// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Rolling stripe fringes, cross-stripe carry, and worker-local ring scratch.

use splot_recon::{FramePlaneSamples, PlaneBuf, PlaneId, ReconError, ReconSample};

use super::lr_pipeline_state_error;
use crate::Result;
use crate::filters::cdef::{CdefStripScratch, PlaneStrip, PlaneStripMut};
use crate::pipeline::frame_progress::{DirectPlaneTarget, FrontierRows};

const MAX_RETAINED_SCRATCH_SAMPLES: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub(super) struct DepthBufs {
    b8: Vec<u8>,
    b16: Vec<u16>,
}

impl DepthBufs {
    #[inline]
    pub(super) fn get<T: ReconSample>(&mut self) -> &mut Vec<T> {
        T::depth_vec(&mut self.b8, &mut self.b16)
    }

    fn is_bounded(&self) -> bool {
        self.b8.capacity() <= MAX_RETAINED_SCRATCH_SAMPLES
            && self.b16.capacity() <= MAX_RETAINED_SCRATCH_SAMPLES
    }
}

#[derive(Default)]
pub(super) struct WorkerFilterScratch {
    pub(super) ring: [DepthBufs; 3],
    pub(super) post_ccso: [DepthBufs; 3],
    pub(super) overlap: [[DepthBufs; 2]; 3],
    pub(super) cdef: CdefStripScratch,
    pub(super) lossless_saved: DepthBufs,
}

impl WorkerFilterScratch {
    fn is_bounded(&self) -> bool {
        self.ring.iter().all(DepthBufs::is_bounded)
            && self.post_ccso.iter().all(DepthBufs::is_bounded)
            && self
                .overlap
                .iter()
                .all(|pair| pair.iter().all(DepthBufs::is_bounded))
            && self.lossless_saved.is_bounded()
    }
}

std::thread_local! {
    static WORKER_FILTER_SCRATCH: std::cell::Cell<Option<Box<WorkerFilterScratch>>> =
        const { std::cell::Cell::new(None) };
}

pub(super) fn with_bounded_tls_scratch<S: Default, R>(
    key: &'static std::thread::LocalKey<std::cell::Cell<Option<Box<S>>>>,
    is_bounded: fn(&S) -> bool,
    f: impl FnOnce(&mut S) -> R,
) -> R {
    key.with(|slot| {
        let mut scratch = slot.take().unwrap_or_default();
        let result = f(&mut scratch);
        if is_bounded(&scratch) {
            slot.set(Some(scratch));
        }
        result
    })
}

pub(super) fn with_worker_filter_scratch<R>(f: impl FnOnce(&mut WorkerFilterScratch) -> R) -> R {
    with_bounded_tls_scratch(&WORKER_FILTER_SCRATCH, WorkerFilterScratch::is_bounded, f)
}

/// Carries the last `<= margin` deblocked rows across consecutive stripes before
/// `FrontierRows::release_rows` hands those rows to filter workers.
#[derive(Default)]
pub(crate) struct StripeCarry<T: ReconSample> {
    planes: [PlaneBuf<T>; 3],
    rows: [Option<(usize, usize)>; 3],
    sizes: [(usize, usize); 3],
}

impl<T: ReconSample> StripeCarry<T> {
    pub(crate) fn from_samples(mut samples: FramePlaneSamples<T>) -> Self {
        Self {
            planes: [PlaneId::Y, PlaneId::U, PlaneId::V].map(|plane| samples.take(plane)),
            rows: [None; 3],
            sizes: [(0, 0); 3],
        }
    }

    pub(crate) fn into_samples(self) -> FramePlaneSamples<T> {
        let [y, u, v] = self.planes;
        FramePlaneSamples::new(y, Some(u), Some(v))
    }

    pub(crate) fn clear(&mut self) {
        for plane in &mut self.planes {
            plane.clear();
        }
        self.rows = [None; 3];
        self.sizes = [(0, 0); 3];
    }

    fn overlap(
        &self,
        index: usize,
        size: (usize, usize),
        start: usize,
        end: usize,
    ) -> Option<(usize, core::ops::Range<usize>)> {
        let (carry_start, carry_end) = self.rows[index]?;
        if self.sizes[index] != size || start < carry_start || start >= carry_end {
            return None;
        }
        let width = size.0;
        let kept_end = carry_end.min(end);
        let first = (start - carry_start).checked_mul(width)?;
        let last = (kept_end - carry_start).checked_mul(width)?;
        Some((kept_end, first..last))
    }
}

#[derive(Clone, Copy, Default)]
struct FringeMeta {
    width: usize,
    p_start: usize,
    p_end: usize,
    win_start: usize,
    win_end: usize,
    top_rows: usize,
}

/// Only the `<= margin` deblocked boundary rows immediately above and below one stripe.
#[derive(Default)]
pub(crate) struct StripeFringes<T: ReconSample> {
    planes: [PlaneBuf<T>; 3],
    meta: [Option<FringeMeta>; 3],
}

impl<T: ReconSample> StripeFringes<T> {
    pub(super) fn from_samples(mut samples: FramePlaneSamples<T>) -> Self {
        Self {
            planes: [PlaneId::Y, PlaneId::U, PlaneId::V].map(|plane| samples.take(plane)),
            meta: [None; 3],
        }
    }

    pub(super) fn into_samples(self) -> FramePlaneSamples<T> {
        let [y, u, v] = self.planes;
        FramePlaneSamples::new(y, Some(u), Some(v))
    }

    pub(crate) fn capture(
        &mut self,
        frame: &mut FrontierRows<T>,
        carry: &mut StripeCarry<T>,
        luma: (usize, usize),
        margin: usize,
        reads: [bool; 3],
        skip: [bool; 3],
    ) -> Result<()> {
        let sub_y = usize::from(frame.info().pixel_format().subsampling_y());
        let storage_height = frame.info().storage_luma_size().height();
        for (index, plane) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
            let samples = &mut self.planes[index];
            samples.clear();
            self.meta[index] = None;
            let Some((width, height)) = frame.plane_size(plane) else {
                carry.rows[index] = None;
                continue;
            };
            let shift = usize::from(plane != PlaneId::Y) * sub_y;
            let p_start = luma.0 >> shift;
            let p_end = luma.1.div_ceil(1 << shift);
            if luma.0 >= luma.1 || p_start >= p_end || p_end > height {
                return Err(lr_pipeline_state_error());
            }
            if !reads[index] {
                carry.rows[index] = None;
                continue;
            }
            let win_start = p_start.saturating_sub(margin);
            let win_end = p_end.saturating_add(margin).min(height);
            let alloc = |_| {
                crate::error::DecodeError::from(ReconError::WorkspaceAllocationFailed {
                    plane,
                    context: "deblocked stripe fringes",
                })
            };
            if !skip[index] {
                let top_rows = p_start - win_start;
                let bottom_rows = win_end - p_end;
                samples
                    .try_reserve_exact((top_rows + bottom_rows) * width)
                    .map_err(alloc)?;
                if top_rows > 0 {
                    let mut next = win_start;
                    if let Some((kept, rows)) =
                        carry.overlap(index, (width, height), win_start, p_start)
                    {
                        samples.append_samples(
                            carry.planes[index]
                                .get(rows)
                                .ok_or_else(lr_pipeline_state_error)?,
                        );
                        next = kept;
                    }
                    if next < p_start {
                        frame
                            .append_rows(plane, next, p_start, samples)
                            .ok_or_else(lr_pipeline_state_error)?;
                    }
                }
                if bottom_rows > 0 {
                    frame
                        .append_rows(plane, p_end, win_end, samples)
                        .ok_or_else(lr_pipeline_state_error)?;
                }
                self.meta[index] = Some(FringeMeta {
                    width,
                    p_start,
                    p_end,
                    win_start,
                    win_end,
                    top_rows,
                });
            }
            if luma.1 < storage_height {
                let next_carry_start = p_end.saturating_sub(margin);
                let overlap = carry.overlap(index, (width, height), next_carry_start, p_start);
                let carried = &mut carry.planes[index];
                let mut from = next_carry_start;
                if let Some((kept, rows)) = overlap {
                    let count = carried
                        .get(rows.clone())
                        .ok_or_else(lr_pipeline_state_error)?
                        .len();
                    carried.copy_within(rows, 0);
                    carried.truncate(count);
                    from = kept;
                } else {
                    carried.clear();
                }
                carried
                    .try_reserve_exact((p_end - from) * width)
                    .map_err(alloc)?;
                if from < p_end {
                    frame
                        .append_rows(plane, from, p_end, carried)
                        .ok_or_else(lr_pipeline_state_error)?;
                }
                carry.rows[index] = Some((next_carry_start, p_end));
                carry.sizes[index] = (width, height);
            } else {
                carry.rows[index] = None;
            }
        }
        frame
            .release_rows(luma.1)
            .then_some(())
            .ok_or_else(lr_pipeline_state_error)
    }

    #[inline]
    pub(crate) fn row(&self, plane: PlaneId, y: usize) -> Option<&[T]> {
        let meta = self.meta[plane.index()]?;
        let local = if y >= meta.win_start && y < meta.p_start {
            y - meta.win_start
        } else if y >= meta.p_end && y < meta.win_end {
            meta.top_rows + (y - meta.p_end)
        } else {
            return None;
        };
        let start = local.checked_mul(meta.width)?;
        self.planes[plane.index()].get(start..start.checked_add(meta.width)?)
    }

    #[inline]
    pub(super) fn top_rows(&self, plane: PlaneId, y0: usize, y1: usize) -> Option<&[T]> {
        let meta = self.meta[plane.index()]?;
        if y0 < meta.win_start || y1 > meta.p_start || y0 > y1 {
            return None;
        }
        let start = (y0 - meta.win_start).checked_mul(meta.width)?;
        let end = (y1 - meta.win_start).checked_mul(meta.width)?;
        self.planes[plane.index()].get(start..end)
    }

    #[inline]
    pub(super) fn bottom_rows(&self, plane: PlaneId, y0: usize, y1: usize) -> Option<&[T]> {
        let meta = self.meta[plane.index()]?;
        if y0 < meta.p_end || y1 > meta.win_end || y0 > y1 {
            return None;
        }
        let start = meta
            .top_rows
            .checked_add(y0 - meta.p_end)?
            .checked_mul(meta.width)?;
        let end = meta
            .top_rows
            .checked_add(y1 - meta.p_end)?
            .checked_mul(meta.width)?;
        self.planes[plane.index()].get(start..end)
    }

    #[inline]
    pub(super) fn window_bounds(
        &self,
        plane: PlaneId,
        p_start: usize,
        p_end: usize,
    ) -> (usize, usize) {
        self.meta[plane.index()].map_or((p_start, p_end), |m| (m.win_start, m.win_end))
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct OverlapSpan {
    pub(super) width: usize,
    pub(super) frame_height: usize,
    pub(super) origin_y: usize,
    pub(super) rows: usize,
}

#[inline]
pub(super) fn ensure_slice<'a, T: ReconSample>(
    buf: &'a mut Vec<T>,
    len: usize,
    plane: PlaneId,
    context: &'static str,
) -> Result<&'a mut [T]> {
    if buf.len() < len {
        buf.try_reserve(len - buf.len())
            .map_err(|_| ReconError::WorkspaceAllocationFailed { plane, context })?;
        buf.resize(len, T::default());
    }
    Ok(&mut buf[..len])
}

#[inline]
fn copy_strided_rows<T: Copy>(src: &[T], stride: usize, w: usize, out: &mut [T]) -> Option<()> {
    if out.is_empty() {
        return Some(());
    }
    if stride == w {
        out.copy_from_slice(src.get(..out.len())?);
        return Some(());
    }
    let rows = out.len() / w;
    let need = rows.checked_sub(1)?.checked_mul(stride)?.checked_add(w)?;
    let src = src.get(..need)?;
    for (d, s) in out.chunks_exact_mut(w).zip(src.chunks(stride)) {
        d.copy_from_slice(&s[..w]);
    }
    Some(())
}

pub(super) fn stage_deblocked_rows<T: ReconSample>(
    buf: &mut Vec<T>,
    (y0, y1): (usize, usize),
    dest: &DirectPlaneTarget<T>,
    plane: PlaneId,
    fringes: &StripeFringes<T>,
    external: Option<PlaneStrip<'_, T>>,
    context: &'static str,
) -> Result<()> {
    let w = dest.width();
    let rows = y1.saturating_sub(y0);
    let out = ensure_slice(buf, rows * w, plane, context)?;
    if rows == 0 {
        return Ok(());
    }
    if let Some(ext) = external {
        if y0 < ext.origin_y || y1 > ext.end_y() || ext.width != w {
            return Err(lr_pipeline_state_error());
        }
        let off = (y0 - ext.origin_y)
            .checked_mul(ext.stride)
            .ok_or_else(lr_pipeline_state_error)?;
        let src = ext.samples.get(off..).ok_or_else(lr_pipeline_state_error)?;
        return copy_strided_rows(src, ext.stride, w, out).ok_or_else(lr_pipeline_state_error);
    }
    let (oy, ey) = (
        dest.origin_y(),
        dest.end_y().ok_or_else(lr_pipeline_state_error)?,
    );
    let mut dst_off = 0;
    if y0 < oy {
        let top_end = oy.min(y1);
        let src = fringes
            .top_rows(plane, y0, top_end)
            .ok_or_else(lr_pipeline_state_error)?;
        out[dst_off..dst_off + src.len()].copy_from_slice(src);
        dst_off += src.len();
    }
    let mid_start = y0.max(oy);
    let mid_end = y1.min(ey);
    if mid_start < mid_end {
        let stride = dest.stride();
        let off = (mid_start - oy)
            .checked_mul(stride)
            .ok_or_else(lr_pipeline_state_error)?;
        let len = (mid_end - mid_start) * w;
        let src = dest
            .samples()
            .get(off..)
            .ok_or_else(lr_pipeline_state_error)?;
        copy_strided_rows(src, stride, w, &mut out[dst_off..dst_off + len])
            .ok_or_else(lr_pipeline_state_error)?;
        dst_off += len;
    }
    if y1 > ey {
        let bot_start = y0.max(ey);
        let src = fringes
            .bottom_rows(plane, bot_start, y1)
            .ok_or_else(lr_pipeline_state_error)?;
        out[dst_off..dst_off + src.len()].copy_from_slice(src);
    }
    Ok(())
}

pub(super) fn copy_target_rows<T: ReconSample>(
    dest: &DirectPlaneTarget<T>,
    (y0, y1): (usize, usize),
    buf: &mut Vec<T>,
    plane: PlaneId,
) -> Result<()> {
    let (oy, ey, w, stride) = (
        dest.origin_y(),
        dest.end_y().ok_or_else(lr_pipeline_state_error)?,
        dest.width(),
        dest.stride(),
    );
    if y0 < oy || y1 > ey || y0 > y1 {
        return Err(lr_pipeline_state_error());
    }
    let out = ensure_slice(buf, (y1 - y0) * w, plane, "post-CCSO LR source")?;
    let off = (y0 - oy)
        .checked_mul(stride)
        .ok_or_else(lr_pipeline_state_error)?;
    let src = dest
        .samples()
        .get(off..)
        .ok_or_else(lr_pipeline_state_error)?;
    copy_strided_rows(src, stride, w, out).ok_or_else(lr_pipeline_state_error)
}

#[inline]
pub(super) fn target_strip<T: ReconSample>(
    target: &DirectPlaneTarget<T>,
) -> Result<PlaneStrip<'_, T>> {
    let origin_y = target.origin_y();
    let end_y = target.end_y().ok_or_else(lr_pipeline_state_error)?;
    Ok(PlaneStrip {
        samples: target.samples(),
        width: target.width(),
        stride: target.stride(),
        frame_height: target.frame_height(),
        origin_y,
        rows: end_y - origin_y,
    })
}

pub(super) fn target_strip_mut<T: ReconSample>(
    target: &mut DirectPlaneTarget<T>,
) -> Result<PlaneStripMut<'_, T>> {
    let (origin_y, end_y) = (
        target.origin_y(),
        target.end_y().ok_or_else(lr_pipeline_state_error)?,
    );
    target_sub_strip_mut(target, origin_y, end_y)
}

pub(super) fn target_sub_strip_mut<T: ReconSample>(
    target: &mut DirectPlaneTarget<T>,
    start_y: usize,
    end_y: usize,
) -> Result<PlaneStripMut<'_, T>> {
    let target_end = target.end_y().ok_or_else(lr_pipeline_state_error)?;
    let (width, stride, frame_height, origin_y) = (
        target.width(),
        target.stride(),
        target.frame_height(),
        target.origin_y(),
    );
    if start_y < origin_y || end_y > target_end || start_y > end_y {
        return Err(lr_pipeline_state_error());
    }
    let rows = end_y - start_y;
    let off = (start_y - origin_y)
        .checked_mul(stride)
        .ok_or_else(lr_pipeline_state_error)?;
    let len = rows
        .checked_mul(stride)
        .ok_or_else(lr_pipeline_state_error)?;
    let samples = target
        .samples_mut()
        .get_mut(off..off + len)
        .ok_or_else(lr_pipeline_state_error)?;
    Ok(PlaneStripMut {
        samples,
        width,
        stride,
        frame_height,
        origin_y: start_y,
        rows,
    })
}

pub(super) fn overlap_strip<'a, T: ReconSample>(
    span: &OverlapSpan,
    buf: &'a mut DepthBufs,
) -> Option<PlaneStrip<'a, T>> {
    overlap_strip_mut(*span, buf).map(PlaneStripMut::into_strip)
}

pub(super) fn dense_sub_strip_mut<T: ReconSample>(
    buf: &mut DepthBufs,
    (width, frame_height, base_y): (usize, usize, usize),
    (y0, y1): (usize, usize),
) -> Result<PlaneStripMut<'_, T>> {
    let start = y0
        .checked_sub(base_y)
        .and_then(|r| r.checked_mul(width))
        .ok_or_else(lr_pipeline_state_error)?;
    let end = y1
        .checked_sub(base_y)
        .and_then(|r| r.checked_mul(width))
        .ok_or_else(lr_pipeline_state_error)?;
    let samples = buf
        .get::<T>()
        .get_mut(start..end)
        .ok_or_else(lr_pipeline_state_error)?;
    Ok(PlaneStripMut {
        samples,
        width,
        stride: width,
        frame_height,
        origin_y: y0,
        rows: y1.saturating_sub(y0),
    })
}

pub(super) fn overlap_strip_mut<T: ReconSample>(
    span: OverlapSpan,
    buf: &mut DepthBufs,
) -> Option<PlaneStripMut<'_, T>> {
    let len = span.rows * span.width;
    (span.rows > 0).then(|| PlaneStripMut {
        samples: &mut buf.get::<T>()[..len],
        width: span.width,
        stride: span.width,
        frame_height: span.frame_height,
        origin_y: span.origin_y,
        rows: span.rows,
    })
}
