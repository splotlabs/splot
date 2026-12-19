// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Owned inter reconstruction commands and consumer-local scratch.

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_core::span::ByteOffset;
use splot_recon::{BitDepth, CurrentFrameSurface, DecodedFrameInfo, PlaneId, ReconSample};

use super::super::find_mv_stack::{MvBlockContext, TemporalMotionBlock, TemporalMvContext};
use super::super::mc;
use super::super::{
    BawpSyntax, InterIntraPrediction, InterReferenceState, InterResidualBlock, MotionVector,
    PlacedInterBlock,
};
#[cfg(feature = "block-evidence")]
use super::super::{
    SINGLE_MODE_GLOBALMV, SINGLE_MODE_NEARMV, SINGLE_MODE_NEWMV, block_reference_slot,
};
use super::compound_path::{FrameRefFacts, append_temporal_motion};
#[cfg(feature = "block-evidence")]
use super::resolve::WarpModelSource;
use super::resolve::{
    InterBlockSyntax, InterMotionSyntax, MvResolutionState,
    predict_by_translation_under_integer_mv, resolve_inter_block,
};
use super::tip::{self, TipReconstructScratch};
use crate::Result;
use crate::bitstream::tile_payload::{FrameQmSegmentScope, TileBlockDecodedState};
#[cfg(feature = "block-evidence")]
use crate::block_evidence::{
    BlockCompoundBlend, BlockEvidenceTree, BlockInterMode, BlockInterMotion, BlockInterPrediction,
    BlockMotion, BlockMotionPrecision, BlockMotionRefinement, BlockPrediction, BlockReference,
    BlockWarpSource, InterMode,
};

#[derive(Clone, Copy)]
pub(super) enum InterReconKind {
    Single,
    Tip {
        use_16x16_units: bool,
    },
    Compound {
        use_refinemv: bool,
        refinemv_switchable: bool,
    },
}

inter_structs! {
    #[derive(Default)]
    pub(super) struct ParsedInterBlock {
        pub(super) ref_frame0: i8, pub(super) bawp: BawpSyntax,
        pub(super) interintra: Option<InterIntraPrediction>,
        pub(super) optflow_distances: Option<[i32; 2]>,
    }
    pub(super) struct PendingInterBlock {
        pub(super) block: ParsedInterBlock, pub(super) syntax: InterBlockSyntax, pub(super) leaf: u32,
        pub(super) residual: Option<super::InterResidual>, pub(super) segment_id: u8, pub(super) qindex: u32,
    }
    pub(super) struct ResolvedInter {
        pub(super) block: super::InterBlock, segment_id: u8, qindex: u32, pub(super) kind: InterReconKind,
    }
    pub(super) struct InterReconCommand {
        pub(super) placed: PlacedInterBlock, segment_id: u8, qindex: u32, kind: InterReconKind,
    }
    #[derive(Default)]
    #[repr(align(64))]
    pub(super) struct InterReconScratch[T: ReconSample] {
        general_intra: crate::pipeline::general_intra::GeneralIntraReconScratch<T>,
        tip: TipReconstructScratch, refined: mc::RefinedUnits,
        interintra: super::interintra::InterIntraScratch<T>, mc: super::super::mc::McScratch,
    }
    pub(super) struct ReconShared['a, T: ReconSample] {
        pub(super) tile_offset: ByteOffset, pub(super) reference: &'a InterReferenceState<T>,
        pub(super) ref_frame_idx: &'a [u32], pub(super) ref_facts: &'a FrameRefFacts,
        pub(super) held: super::super::RowReferences<'a, T>,
        pub(super) temporal_context: &'a TemporalMvContext, pub(super) sequence: &'a SequenceHeader,
        pub(super) core: &'a FrameHeaderCore, pub(super) luma_use_tcq: bool,
        pub(super) residual_use_ddt: bool, pub(super) bit_depth: BitDepth,
        pub(super) tip: core::cell::OnceCell<tip::TipFramePlan>,
    }
}

impl<'a, T: ReconSample> ReconShared<'a, T> {
    inter_fns! {
        #[expect(clippy::too_many_arguments)]
        pub(super) fn new(
            tile_offset: ByteOffset, temporal_context: &'a TemporalMvContext,
            reference: &'a InterReferenceState<T>, (ref_frame_idx, ref_facts): (&'a [u32], &'a FrameRefFacts),
            sequence: &'a SequenceHeader, core: &'a FrameHeaderCore,
            luma_use_tcq: bool, residual_use_ddt: bool, bit_depth: BitDepth,
        ) -> Self => Self {
            tile_offset, reference, ref_frame_idx, ref_facts,
            held: super::super::hold_row_references(reference, (ref_frame_idx, ref_facts), |_| true),
            temporal_context, sequence, core, luma_use_tcq, residual_use_ddt, bit_depth,
            tip: core::cell::OnceCell::new(),
        };
        fn tip(&self, info: DecodedFrameInfo) -> Result<&tip::TipFramePlan> => {
            if let Some(plan) = self.tip.get() { return Ok(plan); }
            let plan = tip::TipFramePlan::new(info, self.temporal_context, self.sequence, self.core, self.ref_frame_idx, self.reference)?;
            Ok(self.tip.get_or_init(|| plan))
        };
    }
}

impl PendingInterBlock {
    inter_fns! {
        #[cfg(feature = "block-evidence")]
        #[cold]
        pub(super) fn prediction(&self, core: &FrameHeaderCore, facts: &FrameRefFacts) -> BlockPrediction => {
            let (syntax, parsed) = (&self.syntax, &self.block);
            let names = core.inter.as_ref().map_or(&[][..], |i| &i.ref_frame_idx[..]);
            let reference = |index| Some(BlockReference::Frame { list_index: u8::try_from(index).ok()?, slot: block_reference_slot(names, index).ok()?, scaled: facts.scaled(index).ok() });
            let (mut references, mut motion_differences, mut skip_mode) = ([None; 2], [None; 2], false);
            let mode = match &syntax.motion {
                InterMotionSyntax::Single(s) => {
                    let sm = match s.mode {
                        SINGLE_MODE_NEARMV => InterMode::Near,
                        SINGLE_MODE_GLOBALMV => InterMode::Global,
                        SINGLE_MODE_NEWMV => { motion_differences[0] = Some(s.mvd); InterMode::New }
                        _ => return BlockPrediction::Unavailable,
                    };
                    references[0] = if s.tip_ref { Some(BlockReference::Tip) } else { reference(parsed.ref_frame0) };
                    BlockInterMode::Single(sm)
                }
                InterMotionSyntax::Warp(w) => {
                    references[0] = reference(parsed.ref_frame0);
                    motion_differences[0] = w.mvd;
                    BlockInterMode::Warp(match w.source {
                        WarpModelSource::LocalSamples => BlockWarpSource::Local,
                        WarpModelSource::Extended => BlockWarpSource::Extended,
                        WarpModelSource::Delta(_) => BlockWarpSource::Delta,
                        WarpModelSource::Candidate => BlockWarpSource::Candidate,
                    })
                }
                InterMotionSyntax::Compound(c) => {
                    references = [reference(parsed.ref_frame0), reference(c.ref_frame1)];
                    motion_differences = if let Some(j) = c.joint {
                        if j.base_list == 0 { [Some(c.mvd[0]), None] } else { [None, Some(c.mvd[0])] }
                    } else { [c.y_mode.list0_is_newmv().then_some(c.mvd[0]), c.y_mode.list1_is_newmv().then_some(c.mvd[1])] };
                    skip_mode = c.skip_mode;
                    BlockInterMode::Compound(c.y_mode)
                }
                InterMotionSyntax::Bru => { references[0] = reference(parsed.ref_frame0); BlockInterMode::BlockRefresh }
            };
            BlockPrediction::Inter(BlockInterPrediction {
                mode, references, precision: BlockMotionPrecision::from_decoder(syntax.precision.mv_precision),
                motion_differences, interpolation: syntax.interp,
                inter_intra: parsed.interintra.map(InterIntraPrediction::mode),
                bawp: parsed.bawp.enabled, skip_mode, adaptive_mvd: syntax.use_amvd,
            })
        };
        #[cfg_attr(not(debug_assertions), inline(always))]
        pub(super) fn resolve(&self, state: &mut MvResolutionState<'_>, (mi_row, mi_col, bw4, bh4): (usize, usize, usize, usize)) -> Result<ResolvedInter> => {
            let syntax = &self.syntax;
            let ParsedInterBlock { ref_frame0, bawp, interintra, optflow_distances } = self.block;
            let (ref_frame1, kind) = match &syntax.motion {
                InterMotionSyntax::Single(s) if s.tip_ref => (None, InterReconKind::Tip { use_16x16_units: syntax.tip_size_16x16 }),
                InterMotionSyntax::Compound(c) => (Some(c.ref_frame1), InterReconKind::Compound { use_refinemv: c.use_refinemv, refinemv_switchable: c.refinemv_switchable }),
                _ => (None, InterReconKind::Single),
            };
            let block = MvBlockContext {
                mi_row, mi_col, bw4, bh4, sb_h4: state.sb_h4, ref_frame0, ref_frame1, mi_rows: state.mi_rows, mi_cols: state.mi_cols,
            };
            let mut resolved = resolve_inter_block(&block, syntax, self.leaf, state)?;
            predict_by_translation_under_integer_mv(syntax, state.core, &mut resolved);
            let block = super::InterBlock {
                ref_frame0, ref_frame1, mv: resolved.mv[0], mv1: resolved.mv[1], interp: syntax.interp,
                warp_params: resolved.warp_params, bawp, interintra, compound_blend: resolved.blend,
                optflow_distances, residual: self.residual.clone(),
            };
            #[cfg(feature = "block-evidence")]
            if let Some(evidence) = &state.evidence {
                evidence.record_motion(
                    BlockEvidenceTree::Shared, mi_col * 4, mi_row * 4, bw4 * 4, bh4 * 4,
                    inter_motion_evidence(&kind, &resolved, optflow_distances.is_some()),
                );
            }
            Ok(ResolvedInter { block, segment_id: self.segment_id, qindex: self.qindex, kind })
        };
    }
}

impl super::InterBlock {
    pub(super) fn reads_current_frame(&self) -> bool {
        self.bawp.enabled || self.interintra.is_some()
    }
}

impl InterReconCommand {
    inter_fns! {
        #[cfg_attr(not(debug_assertions), inline(always))]
        pub(super) fn from_resolved(resolved: &ResolvedInter, placement: super::prediction::InterPlacement, rect: (usize, usize, usize, usize)) -> Self =>
            Self { placed: placement.place(rect, resolved.block.clone()), segment_id: resolved.segment_id, qindex: resolved.qindex, kind: resolved.kind };
        pub(super) const fn is_tip(&self) -> bool => matches!(self.kind, InterReconKind::Tip { .. });
        pub(super) fn prepass_write_is_contained(&self, band: splot_recon::PlaneRect, info: DecodedFrameInfo, residual_blocks: &[InterResidualBlock]) -> bool => {
            if self.placed.block.reads_current_frame() { return false; }
            let placed = &self.placed;
            let (ox, oy, bw, bh) = (band.x(), band.y(), band.width(), band.height());
            let luma = info.storage_luma_size();
            if !clipped_rect_is_inside_band(placed.luma_x(), placed.luma_y(), placed.luma_w(), placed.luma_h(), ox, oy, bw, bh, luma.width(), luma.height()) { return false; }
            if placed.predict_chroma && !clipped_rect_is_inside_band(placed.chroma_luma_x(), placed.chroma_luma_y(), placed.chroma_luma_w(), placed.chroma_luma_h(), ox, oy, bw, bh, luma.width(), luma.height()) { return false; }
            placed.block.residual.as_ref().is_none_or(|res| res.blocks(residual_blocks).is_some_and(|blocks| blocks.iter().all(|b| {
                let (sx, sy, storage) = match b.plane {
                    PlaneId::Y => (0, 0, Some(luma)),
                    PlaneId::U | PlaneId::V => { let f = info.pixel_format(); (usize::from(f.subsampling_x()), usize::from(f.subsampling_y()), f.chroma_size(luma).ok().flatten()) }
                };
                let (Some(storage), Ok((lw, lh))) = (storage, crate::residual::pipeline::tx_size_log2(usize::from(b.tx_size))) else { return false; };
                let (Some(w), Some(h)) = (1usize.checked_shl(lw), 1usize.checked_shl(lh)) else { return false; };
                clipped_rect_is_inside_band(usize::from(b.x), usize::from(b.y), w, h, ox >> sx, oy >> sy, bw >> sx, bh >> sy, storage.width(), storage.height())
            })))
        };
        /// Appends the block's § 7.22 records when its syntax decides them; returns false when they hold vectors refined from
        /// reference samples (§ 7.13.3.3 refinemv, § 7.13.3.12 optical flow, two-reference TIP), which only its prediction derives.
        pub(super) fn append_syntax_motion['p](
            &self, backend: splot_core::simd::SimdBackend, records: &mut Vec<TemporalMotionBlock>, facts: &FrameRefFacts,
            tip_plan: impl FnOnce() -> Result<&'p tip::TipFramePlan>, unit_mvs: &mut Vec<[MotionVector; 2]>, temporal: &TemporalMvContext,
        ) -> Result<bool> => {
            if self.is_tip() { return tip::append_syntax_records(backend, unit_mvs, records, &self.placed, tip_plan()?, temporal); }
            if self.refined().is_some() { return Ok(false); }
            append_temporal_motion(backend, records, facts, &self.placed, None)?;
            Ok(true)
        };
        fn refined(&self) -> Option<(bool, bool)> => match self.kind {
            InterReconKind::Compound { use_refinemv, refinemv_switchable } if use_refinemv || self.placed.block.optflow_distances.is_some() => Some((use_refinemv, refinemv_switchable)),
            _ => None,
        };
    }
}

impl<T: ReconSample> InterReconScratch<T> {
    inter_fns! {
        pub(super) fn with_installed[R](&mut self, f: impl FnOnce(&mut InterReconScratch<T>) -> R) -> R => {
            let mut mc = core::mem::take(&mut self.mc);
            let result = mc.with_installed(|| f(self));
            self.mc = mc;
            result
        };
        pub(super) fn general_intra_mut(&mut self) -> &mut crate::pipeline::general_intra::GeneralIntraReconScratch<T> => &mut self.general_intra;
        fn predict(
            &mut self, backend: splot_core::simd::SimdBackend, command: &InterReconCommand,
            sink: &mut CurrentFrameSurface<'_, '_, T>, block_decoded: &TileBlockDecodedState,
            records: Option<&mut Vec<TemporalMotionBlock>>, shared: &ReconShared<'_, T>,
        ) -> Result<()> => {
            if command.is_tip() {
                let frame = shared.tip(sink.info())?;
                return tip::predict_block(backend, &mut self.tip, sink, records, true, &command.placed, frame, shared.temporal_context, frame.row_references((shared.ref_frame_idx, &shared.held), shared.reference)?, shared.tile_offset);
            }
            if let Some(flags) = command.refined() {
                return super::prediction::predict_refined_inter_block(
                    backend, sink, &mut self.refined, &command.placed, flags,
                    ((shared.ref_frame_idx, &shared.held), shared.reference),
                    true, shared.tile_offset,
                    |units| records.map_or(Ok(()), |r| append_temporal_motion(backend, r, shared.ref_facts, &command.placed, Some(units))),
                );
            }
            if let Some(records) = records { append_temporal_motion(backend, records, shared.ref_facts, &command.placed, None)?; }
            let lists = (shared.ref_frame_idx, &shared.held);
            match &mut *sink {
                CurrentFrameSurface::Frame(ws) if command.placed.block.reads_current_frame() =>
                    super::prediction::reconstruct_placed_inter_block(backend, &mut self.interintra, ws, &command.placed, block_decoded, lists, shared.reference, shared.bit_depth, super::sequence_enables_ibp(shared.sequence), shared.tile_offset),
                surface => super::prediction::reconstruct_pure_inter_block(backend, surface, &command.placed, lists, shared.reference, shared.tile_offset),
            }
        };
        #[expect(clippy::too_many_arguments)]
        pub(super) fn reconstruct(
            &mut self, backend: splot_core::simd::SimdBackend, command: &InterReconCommand,
            sink: &mut CurrentFrameSurface<'_, '_, T>, block_decoded: &TileBlockDecodedState,
            records: Option<&mut Vec<TemporalMotionBlock>>, residual_blocks: &[InterResidualBlock],
            residual_coeffs: &[i32], shared: &ReconShared<'_, T>,
        ) -> Result<()> => {
            self.predict(backend, command, sink, block_decoded, records, shared)?;
            #[cfg(feature = "block-evidence")]
            if !command.is_tip() { super::prediction::capture_inter_prediction(sink, &command.placed); }
            let Some(residual) = command.placed.block.residual.as_ref() else { return Ok(()); };
            let _segment_scope = FrameQmSegmentScope::install(usize::from(command.segment_id));
            super::super::add_inter_residual_to_workspace(backend, sink, residual, residual_blocks, residual_coeffs, command.qindex, shared.luma_use_tcq, shared.residual_use_ddt, shared.bit_depth)
        };
    }
}

inter_fns! {
    #[cfg(feature = "block-evidence")]
    #[cold]
    fn inter_motion_evidence(kind: &InterReconKind, resolved: &super::resolve::ResolvedInterBlock, optical_flow: bool) -> BlockMotion => {
        let compound = matches!(kind, InterReconKind::Compound { .. });
        let refinement = match *kind {
            InterReconKind::Tip { .. } => BlockMotionRefinement::Tip,
            InterReconKind::Compound { use_refinemv, .. } if use_refinemv || optical_flow => BlockMotionRefinement::Compound { refine_mv: use_refinemv, optical_flow },
            _ => BlockMotionRefinement::None,
        };
        let blend = compound.then_some(match resolved.blend {
            mc::CompoundBlend::Average { implicit_mask, cwp_weight } => BlockCompoundBlend::Average { implicit_mask, weight: cwp_weight },
            mc::CompoundBlend::DiffWeighted { inverse } => BlockCompoundBlend::DifferenceWeighted { inverse },
            mc::CompoundBlend::Wedge { index, sign } => BlockCompoundBlend::Wedge { index, sign },
        });
        BlockMotion::Inter(BlockInterMotion { vectors: [Some(resolved.mv[0]), compound.then_some(resolved.mv[1])], warp: resolved.warp_params, refinement, blend })
    };
    #[expect(clippy::too_many_arguments)]
    pub(super) fn clipped_rect_is_inside_band(
        x: usize, y: usize, width: usize, height: usize, band_x: usize, band_y: usize,
        band_w: usize, band_h: usize, storage_w: usize, storage_h: usize,
    ) -> bool => {
        let (Some(ex), Some(ey), Some(bex), Some(bey)) = (x.checked_add(width), y.checked_add(height), band_x.checked_add(band_w), band_y.checked_add(band_h)) else { return false; };
        width != 0 && height != 0 && x < storage_w && y < storage_h && x >= band_x && y >= band_y
            && ex.min(storage_w) <= bex.min(storage_w) && ey.min(storage_h) <= bey.min(storage_h)
    };
}

#[cfg(test)]
mod tests {

    use splot_core::tables::conversion::{TX_HEIGHT, TX_WIDTH};
    use splot_recon::{
        BitDepth, DecodedFrameInfo, InterpolationFilter, OutputIndex, PixelFormat, PlaneId,
        PlaneRect, PlaneSize,
    };

    use super::{InterReconCommand, InterReconScratch};
    use crate::bitstream::tile_payload::LumaCoeffBlock;
    use crate::prediction::inter::{
        BawpSyntax, InterBlock, InterResidual, InterResidualBlock, MotionVector, PlacedInterBlock,
        mc,
    };

    #[test]
    fn inter_recon_command_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<InterReconCommand>();
    }

    #[test]
    fn slot_command_sizes_stay_bounded() {
        assert!(size_of::<super::super::tile::LeafSlot>() <= 128);
        assert!(size_of::<InterReconCommand>() <= 164);
        assert!(size_of::<super::InterBlockSyntax>() <= 104);
    }

    #[test]
    fn worker_reconstruction_scratch_is_cache_aligned() {
        assert_eq!(core::mem::align_of::<InterReconScratch<u8>>(), 64);
    }

    fn info(width: usize, height: usize, format: PixelFormat) -> DecodedFrameInfo {
        let size = PlaneSize::new(width, height).expect("frame size");
        DecodedFrameInfo::new(
            OutputIndex::new(0),
            BitDepth::Eight,
            format,
            size,
            PlaneRect::new(0, 0, width, height).expect("visible rect"),
        )
        .expect("frame info")
    }

    fn sb(x: usize, y: usize) -> PlaneRect {
        PlaneRect::new(x, y, 64, 64).expect("superblock rect")
    }

    fn command(x: usize, y: usize, width: usize, height: usize) -> InterReconCommand {
        InterReconCommand {
            placed: PlacedInterBlock {
                luma: [x, y, width, height].map(|v| v as u32),
                chroma_luma: [x, y, width, height].map(|v| v as u32),
                predict_chroma: false,
                sub8x8_chroma: false,
                interintra_chroma: false,
                interintra_edges: [crate::pipeline::reconstruct::IntraEdgeAvailability::new(
                    true, true,
                ); 2],
                block: InterBlock {
                    ref_frame0: 0,
                    ref_frame1: None,
                    mv: MotionVector::ZERO,
                    mv1: MotionVector::ZERO,
                    interp: InterpolationFilter::EightTap,
                    warp_params: [None, None],
                    bawp: BawpSyntax::default(),
                    interintra: None,
                    compound_blend: mc::CompoundBlend::default(),
                    optflow_distances: None,
                    residual: None,
                },
            },
            segment_id: 0,
            qindex: 0,
            kind: super::InterReconKind::Single,
        }
    }

    fn residual(
        blocks: &mut Vec<InterResidualBlock>,
        plane: PlaneId,
        x: usize,
        y: usize,
        tx_size: usize,
    ) -> InterResidual {
        let start = blocks.len();
        blocks.push(InterResidualBlock {
            plane,
            x: u16::try_from(x).expect("test transform x"),
            y: u16::try_from(y).expect("test transform y"),
            tx_size: tx_size as u8,
            cctx_pair_delta: 0,
            coeffs: LumaCoeffBlock::empty(0, false),
        });
        InterResidual::new(start..blocks.len())
    }

    fn tx_size_for(width: usize, height: usize) -> usize {
        TX_WIDTH
            .iter()
            .zip(&TX_HEIGHT)
            .position(|(&w, &h)| w == width as i32 && h == height as i32)
            .expect("transform size")
    }

    #[test]
    fn footprint_accepts_contained_chroma_sub8_and_partial_edge() {
        for format in [
            PixelFormat::Monochrome,
            PixelFormat::Yuv420,
            PixelFormat::Yuv422,
            PixelFormat::Yuv444,
        ] {
            let mut full = command(0, 0, 64, 64);
            full.placed.predict_chroma = format != PixelFormat::Monochrome;
            full.placed.sub8x8_chroma = true;
            full.placed.chroma_luma = [4, 4, 60, 60];
            assert!(full.prepass_write_is_contained(sb(0, 0), info(128, 128, format), &[]));
        }

        let edge = command(64, 64, 4, 4);
        assert!(edge.prepass_write_is_contained(
            sb(64, 64),
            info(65, 65, PixelFormat::Monochrome),
            &[],
        ));
    }

    #[test]
    fn footprint_rejects_cross_sb_and_residual_bottom_by_one() {
        let crossing = command(63, 0, 2, 8);
        assert!(!crossing.prepass_write_is_contained(
            sb(0, 0),
            info(128, 128, PixelFormat::Monochrome),
            &[],
        ));

        let mut residual_crossing = command(0, 0, 64, 64);
        let mut blocks = Vec::new();
        residual_crossing.placed.block.residual =
            Some(residual(&mut blocks, PlaneId::Y, 0, 63, tx_size_for(4, 4)));
        assert!(!residual_crossing.prepass_write_is_contained(
            sb(0, 0),
            info(128, 128, PixelFormat::Monochrome),
            &blocks,
        ));
    }

    #[test]
    fn footprint_rejects_invalid_residual_tx_size() {
        let mut command = command(0, 0, 64, 64);
        let mut blocks = Vec::new();
        command.placed.block.residual = Some(residual(&mut blocks, PlaneId::Y, 0, 0, usize::MAX));

        assert!(!command.prepass_write_is_contained(
            sb(0, 0),
            info(128, 128, PixelFormat::Monochrome),
            &blocks,
        ));
    }

    #[test]
    fn footprint_checks_native_chroma_plane_bounds() {
        for (format, plane_height) in [
            (PixelFormat::Yuv420, 32usize),
            (PixelFormat::Yuv422, 64usize),
            (PixelFormat::Yuv444, 64usize),
        ] {
            let mut blocks = Vec::new();
            let mut exact = command(0, 0, 64, 64);
            exact.placed.block.residual = Some(residual(
                &mut blocks,
                PlaneId::U,
                0,
                0,
                tx_size_for(16, plane_height),
            ));
            assert!(exact.prepass_write_is_contained(sb(0, 0), info(128, 128, format), &blocks,));

            let mut crossing = command(0, 0, 64, 64);
            crossing.placed.block.residual = Some(residual(
                &mut blocks,
                PlaneId::V,
                0,
                plane_height - 1,
                tx_size_for(4, 4),
            ));
            assert!(!crossing.prepass_write_is_contained(
                sb(0, 0),
                info(128, 128, format),
                &blocks,
            ));
        }

        let mut monochrome = command(0, 0, 64, 64);
        let mut blocks = Vec::new();
        monochrome.placed.block.residual =
            Some(residual(&mut blocks, PlaneId::U, 0, 0, tx_size_for(4, 4)));
        assert!(!monochrome.prepass_write_is_contained(
            sb(0, 0),
            info(128, 128, PixelFormat::Monochrome),
            &blocks,
        ));
    }
}
