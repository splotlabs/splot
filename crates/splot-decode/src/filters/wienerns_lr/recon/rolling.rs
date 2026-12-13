// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Rolling stripe fringes, cross-stripe carry, and worker-local ring scratch.

use splot_recon::{FramePlaneSamples, PlaneBuf, PlaneId, ReconError, ReconSample};

use super::lr_pipeline_state_error;
use crate::Result;
use crate::filters::cdef::{CdefStripScratch, PlaneStrip, PlaneStripMut};
use crate::pipeline::frame_progress::{DirectPlaneTarget, DirectStripeTarget, FrontierRows};

const MAX_RETAINED_SCRATCH_SAMPLES: usize = 256 * 1024;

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
pub(crate) struct StripeCarry<T: ReconSample> {
    planes: [PlaneBuf<T>; 3],
    rows: [Option<(usize, usize)>; 3],
    sizes: [(usize, usize); 3],
}

impl<T: ReconSample> Default for StripeCarry<T> {
    fn default() -> Self {
        Self {
            planes: std::array::from_fn(|_| PlaneBuf::default()),
            rows: [None; 3],
            sizes: [(0, 0); 3],
        }
    }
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
pub(crate) struct StripeFringes<T: ReconSample> {
    planes: [PlaneBuf<T>; 3],
    meta: [Option<FringeMeta>; 3],
}

impl<T: ReconSample> Default for StripeFringes<T> {
    fn default() -> Self {
        Self {
            planes: std::array::from_fn(|_| PlaneBuf::default()),
            meta: [None; 3],
        }
    }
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

pub(super) fn reserve_vec<T: ReconSample>(
    buf: &mut Vec<T>,
    len: usize,
    plane: PlaneId,
    context: &'static str,
) -> Result<()> {
    if buf.len() < len {
        buf.try_reserve_exact(len - buf.len())
            .map_err(|_| ReconError::WorkspaceAllocationFailed { plane, context })?;
    }
    buf.resize(len, T::default());
    Ok(())
}

pub(super) fn read_deblocked_row<'a, T: ReconSample>(
    plane: PlaneId,
    y: usize,
    target: &'a DirectStripeTarget<T>,
    fringes: &'a StripeFringes<T>,
    external: Option<PlaneStrip<'a, T>>,
) -> Option<&'a [T]> {
    if let Some(ext) = external {
        return ext.row(y);
    }
    if let Some(row) = target.get(plane).and_then(|d| d.row(y)) {
        return Some(row);
    }
    fringes.row(plane, y)
}

pub(super) fn roll_ring_plane<'a, T: ReconSample>(
    buf: &mut Vec<T>,
    bounds: &mut (usize, usize),
    (want_start, want_end): (usize, usize),
    width: usize,
    plane: PlaneId,
    read_row: impl Fn(usize) -> Option<&'a [T]>,
) -> Result<()> {
    let (prev_start, prev_end) = *bounds;
    let keep_start = want_start.max(prev_start);
    let keep_end = want_end.min(prev_end);
    let need_len = want_end.saturating_sub(want_start) * width;
    if keep_start < keep_end {
        let src_start = (keep_start - prev_start) * width;
        let src_end = (keep_end - prev_start) * width;
        let dst_start = (keep_start - want_start) * width;
        if buf.len() < need_len {
            reserve_vec(buf, need_len, plane, "CDEF rolling ring")?;
        }
        buf.copy_within(src_start..src_end, dst_start);
        buf.truncate(need_len);
    } else {
        reserve_vec(buf, need_len, plane, "CDEF rolling ring")?;
    }
    let fill = |buf: &mut [T], rows: core::ops::Range<usize>| -> Result<()> {
        for y in rows {
            let src = read_row(y).ok_or_else(lr_pipeline_state_error)?;
            let off = (y - want_start) * width;
            buf[off..off + width].copy_from_slice(src);
        }
        Ok(())
    };
    if keep_start < keep_end {
        fill(buf, want_start..keep_start)?;
        fill(buf, keep_end..want_end)?;
    } else {
        fill(buf, want_start..want_end)?;
    }
    *bounds = (want_start, want_end);
    Ok(())
}

pub(super) fn target_strip_mut<T: ReconSample>(
    target: &mut DirectPlaneTarget<T>,
) -> Result<PlaneStripMut<'_, T>> {
    let end_y = target.end_y().ok_or_else(lr_pipeline_state_error)?;
    let (width, stride, frame_height, origin_y) = (
        target.width(),
        target.stride(),
        target.frame_height(),
        target.origin_y(),
    );
    let rows = end_y
        .checked_sub(origin_y)
        .ok_or_else(lr_pipeline_state_error)?;
    Ok(PlaneStripMut {
        samples: target.samples_mut(),
        width,
        stride,
        frame_height,
        origin_y,
        rows,
    })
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
    let off = (start_y - origin_y)
        .checked_mul(stride)
        .ok_or_else(lr_pipeline_state_error)?;
    let rows = end_y - start_y;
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

pub(super) fn overlap_strip_mut<T: ReconSample>(
    span: OverlapSpan,
    buf: &mut DepthBufs,
) -> Option<PlaneStripMut<'_, T>> {
    (span.rows > 0).then(|| PlaneStripMut {
        samples: buf.get::<T>(),
        width: span.width,
        stride: span.width,
        frame_height: span.frame_height,
        origin_y: span.origin_y,
        rows: span.rows,
    })
}

pub(super) fn overlap_sub_strip_mut<T: ReconSample>(
    span: OverlapSpan,
    buf: &mut DepthBufs,
    strip_y: usize,
    strip_end: usize,
    shift: usize,
) -> Option<PlaneStripMut<'_, T>> {
    if span.rows == 0 {
        return None;
    }
    let s0 = strip_y >> shift;
    let s1 = strip_end
        .div_ceil(1 << shift)
        .min(span.origin_y + span.rows);
    if s0 < span.origin_y || s0 >= s1 {
        return None;
    }
    let off = (s0 - span.origin_y) * span.width;
    let len = (s1 - s0) * span.width;
    Some(PlaneStripMut {
        samples: &mut buf.get::<T>()[off..off + len],
        width: span.width,
        stride: span.width,
        frame_height: span.frame_height,
        origin_y: s0,
        rows: s1 - s0,
    })
}
