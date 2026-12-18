// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! In-place loop-restoration application over a rolling filter stripe.

use super::{FilterSetupCore, MI_SIZE, OwnedFilterSetup, StripeFringes};
use crate::Result;
use crate::bitstream::tile_payload::{
    LrUnitRestorationType, WienerNsLrSourceBlock, WienerNsLrUnitFilter,
};
use crate::filters::cdef::{PlaneStrip, PlaneStripMut};
#[cfg(test)]
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::frame::{FrameRestorationType, LrPlaneParams};
use splot_recon::{
    CheckedRows, LoopRestorationPlaneBounds, LoopRestorationSource, LoopRestorationSourceBounds,
    PC_WIENER_CLASSIFY_READ_RADIUS, PC_WIENER_FILTER_TAP_RADIUS, PC_WIENER_FULL_CLASSES,
    PcWienerClassifyParams, PcWienerClassifyScratch, PcWienerFilter, PlaneId, ReconError,
    ReconSample, Result as ReconResult, WIENER_NS_CHROMA_COEFFS, WIENER_NS_CHROMA_TAP_RADIUS,
    WIENER_NS_LUMA_COEFFS, WIENER_NS_LUMA_TAP_RADIUS, WienerNsChromaFilter,
    WienerNsChromaLumaWindow, WienerNsChromaScratch, WienerNsLumaFilter, WienerNsLumaScratch,
    pc_wiener_classify_grid_padded_classes_into_with, pc_wiener_filter_block_padded_with,
    pc_wiener_filter_set_index, pc_wiener_subclass_table, wiener_ns_chroma_luma_window_with,
    wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with,
    wiener_ns_filter_luma_block_padded_cells_into_with,
    wiener_ns_filter_luma_block_padded_into_with,
};

thread_local! {
    static LR_SOURCE_SCRATCH: std::cell::Cell<Option<Box<LrSourceScratch>>> = const { std::cell::Cell::new(None) };
}

const MAX_RETAINED_LR_SCRATCH_ELEMENTS: usize = 256 * 1024;
const MAX_LR_WINDOW_ROWS: usize = 64 + 2 * PC_WIENER_CLASSIFY_READ_RADIUS;

type LrFrameCoeffs = splot_core::tile::InlineVec<
    [i16; WIENER_NS_LUMA_COEFFS],
    { splot_core::headers::frame::MAX_WIENER_NS_CLASSES },
>;

#[derive(Clone, Copy)]
enum LumaLrKind<'a> {
    PcWiener {
        filter_set_index: usize,
    },
    WienerNonsep {
        num_classes: usize,
        filter_set_index: usize,
        coeffs: &'a [[i16; WIENER_NS_LUMA_COEFFS]],
    },
}

gen_structs! {
    #[derive(Default)]
    struct LrSourceScratch { primary: Vec<u16>, primary8: Vec<u8>, cell_subclasses: Vec<u8>, classify: PcWienerClassifyScratch, luma: WienerNsLumaScratch, chroma: WienerNsChromaScratch }
    #[derive(Clone, Copy)]
    pub(super) struct LrPlaneSources['a, T: ReconSample] {
        pub(super) plane_id: PlaneId, pub(super) cdef: PlaneStrip<'a, T>,
        pub(super) external_deblocked: Option<PlaneStrip<'a, T>>, pub(super) fringes: &'a StripeFringes<T>,
        pub(super) overlap: [Option<PlaneStrip<'a, T>>; 2],
    }
    struct ChromaLrMeta['a] {
        frame_coeffs: Option<[i16; WIENER_NS_CHROMA_COEFFS]>, blocks: &'a [WienerNsLrSourceBlock],
        start_y: usize, end_y: usize,
    }
    struct LrWindowGeometry {
        resolved: LoopRestorationPlaneBounds, plane_height: usize, y0: isize, x0: isize,
        stride: usize, rows: usize, left: usize, right: usize, pre: usize, mid: usize, mid_start: usize,
    }
}

impl LrSourceScratch {
    def_fns! { fn is_bounded(&self) -> bool => [self.primary.capacity(), self.primary8.capacity(), self.cell_subclasses.capacity()].into_iter().all(|c| c <= MAX_RETAINED_LR_SCRATCH_ELEMENTS); }
}

impl<'a, T: ReconSample> LrPlaneSources<'a, T> {
    def_fns! {
        #[inline] fn curr_row(self, y: usize) -> Option<&'a [T]> => self.external_deblocked.map_or_else(|| self.fringes.row(self.plane_id, y), |ext| ext.row(y));
        #[inline] fn cdef_row(self, y: usize) -> Option<&'a [T]> => self.cdef.row(y).or_else(|| self.overlap[0].and_then(|b| b.row(y))).or_else(|| self.overlap[1].and_then(|b| b.row(y)));
    }
}

impl<'a> ChromaLrMeta<'a> {
    def_fns! {
        fn new(active: bool, plane: Option<&LrPlaneParams>, blocks: &'a [WienerNsLrSourceBlock], range: Option<(usize, usize)>) -> Result<Option<Self>> => {
            let Some(plane) = plane.filter(|p| active && p.restoration_type == FrameRestorationType::WienerNonsep) else { return Ok(None); };
            let frame_coeffs = plane.frame_filters_on.then(|| chroma_lr_frame_coeffs(plane)).transpose()?;
            let (start_y, end_y) = range.ok_or_else(super::lr_pipeline_state_error)?;
            Ok(Some(Self { frame_coeffs, blocks, start_y, end_y }))
        };
        fn peek_block(&mut self) -> Option<WienerNsLrSourceBlock> => {
            while let Some((first, rest)) = self.blocks.split_first() {
                if let Some(block) = lr_block_in_rows(first, self.start_y, self.end_y) { return Some(block); }
                self.blocks = rest;
            }
            None
        };
        fn take_if(block: Option<WienerNsLrSourceBlock>, slot: &mut Option<Self>) -> Result<Option<(WienerNsLrSourceBlock, Option<[i16; WIENER_NS_CHROMA_COEFFS]>)>> => {
            let (Some(block), Some(plane)) = (block, slot.as_mut()) else { return Ok(None); };
            plane.blocks = plane.blocks.split_first().ok_or_else(super::lr_pipeline_state_error)?.1;
            if block.restoration_type != LrUnitRestorationType::WienerNonsep { return Err(super::lr_pipeline_state_error()); }
            Ok(Some((block, plane.frame_coeffs)))
        };
    }
}

impl LrWindowGeometry {
    def_fns! {
        fn new(plane_id: PlaneId, (plane_width, plane_height): (usize, usize), bounds: &LoopRestorationSourceBounds, (block_x, block_y): (isize, isize), (width, height): (usize, usize), (radius_x, radius_y): (usize, usize)) -> Option<Self> => {
            let (stride, rows) = (width.checked_add(radius_x.checked_mul(2)?)?, height.checked_add(radius_y.checked_mul(2)?)?);
            let (x0, y0) = (block_x.checked_sub(isize::try_from(radius_x).ok()?)?, block_y.checked_sub(isize::try_from(radius_y).ok()?)?);
            let resolved = LoopRestorationPlaneBounds::new(plane_id, bounds).ok()?;
            let (left, right) = (resolved.sample(isize::MIN, 0).x, resolved.sample(isize::MAX, 0).x);
            if right >= plane_width { return None; }
            let (min_x, max_x, stride_i) = (isize::try_from(left).ok()?, isize::try_from(right).ok()?, isize::try_from(stride).ok()?);
            let pre = min_x.checked_sub(x0)?.clamp(0, stride_i) as usize;
            let post = x0.checked_add(stride_i)?.checked_sub(1)?.checked_sub(max_x)?.clamp(0, stride_i - pre as isize) as usize;
            Some(Self { resolved, plane_height, y0, x0, stride, rows, left, right, pre, mid: stride - pre - post, mid_start: (x0 + pre as isize) as usize })
        };
        fn row_at['a, T: ReconSample](&self, (kind, sy): (LoopRestorationSource, usize), source: LrPlaneSources<'a, T>) -> Option<&'a [T]> =>
            (sy < self.plane_height).then(|| match kind { LoopRestorationSource::CurrFrame => source.curr_row(sy), LoopRestorationSource::CdefFrame => source.cdef_row(sy) }).flatten();
        fn write[T: Copy](&self, source_row: &[T], output: &mut [T]) -> Option<()> => {
            let (pre, mid) = (self.pre, self.mid);
            output[..pre].fill(*source_row.get(self.left)?);
            if mid > 0 { output[pre..pre + mid].copy_from_slice(source_row.get(self.mid_start..self.mid_start.checked_add(mid)?)?); }
            output[pre + mid..].fill(*source_row.get(self.right)?);
            Some(())
        };
    }
}

type ChromaPairItem = Option<(PlaneId, [i16; WIENER_NS_CHROMA_COEFFS])>;
type LumaLrFn<'a> = &'a mut dyn FnMut(
    &WienerNsLrSourceBlock,
    &LoopRestorationSourceBounds,
    (isize, isize),
    u32,
    LumaLrKind<'_>,
) -> Result<()>;
type ChromaLrFn<'a> = &'a mut dyn FnMut(
    &WienerNsLrSourceBlock,
    &LoopRestorationSourceBounds,
    (isize, isize),
    (usize, usize),
    &WienerNsChromaLumaWindow,
    [ChromaPairItem; 2],
) -> Result<()>;
type LrRowsFn<'a, T> = &'a mut dyn FnMut(&[&[T]], isize, isize) -> Result<()>;

impl FilterSetupCore {
    def_fns! {
        fn for_each_luma_lr_block(&self, active: bool, y_range: Option<(usize, usize)>, blocks: &[WienerNsLrSourceBlock], on_block: LumaLrFn<'_>) -> Result<()> => {
            let err = super::lr_pipeline_state_error;
            let Some(plane) = self.core.lr_params.as_ref().and_then(|lp| lp.planes.first()).filter(|p| active && matches!(p.restoration_type, FrameRestorationType::WienerNonsep | FrameRestorationType::PcWiener | FrameRestorationType::Switchable)) else { return Ok(()); };
            let qindex = self.core.quantization_params.as_ref().ok_or(crate::error::DecodeHeaderStateError::InvalidSelectableTransformRecords)?.base_q_idx;
            let fset = pc_wiener_filter_set_index(qindex);
            let frame_coeffs = (plane.restoration_type != FrameRestorationType::PcWiener && plane.frame_filters_on).then(|| { let n = usize::from(plane.num_filter_classes.unwrap_or(1)); luma_lr_frame_coeffs(plane, n).map(|c| (c, n)) }).transpose()?;
            let (start_y, end_y) = y_range.ok_or_else(err)?;
            for block in blocks.iter().filter_map(|b| lr_block_in_rows(b, start_y, end_y)) {
                let unit_coeffs;
                let kind = match block.restoration_type {
                    LrUnitRestorationType::PcWiener => LumaLrKind::PcWiener { filter_set_index: fset },
                    LrUnitRestorationType::WienerNonsep => if let Some((coeffs, num_classes)) = frame_coeffs.as_ref() { LumaLrKind::WienerNonsep { num_classes: *num_classes, filter_set_index: fset, coeffs } } else { unit_coeffs = [lr_unit_coeffs(&self.lr_unit_filters, &block)?]; LumaLrKind::WienerNonsep { num_classes: 1, filter_set_index: 0, coeffs: &unit_coeffs } },
                    LrUnitRestorationType::None => return Err(err()),
                };
                let clipped = clipped_lr_source_block(&block, self.luma_width, self.luma_height, self.luma_width, self.luma_height)?;
                let bounds = crate::filters::wienerns_lr::wienerns_lr_source_block_bounds(&clipped, 0, 0);
                on_block(&clipped, &bounds, (isize::try_from(clipped.x).map_err(|_| err())?, isize::try_from(clipped.y).map_err(|_| err())?), qindex, kind)?;
            }
            Ok(())
        };
        fn for_each_chroma_lr_pair(&self, active: [bool; 2], ranges: [Option<(usize, usize)>; 2], plane_blocks: [&[WienerNsLrSourceBlock]; 2], on_pair: ChromaLrFn<'_>) -> Result<()> => {
            let Some(lr_params) = self.core.lr_params.as_ref() else { return Ok(()); };
            let err = super::lr_pipeline_state_error;
            let (mut u, mut v) = (ChromaLrMeta::new(active[0], lr_params.planes.get(1), plane_blocks[0], ranges[0])?, ChromaLrMeta::new(active[1], lr_params.planes.get(2), plane_blocks[1], ranges[1])?);
            loop {
                let (ub, vb) = match (u.as_mut().and_then(ChromaLrMeta::peek_block), v.as_mut().and_then(ChromaLrMeta::peek_block)) {
                    (Some(ub), Some(vb)) if same_chroma_lr_geometry(&ub, &vb) => (Some(ub), Some(vb)),
                    (Some(ub), Some(vb)) if (ub.y, ub.x) <= (vb.y, vb.x) => (Some(ub), None),
                    (Some(_), Some(vb)) => (None, Some(vb)), (None, None) => break, pair => pair,
                };
                let (u_item, v_item) = (ChromaLrMeta::take_if(ub, &mut u)?, ChromaLrMeta::take_if(vb, &mut v)?);
                let Some(first) = u_item.as_ref().or(v_item.as_ref()).map(|(b, _)| b) else { continue; };
                let (sub_x, sub_y) = self.subsampling;
                let clipped = clipped_lr_source_block(first, self.luma_width.div_ceil(1 << sub_x), self.luma_height.div_ceil(1 << sub_y), self.luma_width, self.luma_height)?;
                let bounds = crate::filters::wienerns_lr::wienerns_lr_source_block_bounds(&clipped, sub_x as u8, sub_y as u8);
                let pos = (isize::try_from(clipped.x).map_err(|_| err())?, isize::try_from(clipped.y).map_err(|_| err())?);
                let window = WienerNsChromaLumaWindow { x: clipped.x, y: clipped.y, width: clipped.width, height: clipped.height, bit_depth: self.bit_depth, subsampling_x: sub_x as u8, subsampling_y: sub_y as u8, luma_start_x: clipped.luma_start_x.into(), luma_end_x: clipped.luma_end_x.into(), mi_rows: self.mi_rows, cfl_ds_filter_index: self.cfl_ds_filter_index };
                let coeffs = |item: Option<(WienerNsLrSourceBlock, Option<[i16; WIENER_NS_CHROMA_COEFFS]>)>, pid: PlaneId| -> Result<ChromaPairItem> {
                    item.map(|(b, fc)| Ok((pid, match fc { Some(c) => c, None => lr_unit_coeffs(&self.lr_unit_filters, &b)? }))).transpose()
                };
                on_pair(&clipped, &bounds, pos, (sub_x, sub_y), &window, [coeffs(u_item, PlaneId::U)?, coeffs(v_item, PlaneId::V)?])?;
            }
            Ok(())
        };
        fn luma_classify_setup(&self, block: &WienerNsLrSourceBlock, qindex: u32, num_classes: usize, filter_set_index: usize) -> Result<(PcWienerClassifyParams, usize, usize, &'static [u8; 256])> => {
            let (err, mul_mi) = (super::lr_pipeline_state_error, |v: usize| v.checked_mul(MI_SIZE).ok_or_else(super::lr_pipeline_state_error));
            let (cell_cols, cell_rows) = (block.width.div_ceil(MI_SIZE).max(1), block.height.div_ceil(MI_SIZE).max(1));
            let (tile_start_y, tile_end_y, tile_end_x) = (mul_mi(usize::from(block.tile_mi_row_start))?, mul_mi(usize::from(block.tile_mi_row_end))?.checked_sub(1).ok_or_else(err)?, mul_mi(usize::from(block.tile_mi_col_end))?.checked_sub(1).ok_or_else(err)?);
            let subclass_table = pc_wiener_subclass_table(num_classes, filter_set_index).map_err(lr_window_error)?;
            let last_x = mul_mi(cell_cols - 1)?.checked_add(block.x).ok_or_else(err)?;
            let params = PcWienerClassifyParams { x: isize::try_from(block.x).map_err(|_| err())?, y: isize::try_from(block.y).map_err(|_| err())?, bit_depth: self.bit_depth, base_q_idx: qindex, block_start_x: (block.x >> 6) << 6, block_end_x: tile_end_x.min(((last_x >> 6) << 6).checked_add(63).ok_or_else(err)?), luma_stripe_start_y: block.luma_stripe_start_y.into(), luma_stripe_end_y: block.luma_stripe_end_y.into(), tile_start_y, tile_end_y };
            Ok((params, cell_cols, cell_rows, subclass_table))
        };
    }
}

impl<T: ReconSample> OwnedFilterSetup<T> {
    def_fns! {
        pub(super) fn apply_lr_stripe_in_place['s](&self, backend: splot_core::simd::SimdBackend, sources: &[Option<LrPlaneSources<'s, T>>; 3], mut dst: [Option<PlaneStripMut<'_, T>>; 3], plane_blocks: [&'s [WienerNsLrSourceBlock]; 3], active_planes: [bool; 3]) -> Result<()> => {
            if self.core.lr_params.is_none() { return Ok(()); }
            let (err, luma_source) = (super::lr_pipeline_state_error, sources[0].ok_or_else(super::lr_pipeline_state_error)?);
            with_lr_source_scratch(|scratch| -> Result<()> {
                let (mut s_rows, [dst_y, dst_u, dst_v]) = ([&[][..]; MAX_LR_WINDOW_ROWS], &mut dst);
                self.for_each_luma_lr_block(active_planes[0], dst_y.as_ref().map(|d| (d.origin_y, d.end_y())), plane_blocks[0], &mut |block, bounds, pos, qindex, kind| {
                    self.compute_luma_lr_block(backend, block, bounds, pos, luma_source, qindex, kind, dst_y.as_mut().ok_or_else(err)?, &mut s_rows, scratch)
                })?;
                let c_ranges = [dst_u.as_ref().map(|d| (d.origin_y, d.end_y())), dst_v.as_ref().map(|d| (d.origin_y, d.end_y()))];
                self.for_each_chroma_lr_pair([active_planes[1], active_planes[2]], c_ranges, [plane_blocks[1], plane_blocks[2]], &mut |clipped, bounds, pos, sub, window, pair| {
                    self.compute_chroma_lr_blocks(backend, clipped, bounds, pos, sub, window, pair, [sources[1], sources[2]], [dst_u.as_mut(), dst_v.as_mut()], luma_source, &mut s_rows, scratch)
                })
            })
        };
        #[expect(clippy::too_many_arguments)]
        fn compute_chroma_lr_blocks['s](&self, backend: splot_core::simd::SimdBackend, clipped: &WienerNsLrSourceBlock, bounds: &LoopRestorationSourceBounds, (block_x, block_y): (isize, isize), (sub_x, sub_y): (usize, usize), window: &WienerNsChromaLumaWindow, pair: [ChromaPairItem; 2], sources: [Option<LrPlaneSources<'s, T>>; 2], mut dsts: [Option<&mut PlaneStripMut<'_, T>>; 2], luma_source: LrPlaneSources<'s, T>, s_rows: &mut [&'s [T]; MAX_LR_WINDOW_ROWS], scratch: &mut LrSourceScratch) -> Result<()> => {
            let (err, LrSourceScratch { primary, primary8, chroma, .. }) = (super::lr_pipeline_state_error, scratch);
            let (buf, mut luma_ds_ready) = (T::depth_vec(primary8, primary), false);
            for (i, item) in pair.into_iter().enumerate() {
                let Some((plane_id, coeffs)) = item else { continue; };
                let (source, post_lr) = (sources[i].ok_or_else(err)?, dsts[i].as_mut().ok_or_else(err)?);
                let (output, output_stride) = lr_block_destination(post_lr, clipped)?;
                let params = WienerNsChromaFilter { window: *window, output_stride, coeffs: &coeffs };
                if params.reads_luma() && !luma_ds_ready {
                    with_lr_rows(s_rows, buf, luma_source, bounds, (block_x.checked_mul(1 << sub_x).ok_or_else(err)?, block_y.checked_mul(1 << sub_y).ok_or_else(err)?), (clipped.width.checked_shl(sub_x as u32).ok_or_else(err)?, clipped.height.checked_shl(sub_y as u32).ok_or_else(err)?), (WIENER_NS_CHROMA_TAP_RADIUS << sub_x, WIENER_NS_CHROMA_TAP_RADIUS << sub_y), &mut |l_rows, _, _| { let _ = wiener_ns_chroma_luma_window_with(backend, &params.window, l_rows, chroma).map_err(|e| lr_err(e, Some(plane_id)))?; Ok(()) })?;
                    luma_ds_ready = true;
                }
                with_lr_rows(s_rows, buf, source, bounds, (block_x, block_y), (clipped.width, clipped.height), (WIENER_NS_CHROMA_TAP_RADIUS, WIENER_NS_CHROMA_TAP_RADIUS), &mut |c_rows, _, _| wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with(backend, output, &params, (c_rows, 0), chroma).map_err(|e| lr_err(e, Some(plane_id))))?;
                self.preserve_lossless_lr_samples(plane_id, clipped, source, output, output_stride)?;
            }
            Ok(())
        };
        #[expect(clippy::too_many_arguments)]
        fn compute_luma_lr_block['s](&self, backend: splot_core::simd::SimdBackend, block: &WienerNsLrSourceBlock, bounds: &LoopRestorationSourceBounds, (block_x, block_y): (isize, isize), source: LrPlaneSources<'s, T>, qindex: u32, kind: LumaLrKind<'_>, post_lr: &mut PlaneStripMut<'_, T>, s_rows: &mut [&'s [T]; MAX_LR_WINDOW_ROWS], scratch: &mut LrSourceScratch) -> Result<()> => {
            let (err, (output, output_stride)) = (super::lr_pipeline_state_error, lr_block_destination(post_lr, block)?);
            let (tap_radius, cls_args) = match kind {
                LumaLrKind::PcWiener { filter_set_index } => (PC_WIENER_FILTER_TAP_RADIUS, Some((PC_WIENER_FULL_CLASSES, filter_set_index))),
                LumaLrKind::WienerNonsep { num_classes, filter_set_index, .. } => (WIENER_NS_LUMA_TAP_RADIUS, (num_classes > 1).then_some((num_classes, filter_set_index))),
            };
            let (read_rad, LrSourceScratch { primary, primary8, cell_subclasses, classify, luma, .. }) = (if cls_args.is_some() { tap_radius.max(PC_WIENER_CLASSIFY_READ_RADIUS) } else { tap_radius }, scratch);
            with_lr_rows(s_rows, T::depth_vec(primary8, primary), source, bounds, (block_x, block_y), (block.width, block.height), (read_rad, read_rad), &mut |rows, origin_x, origin_y| {
                let (checked, pad) = (CheckedRows::new_with(backend, rows, self.bit_depth).map_err(lr_window_error)?, read_rad - tap_radius);
                let tail = checked.sub_rows(pad, rows.len() - pad).ok_or_else(err)?;
                for_each_lr_strip(backend, tail.rows(), pad, block.width, tap_radius, self.bit_depth.max_sample(), |x, end, flat| {
                    if flat.is_some() { return Ok(()); }
                    let (output, sub, src) = (output.get_mut(x..).ok_or_else(err)?, WienerNsLrSourceBlock { x: block.x + x, width: end - x, ..*block }, (tail, pad + x));
                    let cell_map = cls_args.map(|(c, f)| self.luma_lr_cell_subclasses(backend, &sub, (checked, origin_x, origin_y), qindex, c, f, classify, cell_subclasses)).transpose()?;
                    match kind {
                        LumaLrKind::PcWiener { filter_set_index } => pc_wiener_filter_block_padded_with(backend, output, &PcWienerFilter { width: sub.width, height: sub.height, output_stride, bit_depth: self.bit_depth, filter_set_index, subclasses: cell_map.unwrap_or(&[]) }, src),
                        LumaLrKind::WienerNonsep { coeffs, .. } => {
                            let params = WienerNsLumaFilter { width: sub.width, height: sub.height, output_stride, bit_depth: self.bit_depth, coeffs_by_class: coeffs };
                            match cell_map { Some(cells) => wiener_ns_filter_luma_block_padded_cells_into_with(backend, output, &params, src, cells, luma), None => wiener_ns_filter_luma_block_padded_into_with(backend, output, &params, src, luma) }
                        }
                    }.map_err(lr_window_error)
                })
            })?;
            self.preserve_lossless_lr_samples(PlaneId::Y, block, source, output, output_stride)
        };
        fn preserve_lossless_lr_samples(&self, plane_id: PlaneId, block: &WienerNsLrSourceBlock, source: LrPlaneSources<'_, T>, output: &mut [T], output_stride: usize) -> Result<()> => {
            let Some(lossless_grid) = self.lossless_grid.as_ref() else { return Ok(()); };
            let (err, (sub_x, sub_y)) = (super::lr_pipeline_state_error, if plane_id == PlaneId::Y { (0, 0) } else { self.subsampling });
            for row in 0..block.height {
                let y = block.y.checked_add(row).ok_or_else(err)?;
                let src = source.external_deblocked.unwrap_or(source.cdef).row(y).ok_or_else(err)?;
                let start = row.checked_mul(output_stride).ok_or_else(err)?;
                let (filtered, mut col) = (output.get_mut(start..start + block.width).ok_or_else(err)?, 0);
                while col < block.width {
                    let x = block.x + col;
                    let next = (((((x << sub_x) / MI_SIZE + 1) * MI_SIZE) >> sub_x) - block.x).clamp(col + 1, block.width);
                    if lossless_grid.plane_sample_lossless(plane_id, x, y, sub_x, sub_y) {
                        filtered[col..next].copy_from_slice(src.get(x..x + next - col).ok_or_else(err)?);
                    }
                    col = next;
                }
            }
            Ok(())
        };
        #[expect(clippy::too_many_arguments)]
        fn luma_lr_cell_subclasses['a](&self, backend: splot_core::simd::SimdBackend, block: &WienerNsLrSourceBlock, (window, origin_x, origin_y): (CheckedRows<'_, T>, isize, isize), qindex: u32, num_classes: usize, filter_set_index: usize, classify: &mut PcWienerClassifyScratch, cell_subclasses: &'a mut Vec<u8>) -> Result<&'a [u8]> => {
            let tx_skip_grid = self.tx_skip_grid.as_ref().ok_or_else(super::lr_pipeline_state_error)?;
            let (params, cell_cols, cell_rows, subclass_table) = self.luma_classify_setup(block, qindex, num_classes, filter_set_index)?;
            pc_wiener_classify_grid_padded_classes_into_with::<T, _>(backend, &params, cell_cols, cell_rows, (window, 0, origin_x, origin_y), |run| tx_skip_grid.run(run.row, run.col, run.len), subclass_table, classify, cell_subclasses).map_err(lr_window_error)
        };
    }
}

def_fns! {
    fn with_lr_source_scratch[R](f: impl FnOnce(&mut LrSourceScratch) -> R) -> R =>
        super::rolling::with_bounded_tls_scratch(&LR_SOURCE_SCRATCH, LrSourceScratch::is_bounded, f);
    fn lr_err(error: ReconError, plane: Option<PlaneId>) -> crate::error::DecodeError => match error {
        ReconError::WorkspaceAllocationFailed { plane: p, context } => ReconError::WorkspaceAllocationFailed { plane: plane.unwrap_or(p), context }.into(),
        _ => super::lr_pipeline_state_error(),
    };
    fn lr_window_error(error: ReconError) -> crate::error::DecodeError => lr_err(error, None);
    fn luma_lr_frame_coeffs(plane: &LrPlaneParams, num_classes: usize) -> Result<LrFrameCoeffs> => {
        let err = super::lr_pipeline_state_error;
        let bank = plane.frame_filter_bank.as_ref().filter(|b| num_classes > 0 && b.classes.len() == num_classes).ok_or_else(err)?;
        let mut coeffs = LrFrameCoeffs::default();
        for class in &bank.classes { coeffs.push(class.coeffs.as_ref().try_into().map_err(|_| err())?).ok_or_else(err)?; }
        Ok(coeffs)
    };
    fn lr_unit_coeffs[const N: usize](filters: &[WienerNsLrUnitFilter], block: &WienerNsLrSourceBlock) -> Result<[i16; N]> => {
        let err = super::lr_pipeline_state_error;
        filters.get(block.unit_filter_index.ok_or_else(err)? as usize)
            .filter(|f| (f.plane, f.unit_row, f.unit_col) == (block.plane, block.unit_row, block.unit_col) && WienerNsLrUnitFilter::coeff_count(f.plane.into()) == N)
            .ok_or_else(err)?.coeffs[..N].try_into().map_err(|_| err())
    };
    fn chroma_lr_frame_coeffs(plane: &LrPlaneParams) -> Result<[i16; WIENER_NS_CHROMA_COEFFS]> => {
        let err = super::lr_pipeline_state_error;
        match plane.frame_filter_bank.as_ref().ok_or_else(err)?.classes.as_ref() {
            [class] => class.coeffs.as_ref().try_into().map_err(|_| err()),
            _ => Err(err()),
        }
    };
    pub(crate) fn filter_lr_source_blocks_for_bru(blocks: Vec<WienerNsLrSourceBlock>, bru_modes: Option<&crate::filters::bru::BruModeMap>, subsampling: (usize, usize)) -> Result<Vec<WienerNsLrSourceBlock>> => {
        let Some(modes) = bru_modes else { return Ok(blocks); };
        let (err, mut filtered) = (super::lr_pipeline_state_error, Vec::with_capacity(blocks.len()));
        for block in blocks.into_iter().filter(|b| b.plane < 3) {
            let (sub_x, sub_y) = if block.plane == 0 { (0, 0) } else { subsampling };
            let (sb_w, end_x, end_y) = ((modes.sb_samples() >> sub_x).max(1), block.x.checked_add(block.width).ok_or_else(err)?, block.y.checked_add(block.height).ok_or_else(err)?);
            let mut cur_y = block.y;
            while cur_y < end_y {
                let cur_mi = (cur_y << sub_y) / MI_SIZE;
                let next_y = ((((((cur_mi + 2) >> 4) + 1) * 16 - 2) * MI_SIZE) >> sub_y).min(end_y);
                if next_y <= cur_y { return Err(err()); }
                let (mut cur_x, mut active_start) = (block.x, None);
                let mut push = |sx, ex| filtered.push(WienerNsLrSourceBlock { x: sx, y: cur_y, width: ex - sx, height: next_y - cur_y, ..block });
                while cur_x < end_x {
                    let next_x = ((cur_x / sb_w + 1) * sb_w).min(end_x);
                    if modes.lr_stripe_active(cur_mi, (cur_x << sub_x) / MI_SIZE, usize::from(block.tile_mi_row_end)).ok_or_else(err)? { active_start.get_or_insert(cur_x); }
                    else if let Some(sx) = active_start.take() { push(sx, cur_x); }
                    cur_x = next_x;
                }
                if let Some(sx) = active_start { push(sx, end_x); }
                cur_y = next_y;
            }
        }
        Ok(filtered)
    };
    pub(crate) fn lr_source_blocks_by_plane(mut blocks: Vec<WienerNsLrSourceBlock>) -> (Vec<WienerNsLrSourceBlock>, [usize; 2]) => {
        blocks.retain(|b| b.plane < 3);
        blocks.sort_unstable_by_key(|b| (b.plane, b.y, b.x));
        let (y_end, u_end) = (blocks.partition_point(|b| b.plane < 1), blocks.partition_point(|b| b.plane < 2));
        (blocks, [y_end, u_end])
    };
    pub fn clipped_lr_source_block(block: &WienerNsLrSourceBlock, plane_width: usize, plane_height: usize, luma_width: usize, luma_height: usize) -> Result<WienerNsLrSourceBlock> => {
        let (err, mut c) = (super::lr_pipeline_state_error, *block);
        c.width = block.width.min(plane_width.checked_sub(block.x).ok_or_else(err)?);
        c.height = block.height.min(plane_height.checked_sub(block.y).ok_or_else(err)?);
        if c.width == 0 || c.height == 0 || luma_width == 0 || luma_height == 0 { return Err(err()); }
        let [lex, ley] = [luma_width, luma_height].map(|n| (n - 1).min(usize::from(u16::MAX)) as u16);
        (c.luma_end_x, c.luma_end_y, c.luma_stripe_end_y) = (c.luma_end_x.min(lex), c.luma_end_y.min(ley), c.luma_stripe_end_y.min(ley));
        if c.luma_start_x > c.luma_end_x || c.luma_start_y > c.luma_end_y || c.luma_stripe_start_y > c.luma_stripe_end_y { return Err(err()); }
        Ok(c)
    };
    fn lr_block_in_rows(block: &WienerNsLrSourceBlock, start_y: usize, end_y: usize) -> Option<WienerNsLrSourceBlock> => {
        let (y, end) = (block.y.max(start_y), block.y.checked_add(block.height)?.min(end_y));
        (y < end).then(|| WienerNsLrSourceBlock { y, height: end - y, ..*block })
    };
    pub(super) fn lr_blocks_near_rows(blocks: &[WienerNsLrSourceBlock], start_y: usize, end_y: usize) -> core::ops::Range<usize> => {
        let end = blocks.partition_point(|b| b.y < end_y);
        blocks[..end].iter().position(|b| lr_block_in_rows(b, start_y, end_y).is_some()).unwrap_or(end)..end
    };
    fn same_chroma_lr_geometry(u: &WienerNsLrSourceBlock, v: &WienerNsLrSourceBlock) -> bool => {
        let k = |b: &WienerNsLrSourceBlock| ((b.x, b.y, b.width, b.height), (b.tile_mi_row_start, b.tile_mi_row_end, b.tile_mi_col_end), (b.luma_start_x, b.luma_end_x, b.luma_start_y, b.luma_end_y), (b.luma_stripe_start_y, b.luma_stripe_end_y));
        k(u) == k(v)
    };
    fn lr_block_destination['a, T: ReconSample](dst: &'a mut PlaneStripMut<'_, T>, block: &WienerNsLrSourceBlock) -> Result<(&'a mut [T], usize)> => {
        let err = super::lr_pipeline_state_error;
        if block.x.checked_add(block.width).ok_or_else(err)? > dst.width || block.y < dst.origin_y || block.y.checked_add(block.height).ok_or_else(err)? > dst.end_y() { return Err(err()); }
        let start = (block.y - dst.origin_y).checked_mul(dst.stride).and_then(|o| o.checked_add(block.x)).ok_or_else(err)?;
        Ok((dst.samples.get_mut(start..).ok_or_else(err)?, dst.stride))
    };
    #[cold] #[inline(never)]
    fn with_clipped_lr_rows[T: ReconSample](geometry: &LrWindowGeometry, scratch: &mut Vec<T>, source: LrPlaneSources<'_, T>, f: &mut dyn FnMut(&[&[T]]) -> Result<()>) -> Result<()> => {
        let (err, stride, len) = (super::lr_pipeline_state_error, geometry.stride, geometry.rows);
        reserve_window(scratch, source.plane_id, stride.checked_mul(len).ok_or_else(err)?).map_err(lr_window_error)?;
        let (mut slot, mut prev): (_, Option<((LoopRestorationSource, usize), u8)>) = ([u8::MAX; MAX_LR_WINDOW_ROWS], None);
        for row_index in 0..len {
            let s = geometry.resolved.sample(0, geometry.y0 + row_index as isize);
            let key = (s.source, s.y);
            if let Some((pk, pi)) = prev && pk == key { slot[row_index] = pi; continue; }
            let src = geometry.row_at(key, source).ok_or_else(err)?;
            geometry.write(src, &mut scratch[row_index * stride..(row_index + 1) * stride]).ok_or_else(err)?;
            (slot[row_index], prev) = (row_index as u8, Some((key, row_index as u8)));
        }
        let (scratch, mut rows): (&[T], [&[T]; MAX_LR_WINDOW_ROWS]) = (scratch, [&[]; MAX_LR_WINDOW_ROWS]);
        for (row, &s) in rows.iter_mut().zip(&slot).take(len) { *row = &scratch[usize::from(s) * stride..(usize::from(s) + 1) * stride]; }
        f(&rows[..len])
    };
    #[expect(clippy::too_many_arguments)]
    fn with_lr_rows['s, T: ReconSample](s_rows: &mut [&'s [T]; MAX_LR_WINDOW_ROWS], scratch: &mut Vec<T>, source: LrPlaneSources<'s, T>, bounds: &LoopRestorationSourceBounds, pos: (isize, isize), size: (usize, usize), radius: (usize, usize), f: LrRowsFn<'_, T>) -> Result<()> => {
        let err = super::lr_pipeline_state_error;
        let geometry = LrWindowGeometry::new(source.plane_id, (source.cdef.width, source.cdef.frame_height), bounds, pos, size, radius).ok_or_else(err)?;
        let (stride, len) = (geometry.stride, geometry.rows);
        if len > MAX_LR_WINDOW_ROWS { return Err(err()); }
        if geometry.mid != stride { return with_clipped_lr_rows(&geometry, scratch, source, &mut |rows| f(rows, geometry.x0, geometry.y0)); }
        let cdef_origin = isize::try_from(source.cdef.origin_y).map_err(|_| err())?;
        let (cdef_first, cdef_last) = geometry.resolved.cdef_rows();
        let (cdef_first, cdef_last) = (cdef_first.max(cdef_origin), cdef_last.min(cdef_origin + source.cdef.rows as isize - 1));
        let (cdef_samples, cdef_stride) = (source.cdef.samples, source.cdef.stride);
        let r0 = (cdef_first - geometry.y0).clamp(0, len as isize) as usize;
        let r1 = (cdef_last + 1 - geometry.y0).clamp(r0 as isize, len as isize) as usize;
        if r0 < r1 {
            let base = (geometry.y0 + r0 as isize - cdef_origin) as usize * cdef_stride + geometry.mid_start;
            let win = cdef_samples.get(base..base + (r1 - r0 - 1) * cdef_stride + stride).ok_or_else(err)?;
            let mut off = 0;
            for slot in &mut s_rows[r0..r1] { *slot = &win[off..off + stride]; off += cdef_stride; }
        }
        let mut prev: Option<((LoopRestorationSource, usize), &'s [T])> = None;
        for range in [0..r0, r1..len] {
            for row_index in range {
                let s = geometry.resolved.sample(0, geometry.y0 + row_index as isize);
                let key = (s.source, s.y);
                s_rows[row_index] = if let Some((pk, slice)) = prev && pk == key { slice } else {
                    let slice = geometry.row_at(key, source).ok_or_else(err)?.get(geometry.mid_start..geometry.mid_start + stride).ok_or_else(err)?;
                    prev = Some((key, slice));
                    slice
                };
            }
        }
        f(&s_rows[..len], geometry.x0, geometry.y0)
    };
    fn flat_lr_window[T: ReconSample](backend: splot_core::simd::SimdBackend, rows: &[&[T]], col: usize, width: usize) -> Option<u16> => {
        let first = rows.first()?;
        let (value, end) = (first.get(col)?.to_u16(), col.checked_add(width)?);
        if width > 1 && (first.get(end - 1)?.to_u16() != value || first.get(col + width / 2)?.to_u16() != value) { return None; }
        let start = col.min(end.saturating_sub(16));
        rows.iter().all(|row| row.get(start..end).is_some_and(|r| splot_recon::cdef_row_holds_value_with(backend, r, value) == Some(true))).then_some(value)
    };
    fn for_each_lr_strip[T: ReconSample](backend: splot_core::simd::SimdBackend, rows: &[&[T]], col: usize, width: usize, radius: usize, max_sample: u16, mut run: impl FnMut(usize, usize, Option<u16>) -> Result<()>) -> Result<()> => {
        const STRIP: usize = 64;
        let flat_at = |x: usize| flat_lr_window(backend, rows, col + x, STRIP.min(width - x) + 2 * radius).filter(|&v| v <= max_sample);
        let (mut x, mut next) = (0, flat_at(0));
        while x < width {
            let (flat, mut end) = (next.take(), (x + STRIP).min(width));
            while end < width {
                next = flat_at(end);
                if flat.is_some() || next.is_some() { break; }
                end = (end + STRIP).min(width);
            }
            run(x, end, flat)?;
            x = end;
        }
        Ok(())
    };
    fn reserve_window[T: ReconSample](samples: &mut Vec<T>, plane: PlaneId, sample_count: usize) -> ReconResult<()> => {
        if let Some(missing) = sample_count.checked_sub(samples.len()).filter(|n| *n > 0) {
            samples.try_reserve_exact(missing).map_err(|_| ReconError::WorkspaceAllocationFailed { plane, context: "LR source window" })?;
            samples.resize(sample_count, T::default());
        }
        Ok(())
    };
}

#[cfg(test)]
#[path = "final_filters_tests.rs"]
mod tests;
