// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Owned inter reconstruction commands and consumer-local scratch.
//!
//! Feature tracking: `INFRA-DECODE-PARALLEL-STAGES`.

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_core::span::ByteOffset;
use splot_recon::{BitDepth, CurrentFrameSurface, DecodedFrameInfo, PlaneId, ReconSample};

use super::super::find_mv_stack::{MvBlockContext, NeighbourFlagSyntax};
use super::super::find_mv_stack::{TemporalMotionBlock, TemporalMvContext};
use super::super::mc;
use super::super::{
    BawpSyntax, InterBlock, InterIntraPrediction, InterReferenceState, InterResidual,
    InterResidualBlock, PlacedInterBlock,
};
#[cfg(feature = "block-evidence")]
use super::super::{
    SINGLE_MODE_GLOBALMV, SINGLE_MODE_NEARMV, SINGLE_MODE_NEWMV, block_reference_slot,
};
use super::compound_path::{FrameRefFacts, append_compound_temporal_motion};
#[cfg(feature = "block-evidence")]
use super::resolve::WarpModelSource;
use super::resolve::{
    InterBlockSyntax, InterMotionSyntax, MvResolutionState, SingleMotionSyntax,
    predict_by_translation_under_integer_mv, resolve_inter_block,
};
use super::temporal::temporal_motion_block;
use super::tip::{self, TipReconstructScratch};
use crate::Result;
use crate::bitstream::tile_payload::{FrameQmSegmentScope, TileBlockDecodedState};
#[cfg(feature = "block-evidence")]
use crate::block_evidence::{
    BlockCompoundBlend, BlockEvidenceTree, BlockInterMode, BlockInterMotion, BlockInterPrediction,
    BlockMotion, BlockMotionPrecision, BlockMotionRefinement, BlockPrediction, BlockReference,
    BlockWarpSource, InterMode,
};

#[derive(Default)]
pub(super) struct ParsedInterBlock {
    pub(super) ref_frame0: i8,
    pub(super) bawp: BawpSyntax,
    pub(super) interintra: Option<InterIntraPrediction>,
    pub(super) optflow_distances: Option<[i32; 2]>,
    pub(super) residual: Option<InterResidual>,
}

pub(super) struct PendingInterCommand {
    pub(super) placed: PlacedInterBlock<ParsedInterBlock>,
    pub(super) syntax: InterBlockSyntax,
    pub(super) segment_id: u8,
    pub(super) qindex: u32,
    /// The leaf's record in the grid the resolve pass publishes into.
    pub(super) leaf: u32,
}

pub(super) struct InterReconCommand {
    placed: PlacedInterBlock,
    segment_id: u8,
    qindex: u32,
    motion_derived: bool,
    kind: InterReconKind,
}

enum InterReconKind {
    Single,
    Tip {
        use_16x16_units: bool,
    },
    Compound {
        use_refinemv: bool,
        refinemv_switchable: bool,
    },
}

#[derive(Default)]
#[repr(align(64))]
pub(super) struct InterReconScratch<T: ReconSample> {
    general_intra: crate::pipeline::general_intra::GeneralIntraReconScratch<T>,
    tip: TipReconstructScratch,
    refined: mc::RefinedUnits,
    pub(super) temporal: Vec<TemporalMotionBlock>,
    interintra: super::interintra::InterIntraScratch<T>,
    mc: super::super::mc::McScratch,
}

/// The frame-level facts every inter reconstruction reads, gathered once so the
/// motion and prediction halves take one argument instead of eight.
pub(super) struct ReconShared<'a, T: ReconSample> {
    pub(super) tile_offset: ByteOffset,
    pub(super) reference: &'a InterReferenceState<T>,
    pub(super) ref_frame_idx: &'a [u32],
    pub(super) ref_facts: &'a FrameRefFacts,
    /// The row's reference borrows, taken after its reference admission.
    pub(super) held: super::super::RowReferences<'a, T>,
    pub(super) temporal_context: &'a TemporalMvContext,
    pub(super) sequence: &'a SequenceHeader,
    pub(super) core: &'a FrameHeaderCore,
    pub(super) luma_use_tcq: bool,
    pub(super) residual_use_ddt: bool,
    pub(super) bit_depth: BitDepth,
    pub(super) mi_rows: usize,
    pub(super) mi_cols: usize,
    pub(super) current_order_hint: u32,
    pub(super) tip: core::cell::OnceCell<tip::TipFramePlan>,
}

impl<'a, T: ReconSample> ReconShared<'a, T> {
    #[expect(clippy::too_many_arguments)]
    pub(super) fn new(
        tile_offset: ByteOffset,
        temporal_context: &'a TemporalMvContext,
        reference: &'a InterReferenceState<T>,
        (ref_frame_idx, ref_facts): (&'a [u32], &'a FrameRefFacts),
        sequence: &'a SequenceHeader,
        core: &'a FrameHeaderCore,
        mi_rows: usize,
        mi_cols: usize,
        current_order_hint: u32,
        luma_use_tcq: bool,
        residual_use_ddt: bool,
        bit_depth: BitDepth,
    ) -> Self {
        Self {
            tile_offset,
            reference,
            ref_frame_idx,
            ref_facts,
            held: super::super::hold_row_references(reference, (ref_frame_idx, ref_facts)),
            temporal_context,
            sequence,
            core,
            luma_use_tcq,
            residual_use_ddt,
            bit_depth,
            mi_rows,
            mi_cols,
            current_order_hint,
            tip: core::cell::OnceCell::new(),
        }
    }

    fn tip(&self, info: DecodedFrameInfo) -> Result<&tip::TipFramePlan> {
        if let Some(plan) = self.tip.get() {
            return Ok(plan);
        }
        let plan = tip::TipFramePlan::new(
            info,
            self.temporal_context,
            self.sequence,
            self.core,
            self.ref_frame_idx,
            self.reference,
        )?;
        Ok(self.tip.get_or_init(|| plan))
    }
}

impl PendingInterCommand {
    /// The neighbour flags the parser published for this leaf.
    pub(super) fn flag_syntax(&self) -> NeighbourFlagSyntax {
        self.syntax.flag_syntax(self.placed.block.ref_frame0)
    }

    #[cfg(feature = "block-evidence")]
    #[cold]
    pub(super) fn prediction(
        &self,
        core: &FrameHeaderCore,
        facts: &FrameRefFacts,
    ) -> BlockPrediction {
        let parsed = &self.placed.block;
        let names = core
            .inter
            .as_ref()
            .map_or(&[][..], |inter| &inter.ref_frame_idx[..]);
        let reference = |index| {
            Some(BlockReference::Frame {
                list_index: u8::try_from(index).ok()?,
                slot: block_reference_slot(names, index).ok()?,
                scaled: facts.scaled(index).ok(),
            })
        };
        let mut references = [None; 2];
        let mut motion_differences = [None; 2];
        let mut skip_mode = false;
        let mode = match &self.syntax.motion {
            InterMotionSyntax::Single(single) => {
                let single_mode = match single.mode {
                    SINGLE_MODE_NEARMV => InterMode::Near,
                    SINGLE_MODE_GLOBALMV => InterMode::Global,
                    SINGLE_MODE_NEWMV => {
                        motion_differences[0] = Some(single.mvd);
                        InterMode::New
                    }
                    _ => return BlockPrediction::Unavailable,
                };
                references[0] = if single.tip_ref {
                    Some(BlockReference::Tip)
                } else {
                    reference(parsed.ref_frame0)
                };
                BlockInterMode::Single(single_mode)
            }
            InterMotionSyntax::Warp(warp) => {
                references[0] = reference(parsed.ref_frame0);
                motion_differences[0] = warp.mvd;
                BlockInterMode::Warp(match warp.source {
                    WarpModelSource::LocalSamples => BlockWarpSource::Local,
                    WarpModelSource::Extended => BlockWarpSource::Extended,
                    WarpModelSource::Delta(_) => BlockWarpSource::Delta,
                    WarpModelSource::Candidate => BlockWarpSource::Candidate,
                })
            }
            InterMotionSyntax::Compound(compound) => {
                references = [reference(parsed.ref_frame0), reference(compound.ref_frame1)];
                motion_differences = if let Some(joint) = compound.joint {
                    if joint.base_list == 0 {
                        [Some(compound.mvd[0]), None]
                    } else {
                        [None, Some(compound.mvd[0])]
                    }
                } else {
                    [
                        compound.y_mode.list0_is_newmv().then_some(compound.mvd[0]),
                        compound.y_mode.list1_is_newmv().then_some(compound.mvd[1]),
                    ]
                };
                skip_mode = compound.skip_mode;
                BlockInterMode::Compound(compound.y_mode)
            }
            InterMotionSyntax::Bru => {
                references[0] = reference(parsed.ref_frame0);
                BlockInterMode::BlockRefresh
            }
        };
        BlockPrediction::Inter(BlockInterPrediction {
            mode,
            references,
            precision: BlockMotionPrecision::from_decoder(self.syntax.precision.mv_precision),
            motion_differences,
            interpolation: self.syntax.interp,
            inter_intra: parsed.interintra.map(InterIntraPrediction::mode),
            bawp: parsed.bawp.enabled,
            skip_mode,
            adaptive_mvd: self.syntax.use_amvd,
        })
    }

    /// Resolves the leaf's § 7.12 motion. A warp block of a
    /// `force_integer_mv` frame keeps its stored warp model but predicts by
    /// translation (`useWarp = 0`, § 7.13.3.14).
    pub(super) fn resolve(&self, state: &mut MvResolutionState<'_>) -> Result<InterReconCommand> {
        let placed = &self.placed;
        let parsed = &placed.block;
        let (ref_frame1, kind) = match self.syntax.motion {
            InterMotionSyntax::Single(SingleMotionSyntax { tip_ref: true, .. }) => (
                None,
                InterReconKind::Tip {
                    use_16x16_units: self.syntax.tip_size_16x16,
                },
            ),
            InterMotionSyntax::Compound(ref compound) => (
                Some(compound.ref_frame1),
                InterReconKind::Compound {
                    use_refinemv: compound.use_refinemv,
                    refinemv_switchable: compound.refinemv_switchable,
                },
            ),
            _ => (None, InterReconKind::Single),
        };
        let block = MvBlockContext {
            mi_row: placed.luma_y() / 4,
            mi_col: placed.luma_x() / 4,
            bw4: placed.luma_w() / 4,
            bh4: placed.luma_h() / 4,
            sb_h4: state.sb_h4,
            ref_frame0: parsed.ref_frame0,
            ref_frame1,
            mi_rows: state.mi_rows,
            mi_cols: state.mi_cols,
        };
        let mut resolved = resolve_inter_block(&block, &self.syntax, self.leaf, state)?;
        predict_by_translation_under_integer_mv(&self.syntax, state.core, &mut resolved);
        #[cfg(feature = "block-evidence")]
        if let Some(evidence) = &state.evidence {
            evidence.record_motion(
                BlockEvidenceTree::Shared,
                placed.luma_x(),
                placed.luma_y(),
                placed.luma_w(),
                placed.luma_h(),
                inter_motion_evidence(&kind, &resolved, parsed.optflow_distances.is_some()),
            );
        }
        let placed = placed.with_block(InterBlock {
            ref_frame0: parsed.ref_frame0,
            ref_frame1,
            mv: resolved.mv[0],
            mv1: resolved.mv[1],
            interp: self.syntax.interp,
            warp_params: resolved.warp_params,
            bawp: parsed.bawp,
            interintra: parsed.interintra,
            compound_blend: resolved.blend,
            optflow_distances: parsed.optflow_distances,
            residual: parsed.residual.clone(),
        });
        Ok(InterReconCommand {
            placed,
            segment_id: self.segment_id,
            qindex: self.qindex,
            motion_derived: false,
            kind,
        })
    }
}

#[cfg(feature = "block-evidence")]
#[cold]
fn inter_motion_evidence(
    kind: &InterReconKind,
    resolved: &super::resolve::ResolvedInterBlock,
    optical_flow: bool,
) -> BlockMotion {
    let compound = matches!(kind, InterReconKind::Compound { .. });
    let refinement = match *kind {
        InterReconKind::Tip { .. } => BlockMotionRefinement::Tip,
        InterReconKind::Compound { use_refinemv, .. } if use_refinemv || optical_flow => {
            BlockMotionRefinement::Compound {
                refine_mv: use_refinemv,
                optical_flow,
            }
        }
        _ => BlockMotionRefinement::None,
    };
    let blend = compound.then_some(match resolved.blend {
        mc::CompoundBlend::Average {
            implicit_mask,
            cwp_weight,
        } => BlockCompoundBlend::Average {
            implicit_mask,
            weight: cwp_weight,
        },
        mc::CompoundBlend::DiffWeighted { inverse } => {
            BlockCompoundBlend::DifferenceWeighted { inverse }
        }
        mc::CompoundBlend::Wedge { index, sign } => BlockCompoundBlend::Wedge { index, sign },
    });
    BlockMotion::Inter(BlockInterMotion {
        vectors: [Some(resolved.mv[0]), compound.then_some(resolved.mv[1])],
        warp: resolved.warp_params,
        refinement,
        blend,
    })
}

impl InterReconCommand {
    /// The placed block this command reconstructs.
    pub(super) const fn placed(&self) -> &PlacedInterBlock {
        &self.placed
    }

    /// Whether § 7.13.3.2 TIP synthesis reconstructs this command.
    pub(super) const fn is_tip(&self) -> bool {
        matches!(self.kind, InterReconKind::Tip { .. })
    }

    pub(super) const fn tip_unit_size(&self) -> usize {
        if matches!(
            self.kind,
            InterReconKind::Tip {
                use_16x16_units: true
            }
        ) {
            16
        } else {
            8
        }
    }

    pub(super) fn reads_current_frame(&self) -> bool {
        self.placed.block.bawp.enabled || self.placed.block.interintra.is_some()
    }

    pub(super) fn prepass_write_is_contained(
        &self,
        superblock_origin: [usize; 2],
        sb_h4: usize,
        info: DecodedFrameInfo,
        residual_blocks: &[InterResidualBlock],
    ) -> bool {
        if self.reads_current_frame() {
            return false;
        }
        let placed = &self.placed;
        let Some(origin_y) = superblock_origin[0].checked_mul(4) else {
            return false;
        };
        let Some(origin_x) = superblock_origin[1].checked_mul(4) else {
            return false;
        };
        let Some(side) = sb_h4.checked_mul(4) else {
            return false;
        };
        let luma = info.storage_luma_size();
        if !clipped_rect_is_inside_band(
            placed.luma_x(),
            placed.luma_y(),
            placed.luma_w(),
            placed.luma_h(),
            origin_x,
            origin_y,
            side,
            side,
            luma.width(),
            luma.height(),
        ) {
            return false;
        }
        if placed.predict_chroma
            && !clipped_rect_is_inside_band(
                placed.chroma_luma_x(),
                placed.chroma_luma_y(),
                placed.chroma_luma_w(),
                placed.chroma_luma_h(),
                origin_x,
                origin_y,
                side,
                side,
                luma.width(),
                luma.height(),
            )
        {
            return false;
        }
        placed.block.residual.as_ref().is_none_or(|residual| {
            residual.blocks(residual_blocks).is_some_and(|blocks| {
                blocks.iter().all(|block| {
                    let (sub_x, sub_y, storage) = match block.plane {
                        PlaneId::Y => (0, 0, Some(luma)),
                        PlaneId::U | PlaneId::V => {
                            let format = info.pixel_format();
                            (
                                usize::from(format.subsampling_x()),
                                usize::from(format.subsampling_y()),
                                format.chroma_size(luma).ok().flatten(),
                            )
                        }
                    };
                    let Some(storage) = storage else {
                        return false;
                    };
                    let Ok((log2_width, log2_height)) = super::super::inter_residual_log2(block)
                    else {
                        return false;
                    };
                    let Some(width) = 1usize.checked_shl(log2_width) else {
                        return false;
                    };
                    let Some(height) = 1usize.checked_shl(log2_height) else {
                        return false;
                    };
                    clipped_rect_is_inside_band(
                        usize::from(block.x),
                        usize::from(block.y),
                        width,
                        height,
                        origin_x >> sub_x,
                        origin_y >> sub_y,
                        side >> sub_x,
                        side >> sub_y,
                        storage.width(),
                        storage.height(),
                    )
                })
            })
        })
    }

    fn single_temporal_record<T: ReconSample>(
        &self,
        shared: &ReconShared<'_, T>,
    ) -> TemporalMotionBlock {
        let block = &self.placed.block;
        temporal_motion_block(
            shared.reference,
            shared.ref_frame_idx,
            self.placed.luma_y() / 4,
            self.placed.luma_x() / 4,
            self.placed.luma_w() / 4,
            self.placed.luma_h() / 4,
            shared.mi_rows,
            shared.mi_cols,
            shared.current_order_hint,
            block.ref_frame0,
            block.ref_frame1,
            block.mv,
            block.mv1,
            block.warp_params,
        )
    }

    /// `(use_refinemv, refinemv_switchable)` of a compound block that refines
    /// its motion by § 7.13.3.3 refine-MV or § 7.13.3.8 optical flow, which
    /// [`super::prediction::predict_refined_inter_block`] predicts.
    fn refined(&self) -> Option<(bool, bool)> {
        match self.kind {
            InterReconKind::Compound {
                use_refinemv,
                refinemv_switchable,
            } if use_refinemv || self.placed.block.optflow_distances.is_some() => {
                Some((use_refinemv, refinemv_switchable))
            }
            _ => None,
        }
    }

    /// Appends the § 7.22 temporal records of a compound block, from the
    /// refined `motion` of its units when it refines.
    fn compound_records<T: ReconSample>(
        &self,
        backend: splot_core::simd::SimdBackend,
        temporal_records: &mut Vec<TemporalMotionBlock>,
        shared: &ReconShared<'_, T>,
        motion: Option<&mc::RefinedUnits>,
    ) -> Result<()> {
        append_compound_temporal_motion(
            backend,
            temporal_records,
            shared.reference,
            shared.ref_frame_idx,
            &self.placed,
            motion,
            shared.mi_rows,
            shared.mi_cols,
            shared.current_order_hint,
        )
    }

    /// Derives the block's § 7.22 temporal records (for a refined block from
    /// the motion it derives into `refined`).
    ///
    /// This reads reference samples and writes none, so it is the half a motion
    /// resolution pass runs ahead of reconstruction.
    fn derive_motion<T: ReconSample>(
        &self,
        backend: splot_core::simd::SimdBackend,
        sink: &mut CurrentFrameSurface<'_, '_, T>,
        temporal_records: &mut Vec<TemporalMotionBlock>,
        shared: &ReconShared<'_, T>,
        (tip_scratch, refined): (&mut TipReconstructScratch, &mut mc::RefinedUnits),
    ) -> Result<()> {
        if self.is_tip() {
            let frame = shared.tip(sink.info())?;
            tip::predict_block(
                backend,
                tip_scratch,
                sink,
                Some(temporal_records),
                false,
                &self.placed,
                frame,
                shared.temporal_context,
                (shared.reference, &shared.held),
                shared.tile_offset,
            )?;
            return Ok(());
        }
        if let Some(flags) = self.refined() {
            return super::prediction::predict_refined_inter_block(
                backend,
                sink,
                refined,
                &self.placed,
                flags,
                (
                    (shared.ref_frame_idx, shared.ref_facts, &shared.held),
                    shared.reference,
                ),
                false,
                shared.tile_offset,
                |units| self.compound_records(backend, temporal_records, shared, Some(units)),
            );
        }
        if let InterReconKind::Compound { .. } = self.kind {
            return self.compound_records(backend, temporal_records, shared, None);
        }
        temporal_records.push(self.single_temporal_record(shared));
        Ok(())
    }

    /// Reconstructs the samples of a block that does not refine its motion.
    #[expect(clippy::too_many_arguments)]
    fn reconstruct_from_motion<T: ReconSample>(
        &self,
        backend: splot_core::simd::SimdBackend,
        sink: &mut CurrentFrameSurface<'_, '_, T>,
        block_decoded: &TileBlockDecodedState,
        residual_blocks: &[InterResidualBlock],
        residual_coeffs: &[i32],
        shared: &ReconShared<'_, T>,
        interintra_scratch: &mut super::interintra::InterIntraScratch<T>,
        residual_scratch: &mut crate::bitstream::tile_payload::ResidualScratch,
    ) -> Result<()> {
        let _segment_scope = FrameQmSegmentScope::install(usize::from(self.segment_id));
        match sink {
            CurrentFrameSurface::Frame(workspace) => {
                super::prediction::reconstruct_placed_inter_block(
                    backend,
                    interintra_scratch,
                    residual_scratch,
                    workspace,
                    &self.placed,
                    residual_blocks,
                    residual_coeffs,
                    block_decoded,
                    (shared.ref_frame_idx, shared.ref_facts, &shared.held),
                    shared.reference,
                    self.qindex,
                    shared.luma_use_tcq,
                    shared.residual_use_ddt,
                    shared.bit_depth,
                    super::sequence_enables_ibp(shared.sequence),
                    shared.tile_offset,
                )?;
            }
            sink @ (CurrentFrameSurface::Rect(_) | CurrentFrameSurface::OwnedRect(_)) => {
                super::prediction::reconstruct_pure_inter_block(
                    backend,
                    sink,
                    residual_scratch,
                    &self.placed,
                    residual_blocks,
                    residual_coeffs,
                    (shared.ref_frame_idx, shared.ref_facts, &shared.held),
                    shared.reference,
                    self.qindex,
                    shared.luma_use_tcq,
                    shared.residual_use_ddt,
                    shared.bit_depth,
                    shared.tile_offset,
                )?;
            }
        }
        Ok(())
    }

    /// Reconstructs a § 7.13.3.2 TIP block or a refined compound block in
    /// one pass, deriving its § 7.22 records unless a motion pass already did.
    fn reconstruct_unit_block<T: ReconSample>(
        &self,
        backend: splot_core::simd::SimdBackend,
        sink: &mut CurrentFrameSurface<'_, '_, T>,
        temporal_records: &mut Vec<TemporalMotionBlock>,
        residual: (&[InterResidualBlock], &[i32]),
        shared: &ReconShared<'_, T>,
        (tip_scratch, refined, residual_scratch): (
            &mut TipReconstructScratch,
            &mut mc::RefinedUnits,
            &mut crate::bitstream::tile_payload::ResidualScratch,
        ),
    ) -> Result<()> {
        let _segment_scope = FrameQmSegmentScope::install(usize::from(self.segment_id));
        let records = (!self.motion_derived).then_some(temporal_records);
        if let Some(flags) = self.refined() {
            super::prediction::predict_refined_inter_block(
                backend,
                sink,
                refined,
                &self.placed,
                flags,
                (
                    (shared.ref_frame_idx, shared.ref_facts, &shared.held),
                    shared.reference,
                ),
                true,
                shared.tile_offset,
                |units| {
                    records.map_or(Ok(()), |records| {
                        self.compound_records(backend, records, shared, Some(units))
                    })
                },
            )?;
        } else {
            let frame = shared.tip(sink.info())?;
            tip::predict_block(
                backend,
                tip_scratch,
                sink,
                records,
                true,
                &self.placed,
                frame,
                shared.temporal_context,
                (shared.reference, &shared.held),
                shared.tile_offset,
            )?;
        }
        #[cfg(feature = "block-evidence")]
        if !self.is_tip() {
            super::prediction::capture_inter_prediction(sink, &self.placed);
        }
        let Some(block_residual) = self.placed.block.residual.as_ref() else {
            return Ok(());
        };
        super::super::add_inter_residual_to_workspace(
            backend,
            sink,
            residual_scratch,
            block_residual,
            residual.0,
            residual.1,
            self.qindex,
            shared.luma_use_tcq,
            shared.residual_use_ddt,
            shared.bit_depth,
        )
    }

    #[expect(clippy::too_many_arguments)]
    fn reconstruct_ordered<T: ReconSample>(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        sink: &mut CurrentFrameSurface<'_, '_, T>,
        block_decoded: &TileBlockDecodedState,
        temporal_records: &mut Vec<TemporalMotionBlock>,
        residual_blocks: &[InterResidualBlock],
        residual_coeffs: &[i32],
        shared: &ReconShared<'_, T>,
        (tip_scratch, refined, residual_scratch): (
            &mut TipReconstructScratch,
            &mut mc::RefinedUnits,
            &mut crate::bitstream::tile_payload::ResidualScratch,
        ),
        interintra_scratch: &mut super::interintra::InterIntraScratch<T>,
    ) -> Result<()> {
        if self.is_tip() || self.refined().is_some() {
            return self.reconstruct_unit_block(
                backend,
                sink,
                temporal_records,
                (residual_blocks, residual_coeffs),
                shared,
                (tip_scratch, refined, residual_scratch),
            );
        }
        if !self.motion_derived {
            self.derive_motion(
                backend,
                sink,
                temporal_records,
                shared,
                (tip_scratch, refined),
            )?;
        }
        self.reconstruct_from_motion(
            backend,
            sink,
            block_decoded,
            residual_blocks,
            residual_coeffs,
            shared,
            interintra_scratch,
            residual_scratch,
        )
    }
}

impl<T: ReconSample> InterReconScratch<T> {
    pub(super) fn with_installed<R>(
        &mut self,
        f: impl FnOnce(&mut InterReconScratch<T>) -> R,
    ) -> R {
        let mut mc = core::mem::take(&mut self.mc);
        let result = mc.with_installed(|| f(self));
        self.mc = mc;
        result
    }

    pub(super) fn general_intra_mut(
        &mut self,
    ) -> &mut crate::pipeline::general_intra::GeneralIntraReconScratch<T> {
        &mut self.general_intra
    }

    pub(super) fn derive_motion_logged(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        command: &mut InterReconCommand,
        sink: &mut CurrentFrameSurface<'_, '_, T>,
        temporal_records: &mut Vec<TemporalMotionBlock>,
        shared: &ReconShared<'_, T>,
    ) -> Result<()> {
        command.derive_motion(
            backend,
            sink,
            temporal_records,
            shared,
            (&mut self.tip, &mut self.refined),
        )?;
        command.motion_derived = true;
        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn reconstruct(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        command: &mut InterReconCommand,
        sink: &mut CurrentFrameSurface<'_, '_, T>,
        block_decoded: &TileBlockDecodedState,
        temporal_records: &mut Vec<TemporalMotionBlock>,
        residual_blocks: &[InterResidualBlock],
        residual_coeffs: &[i32],
        shared: &ReconShared<'_, T>,
    ) -> Result<()> {
        command.reconstruct_ordered(
            backend,
            sink,
            block_decoded,
            temporal_records,
            residual_blocks,
            residual_coeffs,
            shared,
            (
                &mut self.tip,
                &mut self.refined,
                &mut self.general_intra.residual,
            ),
            &mut self.interintra,
        )
    }
}

#[expect(clippy::too_many_arguments)]
fn clipped_rect_is_inside_band(
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    band_x: usize,
    band_y: usize,
    band_w: usize,
    band_h: usize,
    storage_w: usize,
    storage_h: usize,
) -> bool {
    let Some(end_x) = x.checked_add(width) else {
        return false;
    };
    let Some(end_y) = y.checked_add(height) else {
        return false;
    };
    let Some(band_end_x) = band_x.checked_add(band_w) else {
        return false;
    };
    let Some(band_end_y) = band_y.checked_add(band_h) else {
        return false;
    };
    width != 0
        && height != 0
        && x < storage_w
        && y < storage_h
        && x >= band_x
        && y >= band_y
        && end_x.min(storage_w) <= band_end_x.min(storage_w)
        && end_y.min(storage_h) <= band_end_y.min(storage_h)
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

    fn assert_send<T: Send>() {}

    #[test]
    fn inter_recon_command_is_send() {
        assert_send::<InterReconCommand>();
    }

    #[test]
    fn slot_command_sizes_stay_bounded() {
        assert!(core::mem::size_of::<InterReconCommand>() <= 328);
        assert!(core::mem::size_of::<super::InterBlockSyntax>() <= 104);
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
            motion_derived: false,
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
            full.placed.chroma_luma[0] = 4;
            full.placed.chroma_luma[1] = 4;
            full.placed.chroma_luma[2] = 60;
            full.placed.chroma_luma[3] = 60;
            assert!(full.prepass_write_is_contained([0, 0], 16, info(128, 128, format), &[]));
        }

        let edge = command(64, 64, 4, 4);
        assert!(edge.prepass_write_is_contained(
            [16, 16],
            16,
            info(65, 65, PixelFormat::Monochrome),
            &[],
        ));
    }

    #[test]
    fn footprint_rejects_cross_sb_and_residual_bottom_by_one() {
        let crossing = command(63, 0, 2, 8);
        assert!(!crossing.prepass_write_is_contained(
            [0, 0],
            16,
            info(128, 128, PixelFormat::Monochrome),
            &[],
        ));

        let mut residual_crossing = command(0, 0, 64, 64);
        let mut blocks = Vec::new();
        residual_crossing.placed.block.residual =
            Some(residual(&mut blocks, PlaneId::Y, 0, 63, tx_size_for(4, 4)));
        assert!(!residual_crossing.prepass_write_is_contained(
            [0, 0],
            16,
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
            [0, 0],
            16,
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
            assert!(exact.prepass_write_is_contained([0, 0], 16, info(128, 128, format), &blocks,));

            let mut crossing = command(0, 0, 64, 64);
            crossing.placed.block.residual = Some(residual(
                &mut blocks,
                PlaneId::V,
                0,
                plane_height - 1,
                tx_size_for(4, 4),
            ));
            assert!(!crossing.prepass_write_is_contained(
                [0, 0],
                16,
                info(128, 128, format),
                &blocks,
            ));
        }

        let mut monochrome = command(0, 0, 64, 64);
        let mut blocks = Vec::new();
        monochrome.placed.block.residual =
            Some(residual(&mut blocks, PlaneId::U, 0, 0, tx_size_for(4, 4)));
        assert!(!monochrome.prepass_write_is_contained(
            [0, 0],
            16,
            info(128, 128, PixelFormat::Monochrome),
            &blocks,
        ));
    }
}
