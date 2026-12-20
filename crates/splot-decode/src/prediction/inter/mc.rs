// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
use splot_recon::BitDepth;
use splot_recon::{
    CellPlacement, CurrentFrameSurface, CurrentFrameWorkspace, DecodedFrameInfo, ExtWarpOutput,
    InterpolationFilter, PixelFormat, PlaneId, PlaneMut, PlaneRect, PlaneSlice,
    PreparedWarpPrediction, ReconError, ReconSample, SubpelPredictParams, UnscaledPut,
    WARPED_BLOCK_SIZE, WarpPredictBlockParams, WarpShear, ext_warp_predict_block_with,
    refinemv_window_centre_with,
    subpel_predict_block_compound_average_fast_validated_strided_into_with,
    subpel_predict_block_compound_average_strided_into_with,
    subpel_predict_block_compound_intermediate_into_with, subpel_predict_block_strided_into_with,
    subpel_predict_rows_into_with, subpel_put_block_with,
};

use super::MotionVector;
use super::mv_scaling::PlaneScaling;
use super::reference::{
    ReferenceSamples, compound_last_row, subpel_last_reference_row, subpel_last_row,
    warp_plane_last_row,
};
use crate::Result;
use splot_core::simd::SimdBackend;
use splot_core::span::ByteOffset;
use splot_recon::math::clip3;
#[cfg(test)]
use splot_recon::math::round2_i32;

macro_rules! mc_structs {
    ($($(#[$m:meta])* $vis:vis struct $n:ident $([$($g:tt)*])? { $($(#[$fm:meta])* $fv:vis $f:ident : $t:ty),* $(,)? })*) => {
        $($(#[$m])* $vis struct $n $(<$($g)*>)? { $($(#[$fm])* $fv $f: $t,)* })*
    };
}

macro_rules! mc_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident $([$($g:tt)*])? ($($a:tt)*) $(-> $t:ty)? => $b:block; $($r:tt)*) => { $(#[$m])* $vis const fn $n $(<$($g)*>)? ($($a)*) $(-> $t)? $b mc_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis const fn $n:ident $([$($g:tt)*])? ($($a:tt)*) $(-> $t:ty)? => $b:expr; $($r:tt)*) => { $(#[$m])* $vis const fn $n $(<$($g)*>)? ($($a)*) $(-> $t)? { $b } mc_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) $(-> $t:ty)? => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) $(-> $t)? $b mc_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) $(-> $t:ty)? => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) $(-> $t)? { $b } mc_fns! { $($r)* } };
}

mod blend;
mod compound_average;
mod compound_mask;
mod optflow;
mod refinemv;
use blend::blend_compound_average;
pub use optflow::RefinedUnits;
pub(crate) use optflow::{
    TipUnits, predict_refined_block, predict_tip_units, refine_block_units, refine_tip_units,
};
use refinemv::TipSearchScratch;

/// Equal compound weight (8/16).
pub const CWP_EQUAL: i16 = 8;
const INTER_POST_ROUND: u32 = 4;

pub_structs! {
    /// Luma and chroma block rectangles for motion compensation.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct McBlockRect {
        pub(crate) luma_x: usize, pub(crate) luma_y: usize, pub(crate) luma_w: usize, pub(crate) luma_h: usize,
        pub(crate) chroma_luma_x: usize, pub(crate) chroma_luma_y: usize,
        pub(crate) chroma_luma_w: usize, pub(crate) chroma_luma_h: usize,
    }
}

pub_enums! {
    /// Compound prediction blending mode.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum CompoundBlend {
        Average { implicit_mask: bool, cwp_weight: i16 },
        DiffWeighted { inverse: bool },
        Wedge { index: u8, sign: bool },
    }
}

mc_structs! {
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct CompoundMcBlock['a, T: ReconSample] {
        references: [ReferenceSamples<'a, T>; 2], rect: McBlockRect, mvs: [MotionVector; 2], interp: InterpolationFilter,
        blend: CompoundBlend, optflow_distances: Option<[i32; 2]>, warp_params: &'a [Option<[i32; 6]>; 2],
        has_chroma: bool, sub8x8_chroma: bool, use_refinemv: bool, search_refinemv: bool,
        refinemv_switchable: bool, optflow_sad_threshold: Option<u32>,
    }
    #[derive(Default)]
    pub(crate) struct McScratch {
        compound_predictions: [Vec<i32>; 2],
        samples: crate::support::reusable_scratch::ReusableVecs,
    }
    struct McInstallGuard['a] { scratch: &'a mut McScratch, swapped: bool }
    struct CompoundSubpelPlane['a, T: ReconSample] {
        views: [&'a PlaneSlice<'a, T>; 2], plane_x: usize, plane_y: usize,
        block_w: usize, block_h: usize, scalings: [PlaneScaling; 2],
    }
    struct TranslationalCompoundPlane['a, T: ReconSample] {
        plane: CompoundSubpelPlane<'a, T>, params: [SubpelPredictParams; 2],
    }
}

impl McBlockRect {
    mc_fns! {
        /// Builds a block rect with matching luma and chroma coordinates.
        pub const fn from_luma_rect(luma_x: usize, luma_y: usize, luma_w: usize, luma_h: usize) -> Self => Self {
            luma_x, luma_y, luma_w, luma_h,
            chroma_luma_x: luma_x, chroma_luma_y: luma_y, chroma_luma_w: luma_w, chroma_luma_h: luma_h,
        };
        const fn plane_luma_rect(self, plane: PlaneId) -> (usize, usize, usize, usize) => match plane {
            PlaneId::Y => (self.luma_x, self.luma_y, self.luma_w, self.luma_h),
            PlaneId::U | PlaneId::V => (self.chroma_luma_x, self.chroma_luma_y, self.chroma_luma_w, self.chroma_luma_h),
        };
        pub(in crate::prediction::inter) fn plane_rect(self, plane: PlaneId, sub_x: u32, sub_y: u32) -> (usize, usize, usize, usize) => {
            let (x, y, w, h) = self.plane_luma_rect(plane);
            let (px, py) = (x >> sub_x, y >> sub_y);
            (px, py, ceil_shift(x.saturating_add(w), sub_x).saturating_sub(px), ceil_shift(y.saturating_add(h), sub_y).saturating_sub(py))
        };
    }
}

impl CompoundBlend {
    mc_fns! {
        /// Equal-weight average blend with an optional implicit edge mask.
        pub const fn average_with_implicit_mask(implicit_mask: bool) -> Self => Self::Average { implicit_mask, cwp_weight: CWP_EQUAL };
        /// Sets the CWP weight on an `Average` blend.
        #[must_use]
        pub const fn average_with_cwp_weight(self, cwp_weight: i16) -> Self => match self {
            Self::Average { implicit_mask, .. } => Self::Average { implicit_mask, cwp_weight },
            other => other,
        };
        pub(crate) const fn cwp_weight(self) -> i16 => match self {
            Self::Average { cwp_weight, .. } => cwp_weight,
            Self::DiffWeighted { .. } | Self::Wedge { .. } => CWP_EQUAL,
        };
    }
}

impl Default for CompoundBlend {
    fn default() -> Self {
        Self::average_with_implicit_mask(false)
    }
}

impl<'a, T: ReconSample> CompoundMcBlock<'a, T> {
    mc_fns! {
        pub(crate) const fn new(references: [ReferenceSamples<'a, T>; 2], rect: McBlockRect, mvs: [MotionVector; 2], interp: InterpolationFilter, blend: CompoundBlend) -> Self => Self {
            references, rect, mvs, interp, blend, optflow_distances: None, warp_params: &[None, None],
            has_chroma: true, sub8x8_chroma: false, use_refinemv: false,
            search_refinemv: false, refinemv_switchable: false, optflow_sad_threshold: None,
        };
        pub(crate) const fn with_chroma(mut self, has_chroma: bool) -> Self => { self.has_chroma = has_chroma; self };
        pub(crate) const fn with_refinemv(mut self, use_refinemv: bool) -> Self => { self.use_refinemv = use_refinemv; self.search_refinemv = use_refinemv; self };
        pub(crate) const fn with_refinemv_search(mut self, enabled: bool) -> Self => { self.search_refinemv = self.use_refinemv && enabled; self };
        pub(crate) const fn with_switchable_refinemv(mut self, switchable: bool) -> Self => { self.refinemv_switchable = switchable; self };
        pub(crate) const fn with_sub8x8_chroma(mut self, enabled: bool) -> Self => { self.sub8x8_chroma = enabled; self };
        pub(crate) const fn with_optflow(mut self, distances: Option<[i32; 2]>, sad_threshold: Option<u32>) -> Self => { self.optflow_distances = distances; self.optflow_sad_threshold = sad_threshold; self };
        pub(crate) const fn with_warp(mut self, models: &'a [Option<[i32; 6]>; 2]) -> Self => { self.warp_params = models; self };
    }
}

struct RecycledMcSamples<T: Send + 'static>(Vec<T>);
impl<T: Send + 'static> RecycledMcSamples<T> {
    fn take() -> Self {
        Self(MC_SAMPLES_RECYCLER.with(crate::support::reusable_scratch::take_reusable_vec))
    }
}
impl<T: Send + 'static> std::ops::Deref for RecycledMcSamples<T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl<T: Send + 'static> std::ops::DerefMut for RecycledMcSamples<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
impl<T: Send + 'static> Drop for RecycledMcSamples<T> {
    fn drop(&mut self) {
        MC_SAMPLES_RECYCLER
            .with(|c| crate::support::reusable_scratch::recycle_reusable_vec(c, &mut self.0));
    }
}

impl Drop for McInstallGuard<'_> {
    fn drop(&mut self) {
        if self.swapped {
            self.scratch.swap_with_thread_locals();
        }
        MC_INSTALL_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

impl McScratch {
    mc_fns! {
        pub(crate) fn with_installed[R](&mut self, f: impl FnOnce() -> R) -> R => {
            let nested = MC_INSTALL_DEPTH.with(|d| { let n = d.get() != 0; d.set(d.get().saturating_add(1)); n });
            let mut guard = McInstallGuard { scratch: self, swapped: false };
            if !nested { guard.scratch.swap_with_thread_locals(); guard.swapped = true; }
            f()
        };
        fn swap_with_thread_locals(&mut self) => {
            COMPOUND_PREDICTION_BUFFERS.with(|slot| {
                let mut active = slot.take().unwrap_or_default();
                std::mem::swap(&mut active, &mut self.compound_predictions);
                slot.set(Some(active));
            });
            MC_SAMPLES_RECYCLER.with(|slot| std::mem::swap(&mut *slot.borrow_mut(), &mut self.samples));
        };
    }
}

std::thread_local! {
    static MC_INSTALL_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static COMPOUND_PREDICTION_BUFFERS: std::cell::Cell<Option<[Vec<i32>; 2]>> = const { std::cell::Cell::new(None) };
    static MC_SAMPLES_RECYCLER: std::cell::RefCell<crate::support::reusable_scratch::ReusableVecs> = const { std::cell::RefCell::new(Vec::new()) };
}

mc_fns! {
    pub(crate) const fn mc_planes(pixel_format: PixelFormat) -> [(PlaneId, u32, u32); 3] => {
        let (sx, sy) = (pixel_format.subsampling_x() as u32, pixel_format.subsampling_y() as u32);
        [(PlaneId::Y, 0, 0), (PlaneId::U, sx, sy), (PlaneId::V, sx, sy)]
    };
    pub(super) const fn optflow_unit_size(luma_w: usize, luma_h: usize) -> usize => if luma_w <= 8 && luma_h <= 8 { 4 } else { 8 };
    const fn ceil_shift(value: usize, shift: u32) -> usize => (value >> shift) + if (value & ((1 << shift) - 1)) != 0 { 1 } else { 0 };
}

mc_fns! {
    pub(crate) fn predict_compound_block[T: ReconSample](backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, T>, block: &CompoundMcBlock<'_, T>, offset: ByteOffset) -> Result<()> => {
        if compound_average::predict_translational_direct(backend, sink, block, offset)? { return Ok(()); }
        predict_compound_into(backend, sink, block, offset)
    };

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn motion_compensate_single_block_into[T: ReconSample](
        backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, T>, reference: ReferenceSamples<'_, T>,
        rect: McBlockRect, mv: MotionVector, interp: InterpolationFilter, has_chroma: bool, offset: ByteOffset,
    ) -> Result<()> => {
        let info = sink.info();
        if reference.scaling(PlaneId::Y).is_scaled() {
            return motion_compensate_planes(sink, has_chroma, |sink, plane, sx, sy| {
                predict_plane(backend, sink, reference, plane, rect, mv, interp, (sx, sy), offset)
            });
        }
        let [_, (_, sx, sy), _] = mc_planes(info.pixel_format());
        let chroma = has_chroma.then(|| {
            Some(([reference.settled_plane_view(PlaneId::U)?, reference.settled_plane_view(PlaneId::V)?], unscaled_put(rect, PlaneId::U, (sx, sy), mv, reference)?))
        }).flatten();
        let [luma_put, chroma_put] = match unscaled_put(rect, PlaneId::Y, (0, 0), mv, reference) {
            Some(luma) => {
                let view = luma_view(reference, luma, offset)?;
                subpel_put_block_with(backend, sink, interp, (view, luma), chroma)
            }
            None => [false; 2],
        };
        if !luma_put { predict_plane(backend, sink, reference, PlaneId::Y, rect, mv, interp, (0, 0), offset)?; }
        if has_chroma && !chroma_put {
            for plane in [PlaneId::U, PlaneId::V] {
                predict_plane(backend, sink, reference, plane, rect, mv, interp, (sx, sy), offset)?;
            }
        }
        Ok(())
    };

    #[inline]
    pub(super) fn unscaled_put[T: ReconSample](rect: McBlockRect, plane: PlaneId, (sx, sy): (u32, u32), mv: MotionVector, reference: ReferenceSamples<'_, T>) -> Option<UnscaledPut> => {
        let (x, y, w, h) = rect.plane_rect(plane, sx, sy);
        let start = |pos: usize, mv: i32, sub: u32| ((((pos as i32) << 4) + ((2 * mv) >> sub)) << 6) + 32;
        let scale = reference.scaling(plane);
        Some(UnscaledPut { rect: PlaneRect::new(x, y, w, h).ok()?, start: [start(x, mv.col, sx), start(y, mv.row, sy)], last: [scale.last_x, scale.last_y] })
    };

    #[inline]
    pub(super) fn luma_view['a, T: ReconSample](reference: ReferenceSamples<'a, T>, put: UnscaledPut, offset: ByteOffset) -> Result<&'a PlaneSlice<'a, T>> => {
        if let Some(view) = reference.settled_plane_view(PlaneId::Y) { return Ok(view); }
        let last_row = subpel_last_row(put.start[1], 1 << 10, put.rect.height(), put.last[1]);
        reference.plane_view(PlaneId::Y, last_row, offset)
    };

    fn motion_compensate_planes[T: ReconSample](sink: &mut CurrentFrameSurface<'_, '_, T>, has_chroma: bool, mut predict: impl FnMut(&mut CurrentFrameSurface<'_, '_, T>, PlaneId, u32, u32) -> Result<()>) -> Result<()> => {
        for (plane, sx, sy) in mc_planes(sink.info().pixel_format()) {
            if plane == PlaneId::Y || has_chroma { predict(sink, plane, sx, sy)?; }
        }
        Ok(())
    };

    #[inline]
    pub(super) fn grown[V: Copy + Default](buffer: &mut Vec<V>, len: usize) -> &mut [V] => {
        if buffer.len() < len { buffer.resize(len, V::default()); }
        &mut buffer[..len]
    };

    #[inline]
    pub(super) fn write_plane[T: ReconSample](backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, T>, plane: PlaneId, rect: PlaneRect, predict: impl FnOnce(PlaneMut<'_, T>) -> Result<()>) -> Result<()> => {
        if let Some(output) = sink.rect_rows_mut(plane, rect) { return predict(output); }
        let len = rect.width().checked_mul(rect.height()).ok_or(ReconError::ArithmeticOverflow { context: "staged plane prediction sample count" })?;
        let mut staged = RecycledMcSamples::<T>::take();
        staged.clear();
        staged.resize(len, T::default());
        predict(PlaneMut::new(&mut staged, rect.width(), rect.width(), rect.height()).ok_or(ReconError::InvalidBounds { context: "staged plane prediction rows" })?)?;
        Ok(sink.write_rect_with(backend, plane, rect, &staged, rect.width())?)
    };

    /// The contiguous rows of a `write_plane` target, for predictors that still index by stride.
    pub(super) fn whole_rows['a, T](output: PlaneMut<'a, T>) -> Result<(&'a mut [T], usize)> => {
        Ok(output.into_full_rows().ok_or(ReconError::InvalidBounds { context: "whole-row prediction target" })?)
    };

    pub(super) fn predict_compound_into[T: ReconSample](backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, T>, block: &CompoundMcBlock<'_, T>, offset: ByteOffset) -> Result<()> => {
        if compound_mask::predict(backend, sink, block, offset)? { return Ok(()); }
        let (info, shears) = (sink.info(), block.warp_params.map(|w| w.and_then(WarpShear::new)));
        with_compound_predictions(|buffers| {
            motion_compensate_planes(sink, block.has_chroma, |sink, plane, sx, sy| {
                if plane != PlaneId::Y && block.sub8x8_chroma {
                    return predict_plane(backend, sink, block.references[0], plane, block.rect, block.mvs[0], block.interp, (sx, sy), offset);
                }
                let (x, y, w, h) = block.rect.plane_rect(plane, sx, sy);
                let rect = PlaneRect::new(x, y, w, h)?;
                write_plane(backend, sink, plane, rect, |out| {
                    predict_compound_plane_output(backend, info, (block, shears), (plane, rect, (sx, sy)), offset, buffers, whole_rows(out)?)
                })
            })
        })
    };

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn motion_compensate_single_warp_block_into[T: ReconSample](
        backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, T>, reference: ReferenceSamples<'_, T>,
        rect: McBlockRect, (mv, warp_params): (MotionVector, [i32; 6]), interp: InterpolationFilter,
        (has_chroma, sub8x8_chroma): (bool, bool), offset: ByteOffset,
    ) -> Result<()> => {
        let (mut paired, shear) = (false, WarpShear::new(warp_params));
        motion_compensate_planes(sink, has_chroma, |sink, plane, sx, sy| {
            if plane != PlaneId::Y && sub8x8_chroma {
                return predict_plane(backend, sink, reference, plane, rect, mv, interp, (sx, sy), offset);
            }
            if !paired { paired = predict_warp_plane(backend, sink, reference, (plane, rect, (sx, sy)), (warp_params, shear), offset)?; }
            Ok(())
        })
    };

    #[inline]
    #[expect(clippy::too_many_arguments)]
    fn predict_plane[T: ReconSample](
        backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, T>, reference: ReferenceSamples<'_, T>,
        plane: PlaneId, rect: McBlockRect, mv: MotionVector, interp: InterpolationFilter, (sx, sy): (u32, u32), offset: ByteOffset,
    ) -> Result<()> => {
        let (view, target, params) = plane_prediction(sink.info(), reference, plane, rect, mv, interp, sx, sy, offset)?;
        write_plane(backend, sink, plane, target, |out| Ok(subpel_predict_rows_into_with(backend, view, &params, out)?))
    };

    /// Resolves a single-reference subpel plane slice, target rectangle, and parameters.
    #[expect(clippy::too_many_arguments)]
    #[inline]
    pub fn plane_prediction['a, T: ReconSample](
        info: DecodedFrameInfo, reference: ReferenceSamples<'a, T>, plane: PlaneId, rect: McBlockRect,
        mv: MotionVector, interp: InterpolationFilter, sub_x: u32, sub_y: u32, offset: ByteOffset,
    ) -> Result<(&'a PlaneSlice<'a, T>, PlaneRect, SubpelPredictParams)> => {
        let (px, py, bw, bh) = rect.plane_rect(plane, sub_x, sub_y);
        let scaling = reference.scaling(plane).with_mv(px as i32, py as i32, mv.row, mv.col, sub_x, sub_y);
        let params = scaling.subpel_params(interp, bw, bh, info.bit_depth());
        let view = reference.plane_view(plane, subpel_last_reference_row(&params), offset)?;
        Ok((view, PlaneRect::new(px, py, bw, bh)?, params))
    };

    fn warp_plane_view['a, T: ReconSample](
        reference: ReferenceSamples<'a, T>, plane: PlaneId, rect: (usize, usize, usize, usize),
        warp_params: [i32; 6], (sx, sy): (u32, u32), scaling: PlaneScaling, offset: ByteOffset,
    ) -> Result<&'a PlaneSlice<'a, T>> => {
        reference.settled_plane_view(plane).map_or_else(|| reference.plane_view(plane, warp_plane_last_row(warp_params, rect, sx, sy, scaling), offset), Ok)
    };

    fn warp_block_params[T: ReconSample](
        view: &PlaneSlice<'_, T>, (px, py): (usize, usize), warp_params: [i32; 6], (sx, sy): (u32, u32), scaling: PlaneScaling, bit_depth: splot_recon::BitDepth,
    ) -> WarpPredictBlockParams => WarpPredictBlockParams {
        warp_params, block_x: px as i32, block_y: py as i32, subsampling_x: sx as u8, subsampling_y: sy as u8,
        reference_scale_x: scaling.scale_x, reference_scale_y: scaling.scale_y,
        first_x: 0, first_y: 0, last_x: view.width() as i32 - 1, last_y: view.height() as i32 - 1, bit_depth,
    };

    fn valid_warp['p](params: &'p WarpPredictBlockParams, [bw, bh]: [usize; 2], scaling: PlaneScaling, shear: Option<WarpShear>) -> Result<Option<PreparedWarpPrediction<'p>>> => {
        let Some(shear) = shear.filter(|_| bw >= WARPED_BLOCK_SIZE && bh >= WARPED_BLOCK_SIZE && !scaling.is_scaled()) else { return Ok(None); };
        Ok(Some(PreparedWarpPrediction::with_shear(params, shear)?))
    };

    /// Predicts `plane` of a warped block; `true` when an extended warp of U wrote V too.
    fn predict_warp_plane[T: ReconSample](
        backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, T>, reference: ReferenceSamples<'_, T>,
        (plane, rect, (sx, sy)): (PlaneId, McBlockRect, (u32, u32)), (warp_params, shear): ([i32; 6], Option<WarpShear>), offset: ByteOffset,
    ) -> Result<bool> => {
        let dst = sink.plane_storage_size(plane)?;
        let (px, py, bw, bh) = rect.plane_rect(plane, sx, sy);
        let scaling = *reference.scaling(plane);
        let view_of = |plane| warp_plane_view(reference, plane, (px, py, bw, bh), warp_params, (sx, sy), scaling, offset);
        let view = view_of(plane)?;
        let params = warp_block_params(view, (px, py), warp_params, (sx, sy), scaling, sink.info().bit_depth());
        let Some(prepared) = valid_warp(&params, [bw, bh], scaling, shear)? else {
            let target = PlaneRect::new(px, py, bw, bh)?;
            let bounds = ext_warp_bounds(&params, rect, plane, [bw, bh], sink.info().storage_luma_size(), scaling);
            if plane == PlaneId::U {
                let other = view_of(PlaneId::V)?;
                if (view.width(), view.height()) == (other.width(), other.height()) && let Some(outputs) = sink.chroma_rects_mut(target) {
                    let [first, second] = outputs.map(|(output, stride)| ExtWarpOutput::Clipped { output, stride });
                    ext_warp_predict_block_with(backend, &mut [(view, first), (other, second)], &params, [bw, bh], bounds)?;
                    return Ok(true);
                }
            }
            write_plane(backend, sink, plane, target, |output| {
                let (output, stride) = whole_rows(output)?;
                Ok(ext_warp_predict_block_with(backend, &mut [(view, ExtWarpOutput::Clipped { output, stride })], &params, [bw, bh], bounds)?)
            })?;
            return Ok(false);
        };
        let (vw, vh) = (bw.min(dst.width().saturating_sub(px)), bh.min(dst.height().saturating_sub(py)));
        let (bw, bh) = if vw > 0 && vh > 0 { (vw, vh) } else { (bw, bh) };
        write_plane(backend, sink, plane, PlaneRect::new(px, py, bw, bh)?, |out| {
            let (out, stride) = whole_rows(out)?;
            Ok(prepared.predict_clipped_into_with(backend, view, [px, py, bw, bh], out, stride)?)
        })?;
        Ok(false)
    };

    fn predict_compound_plane_output[T: ReconSample](
        backend: SimdBackend, info: DecodedFrameInfo, (block, shears): (&CompoundMcBlock<'_, T>, [Option<WarpShear>; 2]),
        (plane, target, (sx, sy)): (PlaneId, PlaneRect, (u32, u32)), offset: ByteOffset,
        [first, second]: &mut [Vec<i32>; 2], (samples, stride): (&mut [T], usize),
    ) -> Result<()> => {
        let sz = info.storage_luma_size();
        let (fw, fh) = (sz.width().div_ceil(1 << sx), sz.height().div_ceil(1 << sy));
        let (bw, bh) = (target.width(), target.height());
        let len = bw.checked_mul(bh).ok_or(ReconError::ArithmeticOverflow { context: "compound prediction sample count" })?;
        let run = |r: usize, dst: &mut [i32]| compound_ref_intermediate(backend, info, block.references[r], (plane, block.rect, target), (block.warp_params[r], shears[r], block.mvs[r], block.interp), (sx, sy), offset, dst);
        let (pred0, pred1) = (grown(first, len), grown(second, len));
        let (s0, s1) = (run(0, pred0)?, run(1, pred1)?);
        if !matches!(block.blend, CompoundBlend::Average { .. }) {
            let [_, (_, cx, cy), _] = mc_planes(info.pixel_format());
            let layout = compound_mask::PlaneLayout { plane, size: (bw, bh), sub: (sx, sy), chroma_sub: (cx, cy), scalings: [s0, s1], frame: (fw, fh) };
            return Ok(compound_mask::blend_warp_plane(backend, block, &layout, [pred0, pred1], (samples, stride), info.bit_depth())?);
        }
        Ok(blend_compound_average::<T>(backend, pred0, pred1, info.bit_depth(), bw, bh, block.blend, s0, s1, fw, fh, samples, stride)?)
    };

    #[inline]
    #[expect(clippy::too_many_arguments)]
    fn predict_compound_average_into[T: ReconSample](
        backend: SimdBackend, [first, second]: [&PlaneSlice<'_, T>; 2], params: &[SubpelPredictParams; 2],
        cwp_weight: i16, pred0_scratch: Option<&mut [i32]>, intermediate_scratch: Option<&mut [i16]>,
        output: &mut [T], output_stride: usize,
    ) -> splot_recon::Result<()> => {
        if subpel_predict_block_compound_average_fast_validated_strided_into_with(
            backend, first, &params[0], second, &params[1], cwp_weight, output, output_stride,
        )? { return Ok(()); }
        let n = params[0].w.checked_mul(params[0].h).ok_or(ReconError::ArithmeticOverflow { context: "compound prediction sample count" })?;
        let finish = |pred0: &mut [i32], mut inter: Option<&mut [i16]>, output: &mut [T]| {
            subpel_predict_block_compound_intermediate_into_with(backend, first, &params[0], inter.as_deref_mut(), pred0, params[0].w)?;
            subpel_predict_block_compound_average_strided_into_with(backend, second, &params[1], pred0, cwp_weight, inter, output, output_stride)
        };
        match pred0_scratch.and_then(|s| s.get_mut(..n)) {
            Some(pred0) => finish(pred0, intermediate_scratch, output),
            None => with_compound_primary_prediction(n, |pred0| finish(pred0, intermediate_scratch, output)),
        }
    };

    fn with_compound_predictions[R](predict: impl FnOnce(&mut [Vec<i32>; 2]) -> R) -> R => {
        let mut buffers = COMPOUND_PREDICTION_BUFFERS.take().unwrap_or_default();
        let result = predict(&mut buffers);
        COMPOUND_PREDICTION_BUFFERS.set(Some(buffers));
        result
    };

    fn with_compound_primary_prediction[R](len: usize, predict: impl FnOnce(&mut [i32]) -> splot_recon::Result<R>) -> splot_recon::Result<R> => {
        with_compound_predictions(|b| predict(grown(&mut b[0], len)))
    };

    #[inline(always)]
    fn compound_subpel_plane['a, T: ReconSample](block: &CompoundMcBlock<'a, T>, plane: PlaneId, sub_x: u32, sub_y: u32, offset: ByteOffset) -> Result<CompoundSubpelPlane<'a, T>> => {
        let (plane_x, plane_y, block_w, block_h) = block.rect.plane_rect(plane, sub_x, sub_y);
        let (x, y) = (plane_x as i32, plane_y as i32);
        let scaling = |r: usize| block.references[r].scaling(plane).with_mv(x, y, block.mvs[r].row, block.mvs[r].col, sub_x, sub_y);
        let scalings = [scaling(0), scaling(1)];
        Ok(CompoundSubpelPlane { views: compound_plane_views(block, plane, scalings, block_h, offset)?, plane_x, plane_y, block_w, block_h, scalings })
    };

    fn compound_plane_views['a, T: ReconSample](block: &CompoundMcBlock<'a, T>, plane: PlaneId, scalings: [PlaneScaling; 2], block_h: usize, offset: ByteOffset) -> Result<[&'a PlaneSlice<'a, T>; 2]> => {
        let view = |r: usize| {
            let (reference, s) = (block.references[r], &scalings[r]);
            reference.settled_plane_view(plane).map_or_else(|| reference.plane_view(plane, compound_last_row(s.start_y, s.step_y, block_h, s.last_y), offset), Ok)
        };
        Ok([view(0)?, view(1)?])
    };

    #[inline(always)] fn translational_compound_plane['a, T: ReconSample](info: DecodedFrameInfo, block: &CompoundMcBlock<'a, T>, plane: PlaneId, sub_x: u32, sub_y: u32, offset: ByteOffset) -> Result<TranslationalCompoundPlane<'a, T>> => {
        let plane = compound_subpel_plane(block, plane, sub_x, sub_y, offset)?;
        let params = plane.scalings.map(|s| s.subpel_params(block.interp, plane.block_w, plane.block_h, info.bit_depth()));
        Ok(TranslationalCompoundPlane { plane, params })
    };

    #[expect(clippy::too_many_arguments)]
    fn compound_ref_intermediate[T: ReconSample](
        backend: SimdBackend, info: DecodedFrameInfo, reference: ReferenceSamples<'_, T>,
        (plane, rect, target): (PlaneId, McBlockRect, PlaneRect),
        (warp_params, shear, mv, interp): (Option<[i32; 6]>, Option<WarpShear>, MotionVector, InterpolationFilter),
        (sx, sy): (u32, u32), offset: ByteOffset, samples: &mut [i32],
    ) -> Result<PlaneScaling> => {
        let ((px, py), (bw, bh), bd) = ((target.x(), target.y()), (target.width(), target.height()), info.bit_depth());
        let scaling = reference.scaling(plane).with_mv(px as i32, py as i32, mv.row, mv.col, sx, sy);
        let Some(warp) = warp_params else {
            let view = match reference.settled_plane_view(plane) {
                Some(v) => v,
                None => reference.plane_view(plane, compound_last_row(scaling.start_y, scaling.step_y, bh, scaling.last_y), offset)?,
            };
            let params = scaling.subpel_params(interp, bw, bh, bd);
            subpel_predict_block_compound_intermediate_into_with(backend, view, &params, None, samples, bw)?;
            return Ok(scaling);
        };
        let view = warp_plane_view(reference, plane, (px, py, bw, bh), warp, (sx, sy), scaling, offset)?;
        let params = warp_block_params(view, (px, py), warp, (sx, sy), scaling, bd);
        if let Some(prepared) = valid_warp(&params, [bw, bh], scaling, shear)? {
            prepared.predict_compound_into_with(backend, view, [px, py, bw, bh], samples)?;
        } else {
            ext_warp_predict_block_with(backend, &mut [(view, ExtWarpOutput::Compound(samples))], &params, [bw, bh], ext_warp_bounds(&params, rect, plane, [bw, bh], info.storage_luma_size(), scaling))?;
        }
        Ok(scaling)
    };

    #[inline]
    fn compound_average_weights_are_uniform(
        implicit_mask: bool, cwp_weight: i16, w: usize, h: usize,
        base_scalings: [PlaneScaling; 2], uniform_scalings: [PlaneScaling; 2], (fw, fh): (usize, usize),
    ) -> bool => {
        if !implicit_mask || cwp_weight != CWP_EQUAL || base_scalings.into_iter().any(PlaneScaling::is_scaled) { return true; }
        let (lx, ly) = (fw as i32 - 1, fh as i32 - 1);
        uniform_scalings.into_iter().all(|s| {
            let (ex, ey) = (s.start_x + s.step_x * w.saturating_sub(1) as i32, s.start_y + s.step_y * h.saturating_sub(1) as i32);
            s.start_x >> 10 >= 0 && s.start_y >> 10 >= 0 && ex >> 10 <= lx && ey >> 10 <= ly
        })
    };

    fn ext_warp_bounds(params: &WarpPredictBlockParams, rect: McBlockRect, plane: PlaneId, [width, height]: [usize; 2], frame: splot_recon::PlaneSize, scaling: PlaneScaling) -> impl Fn(usize, usize) -> [i32; 4] => {
        const PREC: u32 = 16;
        const MV_BOUND: i64 = 1 << 16;
        const MV_BORDER: i32 = 128;
        let (wp, bx, by) = (params.warp_params, params.block_x, params.block_y);
        let (sx, sy) = (u32::from(params.subsampling_x), u32::from(params.subsampling_y));
        let (bw, bh) = (width.min(8) as i32, height.min(8) as i32);
        let (lx, ly, lw, lh) = rect.plane_luma_rect(plane);
        move |left, top| {
            let (ux, uy) = (bx + left as i32, by + top as i32);
            let (src_x, src_y) = ((ux + (bw >> 1)) << sx, (uy + (bh >> 1)) << sy);
            let proj = |a: i32, b: i32, c: i32, src: i32| {
                let d = i64::from(a) * i64::from(src_x) + i64::from(b) * i64::from(src_y) + i64::from(c);
                clip3(-MV_BOUND + 1, MV_BOUND - 1, (d - (i64::from(src) << PREC)) >> (PREC - 3)) as i32
            };
            let clamp_mv = |mv: i32, pos: usize, dim: usize, lim: usize| {
                let (mi, b4, mis) = ((pos / 4) as i32, (dim / 4) as i32, lim.div_ceil(4) as i32);
                mv.clamp(-(mi + b4) * 32 - MV_BORDER, (mis - mi) * 32 + MV_BORDER)
            };
            let mv_col = clamp_mv(proj(wp[2], wp[3], wp[0], src_x), lx, lw, frame.width());
            let mv_row = clamp_mv(proj(wp[4], wp[5], wp[1], src_y), ly, lh, frame.height());
            let s = scaling.with_mv(ux, uy, mv_row, mv_col, sx, sy);
            [
                ((s.start_x >> 10) - 3).clamp(0, s.last_x),
                ((s.start_y >> 10) - 3).clamp(0, s.last_y),
                (((s.start_x + s.step_x * (bw - 1)) >> 10) + 4).clamp(0, s.last_x),
                (((s.start_y + s.step_y * (bh - 1)) >> 10) + 4).clamp(0, s.last_y),
            ]
        }
    };

    pub(crate) fn intrabc_copy_plane_into[T: ReconSample](workspace: &mut CurrentFrameWorkspace<T>, plane: PlaneId, source: PlaneRect, target: PlaneRect) -> Result<()> => {
        let storage = workspace.plane(plane)?.storage_size();
        let vw = target.width().min(storage.width().saturating_sub(target.x()));
        let vh = target.height().min(storage.height().saturating_sub(target.y()));
        let src = PlaneRect::new(source.x(), source.y(), vw, vh)?;
        let dst = PlaneRect::new(target.x(), target.y(), vw, vh)?;
        workspace.copy_rect_within_plane(plane, src, dst).map_err(Into::into)
    };

    pub(crate) fn intrabc_predict_subpel_plane_into[T: ReconSample](
        backend: SimdBackend, workspace: &mut CurrentFrameWorkspace<T>, plane: PlaneId, target: PlaneRect, scaling: PlaneScaling,
    ) -> Result<()> => {
        let source = workspace.plane(plane)?;
        let (storage, stride) = (source.storage_size(), source.stride_samples());
        let mut params = scaling.subpel_params(InterpolationFilter::Bilinear, target.width(), target.height(), workspace.info().bit_depth());
        let last = params.start_y.saturating_add(i32::try_from(params.h.saturating_sub(1)).unwrap_or(i32::MAX).saturating_mul(params.step_y));
        let top = (params.start_y >> 10).clamp(0, params.last_y);
        let bottom = ((last >> 10) + i32::from((last >> 6) & 15 != 0)).clamp(0, params.last_y);
        let span = || ReconError::ArithmeticOverflow { context: "IntraBC prediction row span" };
        let (first_row, rows) = (usize::try_from(top).map_err(|_| span())?, usize::try_from(bottom - top + 1).map_err(|_| span())?);
        params.start_y -= top << 10;
        params.last_y = bottom - top;
        let len = target.width().checked_mul(target.height()).ok_or(ReconError::ArithmeticOverflow { context: "IntraBC prediction sample count" })?;
        let mut staged = RecycledMcSamples::<T>::take();
        let buf = grown(&mut staged, len);
        let view = PlaneSlice::from_strided(source.rows(first_row, first_row + rows)?, stride, storage.width(), rows)?;
        subpel_predict_block_strided_into_with(backend, &view, &params, buf, target.width())?;
        let mut surface = CurrentFrameSurface::Frame(workspace);
        let (dst, dst_stride) = surface.rect_mut(plane, target).ok_or(ReconError::InvalidBounds { context: "IntraBC prediction target rectangle" })?;
        let w = target.width();
        for (row, src_row) in buf.chunks_exact(w).enumerate() {
            dst[row * dst_stride..row * dst_stride + w].copy_from_slice(src_row);
        }
        Ok(())
    };
}

#[cfg(test)]
#[path = "mc_tests.rs"]
mod tests;
