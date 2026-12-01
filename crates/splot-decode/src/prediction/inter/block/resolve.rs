// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! § 5.20.7 inter syntax records and their § 7.12 motion resolution.
//!
//! [`InterBlockSyntax`] holds everything the entropy pass reads for one inter
//! leaf, with no reference MV stack consulted. [`resolve_inter_block`] turns
//! that record into motion vectors and warp models: it builds the § 7.12
//! stack, derives global-motion and warp models, publishes the neighbour
//! motion plane and updates the reference MV and warp parameter banks.
//!
//! The parse pass publishes only the flag plane and stores one
//! [`EntryState`] on each reconstruction entry. [`resolve_parsed_leaves`]
//! then replays those entries in leaf order, so every bank reseed, bank hit and
//! motion publication lands in the fused walk's order even though symbol
//! decode has already run ahead to the end of the unit.

use super::super::compound::CompoundMode;
use super::super::find_mv_stack::{
    ALL_CANDIDATES, CompoundMvCandidate, CompoundMvStack, INTRABC_REF_FRAME, MvStack,
    NeighbourFlagSyntax, NeighbourMotionValues, OrderHintMvContext, RefMvBank, WarpParamBank,
    compound_motion_mode, find_warp_samples, reduce_warp_model,
};
use super::compound_path::{
    add_mv_clamped, compound_local_warp_models, project_joint_mvd, scale_joint_projected_mvd,
    select_near_near_candidates,
};
use super::tile::{EntryState, LeafSlot, ReconRow};
use super::warp::{
    ExtendWarpContext, apply_warp_delta, extend_warp_estimation, set_warp_translation,
};
use super::*;
#[cfg(feature = "block-evidence")]
use crate::block_evidence::{
    BlockCopyMotion, BlockEvidenceTile, BlockEvidenceTree, BlockMotion, BlockMotionPrecision,
};

impl LeafSlot {
    /// The neighbour flags the parser published for this leaf.
    pub(super) fn flag_syntax(&self, frame_precision: u8) -> NeighbourFlagSyntax {
        match self {
            Self::PendingInter(command) => command.flag_syntax(),
            Self::PendingIntrabc(block) => {
                non_inter_flag_syntax(Some(block.residual.is_none()), frame_precision)
            }
            Self::Inter(_) | Self::Intrabc(_) | Self::Spent => {
                non_inter_flag_syntax(None, frame_precision)
            }
        }
    }
}

/// Stores `slot` as the row's next slot. Rows hold far fewer than `u32::MAX` leaves.
fn push_slot(slots: &mut Vec<LeafSlot>, slot: LeafSlot) -> EntryState {
    let index = slots.len() as u32;
    slots.push(slot);
    EntryState::Slot(index)
}

pub(super) struct PendingIntrabcBlock {
    pub(super) frontier: DecodeBlockFrontier,
    pub(super) n4w: usize,
    pub(super) n4h: usize,
    pub(super) mi_rows: usize,
    pub(super) mi_cols: usize,
    pub(super) info: crate::filters::wienerns_lr::intrabc_records::PendingIntrabcInfo,
    pub(super) residual: Option<InterResidual>,
    pub(super) segment_id: u8,
    pub(super) qindex: u32,
    pub(super) luma_use_tcq: bool,
    pub(super) bit_depth: BitDepth,
    pub(super) subsampling: (u32, u32),
    /// § 7.13.3.25 `AvailU` / `AvailL`, which `is_inside` scopes to the current tile.
    pub(super) avail_up: bool,
    pub(super) avail_left: bool,
}

pub(super) fn pending_intrabc_leaf(
    slots: &mut Vec<LeafSlot>,
    pending: PendingIntrabcBlock,
) -> EntryState {
    push_slot(slots, LeafSlot::PendingIntrabc(pending))
}

/// Replays one parse unit's queued § 7.12 work in leaf order.
///
/// Each entry owns its resolve record, so record and command pairing cannot
/// skew while a row is parsed, admitted, resolved, or recycled.
pub(super) fn resolve_parsed_leaves(
    row: &mut ReconRow,
    state: &mut MvResolutionState<'_>,
) -> Result<()> {
    let local_ibc_end = row.local_ibc_sb_end().min(row.superblocks.len());
    if state.ibc_local.is_some() && local_ibc_end > 0 {
        if row.last_intrabc_sb.is_none() && state.sb_h4 == 16 {
            if let Some(ibc) = state.ibc_local.as_mut() {
                for superblock in &row.superblocks[..local_ibc_end] {
                    ibc.record_non_intrabc_sb64(
                        superblock.origin[0],
                        superblock.origin[1],
                        superblock.bru_inactive,
                    );
                }
            }
            return resolve_parsed_leaves_inner::<false>(
                &row.superblocks,
                &mut row.entries,
                &mut row.slots,
                state,
            );
        }
        resolve_parsed_leaves_inner::<true>(
            &row.superblocks[..local_ibc_end],
            &mut row.entries,
            &mut row.slots,
            state,
        )?;
        if local_ibc_end < row.superblocks.len() {
            resolve_parsed_leaves_inner::<false>(
                &row.superblocks[local_ibc_end..],
                &mut row.entries,
                &mut row.slots,
                state,
            )?;
        }
        return Ok(());
    }
    resolve_parsed_leaves_inner::<false>(&row.superblocks, &mut row.entries, &mut row.slots, state)
}

fn resolve_parsed_leaves_inner<const LOCAL_IBC: bool>(
    superblocks: &[super::tile::ReconSuperblock],
    entries: &mut [super::tile::ReconRowEntry],
    slots: &mut [LeafSlot],
    state: &mut MvResolutionState<'_>,
) -> Result<()> {
    let sb_h4 = state.sb_h4;
    let is_intra = state.core.frame_is_intra == Some(true);
    let intrabc_sb_h4 = effective_intrabc_sb_h4(sb_h4, is_intra);
    debug_assert_eq!(intrabc_sb_h4, sb_h4);
    for superblock in superblocks {
        let [r, c] = superblock.origin;
        if LOCAL_IBC && let Some(ibc) = state.ibc_local.as_mut() {
            ibc.begin_superblock(r, superblock.bru_inactive);
        }
        if let Some(bank) = state.ref_mv_bank.as_mut() {
            bank.reset_for_leaf(state.grid, r, c, intrabc_sb_h4, !is_intra);
        }
        state
            .warp_param_bank
            .reset_for_leaf(state.grid, r, c, sb_h4);
        let sb_entries = entries
            .get_mut(superblock.entries.clone())
            .ok_or_else(invalid_inter_tile_scheduling_state)?;
        for entry in sb_entries {
            if LOCAL_IBC && matches!(entry.state, EntryState::OutOfFrame) {
                if let Some(ibc) = state.ibc_local.as_mut() {
                    let (mi_row, mi_col, n4w, n4h) = entry
                        .publication
                        .tree_block(superblock.origin)
                        .ok_or_else(invalid_inter_tile_scheduling_state)?;
                    ibc.record_out_of_frame(mi_row, mi_col, n4w, n4h, superblock.bru_inactive);
                }
                continue;
            }
            if let EntryState::Intra(_) = entry.state {
                let luma_block = entry.publication.luma_tree_block(superblock.origin);
                if let Some((mi_row, mi_col, n4w, n4h)) = luma_block {
                    state.grid.record_zero_motion(mi_row, mi_col, n4w, n4h);
                    if let Some(bank) = state.ref_mv_bank.as_mut() {
                        bank.update_count_for_non_inter(mi_row, mi_col, n4w, n4h, intrabc_sb_h4);
                    }
                }
                if LOCAL_IBC && let Some(ibc) = state.ibc_local.as_mut() {
                    let (mi_row, mi_col, n4w, n4h) = luma_block
                        .or_else(|| entry.publication.tree_block(superblock.origin))
                        .ok_or_else(invalid_inter_tile_scheduling_state)?;
                    ibc.enter_leaf(mi_row, mi_col, n4w, n4h, superblock.bru_inactive);
                    ibc.finish_large_leaf(mi_row, mi_col, n4w, n4h, superblock.bru_inactive);
                }
                continue;
            }
            let Some(slot) = entry.slot_mut(slots) else {
                continue;
            };
            match slot {
                LeafSlot::PendingInter(command) => {
                    let tree_block = if LOCAL_IBC {
                        Some(
                            entry
                                .publication
                                .tree_block(superblock.origin)
                                .ok_or_else(invalid_inter_tile_scheduling_state)?,
                        )
                    } else {
                        None
                    };
                    if LOCAL_IBC
                        && let Some(ibc) = state.ibc_local.as_mut()
                        && let Some((mi_row, mi_col, n4w, n4h)) = tree_block
                    {
                        ibc.enter_leaf(mi_row, mi_col, n4w, n4h, superblock.bru_inactive);
                    }
                    *slot = LeafSlot::Inter(command.resolve(state)?);
                    if LOCAL_IBC
                        && let Some(ibc) = state.ibc_local.as_mut()
                        && let Some((mi_row, mi_col, n4w, n4h)) = tree_block
                    {
                        ibc.finish_large_leaf(mi_row, mi_col, n4w, n4h, superblock.bru_inactive);
                    }
                }
                LeafSlot::PendingIntrabc(_) => {
                    let LeafSlot::PendingIntrabc(block) = core::mem::replace(slot, LeafSlot::Spent)
                    else {
                        return Err(invalid_inter_tile_scheduling_state());
                    };
                    if LOCAL_IBC && let Some(ibc) = state.ibc_local.as_mut() {
                        ibc.enter_leaf(
                            block.frontier.r,
                            block.frontier.c,
                            block.n4w,
                            block.n4h,
                            superblock.bru_inactive,
                        );
                    }
                    *slot = LeafSlot::Intrabc(resolve_pending_intrabc(
                        block,
                        state,
                        intrabc_sb_h4,
                        superblock.allow_extra_ibc_range,
                    )?);
                }
                LeafSlot::Inter(_) | LeafSlot::Intrabc(_) | LeafSlot::Spent => {}
            }
        }
    }
    Ok(())
}

pub(super) fn effective_intrabc_sb_h4(sb_h4: usize, frame_is_intra: bool) -> usize {
    if frame_is_intra { sb_h4.min(32) } else { sb_h4 }
}

fn resolve_pending_intrabc(
    pending: PendingIntrabcBlock,
    state: &mut MvResolutionState<'_>,
    sb_h4: usize,
    allow_extra_ibc_range: bool,
) -> Result<intrabc::IntrabcReconCommand> {
    use crate::filters::wienerns_lr::intrabc_records::resolve_pending_intrabc_info;
    use crate::filters::wienerns_lr::intrabc_ref_mv_stack::{
        IntrabcStackGeometry, select_intrabc_ref_mv_from_candidates,
    };

    let PendingIntrabcBlock {
        frontier,
        n4w,
        n4h,
        mi_rows,
        mi_cols,
        info,
        residual,
        segment_id,
        qindex,
        luma_use_tcq,
        bit_depth,
        subsampling,
        avail_up,
        avail_left,
    } = pending;
    let block = MvBlockContext {
        mi_row: frontier.r,
        mi_col: frontier.c,
        bw4: n4w,
        bh4: n4h,
        sb_h4,
        ref_frame0: INTRABC_REF_FRAME,
        ref_frame1: None,
        mi_rows,
        mi_cols,
    };
    let spatial = state
        .grid
        .capture_spatial_intrabc_probes(&block)
        .resolve(|row, col| state.grid.intrabc_mv_at(row, col));
    let bank_candidates = state
        .ref_mv_bank
        .as_ref()
        .map(super::super::find_mv_stack::RefMvBank::intrabc_candidates);
    let stack_geometry = IntrabcStackGeometry {
        mi_row: frontier.r,
        mi_col: frontier.c,
        n4w,
        n4h,
        sb_samples: i32::try_from(sb_h4.saturating_mul(4)).unwrap_or(i32::MAX),
        frame_w: i32::try_from(block.mi_cols.saturating_mul(4)).unwrap_or(i32::MAX),
        frame_h: i32::try_from(block.mi_rows.saturating_mul(4)).unwrap_or(i32::MAX),
    };
    let pred_mv = select_intrabc_ref_mv_from_candidates(
        bank_candidates.as_deref().unwrap_or(&[]),
        stack_geometry,
        &spatial,
        state.ref_mv_bank.is_some(),
        state.drl_reorder,
        info.ref_selection(),
    );
    let pending_info = info;
    let info = resolve_pending_intrabc_info(pending_info, pred_mv);
    let mv = MotionVector {
        row: info.block_mv.row,
        col: info.block_mv.col,
    };
    let prediction = intrabc::IntrabcReconPrediction::derive(
        state.core,
        &frontier,
        (avail_up, avail_left),
        n4w,
        n4h,
        info,
        subsampling,
        state.tile_offset,
    )?;
    #[cfg(test)]
    crate::filters::wienerns_lr::recon::record_bru_intrabc_block();
    crate::filters::wienerns_lr::intrabc_mv_valid::check_intrabc_block_vector(
        state.core,
        &frontier,
        (n4w, n4h),
        (sb_h4, allow_extra_ibc_range),
        info,
        state.ibc_local.as_deref(),
        state.tile_offset,
    )?;
    #[cfg(feature = "block-evidence")]
    if let Some(evidence) = &state.evidence {
        let tree = if frontier.is_luma_part() {
            BlockEvidenceTree::Luma
        } else {
            BlockEvidenceTree::Shared
        };
        evidence.record_motion(
            tree,
            frontier.c * 4,
            frontier.r * 4,
            n4w * 4,
            n4h * 4,
            BlockMotion::IntraBlockCopy(BlockCopyMotion {
                vector: mv,
                precision: pending_info
                    .difference()
                    .and_then(|_| BlockMotionPrecision::from_decoder(pending_info.precision())),
                difference: pending_info.difference(),
                morph: info.morph_pred,
                source: prediction.direct_luma_source(),
            }),
        );
    }
    let command = intrabc::IntrabcReconCommand::new(
        prediction,
        residual,
        segment_id,
        qindex,
        luma_use_tcq,
        bit_depth,
    );
    state.grid.record_motion(
        frontier.r,
        frontier.c,
        n4w,
        n4h,
        NeighbourMotionValues {
            mv: [mv, MotionVector::ZERO],
            cwp_weight: mc::CWP_EQUAL,
            stored_warp: None,
            global_mv: [false, false],
            splat_warp: [None, None],
        },
    );
    if let Some(bank) = state.ref_mv_bank.as_mut() {
        bank.update_for_block(
            INTRABC_REF_FRAME,
            None,
            mv,
            None,
            mc::CWP_EQUAL,
            frontier.r,
            frontier.c,
            n4w,
            n4h,
            sb_h4,
        );
    }
    Ok(command)
}

/// Drops the warp model a warp block of a `force_integer_mv` frame predicts
/// with: it keeps the stored model but predicts by translation (`useWarp = 0`,
/// § 7.13.3.14). The encoder facade predicts through it too.
pub(super) fn predict_by_translation_under_integer_mv(
    syntax: &InterBlockSyntax,
    core: &FrameHeaderCore,
    resolved: &mut ResolvedInterBlock,
) {
    if matches!(syntax.motion, InterMotionSyntax::Warp(_)) && effective_force_integer_mv(core) {
        resolved.warp_params = [None, None];
    }
}

/// Per-leaf § 5.20.7 inter syntax that § 7.12 resolution and the neighbour
/// flags read; the leaf's [`InterBlock`] holds the rest.
pub(super) struct InterBlockSyntax {
    pub(super) motion: InterMotionSyntax,
    pub(super) interp: ReconInterpolationFilter,
    pub(super) precision: BlockPrecisionRecord,
    pub(super) skip: bool,
    pub(super) use_amvd: bool,
    pub(super) tip_size_16x16: bool,
    pub(super) blend: mc::CompoundBlend,
}

/// Mode-dependent half of [`InterBlockSyntax`].
pub(super) enum InterMotionSyntax {
    Single(SingleMotionSyntax),
    Warp(WarpMotionSyntax),
    Compound(CompoundMotionSyntax),
    /// § 5.20.5.2 `bru_mode_info()`: `NEWMV` with `BlockMvs` set to zero, in a
    /// superblock whose `bru_mode` is not `BRU_ACTIVE`.
    Bru,
}

/// § 5.20.7.11 single-reference and § 5.20.7.16 TIP syntax.
pub(super) struct SingleMotionSyntax {
    pub(super) mode: u8,
    pub(super) tip_ref: bool,
    pub(super) ref_mv_idx: u8,
    pub(super) mvd: MotionVector,
    pub(super) use_temporal_first: bool,
}

/// § 5.20.7.13 warp-mode syntax.
pub(super) struct WarpMotionSyntax {
    pub(super) source: WarpModelSource,
    pub(super) ref_mv_idx: u8,
    pub(super) ref_warp_idx: u8,
    pub(super) mvd: Option<MotionVector>,
    pub(super) extend_delta: (i32, i32),
    pub(super) derive_wrl: bool,
    pub(super) use_temporal_first: bool,
}

/// Which § 7.13.3 derivation builds the block's warp model.
pub(super) enum WarpModelSource {
    /// § 7.13.3.23 least squares over the § 7.12.3 warp samples.
    LocalSamples,
    /// § 7.13.3.24 extension of the DRL candidate's neighbour model.
    Extended,
    /// § 5.20.7.13 warp-delta parameters on top of the warp candidate.
    Delta(WarpDeltaSyntax),
    /// § 5.20.7.13 WARPMV: the warp candidate supplies model and base MV.
    Candidate,
}

impl WarpModelSource {
    const fn motion_mode(&self) -> MotionMode {
        match self {
            Self::LocalSamples => MotionMode::LocalWarp,
            Self::Extended => MotionMode::ExtendWarp,
            Self::Delta(_) | Self::Candidate => MotionMode::DeltaWarp,
        }
    }
}

/// § 5.20.7.13 `warp_delta` parameter deltas for model indices 2 through 5.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct WarpDeltaSyntax {
    pub(super) deltas: Option<[i32; 4]>,
    pub(super) six_param: bool,
}

/// § 7.12.2.4 joint-MVD projection distances and base list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct CompoundJointMvProjection {
    pub(super) base_list: u8,
    pub(super) first_dist: i32,
    pub(super) second_dist: i32,
}

/// § 5.20.7.6 compound and § 5.20.7.10 skip-mode syntax.
#[derive(Clone, Copy)]
pub(super) struct CompoundMotionSyntax {
    pub(super) y_mode: CompoundMode,
    pub(super) ref_frame1: i8,
    pub(super) skip_mode: bool,
    pub(super) use_optflow: bool,
    pub(super) local_warp: bool,
    pub(super) ref_mv_idx: u8,
    pub(super) independent_idx: Option<[u8; 2]>,
    pub(super) mvd: [MotionVector; 2],
    pub(super) joint: Option<CompoundJointMvProjection>,
    pub(super) jmvd_scale_mode: u8,
    /// Whether the paired stack admits a temporal candidate: § 7.12.2 allows one
    /// when the two references differ **or** the block is skip mode. Skip mode is
    /// the reason this is not simply `ref_frame0 != ref_frame1`.
    pub(super) temporal_allowed: bool,
    /// Per-list temporal-first priority for the second-DRL stacks. Those are two
    /// independent single-reference stacks, so each takes the single-reference
    /// condition on its own reference; `temporal_allowed` is a question about a
    /// compound pair and does not apply here.
    pub(super) temporal_first: [bool; 2],
    pub(super) use_refinemv: bool,
    pub(super) refinemv_switchable: bool,
}

/// § 7.12 resolution output consumed by the reconstruction command.
pub(super) struct ResolvedInterBlock {
    pub(super) mv: [MotionVector; 2],
    pub(super) warp_params: [Option<[i32; 6]>; 2],
    pub(super) blend: mc::CompoundBlend,
}

/// Mutable state the § 7.12 resolution chain owns, plus the frame-level facts
/// its derivations read.
pub(super) struct MvResolutionState<'a> {
    #[cfg(feature = "block-evidence")]
    pub(super) evidence: Option<BlockEvidenceTile<'a>>,
    pub(super) grid: &'a mut NeighbourMvGrid,
    pub(super) ref_mv_bank: &'a mut Option<RefMvBank>,
    pub(super) warp_param_bank: &'a mut WarpParamBank,
    pub(super) ibc_local:
        Option<&'a mut crate::filters::wienerns_lr::intrabc_mv_valid::TileLocalIbcState>,
    pub(super) core: &'a FrameHeaderCore,
    pub(super) temporal: Option<&'a TemporalMvView<'a>>,
    pub(super) order_hints: OrderHintMvContext<'a>,
    pub(super) drl_reorder: DrlReorder,
    pub(super) max_drl_bits_minus_1: u32,
    pub(super) frame_precision: u8,
    pub(super) tile_offset: ByteOffset,
    pub(super) sb_h4: usize,
    pub(super) mi_rows: usize,
    pub(super) mi_cols: usize,
}

impl MvResolutionState<'_> {
    fn bank(&self) -> Option<(&RefMvBank, usize)> {
        self.ref_mv_bank
            .as_ref()
            .map(|bank| (bank, self.max_drl_bits_minus_1 as usize + 2))
    }
}

impl InterBlockSyntax {
    /// Flag-plane record for this leaf. Symbol decode of later leaves reads
    /// only this half, so the parse side publishes it before resolution runs.
    pub(super) fn flag_syntax(&self, ref_frame0: i8) -> NeighbourFlagSyntax {
        let (ref_frame1, newmv, skip_mode, motion_mode) = match &self.motion {
            InterMotionSyntax::Single(single) => (
                None,
                [single.mode == SINGLE_MODE_NEWMV, false],
                false,
                MotionMode::Simple,
            ),
            InterMotionSyntax::Warp(warp) => {
                (None, [false, false], false, warp.source.motion_mode())
            }
            InterMotionSyntax::Bru => (None, [true, false], false, MotionMode::Simple),
            InterMotionSyntax::Compound(compound) => (
                Some(compound.ref_frame1),
                [
                    compound.y_mode.list0_is_newmv(),
                    compound.y_mode.list1_is_newmv(),
                ],
                compound.skip_mode,
                compound_motion_mode(compound.local_warp),
            ),
        };
        NeighbourFlagSyntax {
            is_inter: true,
            ref_frame0,
            ref_frame1,
            newmv,
            skip: self.skip,
            skip_mode,
            use_amvd: self.use_amvd,
            masked_compound: !matches!(self.blend, mc::CompoundBlend::Average { .. }),
            tip_size_16x16: self.tip_size_16x16,
            interp_filter: interp_filter_symbol(self.interp),
            motion_mode,
            precision: self.precision,
        }
    }
}

impl CompoundMotionSyntax {
    const fn is_global(&self) -> bool {
        matches!(self.y_mode, CompoundMode::GlobalGlobal)
    }
}

/// Resolves one parsed inter leaf: § 7.12 stack, warp models, motion-plane
/// publication and bank maintenance, in the fused walk's order.
pub(super) fn resolve_inter_block(
    block: &MvBlockContext,
    syntax: &InterBlockSyntax,
    leaf: u32,
    state: &mut MvResolutionState<'_>,
) -> Result<ResolvedInterBlock> {
    let resolved = match &syntax.motion {
        InterMotionSyntax::Single(single) => resolve_single(block, syntax, single, state),
        InterMotionSyntax::Warp(warp) => resolve_warp(block, syntax, warp, state)?,
        InterMotionSyntax::Compound(compound) => resolve_compound(block, syntax, compound, state)?,
        InterMotionSyntax::Bru => return Ok(resolve_bru(block, syntax, leaf, state)),
    };
    let (stored_warp, global_mv) = match &syntax.motion {
        InterMotionSyntax::Single(single) => (
            None,
            [
                single.mode == SINGLE_MODE_GLOBALMV
                    && is_global_mv_candidate(state.core, block.ref_frame0, block.bw4, block.bh4),
                false,
            ],
        ),
        InterMotionSyntax::Warp(_) | InterMotionSyntax::Bru => {
            (resolved.warp_params[0], [false, false])
        }
        InterMotionSyntax::Compound(compound) => {
            let stored_warp = if compound.local_warp {
                resolved.warp_params[0]
            } else {
                None
            };
            let global_mv = compound.is_global().then(|| {
                [block.ref_frame0, compound.ref_frame1].map(|ref_frame| {
                    is_global_mv_candidate(state.core, ref_frame, block.bw4, block.bh4)
                })
            });
            (stored_warp, global_mv.unwrap_or([false; 2]))
        }
    };
    state.grid.record_leaf_motion(
        leaf,
        block.mi_row,
        block.mi_col,
        block.bw4,
        block.bh4,
        NeighbourMotionValues {
            mv: resolved.mv,
            cwp_weight: resolved.blend.cwp_weight(),
            stored_warp,
            global_mv,
            splat_warp: match &syntax.motion {
                InterMotionSyntax::Warp(_) => resolved.warp_params,
                InterMotionSyntax::Compound(compound) if compound.local_warp => {
                    resolved.warp_params
                }
                InterMotionSyntax::Single(_)
                | InterMotionSyntax::Compound(_)
                | InterMotionSyntax::Bru => [None, None],
            },
        },
    );
    if let Some(bank) = state.ref_mv_bank.as_mut() {
        bank.update_for_block(
            block.ref_frame0,
            block.ref_frame1,
            resolved.mv[0],
            block.ref_frame1.map(|_| resolved.mv[1]),
            resolved.blend.cwp_weight(),
            block.mi_row,
            block.mi_col,
            block.bw4,
            block.bh4,
            block.sb_h4,
        );
    }
    Ok(resolved)
}

/// § 5.20.5.2 `bru_mode_info()` motion: a zero motion vector, published to
/// the motion planes without the § 5.20.4.1 bank update of a non-active
/// superblock.
#[cold]
#[inline(never)]
fn resolve_bru(
    block: &MvBlockContext,
    syntax: &InterBlockSyntax,
    leaf: u32,
    state: &mut MvResolutionState<'_>,
) -> ResolvedInterBlock {
    let resolved = ResolvedInterBlock {
        mv: [MotionVector::ZERO, MotionVector::ZERO],
        warp_params: [None, None],
        blend: syntax.blend,
    };
    state.grid.record_leaf_motion(
        leaf,
        block.mi_row,
        block.mi_col,
        block.bw4,
        block.bh4,
        NeighbourMotionValues {
            mv: resolved.mv,
            cwp_weight: resolved.blend.cwp_weight(),
            stored_warp: None,
            global_mv: [false, false],
            splat_warp: [None, None],
        },
    );
    resolved
}

impl ResolvedInterBlock {
    /// Writes this motion into the leaf's parsed `block`.
    pub(super) const fn apply(&self, block: &mut InterBlock) {
        [block.mv, block.mv1] = self.mv;
        block.warp_params = self.warp_params;
        block.compound_blend = self.blend;
    }
}

/// The § 7.12 motion of a single-reference block; the encoder facade calls
/// it too.
#[expect(
    clippy::inline_always,
    reason = "keeps the resolve path of the parent with the facade as second caller"
)]
#[inline(always)]
pub(super) fn resolve_single(
    block: &MvBlockContext,
    syntax: &InterBlockSyntax,
    single: &SingleMotionSyntax,
    state: &MvResolutionState<'_>,
) -> ResolvedInterBlock {
    let mv = if single.mode == SINGLE_MODE_GLOBALMV {
        global_motion_mv(
            state.core,
            block.ref_frame0,
            block,
            syntax.precision.mv_precision,
        )
    } else {
        let stack = single_mv_stack(
            block,
            single.tip_ref,
            single.use_temporal_first,
            state,
            usize::from(single.ref_mv_idx),
        );
        single_mode_mv(
            single,
            &stack,
            (syntax.precision, syntax.use_amvd),
            block,
            state,
        )
    };
    ResolvedInterBlock {
        mv: [mv, MotionVector::ZERO],
        warp_params: [
            (!single.tip_ref && single.mode == SINGLE_MODE_GLOBALMV)
                .then(|| {
                    global_motion_warp(
                        state.core,
                        block.ref_frame0,
                        effective_force_integer_mv(state.core),
                        block.bw4,
                        block.bh4,
                    )
                })
                .flatten(),
            None,
        ],
        blend: syntax.blend,
    }
}

/// The § 7.12 stack of a single-reference block.
#[inline]
pub(super) fn single_mv_stack(
    block: &MvBlockContext,
    tip_ref: bool,
    use_temporal_first: bool,
    state: &MvResolutionState<'_>,
    need: usize,
) -> MvStack {
    let global_mv = if tip_ref {
        MotionVector::ZERO
    } else {
        global_motion_mv(state.core, block.ref_frame0, block, state.frame_precision)
    };
    find_mv_stack_upto(
        state.grid,
        block,
        global_mv,
        IDENTITY_WARP_PARAMS,
        state.bank(),
        state.warp_param_bank,
        false,
        state.drl_reorder,
        state.temporal,
        Some(state.order_hints),
        use_temporal_first,
        need,
    )
}

/// The motion vector `single` codes over `stack`.
#[inline]
pub(super) fn single_mode_mv(
    single: &SingleMotionSyntax,
    stack: &MvStack,
    (precision, use_amvd): (BlockPrecisionRecord, bool),
    block: &MvBlockContext,
    state: &MvResolutionState<'_>,
) -> MotionVector {
    let pred_mv = stack.candidate(usize::from(single.ref_mv_idx));
    match single.mode {
        SINGLE_MODE_GLOBALMV => {
            global_motion_mv(state.core, block.ref_frame0, block, precision.mv_precision)
        }
        SINGLE_MODE_NEARMV => pred_mv,
        _ => {
            let pred_mv = if use_amvd {
                pred_mv
            } else {
                lowered_pred_mv(precision, pred_mv)
            };
            add_mv_clamped(pred_mv, single.mvd)
        }
    }
}

fn resolve_warp(
    block: &MvBlockContext,
    syntax: &InterBlockSyntax,
    warp: &WarpMotionSyntax,
    state: &mut MvResolutionState<'_>,
) -> Result<ResolvedInterBlock> {
    let resolved = warp_motion(block, syntax, warp, state)?;
    if let Some(params) = resolved.warp_params[0] {
        state.warp_param_bank.update(block.ref_frame0, params);
    }
    Ok(resolved)
}

/// The § 7.12 motion and § 7.13.3 model of a warp block, before the warp bank
/// update; the encoder facade calls it too.
pub(super) fn warp_motion(
    block: &MvBlockContext,
    syntax: &InterBlockSyntax,
    warp: &WarpMotionSyntax,
    state: &MvResolutionState<'_>,
) -> Result<ResolvedInterBlock> {
    let global = global_motion_model(state.core, block.ref_frame0).gm_params;
    let (mv, params) = match &warp.source {
        WarpModelSource::Candidate => {
            let base_precision = if warp.mvd.is_some() {
                state.frame_precision
            } else {
                MV_PRECISION_EIGHTH_PEL
            };
            let mut params = if warp.derive_wrl {
                state.warp_param_bank.find_candidate(
                    state.grid,
                    block,
                    global,
                    usize::from(warp.ref_warp_idx),
                )
            } else {
                IDENTITY_WARP_PARAMS
            };
            let base_mv = warp_predicted_mv(params, block, base_precision);
            let mv = warp.mvd.map_or(base_mv, |mvd| add_mv_clamped(base_mv, mvd));
            reduce_warp_model(&mut params);
            set_warp_translation(
                &mut params,
                mv,
                block.mi_row,
                block.mi_col,
                block.bw4,
                block.bh4,
            )?;
            (mv, params)
        }
        source => {
            let global_mv =
                global_motion_mv(state.core, block.ref_frame0, block, state.frame_precision);
            let stack = find_mv_stack_upto(
                state.grid,
                block,
                global_mv,
                global,
                state.bank(),
                state.warp_param_bank,
                warp.derive_wrl && matches!(source, WarpModelSource::Delta(_)),
                state.drl_reorder,
                state.temporal,
                Some(state.order_hints),
                warp.use_temporal_first,
                usize::from(warp.ref_mv_idx),
            );
            let mv = warp_newmv(syntax, warp, &stack);
            let params = warp_newmv_model(source, warp, block, &stack, mv, state)?;
            (mv, params)
        }
    };
    Ok(ResolvedInterBlock {
        mv: [mv, MotionVector::ZERO],
        warp_params: [Some(params), None],
        blend: syntax.blend,
    })
}

fn warp_newmv(syntax: &InterBlockSyntax, warp: &WarpMotionSyntax, stack: &MvStack) -> MotionVector {
    let pred_mv = lowered_pred_mv(
        syntax.precision,
        stack.candidate(usize::from(warp.ref_mv_idx)),
    );
    add_mv_clamped(pred_mv, warp.mvd.unwrap_or(MotionVector::ZERO))
}

fn warp_newmv_model(
    source: &WarpModelSource,
    warp: &WarpMotionSyntax,
    block: &MvBlockContext,
    stack: &MvStack,
    mv: MotionVector,
    state: &MvResolutionState<'_>,
) -> Result<[i32; 6]> {
    match source {
        WarpModelSource::LocalSamples => {
            let samples = find_warp_samples(state.grid, block, block.ref_frame0);
            local_warp_estimation(
                &samples,
                mv,
                block.mi_row,
                block.mi_col,
                block.bw4,
                block.bh4,
            )
        }
        WarpModelSource::Extended => extend_warp_estimation(
            state.grid,
            block,
            &ExtendWarpContext {
                delta: warp.extend_delta,
                global_warp_params: global_motion_model(state.core, block.ref_frame0).gm_params,
            },
            stack,
            usize::from(warp.ref_mv_idx),
            mv,
        ),
        WarpModelSource::Delta(delta) => apply_warp_delta(
            stack.warp_candidate(usize::from(warp.ref_warp_idx)),
            *delta,
            mv,
            block,
        ),
        WarpModelSource::Candidate => Ok(IDENTITY_WARP_PARAMS),
    }
}

fn resolve_compound(
    block: &MvBlockContext,
    syntax: &InterBlockSyntax,
    compound: &CompoundMotionSyntax,
    state: &mut MvResolutionState<'_>,
) -> Result<ResolvedInterBlock> {
    let resolved = compound_motion(block, syntax, compound, state)?;
    if compound.local_warp {
        if let Some(params) = resolved.warp_params[0] {
            state.warp_param_bank.update(block.ref_frame0, params);
        }
        if let Some(params) = resolved.warp_params[1] {
            state.warp_param_bank.update(compound.ref_frame1, params);
        }
    }
    Ok(resolved)
}

/// The § 7.12 motion of a compound or skip-mode block, before the warp bank
/// update; the encoder facade calls it too, so its vectors are the ones the
/// decoder resolves.
#[expect(
    clippy::inline_always,
    reason = "keeps the resolve path of the parent with the facade as second caller"
)]
#[inline(always)]
pub(super) fn compound_motion(
    block: &MvBlockContext,
    syntax: &InterBlockSyntax,
    compound: &CompoundMotionSyntax,
    state: &MvResolutionState<'_>,
) -> Result<ResolvedInterBlock> {
    let precision = state.frame_precision;
    let global_mvs = [
        global_motion_mv(state.core, block.ref_frame0, block, precision),
        global_motion_mv(state.core, compound.ref_frame1, block, precision),
    ];
    let paired_temporal = if compound.temporal_allowed {
        state.temporal
    } else {
        None
    };
    let paired = |idx: usize| {
        find_compound_mv_stack_upto(
            state.grid,
            block,
            global_mvs,
            state.bank(),
            state.drl_reorder,
            paired_temporal,
            idx,
        )
        .candidate(idx)
    };
    if compound.skip_mode {
        let candidate = paired(usize::from(compound.ref_mv_idx));
        return Ok(ResolvedInterBlock {
            mv: candidate.mvs,
            warp_params: [None, None],
            blend: syntax.blend.average_with_cwp_weight(candidate.cwp_weight),
        });
    }
    let independent = |idx: [usize; 2]| {
        [
            single_list_candidate(
                state,
                block,
                block.ref_frame0,
                global_mvs[0],
                idx[0],
                compound.temporal_first[0],
            ),
            single_list_candidate(
                state,
                block,
                compound.ref_frame1,
                global_mvs[1],
                idx[1],
                compound.temporal_first[1],
            ),
        ]
    };
    let mv = if compound.is_global() {
        global_mvs
    } else {
        compound_mvs(syntax, compound, &paired, &independent)
    };
    let warp_params = if compound.local_warp {
        compound_local_warp_models(state.grid, block, compound.ref_frame1, mv[0], mv[1])?
    } else if compound.is_global() {
        let force_integer_mv = effective_force_integer_mv(state.core);
        [block.ref_frame0, compound.ref_frame1].map(|ref_frame| {
            global_motion_warp(
                state.core,
                ref_frame,
                force_integer_mv,
                block.bw4,
                block.bh4,
            )
        })
    } else {
        [None, None]
    };
    Ok(ResolvedInterBlock {
        mv,
        warp_params,
        blend: syntax.blend,
    })
}

fn single_list_candidate(
    state: &MvResolutionState<'_>,
    block: &MvBlockContext,
    ref_frame: i8,
    global_mv: MotionVector,
    idx: usize,
    use_temporal_first: bool,
) -> MotionVector {
    single_list_stack(state, block, ref_frame, global_mv, use_temporal_first, idx).candidate(idx)
}

/// The single-reference stack of list reference `ref_frame` that
/// [`single_list_candidate`] indexes.
fn single_list_stack(
    state: &MvResolutionState<'_>,
    block: &MvBlockContext,
    ref_frame: i8,
    global_mv: MotionVector,
    use_temporal_first: bool,
    need: usize,
) -> MvStack {
    let mut single = *block;
    single.ref_frame0 = ref_frame;
    single.ref_frame1 = None;
    find_mv_stack_upto(
        state.grid,
        &single,
        global_mv,
        IDENTITY_WARP_PARAMS,
        state.bank(),
        state.warp_param_bank,
        false,
        state.drl_reorder,
        state.temporal,
        Some(state.order_hints),
        use_temporal_first,
        need,
    )
}

/// The `NEAR_NEARMV` vectors [`compound_motion`] resolves for each of
/// `syntaxes`, compound blocks at one position with one reference pair
/// that differ in DRL indices, from one paired stack and one stack per list
/// instead of one per block; `None` for any other block.
pub(super) fn near_near_mvs(
    block: &MvBlockContext,
    syntaxes: &[Option<InterBlockSyntax>],
    state: &MvResolutionState<'_>,
) -> Vec<Option<[MotionVector; 2]>> {
    let mut paired: Vec<(bool, CompoundMvStack)> = Vec::new();
    let mut lists: Vec<((i8, bool), MvStack)> = Vec::new();
    let mut out = Vec::with_capacity(syntaxes.len());
    for syntax in syntaxes {
        let Some(compound) = syntax.as_ref().and_then(|syntax| match &syntax.motion {
            InterMotionSyntax::Compound(compound)
                if compound.y_mode == CompoundMode::NearNear
                    && !compound.skip_mode
                    && !compound.local_warp =>
            {
                Some(compound)
            }
            _ => None,
        }) else {
            out.push(None);
            continue;
        };
        let precision = state.frame_precision;
        let refs = [block.ref_frame0, compound.ref_frame1];
        let global_mvs =
            refs.map(|ref_frame| global_motion_mv(state.core, ref_frame, block, precision));
        let mvs = if let Some(indices) = compound.independent_idx {
            core::array::from_fn(|list| {
                let key = (refs[list], compound.temporal_first[list]);
                let index = lists
                    .iter()
                    .position(|(seen, _)| *seen == key)
                    .unwrap_or_else(|| {
                        let stack = single_list_stack(
                            state,
                            block,
                            key.0,
                            global_mvs[list],
                            key.1,
                            ALL_CANDIDATES,
                        );
                        lists.push((key, stack));
                        lists.len() - 1
                    });
                lists[index].1.candidate(usize::from(indices[list]))
            })
        } else {
            let key = compound.temporal_allowed;
            let index = paired
                .iter()
                .position(|(seen, _)| *seen == key)
                .unwrap_or_else(|| {
                    let temporal = if key { state.temporal } else { None };
                    let stack = find_compound_mv_stack_upto(
                        state.grid,
                        block,
                        global_mvs,
                        state.bank(),
                        state.drl_reorder,
                        temporal,
                        ALL_CANDIDATES,
                    );
                    paired.push((key, stack));
                    paired.len() - 1
                });
            paired[index]
                .1
                .candidate(usize::from(compound.ref_mv_idx))
                .mvs
        };
        out.push(Some(mvs));
    }
    out
}

/// AV2 § 7.12.2 compound predictors combined with the parsed MVD pair.
#[expect(
    clippy::inline_always,
    reason = "keeps the resolve path of the parent with the facade as second caller"
)]
#[inline(always)]
fn compound_mvs(
    syntax: &InterBlockSyntax,
    compound: &CompoundMotionSyntax,
    paired: &impl Fn(usize) -> CompoundMvCandidate,
    independent: &impl Fn([usize; 2]) -> [MotionVector; 2],
) -> [MotionVector; 2] {
    let candidates = || {
        select_near_near_candidates(
            compound.independent_idx.map(|idx| idx.map(usize::from)),
            usize::from(compound.ref_mv_idx),
            |idx| paired(idx).mvs,
            independent,
        )
    };
    match compound.y_mode {
        CompoundMode::GlobalGlobal => [MotionVector::ZERO, MotionVector::ZERO],
        CompoundMode::NearNear => candidates(),
        CompoundMode::NearNew | CompoundMode::NewNear => {
            let mut mvs = candidates();
            let new_ref = usize::from(compound.y_mode == CompoundMode::NearNew);
            mvs[new_ref] = add_mv_clamped(
                lowered_amvd_pred(syntax, mvs[new_ref]),
                compound.mvd[new_ref],
            );
            mvs
        }
        CompoundMode::JointNew => joint_new_mvs(
            syntax,
            compound,
            paired(usize::from(compound.ref_mv_idx)).mvs,
        ),
        CompoundMode::NewNew => {
            let candidate = paired(usize::from(compound.ref_mv_idx)).mvs;
            [
                add_mv_clamped(lowered_amvd_pred(syntax, candidate[0]), compound.mvd[0]),
                add_mv_clamped(lowered_amvd_pred(syntax, candidate[1]), compound.mvd[1]),
            ]
        }
    }
}

/// AV2 § 7.12.2.4 JOINT_NEWMV: the base list takes the parsed MVD, the other
/// list takes it projected across the reference distances.
fn joint_new_mvs(
    syntax: &InterBlockSyntax,
    compound: &CompoundMotionSyntax,
    candidates: [MotionVector; 2],
) -> [MotionVector; 2] {
    let Some(projection) = compound.joint else {
        return candidates;
    };
    let diff = compound.mvd[0];
    let base_mv = add_mv_clamped(
        lowered_amvd_pred(syntax, candidates[usize::from(projection.base_list)]),
        diff,
    );
    let projected = scale_joint_projected_mvd(
        project_joint_mvd(diff, projection.second_dist, projection.first_dist),
        compound.jmvd_scale_mode,
        syntax.use_amvd,
    );
    let other_mv = add_mv_clamped(candidates[usize::from(1 - projection.base_list)], projected);
    if projection.base_list == 0 {
        [base_mv, other_mv]
    } else {
        [other_mv, base_mv]
    }
}

fn lowered_amvd_pred(syntax: &InterBlockSyntax, pred_mv: MotionVector) -> MotionVector {
    if syntax.use_amvd {
        pred_mv
    } else {
        lowered_pred_mv(syntax.precision, pred_mv)
    }
}

#[cfg(test)]
#[path = "resolve_tests.rs"]
mod tests;
