// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Rolling stripe fringes, cross-stripe carry, and worker-local ring scratch.

use splot_recon::{FramePlaneSamples, PlaneBuf, PlaneId, ReconError, ReconSample};

use super::{LR_EDGE_PAD, lr_pipeline_state_error};
use crate::Result;
use crate::filters::cdef::{CdefStripScratch, PlaneStrip, PlaneStripMut};
use crate::pipeline::frame_progress::{DirectPlaneTarget, FrontierRows};

/// Luma columns a stripe pass computes beyond the columns it keeps, covering every filter tap that reads a neighbour.
pub(super) const SPLIT_HALO: usize = 8;

const MAX_RETAINED_SCRATCH_SAMPLES: usize = 2 * 1024 * 1024;

gen_structs! {
    #[derive(Default)]
    pub(super) struct DepthBufs { b8: Vec<u8>, b16: Vec<u16> }
    #[derive(Default)]
    pub(super) struct WorkerFilterScratch {
        pub(super) ring: [DepthBufs; 3],
        pub(super) overlap: [[DepthBufs; 2]; 3], pub(super) cdef: CdefStripScratch,
        pub(super) lossless_saved: DepthBufs,
    }
    #[derive(Default)]
    pub(super) struct PartOutput { pub(super) planes: [DepthBufs; 3] }
    #[derive(Default)]
    pub(crate) struct StripeCarry[T: ReconSample] { planes: [PlaneBuf<T>; 3], rows: [Option<(usize, usize)>; 3], geoms: [(usize, usize, usize); 3] }
    #[derive(Clone, Copy, Default)]
    struct FringeMeta { width: usize, stride: usize, p_start: usize, p_end: usize, win_start: usize, win_end: usize, top_rows: usize }
    #[derive(Default)]
    pub(crate) struct StripeFringes[T: ReconSample] { planes: [PlaneBuf<T>; 3], meta: [Option<FringeMeta>; 3] }
    #[derive(Clone, Copy, Default)]
    pub(super) struct StripMeta { pub(super) width: usize, pub(super) stride: usize, pub(super) frame_height: usize, pub(super) origin_y: usize, pub(super) rows: usize }
}

std::thread_local! {
    static WORKER_FILTER_SCRATCH: std::cell::Cell<Option<Box<WorkerFilterScratch>>> = const { std::cell::Cell::new(None) };
    static PART_OUTPUT: std::cell::Cell<Option<Box<PartOutput>>> = const { std::cell::Cell::new(None) };
    static SPLIT_RING: std::cell::Cell<Option<Box<PartOutput>>> = const { std::cell::Cell::new(None) };
}

impl DepthBufs {
    def_fns! {
        #[inline] pub(super) fn get[T: ReconSample](&mut self) -> &mut Vec<T> => T::depth_vec(&mut self.b8, &mut self.b16);
        fn is_bounded(&self) -> bool => self.b8.capacity() <= MAX_RETAINED_SCRATCH_SAMPLES && self.b16.capacity() <= MAX_RETAINED_SCRATCH_SAMPLES;
    }
}

impl PartOutput {
    def_fns! { fn is_bounded(&self) -> bool => self.planes.iter().all(DepthBufs::is_bounded); }
}

impl WorkerFilterScratch {
    def_fns! {
        fn is_bounded(&self) -> bool => self.ring.iter().all(DepthBufs::is_bounded)
            && self.overlap.iter().all(|pair| pair.iter().all(DepthBufs::is_bounded))
            && self.lossless_saved.is_bounded();
    }
}

impl<T: ReconSample> StripeCarry<T> {
    def_fns! {
        pub(crate) fn from_samples(mut samples: FramePlaneSamples<T>) -> Self => Self {
            planes: [PlaneId::Y, PlaneId::U, PlaneId::V].map(|plane| samples.take(plane)),
            rows: [None; 3], geoms: [(0, 0, 0); 3],
        };
        pub(crate) fn into_samples(self) -> FramePlaneSamples<T> => {
            let [y, u, v] = self.planes;
            FramePlaneSamples::new(y, Some(u), Some(v))
        };
        pub(crate) fn clear(&mut self) => {
            for plane in &mut self.planes { plane.clear(); }
            (self.rows, self.geoms) = ([None; 3], [(0, 0, 0); 3]);
        };
    }
}

impl<T: ReconSample> StripeFringes<T> {
    def_fns! {
        pub(super) fn from_samples(mut samples: FramePlaneSamples<T>) -> Self => Self {
            planes: [PlaneId::Y, PlaneId::U, PlaneId::V].map(|plane| samples.take(plane)), meta: [None; 3],
        };
        pub(super) fn into_samples(self) -> FramePlaneSamples<T> => {
            let [y, u, v] = self.planes;
            FramePlaneSamples::new(y, Some(u), Some(v))
        };
        pub(crate) fn capture(&mut self, frame: &mut FrontierRows<T>, carry: &mut StripeCarry<T>, luma: (usize, usize), tile_edges: [bool; 2], reads: [bool; 3], skip: [bool; 3]) -> Result<()> => {
            let (sub_y, storage_height) = (usize::from(frame.info().pixel_format().subsampling_y()), frame.info().storage_luma_size().height());
            if skip == [true; 3] && luma.1 >= storage_height {
                (self.meta, carry.rows) = ([None; 3], [None; 3]);
                return frame.release_rows(luma.1).then_some(()).ok_or_else(lr_pipeline_state_error);
            }
            for (index, plane) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
                let samples = &mut self.planes[index];
                samples.clear();
                self.meta[index] = None;
                let Some((width, height)) = frame.plane_size(plane) else { carry.rows[index] = None; continue; };
                let stride = frame.plane_stride(plane).ok_or_else(lr_pipeline_state_error)?;
                let (geom, shift) = ((width, height, stride), usize::from(plane != PlaneId::Y) * sub_y);
                let (p_start, p_end) = (luma.0 >> shift, luma.1.div_ceil(1 << shift));
                if luma.0 >= luma.1 || p_start >= p_end || p_end > height { return Err(lr_pipeline_state_error()); }
                if !reads[index] { carry.rows[index] = None; continue; }
                let [above, below] = tile_edges.map(|edge| super::STRIPE_WINDOW_MARGIN + usize::from(edge) * (super::TILE_ROW_FRINGE_MARGIN >> shift));
                let (win_start, win_end) = (p_start.saturating_sub(above), p_end.saturating_add(below).min(height));
                let alloc = |_| crate::error::DecodeError::from(ReconError::WorkspaceAllocationFailed { plane, context: "deblocked stripe fringes" });
                let carried = &mut carry.planes[index];
                let top_rows = p_start - win_start;
                if top_rows > 0 && (carry.rows[index] != Some((win_start, p_start)) || carry.geoms[index] != geom || carried.len() != top_rows * stride) {
                    return Err(lr_pipeline_state_error());
                }
                if !skip[index] {
                    if top_rows > 0 { core::mem::swap(samples, carried); }
                    if win_end > p_end {
                        samples.try_reserve_exact((win_end - p_end) * stride).map_err(alloc)?;
                        frame.append_rows(plane, p_end, win_end, samples).ok_or_else(lr_pipeline_state_error)?;
                    }
                    self.meta[index] = Some(FringeMeta { width, stride, p_start, p_end, win_start, win_end, top_rows });
                }
                if luma.1 < storage_height {
                    let next_carry_start = p_end.saturating_sub(below);
                    let from = next_carry_start.max(p_start);
                    let kept = (from - next_carry_start) * stride;
                    if kept > top_rows * stride { return Err(lr_pipeline_state_error()); }
                    if kept == 0 { carried.clear(); }
                    else if skip[index] {
                        carried.copy_within(top_rows * stride - kept.., 0);
                        carried.truncate(kept);
                    }
                    carried.try_reserve_exact((p_end - next_carry_start) * stride - carried.len()).map_err(alloc)?;
                    if kept > 0 && !skip[index] { carried.append_samples(&samples[top_rows * stride - kept..top_rows * stride]); }
                    if from < p_end { frame.append_rows(plane, from, p_end, carried).ok_or_else(lr_pipeline_state_error)?; }
                    (carry.rows[index], carry.geoms[index]) = (Some((next_carry_start, p_end)), geom);
                } else { carry.rows[index] = None; }
            }
            frame.release_rows(luma.1).then_some(()).ok_or_else(lr_pipeline_state_error)
        };
        #[inline]
        pub(crate) fn row(&self, plane: PlaneId, y: usize) -> Option<&[T]> => {
            let m = self.meta[plane.index()]?;
            let local = if y >= m.win_start && y < m.p_start { y - m.win_start } else if y >= m.p_end && y < m.win_end { m.top_rows + (y - m.p_end) } else { return None; };
            let start = local.checked_mul(m.stride)?;
            self.planes[plane.index()].get(start..start.checked_add(m.width)?)
        };
        #[inline]
        fn slice_rows(&self, plane: PlaneId, base: usize, count: usize) -> Option<&[T]> => {
            let s = self.meta[plane.index()]?.stride;
            self.planes[plane.index()].get(base.checked_mul(s)?..base.checked_add(count)?.checked_mul(s)?)
        };
        #[inline]
        pub(super) fn top_rows(&self, plane: PlaneId, y0: usize, y1: usize) -> Option<&[T]> => {
            let m = self.meta[plane.index()]?;
            (y0 >= m.win_start && y1 <= m.p_start && y0 <= y1).then(|| self.slice_rows(plane, y0 - m.win_start, y1 - y0))?
        };
        #[inline]
        pub(super) fn bottom_rows(&self, plane: PlaneId, y0: usize, y1: usize) -> Option<&[T]> => {
            let m = self.meta[plane.index()]?;
            (y0 >= m.p_end && y1 <= m.win_end && y0 <= y1).then(|| self.slice_rows(plane, m.top_rows.checked_add(y0 - m.p_end)?, y1 - y0))?
        };
        #[inline]
        pub(super) fn window_bounds(&self, plane: PlaneId, p_start: usize, p_end: usize) -> (usize, usize) =>
            self.meta[plane.index()].map_or((p_start, p_end), |m| (m.win_start, m.win_end));
    }
}

impl StripMeta {
    def_fns! {
        #[inline]
        pub(super) fn strip[T: ReconSample](self, buf: &mut DepthBufs) -> PlaneStrip<'_, T> => PlaneStrip {
            samples: &buf.get::<T>()[..self.rows * self.stride], width: self.width, stride: self.stride,
            frame_height: self.frame_height, origin_y: self.origin_y, rows: self.rows,
        };
        /// The staged rows this meta names: a window of `shared` when the stripe is split, else `buf`.
        #[inline]
        pub(super) fn ring_strip['s, T: ReconSample](self, shared: Option<PlaneStrip<'s, T>>, buf: &'s mut DepthBufs) -> Result<PlaneStrip<'s, T>> => match shared {
            None => Ok(self.strip(buf)),
            Some(s) => {
                let off = self.origin_y.checked_sub(s.origin_y).and_then(|r| r.checked_mul(s.stride)).ok_or_else(lr_pipeline_state_error)?;
                let samples = s.samples.get(off..off + self.rows * s.stride).ok_or_else(lr_pipeline_state_error)?;
                Ok(PlaneStrip { samples, origin_y: self.origin_y, rows: self.rows, ..s })
            }
        };
        #[inline]
        pub(super) fn opt_strip[T: ReconSample](self, buf: &mut DepthBufs) -> Option<PlaneStrip<'_, T>> => (self.rows > 0).then(|| self.strip(buf));
        #[inline]
        pub(super) fn strip_mut[T: ReconSample](self, buf: &mut DepthBufs) -> Option<PlaneStripMut<'_, T>> => (self.rows > 0).then(|| PlaneStripMut {
            samples: &mut buf.get::<T>()[..self.rows * self.stride], width: self.width, stride: self.stride,
            frame_height: self.frame_height, origin_y: self.origin_y, rows: self.rows,
        });
    }
}

def_fns! {
    pub(super) fn with_bounded_tls_scratch[S: Default, R](key: &'static std::thread::LocalKey<std::cell::Cell<Option<Box<S>>>>, is_bounded: fn(&S) -> bool, f: impl FnOnce(&mut S) -> R) -> R => {
        key.with(|slot| {
            let mut scratch = slot.take().unwrap_or_default();
            let result = f(&mut scratch);
            if is_bounded(&scratch) { slot.set(Some(scratch)); }
            result
        })
    };
    pub(super) fn with_worker_filter_scratch[R](f: impl FnOnce(&mut WorkerFilterScratch) -> R) -> R =>
        with_bounded_tls_scratch(&WORKER_FILTER_SCRATCH, WorkerFilterScratch::is_bounded, f);
    pub(super) fn with_part_output[R](f: impl FnOnce(&mut PartOutput) -> R) -> R =>
        with_bounded_tls_scratch(&PART_OUTPUT, PartOutput::is_bounded, f);
    /// Takes this thread's spare split-stripe ring, keeping its sample counts so restaging writes no fill.
    pub(super) fn take_split_ring[T: ReconSample]() -> [Vec<T>; 3] =>
        with_bounded_tls_scratch(&SPLIT_RING, PartOutput::is_bounded, |o| o.planes.each_mut().map(|p| core::mem::take(p.get::<T>())));
    pub(super) fn give_split_ring[T: ReconSample](planes: [Vec<T>; 3]) =>
        with_bounded_tls_scratch(&SPLIT_RING, PartOutput::is_bounded, |o| for (slot, plane) in o.planes.iter_mut().zip(planes) { if plane.capacity() > slot.get::<T>().capacity() { *slot.get::<T>() = plane; } });
    #[inline]
    pub(super) fn ensure_slice['a, T: ReconSample](buf: &'a mut Vec<T>, len: usize, plane: PlaneId, context: &'static str) -> Result<&'a mut [T]> => {
        if buf.len() < len {
            buf.try_reserve(len - buf.len()).map_err(|_| ReconError::WorkspaceAllocationFailed { plane, context })?;
            buf.resize(len, T::default());
        }
        Ok(&mut buf[..len])
    };
    /// Copies deblocked rows `y0..y1` from `mid` and the fringes around it; `cols` limits the copy to those columns.
    pub(super) fn stage_deblocked_rows[T: ReconSample](out: &mut [T], (y0, y1): (usize, usize), mid: PlaneStrip<'_, T>, plane: PlaneId, fringes: &StripeFringes<T>, cols: Option<(usize, usize)>) -> Result<()> => {
        let (stride, rows) = (mid.stride, y1.saturating_sub(y0));
        let out = out.get_mut(..rows * stride).ok_or_else(lr_pipeline_state_error)?;
        if rows == 0 { return Ok(()); }
        let ((oy, ey), mut dst_off) = ((mid.origin_y, mid.end_y()), 0);
        if let Some((c0, c1)) = cols {
            for (y, dst) in (y0..y1).zip(out.chunks_exact_mut(stride)) {
                let src = if (oy..ey).contains(&y) { mid.row(y) } else { fringes.row(plane, y) };
                dst.get_mut(c0..c1).ok_or_else(lr_pipeline_state_error)?.copy_from_slice(src.and_then(|r| r.get(c0..c1)).ok_or_else(lr_pipeline_state_error)?);
            }
            return Ok(());
        }
        if y0 < oy {
            let src = fringes.top_rows(plane, y0, oy.min(y1)).ok_or_else(lr_pipeline_state_error)?;
            out[dst_off..dst_off + src.len()].copy_from_slice(src);
            dst_off += src.len();
        }
        let (mid_start, mid_end) = (y0.max(oy), y1.min(ey));
        if mid_start < mid_end {
            let (off, len) = ((mid_start - oy) * stride, (mid_end - mid_start) * stride);
            out[dst_off..dst_off + len].copy_from_slice(mid.samples.get(off..off + len).ok_or_else(lr_pipeline_state_error)?);
            dst_off += len;
        }
        if y1 > ey {
            let src = fringes.bottom_rows(plane, y0.max(ey), y1).ok_or_else(lr_pipeline_state_error)?;
            out[dst_off..dst_off + src.len()].copy_from_slice(src);
        }
        Ok(())
    };
    /// Copies rows `y0..y1` of `src` (columns `c0..c1`) into an LR source with edge padding at the frame sides.
    pub(super) fn copy_target_rows[T: ReconSample](src: PlaneStrip<'_, T>, (y0, y1): (usize, usize), buf: &mut Vec<T>, plane: PlaneId, (c0, c1): (usize, usize)) -> Result<()> => {
        let (oy, ey, stride, width) = (src.origin_y, src.end_y(), src.stride, src.width);
        if y0 < oy || y1 > ey || y0 > y1 || c0 >= c1 || c1 > width || stride < width + 2 * LR_EDGE_PAD { return Err(lr_pipeline_state_error()); }
        let (len, off) = ((y1 - y0) * stride, (y0 - oy) * stride);
        let out = ensure_slice(buf, LR_EDGE_PAD + len, plane, "post-CCSO LR source")?;
        let rows = src.samples.get(off..off + len).ok_or_else(lr_pipeline_state_error)?;
        if (c0, c1) == (0, width) { out[LR_EDGE_PAD..].copy_from_slice(rows); }
        else { for (dst, row) in out[LR_EDGE_PAD..].chunks_exact_mut(stride).zip(rows.chunks_exact(stride)) { dst[c0..c1].copy_from_slice(&row[c0..c1]); } }
        for row in (LR_EDGE_PAD..out.len()).step_by(stride) {
            if c0 == 0 { let first = out[row]; out[row - LR_EDGE_PAD..row].fill(first); }
            if c1 == width { let last = out[row + width - 1]; out[row + width..row + width + LR_EDGE_PAD].fill(last); }
        }
        Ok(())
    };
    #[inline]
    pub(super) fn target_strip[T: ReconSample](t: &DirectPlaneTarget<T>) -> PlaneStrip<'_, T> => PlaneStrip {
        samples: t.samples(), width: t.width(), stride: t.stride(), frame_height: t.frame_height(), origin_y: t.origin_y(), rows: t.end_y() - t.origin_y(),
    };
    #[inline]
    pub(super) fn strip_view['a, T: ReconSample](s: &'a PlaneStripMut<'_, T>) -> PlaneStrip<'a, T> => PlaneStrip {
        samples: s.samples, width: s.width, stride: s.stride, frame_height: s.frame_height, origin_y: s.origin_y, rows: s.rows,
    };
    #[inline]
    pub(super) fn target_strip_mut[T: ReconSample](t: &mut DirectPlaneTarget<T>) -> PlaneStripMut<'_, T> => {
        let (width, stride, frame_height, origin_y, rows) = (t.width(), t.stride(), t.frame_height(), t.origin_y(), t.end_y() - t.origin_y());
        PlaneStripMut { samples: t.samples_mut(), width, stride, frame_height, origin_y, rows }
    };
}
