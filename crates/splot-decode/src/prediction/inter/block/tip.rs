// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use core::sync::atomic::{AtomicUsize, Ordering};
use splot_core::headers::frame::RESTRICTED_ORDER_HINT;
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_recon::{CurrentFrameSurface, CurrentFrameWorkspace, DecodedFrame, ReconError};

use super::super::find_mv_stack::TemporalMotionBlock;
use super::super::mv_scaling::PlaneScaling;
use super::super::reference::ReferenceSamples;
use super::*;
use crate::DecodeHeaderStateError;

#[doc = "AV2 § 7.13.3.1 Tip_Weighting_Factor."]
const TIP_WEIGHTING_FACTORS: [i16; 8] = [8, 12, 16, 18, 20, 4, 6, -4];
const TIP_SINGLE_WEIGHT: i16 = 16;
const TIP_OUTPUT_BAND_LUMA_ROWS: usize = 64;
const TIP_OUTPUT_BAND_LUMA_COLS: usize = 256;

/// TIP frames return both buffers together when the last reader releases the task.
pub(crate) type TipSpares = parking_lot::Mutex<Vec<(TipOutputScratch, TemporalMvContext)>>;

#[expect(
    clippy::large_enum_variant,
    reason = "The stage owns one inline plan and needs no per-frame allocation."
)]
enum TipMotion {
    Inline(parking_lot::Mutex<Option<TemporalMotionField>>),
    Scheduled {
        handle: MotionFieldHandle,
        plan: super::super::find_mv_stack::TemporalBandPlan,
    },
}

inter_structs! {
    #[derive(Debug)]
    struct TipUnit { rect: mc::McBlockRect, has_chroma: bool, mvs: [MotionVector; 2] }
    #[derive(Clone, Copy)]
    struct TipPrediction['a, T: ReconSample] {
        reference0: ReferenceSamples<'a, T>, reference1: Option<ReferenceSamples<'a, T>>,
        interpolation_filter: ReconInterpolationFilter, blend: mc::CompoundBlend,
        optflow_distances: Option<[i32; 2]>, use_refinemv: bool, search_refinemv: bool,
        optflow_sad_threshold: Option<u32>,
    }
    #[derive(Clone, Copy, Debug)]
    struct TipReferencePlan {
        past: u32, future: Option<u32>, lists: [i8; 2],
        interpolation_filter: ReconInterpolationFilter, blend: mc::CompoundBlend,
        optflow_distances: Option<[i32; 2]>, use_refinemv: bool, search_refinemv: bool,
        optflow_sad_threshold: Option<u32>,
    }
    struct TipHeldReferences['a, T: ReconSample] { past: ReferenceSamples<'a, T>, future: Option<ReferenceSamples<'a, T>> }
    #[derive(Debug, Default)]
    pub struct TipReconstructScratch { unit_mvs: Vec<[MotionVector; 2]>, tip_units: mc::TipUnits }
    #[derive(Debug, Default)]
    pub(crate) struct TipOutputScratch { bands: Vec<TipBandSlot>, rows: Vec<(usize, usize)> }
    #[derive(Debug)]
    struct TipBandSlot {
        /// The first strip of each motion band counts the strips that finished.
        finished: AtomicUsize, rect: splot_recon::PlaneRect,
        bounds: std::sync::OnceLock<super::row_gate::RowReferenceBounds>,
        work: parking_lot::Mutex<TipOutputBand>,
    }
    #[derive(Debug, Default)]
    struct TipOutputBand { scratch: TipReconstructScratch, records: Vec<TemporalMotionBlock> }
    /// The frame-constant § 7.13.3.2 settings every TIP block of a frame shares.
    #[derive(Clone, Copy, Debug)]
    pub struct TipFramePlan {
        plan: TipReferencePlan, output: bool, enable_tip_refinemv: bool, optflow_allowed: bool,
        frame_size: splot_recon::PlaneSize, current_order_hint: u32,
        ref_order_hints: [Option<u32>; 2], scalings: [[PlaneScaling; 2]; 2],
    }
    #[derive(Debug)]
    struct TipBlockPlan {
        plan: TipReferencePlan, columns: usize, unit_size: usize, unit_count: usize,
        block_h: usize, batch_rect: mc::McBlockRect, batch_has_chroma: bool,
        frame_mi_rows: usize, frame_mi_cols: usize,
    }
    pub(crate) struct TipOutputStages[T: ReconSample] {
        temporal: TemporalMvContext, output: TipOutputScratch, info: splot_recon::DecodedFrameInfo,
        progress: Arc<crate::pipeline::frame_progress::FrameProgress<T>>, motion: TipMotion,
        folded: AtomicUsize, placed: PlacedInterBlock, parts: usize, band_w: usize, offset: ByteOffset,
    }
}

impl<'a, T: ReconSample> TipPrediction<'a, T> {
    inter_fns! {
        fn block_params(&self, unit: &TipUnit) -> mc::InterBlockParams<'a, T> => {
            let params = if let Some(ref1) = self.reference1 {
                mc::InterBlockParams::compound_average(self.reference0, ref1, unit.rect, unit.mvs[0], unit.mvs[1], self.interpolation_filter, self.blend)
                    .with_optflow_distances(self.optflow_distances)
            } else {
                mc::InterBlockParams::single(self.reference0, unit.rect, unit.mvs[0], self.interpolation_filter)
            };
            params.with_chroma(unit.has_chroma).with_refinemv(self.use_refinemv).with_refinemv_search(self.search_refinemv).with_optflow_sad_threshold(self.optflow_sad_threshold)
        };
    }
}

impl TipReferencePlan {
    inter_fns! {
        fn hold['a, T: ReconSample](&self, reference: &'a InterReferenceState<T>, row: &super::super::RowReferences<'a, T>, scalings: &'a [[PlaneScaling; 2]; 2]) -> Result<TipHeldReferences<'a, T>> => {
            let past = super::super::row_reference(row, self.lists[0]);
            let future = self.future.filter(|f| *f != self.past).map(|_| super::super::row_reference(row, self.lists[1]));
            if let (Some(past), None | Some(Some(_))) = (past, future) {
                return Ok(TipHeldReferences { past, future: future.flatten() });
            }
            let (past, future) = super::super::hold_reference_pair(reference, self.past, self.future)?;
            Ok(TipHeldReferences { past: past.samples(&scalings[0]), future: future.map(|f| f.samples(&scalings[1])) })
        };
    }
}

impl<'a, T: ReconSample> TipHeldReferences<'a, T> {
    inter_fns! {
        fn prediction(&self, plan: &TipReferencePlan, scalings: &'a [[PlaneScaling; 2]; 2]) -> TipPrediction<'a, T> => {
            let compound_ref = self.future.unwrap_or(self.past);
            TipPrediction {
                reference0: self.past.with_scalings(&scalings[0]),
                reference1: plan.future.is_some().then(|| compound_ref.with_scalings(&scalings[1])),
                interpolation_filter: plan.interpolation_filter, blend: plan.blend,
                optflow_distances: plan.optflow_distances, use_refinemv: plan.use_refinemv,
                search_refinemv: plan.search_refinemv, optflow_sad_threshold: plan.optflow_sad_threshold,
            }
        };
    }
}

impl TipBlockPlan {
    inter_fns! {
        const fn unit_rect(&self, index: usize) -> mc::McBlockRect => mc::McBlockRect::from_luma_rect(
            self.batch_rect.luma_x + index % self.columns * self.unit_size,
            self.batch_rect.luma_y + index / self.columns * self.unit_size,
            self.unit_size, self.unit_size,
        );
        const fn batch_unit(&self, mvs: [MotionVector; 2]) -> TipUnit => TipUnit { rect: self.batch_rect, has_chroma: self.batch_has_chroma, mvs };
    }
}

impl TipFramePlan {
    inter_fns! {
        pub fn new(
            info: splot_recon::DecodedFrameInfo, temporal: &TemporalMvContext, sequence: &SequenceHeader,
            core: &FrameHeaderCore, ref_frame_idx: &[u32], reference: &ReferenceMetadata,
        ) -> Result<Self> => {
            let references = temporal.tip_references().ok_or(DecodeHeaderStateError::InvalidInterTemporalMotionState)?;
            let (past_offset, future_offset) = (references.past_offset, references.future_offset);
            let (inter, mode, weight, opfl_refine_type) = tip_prediction_controls(core.inter.as_ref())?;
            let tools = sequence.inter.as_ref();
            let blend = mc::CompoundBlend::average_with_implicit_mask(tools.is_some_and(|t| t.enable_imp_msk_bld)).average_with_cwp_weight(weight);
            let (two_references, enable_tip_refinemv, output) = (tip_uses_two_references(weight), tools.is_some_and(|t| t.enable_tip_refinemv), mode == TipFrameMode::AsOutput);
            let unscaled = tip_references_unscaled(core.frame_type, core.frame_size, ref_frame_idx, &reference.header_state, [references.past_ref, references.future_ref]);
            let use_refinemv = tools.is_some_and(|t| tip_uses_refinemv(output, t.enable_refinemv, t.enable_tip_refinemv, weight));
            let search_refinemv = use_refinemv && unscaled && tip_refinemv_offsets_allowed(past_offset, future_offset);
            let interpolation_filter = if output { output_interpolation_filter(inter)? } else { ReconInterpolationFilter::EightTapSharp };
            let optflow_allowed = opfl_refine_type != 0 && enable_tip_refinemv
                && interpolation_filter == ReconInterpolationFilter::EightTapSharp && two_references
                && tip_optflow_weight_and_references_allowed(output, weight, unscaled && tip_optflow_offsets_allowed(past_offset, future_offset));
            let past = super::super::block_reference_slot(ref_frame_idx, references.past_ref)?;
            let future = two_references.then(|| super::super::block_reference_slot(ref_frame_idx, references.future_ref)).transpose()?;
            let order_hint = |slot: u32| reference.header_state.slot_facts_or_default(slot as usize).map(|f| f.order_hint);
            let scalings = |slot: u32| PlaneScaling::of_reference_planes(reference.frame_info(slot).unwrap_or(info), info.coded_luma_size());
            Ok(Self {
                plan: TipReferencePlan {
                    past, future, lists: [references.past_ref, references.future_ref], interpolation_filter, blend,
                    optflow_distances: Some([past_offset, future_offset]), use_refinemv, search_refinemv,
                    optflow_sad_threshold: Some(if output { 15 } else { 6 }),
                },
                output, enable_tip_refinemv, optflow_allowed, frame_size: info.storage_luma_size(),
                current_order_hint: core.display_order_hint().ok_or(DecodeHeaderStateError::MissingDisplayOrderHint)?,
                ref_order_hints: [order_hint(past), future.and_then(order_hint)],
                scalings: [scalings(past), scalings(future.unwrap_or(past))],
            })
        };
        fn block(&self, placed: &PlacedInterBlock) -> Result<TipBlockPlan> => {
            let unit_size = if self.output { output_prediction_unit_size(self.enable_tip_refinemv, self.plan.interpolation_filter) }
                else { prediction_unit_size(placed.luma_w(), placed.luma_h(), self.enable_tip_refinemv) };
            let extent = |size: usize, frame: usize, at: usize| size.min(frame.saturating_sub(at).next_multiple_of(unit_size)).next_multiple_of(unit_size);
            let (block_w, block_h) = (extent(placed.luma_w(), self.frame_size.width(), placed.luma_x()), extent(placed.luma_h(), self.frame_size.height(), placed.luma_y()));
            if block_w == 0 || block_h == 0 { return Err(DecodeHeaderStateError::InvalidBlockGeometry.into()); }
            let unit_count = block_w.div_ceil(unit_size).checked_mul(block_h.div_ceil(unit_size))
                .ok_or(ReconError::ArithmeticOverflow { context: "TIP prediction unit count" })?;
            let mut plan = self.plan;
            if !(unit_size == 8 && self.optflow_allowed) { (plan.optflow_distances, plan.optflow_sad_threshold) = (None, None); }
            let (bcx, bcy) = (placed.luma_x().max(placed.chroma_luma_x()), placed.luma_y().max(placed.chroma_luma_y()));
            let cend = |le: usize, ce: usize| if self.output { le } else { le.min(ce) };
            let bc_ex = cend(placed.luma_x().saturating_add(block_w), placed.chroma_luma_x().saturating_add(placed.chroma_luma_w()));
            let bc_ey = cend(placed.luma_y().saturating_add(block_h), placed.chroma_luma_y().saturating_add(placed.chroma_luma_h()));
            Ok(TipBlockPlan {
                plan, columns: block_w / unit_size, unit_size, unit_count, block_h,
                batch_rect: mc::McBlockRect {
                    luma_x: placed.luma_x(), luma_y: placed.luma_y(), luma_w: block_w, luma_h: block_h,
                    chroma_luma_x: bcx, chroma_luma_y: bcy, chroma_luma_w: bc_ex.saturating_sub(bcx), chroma_luma_h: bc_ey.saturating_sub(bcy),
                },
                batch_has_chroma: placed.predict_chroma && bc_ex > bcx && bc_ey > bcy,
                frame_mi_rows: self.frame_size.height().div_ceil(4), frame_mi_cols: self.frame_size.width().div_ceil(4),
            })
        };
    }
}

impl<T: ReconSample> TipOutputStages<T> {
    inter_fns! {
        #[expect(clippy::too_many_arguments)]
        pub(crate) fn init(
            backend: splot_core::simd::SimdBackend, spares: Option<(TipOutputScratch, TemporalMvContext)>,
            progress: Arc<crate::pipeline::frame_progress::FrameProgress<T>>, sequence: &SequenceHeader,
            core: &FrameHeaderCore, reference: &ReferenceMetadata, geometry: super::super::FrameDecodeGeometry,
            offset: ByteOffset, publish: Option<MotionFieldHandle>,
        ) -> Result<Self> => {
            let (mut output, mut temporal) = spares.unwrap_or_else(|| (TipOutputScratch::default(), TemporalMvContext::empty()));
            let info = geometry.info();
            let inter = core.inter.as_ref().ok_or(DecodeHeaderStateError::MissingInterControlRegion)?;
            let ref_frame_idx = &inter.ref_frame_idx;
            let (width, height) = (info.storage_luma_size().width(), info.storage_luma_size().height());
            let ((mi_rows, mi_cols), sb_h4, projection_step) = (geometry.mi_dimensions(), geometry.sb_h4(), tmvp_projection_step(core));
            let current_order_hint = core.display_order_hint().ok_or(DecodeHeaderStateError::MissingDisplayOrderHint)?;
            if sequence.partition.is_none() { return Err(DecodeHeaderStateError::IncompleteInterFrameTools.into()); }
            let config = TemporalProjectionConfig {
                frame_size: (info.coded_luma_size().width(), info.coded_luma_size().height()),
                step: projection_step, unit_size8: tmvp_unit_size8(projection_step, sb_h4),
                enable_tip: sequence.inter.as_ref().is_some_and(|t| t.enable_tip),
                enable_trajectory: false, // only § 7.12.2 reads TrajMv/TrajValid, and a TIP_FRAME_AS_OUTPUT frame parses no blocks
                reduced: sequence.inter.as_ref().is_some_and(|t| t.reduced_ref_frame_mvs_mode), bru_ref: None,
            };
            let hints = super::super::find_mv_stack::reference_order_hints(ref_frame_idx, &reference.header_state);
            let tip_pair = super::super::find_mv_stack::tip_reference_pair_from_hints(current_order_hint, &hints);
            let scheduled = if let Some(handle) = publish {
                let (metadata, layouts) = scheduled_motion_field_inputs(&reference.ref_motion_fields, ref_frame_idx)?;
                let fill_holes = inter.allow_tip_hole_fill.ok_or(DecodeHeaderStateError::IncompleteInterFrameTools)?;
                let pair = tip_pair.ok_or(DecodeHeaderStateError::InvalidInterTemporalMotionState)?;
                Some((handle, temporal.begin_banded_refresh(
                    geometry.motion_layout(), current_order_hint, config, ref_frame_idx,
                    &reference.header_state, &metadata, &layouts, Some(pair), true, fill_holes,
                ).ok_or(DecodeHeaderStateError::InvalidInterTileSchedulingState)?))
            } else {
                let ref_motion_fields = reference.resolve_motion_fields(ref_frame_idx)?;
                temporal.refresh_from_references(backend, (mi_rows, mi_cols), current_order_hint, config, ref_frame_idx, &reference.header_state, &ref_motion_fields)?;
                prepare_motion_field(backend, &mut temporal, core, sb_h4, tip_pair)?;
                None
            };
            let global_mv = inter.tip_global_mv.ok_or(DecodeHeaderStateError::IncompleteTipOutput)?;
            let band_h = (if scheduled.is_some() { geometry.motion_layout().band_rows8() * 8 } else { TIP_OUTPUT_BAND_LUMA_ROWS }).min(height);
            let band_w = TIP_OUTPUT_BAND_LUMA_COLS.min(width);
            let placed = PlacedInterBlock {
                luma: [0, 0, band_w, band_h].map(|v| v as u32), chroma_luma: [0, 0, band_w, band_h].map(|v| v as u32),
                predict_chroma: sequence.general.chroma_format_idc != ChromaFormatIdc::Monochrome,
                sub8x8_chroma: false, interintra_chroma: false,
                interintra_edges: [crate::pipeline::reconstruct::IntraEdgeAvailability::new(true, true); 2],
                block: InterBlock {
                    ref_frame0: TIP_REF_FRAME, ref_frame1: None,
                    mv: MotionVector { row: global_mv.row, col: global_mv.col }, mv1: MotionVector::ZERO,
                    interp: ReconInterpolationFilter::EightTapSharp, warp_params: [None, None],
                    bawp: BawpSyntax::default(), interintra: None, compound_blend: mc::CompoundBlend::default(),
                    optflow_distances: None, residual: None,
                },
            };
            output.rows.clear();
            let columns = if scheduled.is_some() { width.div_ceil(band_w) } else { 1 };
            let strip_h = band_h.div_ceil(columns.min(band_h / 16).max(1)).next_multiple_of(16).min(band_h);
            let parts = band_h.div_ceil(strip_h);
            for band_y in (0..height).step_by(band_h) {
                let band_end = (band_y + band_h).min(height);
                for strip_y in (band_y..band_end).step_by(strip_h) {
                    let strip_end = (strip_y + strip_h).min(band_end);
                    let rect = splot_recon::PlaneRect::new(0, strip_y, width, strip_end - strip_y)?;
                    if let Some(slot) = output.bands.get_mut(output.rows.len()) {
                        slot.rect = rect;
                        slot.bounds.take();
                        *slot.finished.get_mut() = 0;
                    } else {
                        output.bands.push(TipBandSlot { finished: AtomicUsize::new(0), rect, bounds: std::sync::OnceLock::new(), work: parking_lot::Mutex::default() });
                    }
                    output.rows.push((strip_y, strip_end));
                }
            }
            progress.begin(&output.rows)?; // § 7.10.6 predicts every coded sample of these rows before the freeze
            let motion = if let Some((handle, plan)) = scheduled {
                if height.div_ceil(band_h) != handle.layout().band_count() { return Err(DecodeHeaderStateError::InvalidInterTemporalMotionState.into()); }
                handle.begin_units(geometry.motion_field_header(&hints), output.rows.len(), parts)?;
                TipMotion::Scheduled { handle, plan }
            } else {
                let field = geometry.new_motion_field(&hints, progress.buffers().map(|b| Arc::clone(b.temporal_cells())))
                    .ok_or(ReconError::WorkspaceAllocationFailed { plane: splot_recon::PlaneId::Y, context: "TIP-output motion field" })?;
                TipMotion::Inline(parking_lot::Mutex::new(Some(field)))
            };
            Ok(Self { temporal, output, info, progress, motion, folded: AtomicUsize::new(0), placed, parts, band_w, offset })
        };
        pub(crate) fn band_count(&self) -> usize => self.output.rows.len();
        pub(crate) fn projected_bands(&self) -> usize => match &self.motion { TipMotion::Inline(_) => 0, TipMotion::Scheduled { plan, .. } => plan.len() };
        pub(crate) fn projection_ready(&self, index: usize, reference: &ReferenceMetadata) -> bool =>
            matches!(&self.motion, TipMotion::Scheduled { plan, .. } if plan.sources_settled(index, &reference.ref_motion_fields));
        pub(crate) fn project(&self, backend: splot_core::simd::SimdBackend, index: usize, core: &FrameHeaderCore, reference: &InterReferenceState<T>) -> Result<()> => {
            let TipMotion::Scheduled { plan, .. } = &self.motion else { return Err(DecodeHeaderStateError::InvalidInterTileSchedulingState.into()); };
            super::tile::project_temporal_band(backend, plan, &self.temporal, &reference.ref_motion_fields, index)?;
            let inter = core.inter.as_ref().ok_or(DecodeHeaderStateError::MissingInterControlRegion)?;
            let gate = super::row_gate::RowReferenceGate::new(reference, core, &inter.ref_frame_idx, self.info, &self.temporal);
            for band in self.output.bands.iter().take(self.band_count()).skip(index.saturating_mul(self.parts)).take(self.parts) {
                let _ = band.bounds.set(gate.tip_bounds(&rect_placed(&self.placed, band.rect)));
            }
            Ok(())
        };
        pub(crate) fn band_admitted(&self, index: usize, core: &FrameHeaderCore, reference: &InterReferenceState<T>) -> bool =>
            matches!(self.motion, TipMotion::Inline(_)) || self.output.bands.get(index).and_then(|s| s.bounds.get()).is_some_and(|b| {
                let refs = core.inter.as_ref().map_or(&[][..], |i| i.ref_frame_idx.as_slice());
                super::row_gate::bounds_satisfied(reference, core, refs, b)
            });
        fn fold(&self, index: usize, records: &[TemporalMotionBlock]) -> Result<Option<TemporalMotionField>> => {
            match &self.motion {
                TipMotion::Inline(field) => {
                    let mut field = field.lock();
                    field.as_mut().ok_or(DecodeHeaderStateError::IncompleteTipOutput)?.record_blocks(records);
                    if self.folded.fetch_add(1, Ordering::AcqRel) + 1 == self.band_count() { return Ok(field.take()); }
                }
                TipMotion::Scheduled { handle, .. } => {
                    let band = index / self.parts;
                    let first = band * self.parts;
                    let strips = self.parts.min(self.band_count() - first);
                    handle.fold_band(band, records)?;
                    if self.output.bands[first].finished.fetch_add(1, Ordering::AcqRel) + 1 == strips { handle.publish_builder_band(band); }
                    if self.folded.fetch_add(1, Ordering::AcqRel) + 1 == self.band_count() { handle.publish_whole_from_bands(); }
                }
            }
            Ok(None)
        };
        pub(crate) fn band(&self, backend: splot_core::simd::SimdBackend, index: usize, sequence: &SequenceHeader, core: &FrameHeaderCore, reference: &InterReferenceState<T>) -> Result<Option<TemporalMotionField>> => {
            let slot = self.output.bands.get(index).filter(|_| index < self.band_count()).ok_or(DecodeHeaderStateError::InvalidInterTipPredictionState)?;
            let rect = slot.rect;
            let mut band = slot.work.lock();
            let mut lease = self.progress.direct_stripe(index).ok_or(DecodeHeaderStateError::InvalidInterTipPredictionState)?;
            let mut target = lease.take_target().ok_or(DecodeHeaderStateError::InvalidInterTipPredictionState)?;
            let mut planes = { use splot_recon::PlaneId::{U, V, Y}; [Y, U, V].map(|p| target.take(p)) };
            let [y, u, v] = planes.each_mut().map(|p| p.as_mut().map(|p| { let s = p.stride(); (p.samples_mut(), s) }));
            let mut surface = splot_recon::CurrentFrameRect::from_bands(self.info, self.progress.kernels(), rect, [y, u, v])?;
            let mut sink = CurrentFrameSurface::Rect(&mut surface);
            self.predict_band(backend, &mut band, rect, &mut sink, sequence, core, reference)?;
            self.fold(index, &band.records)
        };
        #[expect(clippy::too_many_arguments)]
        fn predict_band(
            &self, backend: splot_core::simd::SimdBackend, band: &mut TipOutputBand, rect: splot_recon::PlaneRect,
            sink: &mut CurrentFrameSurface<'_, '_, T>, sequence: &SequenceHeader, core: &FrameHeaderCore, reference: &InterReferenceState<T>,
        ) -> Result<()> => {
            let inter = core.inter.as_ref().ok_or(DecodeHeaderStateError::MissingInterControlRegion)?;
            band.records.clear();
            let width = self.info.storage_luma_size().width();
            let mut placed = self.placed.clone();
            placed.luma[1] = rect.y() as u32; placed.luma[3] = rect.height() as u32;
            placed.chroma_luma[1] = rect.y() as u32; placed.chroma_luma[3] = rect.height() as u32;
            let frame = TipFramePlan::new(self.info, &self.temporal, sequence, core, &inter.ref_frame_idx, reference)?;
            for band_x in (rect.x()..rect.x() + rect.width()).step_by(self.band_w) {
                let cols = self.band_w.min(width - band_x);
                placed.luma[0] = band_x as u32; placed.luma[2] = cols as u32;
                placed.chroma_luma[0] = band_x as u32; placed.chroma_luma[2] = cols as u32;
                predict_block(backend, &mut band.scratch, sink, Some(&mut band.records), true, &placed, &frame, &self.temporal, (reference, &[None; 8]), self.offset)?;
            }
            Ok(())
        };
        pub(crate) fn check_complete(&self) -> Result<()> =>
            if self.folded.load(Ordering::Acquire) != self.output.rows.len() { Err(DecodeHeaderStateError::IncompleteTipOutput.into()) } else { Ok(()) };
        pub(crate) fn into_spares(self) -> (TipOutputScratch, TemporalMvContext) => (self.output, self.temporal);
        pub(crate) fn finish(self) -> Result<(TipOutputScratch, TemporalMvContext)> => { self.check_complete()?; Ok(self.into_spares()) };
    }
}

inter_fns! {
    fn tip_prediction_controls(inter: Option<&splot_core::headers::frame::InterControl>) -> Result<(&splot_core::headers::frame::InterControl, TipFrameMode, i16, u32)> => {
        let inter = inter.ok_or(DecodeHeaderStateError::MissingInterControlRegion)?;
        let err = || DecodeHeaderStateError::InvalidInterTipPredictionState;
        let mode = inter.tip_frame_mode.filter(|m| matches!(m, TipFrameMode::AsRef | TipFrameMode::AsOutput)).ok_or_else(err)?;
        let weight = TIP_WEIGHTING_FACTORS.get(usize::from(inter.tip_global_wtd_index.ok_or_else(err)?)).copied().ok_or_else(err)?;
        let opfl = inter.opfl_refine_type.filter(|&v| v <= 2).ok_or_else(err)?;
        Ok((inter, mode, weight, opfl))
    };
    const fn tip_uses_two_references(weight: i16) -> bool => weight != TIP_SINGLE_WEIGHT;
    const fn tip_uses_refinemv(output: bool, enable_refinemv: bool, enable_tip_refinemv: bool, weight: i16) -> bool =>
        !output && enable_refinemv && enable_tip_refinemv && weight == mc::CWP_EQUAL;
    #[doc = "AV2 § 7.13.3.1 optical-flow gate: equal weight for a TIP block (§ 7.10.6 output skips it) and `opfl_allowed_for_refs` (§ 5.20.7.6) always."]
    const fn tip_optflow_weight_and_references_allowed(output: bool, weight: i16, references_allowed: bool) -> bool =>
        (output || weight == mc::CWP_EQUAL) && references_allowed;
    #[doc = "AV2 § 5.20.7.17 equal-distance reference gate for refine-MV search."]
    const fn tip_refinemv_offsets_allowed(past_offset: i32, future_offset: i32) -> bool => past_offset != 0 && past_offset == -future_offset;
    #[doc = "AV2 § 5.20.7.14 opposite-direction reference gate for optical flow."]
    const fn tip_optflow_offsets_allowed(past_offset: i32, future_offset: i32) -> bool => (past_offset <= 0) != (future_offset <= 0);
    #[doc = "AV2 § 5.20.7.14 and § 5.20.7.17 unscaled-reference gate of refine-MV search and optical flow."]
    fn tip_references_unscaled(
        frame_type: Option<FrameType>, frame_size: Option<splot_core::headers::frame::FrameSize>,
        ref_frame_idx: &[u32], ref_state: &splot_core::headers::frame::ReferenceHeaderState, references: [i8; 2],
    ) -> bool => {
        if frame_type == Some(FrameType::Switch) { return false; }
        let Some(frame_size) = frame_size else { return false; };
        let no_scale = 1_u32 << 14;
        let scale = |d: u32, c: u32| c != 0 && d.checked_mul(no_scale).and_then(|s| s.checked_add(c / 2)).is_some_and(|s| s / c == no_scale);
        references.into_iter().all(|rf| {
            usize::try_from(rf).ok().and_then(|i| ref_frame_idx.get(i)).and_then(|&s| usize::try_from(s).ok())
                .and_then(|s| ref_state.slot_facts_or_default(s))
                .is_some_and(|f| f.order_hint != RESTRICTED_ORDER_HINT && scale(f.width, frame_size.width) && scale(f.height, frame_size.height))
        })
    };
    #[doc = "AV2 § 7.13.3.1 tipSize selection for TIP prediction."]
    const fn prediction_unit_size(w: usize, h: usize, enable_tip_refinemv: bool) -> usize =>
        if (!enable_tip_refinemv && w >= 16 && h >= 16) || (w >= 256 && h >= 256) { 16 } else { 8 };
    pub const fn reference_uses_16x16_units(n4w: usize, n4h: usize, enable_tip_refinemv: bool) -> bool =>
        prediction_unit_size(n4w * 4, n4h * 4, enable_tip_refinemv) == 16;
    #[doc = "AV2 § 7.10.6 TIP-as-output prediction-unit size."]
    const fn output_prediction_unit_size(enable_tip_refinemv: bool, interp: ReconInterpolationFilter) -> usize =>
        if enable_tip_refinemv && matches!(interp, ReconInterpolationFilter::EightTapSharp) { 8 } else { 16 };
    fn output_interpolation_filter(inter: &splot_core::headers::frame::InterControl) -> Result<ReconInterpolationFilter> => match inter.tip_interpolation_filter {
        Some(splot_core::headers::frame::InterpolationFilter::Eighttap) => Ok(ReconInterpolationFilter::EightTap),
        Some(splot_core::headers::frame::InterpolationFilter::EighttapSmooth) => Ok(ReconInterpolationFilter::EightTapSmooth),
        Some(splot_core::headers::frame::InterpolationFilter::EighttapSharp) => Ok(ReconInterpolationFilter::EightTapSharp),
        _ => Err(DecodeHeaderStateError::IncompleteTipOutput.into()),
    };
    pub(super) fn prepare_motion_field(
        backend: splot_core::simd::SimdBackend, temporal: &mut TemporalMvContext, core: &FrameHeaderCore,
        sb_h4: usize, references: Option<super::TipReferencePair>,
    ) -> Result<()> => {
        let step = tmvp_projection_step(core);
        let unit8 = tmvp_unit_size8(step, sb_h4);
        let Some(inter) = core.inter.as_ref() else { temporal.fill_sampling_gaps(step, unit8); return Ok(()); };
        if inter.tip_frame_mode.ok_or(DecodeHeaderStateError::IncompleteInterFrameTools)? == TipFrameMode::Disabled {
            temporal.fill_sampling_gaps(step, unit8);
            return Ok(());
        }
        let refs = references.ok_or(DecodeHeaderStateError::InvalidInterTemporalMotionState)?;
        let fill = inter.allow_tip_hole_fill.ok_or(DecodeHeaderStateError::IncompleteInterFrameTools)?;
        temporal.prepare_tip(backend, refs, step, unit8, fill)?;
        Ok(())
    };
    pub(super) fn tmvp_projection_step(core: &FrameHeaderCore) -> usize =>
        core.inter.as_ref().map_or(1, |i| usize::from(i.tmvp_sample_step_minus_1.unwrap_or(false)) + 1);
    pub(super) fn tmvp_unit_size8(projection_step: usize, sb_h4: usize) -> usize =>
        if projection_step == 1 || sb_h4 == 16 { 8 } else { 16 };
    pub(super) fn read_reference(
        cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, tip_frame_mode: TipFrameMode,
        frontier: &DecodeBlockFrontier, neighbour_ctx: &BlockNeighbourContext, (n4w, n4h): (usize, usize),
    ) -> bool => tip_frame_mode != TipFrameMode::Disabled && tip_block_allowed(frontier, n4w, n4h)
        && read_row(symbols, row_at(cdfs.block_rows_mut().tip_mode(), neighbour_ctx.tip_mode_ctx())) != 0;
    pub fn tip_block_allowed(frontier: &DecodeBlockFrontier, n4w: usize, n4h: usize) -> bool =>
        tip_allowed_for_block_indices(frontier.chroma_offset, frontier.is_luma_part(), frontier.is_chroma_part(), frontier.b_size.index(), frontier.chroma_ref_geometry().size().index(), n4w, n4h);
    pub(crate) fn tip_allowed_for_block_indices(chroma_offset: bool, is_luma_part: bool, is_chroma_part: bool, mi_size: usize, chroma_mi_size: usize, n4w: usize, n4h: usize) -> bool =>
        !chroma_offset && !is_luma_part && !is_chroma_part && mi_size == chroma_mi_size && n4w >= 2 && n4h >= 2;
    fn batch_candidates(unit_mvs: &mut Vec<[MotionVector; 2]>, plan: &TipBlockPlan, placed: &PlacedInterBlock, temporal: &TemporalMvContext) -> Result<()> => {
        unit_mvs.clear();
        unit_mvs.try_reserve_exact(plan.unit_count).map_err(|_| inter_allocation!("TIP prediction units"))?;
        let (x8, y8, step) = (placed.luma_x() / 8, placed.luma_y() / 8, plan.unit_size / 8);
        for row in 0..plan.block_h / plan.unit_size {
            let cand = temporal.tip_candidate_row(y8 + row * step, placed.block.mv).ok_or(DecodeHeaderStateError::InvalidInterTemporalMotionState)?;
            for col in 0..plan.columns {
                unit_mvs.push(cand(x8 + col * step).ok_or(DecodeHeaderStateError::InvalidInterTemporalMotionState)?);
            }
        }
        Ok(())
    };
    /// Derives one § 7.13.3.2 TIP block's units and, with `records`, every unit's § 7.22 temporal record; with `predict`, it also predicts the block into `sink`.
    #[expect(clippy::too_many_arguments)]
    pub fn predict_block[T: ReconSample](
        backend: splot_core::simd::SimdBackend, scratch: &mut TipReconstructScratch,
        sink: &mut CurrentFrameSurface<'_, '_, T>, mut records: Option<&mut Vec<TemporalMotionBlock>>,
        predict: bool, placed: &PlacedInterBlock, frame: &TipFramePlan, temporal: &TemporalMvContext,
        (reference, row): (&InterReferenceState<T>, &super::super::RowReferences<'_, T>), tile_offset: ByteOffset,
    ) -> Result<()> => {
        let plan = frame.block(placed)?;
        if let Some(records) = records.as_deref_mut() {
            records.try_reserve(plan.unit_count).map_err(|_| inter_allocation!("TIP temporal records"))?;
        }
        batch_candidates(&mut scratch.unit_mvs, &plan, placed, temporal)?;
        let held = plan.plan.hold(reference, row, &frame.scalings)?;
        let first = *scratch.unit_mvs.first().ok_or(ReconError::ZeroDimension { field: "TIP compound batch" })?;
        let prediction = held.prediction(&plan.plan, &frame.scalings);
        let grid = (plan.columns, plan.unit_size);
        let Some(block) = prediction.block_params(&plan.batch_unit(first)).into_compound() else {
            let cands = &scratch.unit_mvs;
            if let Some(records) = records { push_batch_records(records, &plan, frame, |i| cands.get(i).copied())?; }
            if predict {
                for (i, mvs) in cands.iter().enumerate() {
                    mc::motion_compensate_single_block_into(backend, sink, prediction.reference0, plan.unit_rect(i), mvs[0], plan.plan.interpolation_filter, plan.batch_has_chroma, tile_offset)?;
                }
            }
            return Ok(());
        };
        let units = &mut scratch.tip_units;
        mc::refine_tip_units(backend, sink, &block, &scratch.unit_mvs, units, grid, tile_offset)?;
        if let Some(records) = records { push_batch_records(records, &plan, frame, |i| units.stored_mvs(i))?; }
        if predict { mc::predict_tip_units(backend, sink, &block, &mut scratch.unit_mvs, units, grid, tile_offset)?; }
        Ok(())
    };
    fn push_batch_records(records: &mut Vec<TemporalMotionBlock>, plan: &TipBlockPlan, frame: &TipFramePlan, stored_mvs: impl Fn(usize) -> Option<[MotionVector; 2]>) -> Result<()> => {
        let stored = |i| stored_mvs(i).ok_or(ReconError::ArithmeticOverflow { context: "compound motion-grid lookup" });
        let (cols, size, x, y) = (plan.columns, plan.unit_size / 4, plan.batch_rect.luma_x / 4, plan.batch_rect.luma_y / 4);
        for (row, row_start) in (0..plan.unit_count).step_by(cols.max(1)).enumerate() {
            let mut run = (row_start, stored(row_start)?);
            for index in row_start + 1..=row_start + cols {
                let next = if index < row_start + cols { Some(stored(index)?) } else { None };
                if next == Some(run.1) { continue; }
                records.push(TemporalMotionBlock::new(
                    y + row * size, x + (run.0 - row_start) * size, (index - run.0) * size, size,
                    plan.frame_mi_rows, plan.frame_mi_cols, frame.current_order_hint, frame.ref_order_hints, run.1, [None, None],
                ));
                if let Some(mvs) = next { run = (index, mvs); }
            }
        }
        Ok(())
    };
    fn rect_placed(placed: &PlacedInterBlock, rect: splot_recon::PlaneRect) -> PlacedInterBlock => {
        let mut band = placed.clone();
        band.luma = [rect.x(), rect.y(), rect.width(), rect.height()].map(|v| v as u32);
        band.chroma_luma = band.luma;
        band
    };
    #[expect(clippy::too_many_arguments)]
    pub(in crate::prediction::inter) fn reconstruct_output[T: ReconSample](
        backend: splot_core::simd::SimdBackend, decode_scratch: &mut super::InterDecodeScratch<T>,
        mut recycled: splot_recon::FramePlaneSamples<T>, sequence: &SequenceHeader, core: &FrameHeaderCore,
        reference: &InterReferenceState<T>, geometry: super::super::FrameDecodeGeometry, offset: ByteOffset,
    ) -> Result<(DecodedFrame<T>, TemporalMotionField)> => {
        let mut lease = crate::support::decode_buffers::DecodeBuffers::lend_temporal(decode_scratch.buffers.as_deref());
        let spares = (core::mem::take(&mut decode_scratch.tip_output), core::mem::replace(&mut lease.temporal, TemporalMvContext::empty()));
        let progress = Arc::new(crate::pipeline::frame_progress::FrameProgress::from_workspace(
            CurrentFrameWorkspace::<T>::new_recycled_for_frame(geometry.info(), decode_scratch.kernels(), &mut recycled, core.refresh_frame_flags != Some(0))?,
            decode_scratch.buffers.as_ref(),
        )?);
        let stages = TipOutputStages::init(backend, Some(spares), Arc::clone(&progress), sequence, core, reference, geometry, offset, None)?;
        let mut motion_field = None;
        for band in 0..stages.band_count() {
            motion_field = stages.band(backend, band, sequence, core, reference)?.or(motion_field);
        }
        let motion_field = motion_field.ok_or(DecodeHeaderStateError::IncompleteTipOutput)?;
        let (output, temporal) = stages.finish()?;
        let mut progress = Arc::into_inner(progress).ok_or(DecodeHeaderStateError::IncompleteTipOutput)?;
        progress.with_unpublished_workspace(|ws| deblock_output(backend, ws, sequence, core))??;
        let frame = progress.freeze()?;
        lease.temporal = temporal;
        decode_scratch.tip_output = output;
        Ok((frame, motion_field))
    };
    pub(crate) fn deblock_output[T: ReconSample](
        backend: splot_core::simd::SimdBackend, workspace: &mut CurrentFrameWorkspace<T>,
        sequence: &SequenceHeader, core: &FrameHeaderCore,
    ) -> Result<()> => {
        let inter = core.inter.as_ref().ok_or(DecodeHeaderStateError::MissingInterControlRegion)?;
        let bit_depth = workspace.info().bit_depth();
        if inter.apply_deblocking_filter_tip == Some(true) {
            let quant = core.quantization_params.ok_or(DecodeHeaderStateError::IncompleteTipOutput)?;
            if sequence.transform_quant_entropy.is_none() { return Err(DecodeHeaderStateError::MissingSequenceTransformQuantEntropy.into()); }
            let interp = output_interpolation_filter(inter)?;
            let enable_tip_refinemv = sequence.inter.as_ref().is_some_and(|t| t.enable_tip_refinemv);
            crate::filters::deblock::deblock_tip_frame(
                backend, workspace, output_prediction_unit_size(enable_tip_refinemv, interp),
                quant, sequence.base_uv_ac_delta_q(),
                core.tile_info.as_ref().map(|t| (t.mi_col_starts.as_ref(), t.mi_row_starts.as_ref())),
                sequence.filter.is_some_and(|f| f.disable_loopfilters_across_tiles), bit_depth,
            ).map_err(|_| DecodeHeaderStateError::IncompleteTipOutput)?;
        }
        Ok(())
    };
}

#[cfg(test)]
mod tests {
    use super::super::super::mv_scaling::PlaneScaling;
    use super::{
        TipHeldReferences, TipReferencePlan, output_interpolation_filter,
        output_prediction_unit_size, prediction_unit_size, tip_optflow_offsets_allowed,
        tip_optflow_weight_and_references_allowed, tip_prediction_controls,
        tip_references_unscaled, tip_refinemv_offsets_allowed, tip_uses_refinemv,
        tip_uses_two_references, tmvp_unit_size8,
    };
    use crate::prediction::inter::mc;
    use crate::prediction::inter::reference::ReferenceSamples;
    use crate::{DecodeContext, DecodeOptions, DecodeRuntimeConfig};
    use splot_core::headers::frame::{
        FrameSize, FrameType, InterControl, InterpolationFilter as FrameInterpolationFilter,
        TipFrameMode,
    };
    use splot_parallel::ThreadCount;
    use splot_recon::{
        BitDepth, CurrentFrameSurface, CurrentFrameWorkspace, DecodedFrameInfo,
        InterpolationFilter, OutputIndex, PixelFormat, PlaneRect, PlaneSize,
    };

    const TIP_FAMILIES_FIXTURE: &[u8] = include_bytes!(
        "../../../../../../tests/conformance/vectors/valid/syn-frame-tip-families-64x64.ivf"
    );

    #[test]
    fn tip_publication_is_byte_exact_at_one_and_four_workers()
    -> Result<(), Box<dyn std::error::Error>> {
        let decode = |threads| -> Result<Vec<u8>, crate::DecodeError> {
            let context = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(threads)))?;
            let mut output = Vec::new();
            context.decode_raw_bytes(
                TIP_FAMILIES_FIXTURE,
                DecodeOptions::default(),
                &mut output,
            )?;
            Ok(output)
        };

        assert_eq!(decode(1)?, decode(4)?);
        Ok(())
    }

    #[test]
    fn lower_tip_strip_waits_for_the_upper_strip_after_reuse()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::prediction::inter::{
            FrameDecodeGeometry, MotionFieldHandle, ReferenceMetadata, test_support,
        };
        use splot_core::headers::frame::{
            RefSlotFacts, RefSlotState, ReferenceHeaderState, TipGlobalMv,
        };
        let (sequence, mut core) =
            test_support::fixture_sequence_and_key_core(TIP_FAMILIES_FIXTURE);
        core.frame_is_intra = Some(false);
        core.frame_type = Some(FrameType::Inter);
        core.frame_size.as_mut().unwrap().width = 512;
        core.order_hint = Some(2);
        let inter = core.inter.get_or_insert_with(InterControl::default);
        inter.ref_frame_idx = [0, 1].into_iter().collect();
        inter.tip_frame_mode = Some(TipFrameMode::AsOutput);
        inter.allow_tip_hole_fill = Some(false);
        inter.tip_global_mv = Some(TipGlobalMv::default());
        let geometry = FrameDecodeGeometry::new(&core, &sequence, BitDepth::Eight, false)?;
        let layout = geometry.motion_layout();
        let mut reference = ReferenceMetadata {
            header_state: ReferenceHeaderState::empty(2),
            ..Default::default()
        };
        let hints = [1, 3];
        reference.ref_motion_fields = super::RefSlots::from_iter_checked(
            hints.into_iter().enumerate().map(|(slot, hint)| {
                reference.header_state.slots[slot] =
                    RefSlotState::Valid(RefSlotFacts::minimal(512, 64, hint));
                let handle = MotionFieldHandle::pending_with_layout(layout);
                handle.publish_metadata(geometry.motion_field_header(&[Some(hint)]).metadata());
                Some(handle)
            }),
        )
        .unwrap();
        let mut spares = None;
        for _ in 0..2 {
            let handle = MotionFieldHandle::pending_with_layout(layout);
            let progress =
                crate::pipeline::frame_progress::FrameProgress::<u8>::new(geometry.info())?;
            let stages = crate::test_support::with_auto_backend!(backend => {
                super::TipOutputStages::init(
                    backend,
                    spares,
                    super::Arc::new(progress),
                    &sequence,
                    &core,
                    &reference,
                    geometry,
                    super::ByteOffset::new(0),
                    Some(handle.clone()),
                )
            })?;
            assert_eq!(stages.output.rows, [(0, 32), (32, 64)]);
            let record = |strip: usize| {
                super::TemporalMotionBlock::new(
                    strip * 8,
                    0,
                    2,
                    2,
                    16,
                    128,
                    2,
                    [Some(hints[strip]), None],
                    [super::MotionVector::ZERO; 2],
                    [None, None],
                )
            };
            stages.fold(1, &[record(1)])?;
            assert!(handle.band_publication(0).is_none());
            assert!(handle.field().is_none());
            stages.fold(0, &[record(0)])?;
            assert!(handle.band(0).is_some());
            let field = handle.field().unwrap();
            assert_eq!(field.stored_cell(0, 0).unwrap()[0], 0);
            assert_eq!(field.stored_cell(4, 0).unwrap()[0], 1);
            spares = Some(stages.finish()?);
        }
        Ok(())
    }

    #[test]
    fn tip_reference_unit_size_follows_refinement_and_large_block_gates() {
        assert_eq!(prediction_unit_size(64, 32, false), 16);
        assert_eq!(prediction_unit_size(8, 32, false), 8);
        assert_eq!(prediction_unit_size(64, 32, true), 8);
        assert_eq!(prediction_unit_size(256, 256, true), 16);
    }

    #[test]
    fn invalid_tip_output_filters_are_typed_header_state_errors() {
        let mut inter = InterControl::default();
        for filter in [
            None,
            Some(FrameInterpolationFilter::Bilinear),
            Some(FrameInterpolationFilter::Switchable),
        ] {
            inter.tip_interpolation_filter = filter;
            assert!(matches!(
                output_interpolation_filter(&inter),
                Err(crate::DecodeError::HeaderState {
                    source: crate::DecodeHeaderStateError::IncompleteTipOutput
                })
            ));
        }
    }

    #[test]
    fn tip_prediction_controls_require_complete_bounded_tip_state() {
        let invalid = |inter: InterControl| {
            assert!(matches!(
                tip_prediction_controls(Some(&inter)),
                Err(crate::DecodeError::HeaderState {
                    source: crate::DecodeHeaderStateError::InvalidInterTipPredictionState
                })
            ));
        };
        assert!(matches!(
            tip_prediction_controls(None),
            Err(crate::DecodeError::HeaderState {
                source: crate::DecodeHeaderStateError::MissingInterControlRegion
            })
        ));
        let mut inter = InterControl::default();
        invalid(inter.clone());
        inter.tip_frame_mode = Some(TipFrameMode::AsRef);
        invalid(inter.clone());
        inter.tip_global_wtd_index = Some(0);
        invalid(inter.clone());
        inter.opfl_refine_type = Some(0);
        assert!(tip_prediction_controls(Some(&inter)).is_ok());
        inter.tip_global_wtd_index = Some(7);
        inter.opfl_refine_type = Some(2);
        inter.tip_frame_mode = Some(TipFrameMode::AsOutput);
        assert!(tip_prediction_controls(Some(&inter)).is_ok());
        inter.tip_frame_mode = Some(TipFrameMode::Disabled);
        invalid(inter.clone());
        inter.tip_frame_mode = Some(TipFrameMode::Other(3));
        invalid(inter.clone());
        inter.tip_frame_mode = Some(TipFrameMode::AsRef);
        inter.tip_global_wtd_index = Some(8);
        invalid(inter.clone());
        inter.tip_global_wtd_index = Some(0);
        inter.opfl_refine_type = Some(3);
        invalid(inter);
    }

    #[test]
    fn logical_compound_pair_survives_a_deduplicated_reference_borrow()
    -> Result<(), Box<dyn std::error::Error>> {
        let reference = tip_workspace()?.freeze()?;
        let held = TipHeldReferences {
            past: ReferenceSamples::settled(&reference),
            future: None,
        };
        let plan = TipReferencePlan {
            past: 0,
            future: Some(0),
            lists: [0, 0],
            interpolation_filter: InterpolationFilter::EightTapSharp,
            blend: mc::CompoundBlend::default(),
            optflow_distances: None,
            use_refinemv: false,
            search_refinemv: false,
            optflow_sad_threshold: None,
        };

        let info = reference.info();
        let scalings = [PlaneScaling::of_reference_planes(info, info.coded_luma_size()); 2];
        assert!(held.prediction(&plan, &scalings).reference1.is_some());
        Ok(())
    }

    /// A one-unit TIP block whose two flat predictions fall under the
    /// § 7.13.3.8 SAD gate keeps its candidates.
    #[test]
    fn one_unit_tip_block_under_the_optflow_sad_gate_keeps_its_candidates()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut reference =
            crate::prediction::inter::InterReferenceState::<u8>::with_slot_count(2)?;
        for slot in 0..2 {
            reference.put(
                splot_recon::ReferenceSlot::new(slot)?,
                crate::pipeline::inflight::RefFrameSlot::completed(splot_recon::SharedFrame::new(
                    tip_workspace()?.freeze()?,
                )),
            )?;
        }
        let plan = TipReferencePlan {
            past: 0,
            future: Some(1),
            lists: [0, 1],
            interpolation_filter: InterpolationFilter::EightTapSharp,
            blend: mc::CompoundBlend::default(),
            optflow_distances: Some([1, -1]),
            use_refinemv: false,
            search_refinemv: false,
            optflow_sad_threshold: Some(6),
        };
        let zero = [crate::prediction::inter::MotionVector::ZERO; 2];
        let unit = super::TipUnit {
            rect: mc::McBlockRect::from_luma_rect(0, 0, 8, 8),
            has_chroma: false,
            mvs: zero,
        };
        let info = tip_workspace()?.info();
        let scalings = [PlaneScaling::of_reference_planes(info, info.coded_luma_size()); 2];
        let held = plan.hold(&reference, &[None; 8], &scalings)?;
        let block = held
            .prediction(&plan, &scalings)
            .block_params(&unit)
            .into_compound()
            .ok_or("compound TIP block")?;
        let mut units = mc::TipUnits::default();
        let mut workspace = tip_workspace()?;
        let sink = CurrentFrameSurface::Frame(&mut workspace);
        let offset = splot_core::span::ByteOffset::new(0);
        crate::test_support::with_auto_backend!(backend => {
            mc::refine_tip_units(backend, &sink, &block, &[zero], &mut units, (1, 8), offset)
        })?;
        assert_eq!(units.stored_mvs(0), Some(zero));
        Ok(())
    }

    fn tip_workspace() -> splot_recon::Result<CurrentFrameWorkspace<u8>> {
        let size = PlaneSize::new(8, 8)?;
        let visible = PlaneRect::new(0, 0, 8, 8)?;
        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            BitDepth::Eight,
            PixelFormat::Yuv420,
            size,
            visible,
        )?;
        CurrentFrameWorkspace::new(info, 0)
    }

    #[test]
    fn tmvp_unit_size_uses_64_pixels_for_step_one_or_64_pixel_superblocks() {
        assert!(
            tmvp_unit_size8(1, 32) == 8
                && tmvp_unit_size8(2, 16) == 8
                && tmvp_unit_size8(2, 32) == 16
        );
    }

    #[test]
    fn tip_output_unit_size_requires_sharp_refinement() {
        assert_eq!(
            output_prediction_unit_size(true, InterpolationFilter::EightTapSharp),
            8
        );
        assert_eq!(
            output_prediction_unit_size(true, InterpolationFilter::EightTapSmooth),
            16
        );
        assert_eq!(
            output_prediction_unit_size(false, InterpolationFilter::EightTapSharp),
            16
        );
    }

    #[test]
    fn tip_weight_sixteen_uses_only_the_past_reference() {
        assert!(tip_uses_two_references(8));
        assert!(!tip_uses_two_references(16));
    }

    #[test]
    fn tip_refinemv_requires_both_sequence_tools_and_equal_weight() {
        assert!(tip_uses_refinemv(false, true, true, 8));
        assert!(!tip_uses_refinemv(true, true, true, 8));
        assert!(!tip_uses_refinemv(false, false, true, 8));
        assert!(!tip_uses_refinemv(false, true, false, 8));
        assert!(!tip_uses_refinemv(false, true, true, 12));
        assert!(!tip_uses_refinemv(false, true, true, 16));
    }

    #[test]
    fn tip_refinemv_requires_symmetric_reference_offsets() {
        assert!(tip_refinemv_offsets_allowed(4, -4));
        assert!(!tip_refinemv_offsets_allowed(4, -5));
        assert!(!tip_refinemv_offsets_allowed(0, 0));
    }

    #[test]
    fn tip_optflow_accepts_unequal_opposite_direction_references() {
        assert!(tip_optflow_offsets_allowed(1, -2));
        assert!(!tip_optflow_offsets_allowed(1, 2));
    }

    #[test]
    fn tip_output_optflow_needs_references_on_both_sides() {
        assert!(tip_optflow_weight_and_references_allowed(true, 12, true));
        assert!(!tip_optflow_weight_and_references_allowed(true, 8, false));
        assert!(tip_optflow_weight_and_references_allowed(false, 8, true));
        assert!(!tip_optflow_weight_and_references_allowed(false, 12, true));
        assert!(!tip_optflow_weight_and_references_allowed(false, 8, false));
    }

    #[test]
    fn tip_refinemv_reference_gate_maps_slots_and_rejects_ineligible_state() {
        let make_state = |order_hints: &[u32], widths: &[u32], heights: &[u32]| {
            let mut state =
                splot_core::headers::frame::ReferenceHeaderState::empty(order_hints.len());
            for i in 0..order_hints.len() {
                let mut facts = splot_core::headers::frame::RefSlotFacts::minimal(
                    widths[i],
                    heights[i],
                    order_hints[i],
                );
                facts.order_hint = order_hints[i];
                state.slots[i] = splot_core::headers::frame::RefSlotState::Valid(facts);
            }
            state
        };
        let allowed = |frame_type, frame_size, order_hints: &[u32], widths: &[u32]| {
            let state = make_state(order_hints, widths, &[352, 1, 352]);
            tip_references_unscaled(frame_type, frame_size, &[2, 0], &state, [0, 1])
        };
        let size = Some(FrameSize::new(352, 352));

        assert!(allowed(
            Some(FrameType::Inter),
            size,
            &[0, 0, 0],
            &[352, 1, 352]
        ));
        assert!(!allowed(
            Some(FrameType::Switch),
            size,
            &[0, 0, 0],
            &[352, 1, 352]
        ));
        assert!(!allowed(
            Some(FrameType::Inter),
            None,
            &[0, 0, 0],
            &[352, 1, 352]
        ));
        assert!(!allowed(
            Some(FrameType::Inter),
            size,
            &[u32::MAX, 0, 0],
            &[352, 1, 352]
        ));
        assert!(!allowed(Some(FrameType::Inter), size, &[], &[352, 1, 352]));
        assert!(!allowed(
            Some(FrameType::Inter),
            size,
            &[0, 0, 0],
            &[351, 1, 352]
        ));
        let state = make_state(&[0, 0, 0], &[352, 1, 352], &[352, 1, 352]);
        assert!(!tip_references_unscaled(
            Some(FrameType::Inter),
            size,
            &[2],
            &state,
            [0, 1],
        ));
    }

    #[test]
    fn tip_refinemv_scale_gate_uses_spec_rounding() {
        let mut state = splot_core::headers::frame::ReferenceHeaderState::empty(2);
        state.slots[0] = splot_core::headers::frame::RefSlotState::Valid(
            splot_core::headers::frame::RefSlotFacts::minimal(65_535, 65_535, 0),
        );
        state.slots[1] = splot_core::headers::frame::RefSlotState::Valid(
            splot_core::headers::frame::RefSlotFacts::minimal(65_536, 65_536, 0),
        );
        assert!(tip_references_unscaled(
            Some(FrameType::Inter),
            Some(FrameSize::new(65_536, 65_536)),
            &[0, 1],
            &state,
            [0, 1],
        ));
    }
}
