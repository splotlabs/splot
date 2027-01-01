// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Single-reference, compound and skip-mode inter leaves of the encoder
//! syntax facade.
//!
//! [`EncoderInterTile`] keeps the decoder's neighbour grid, banks and § 7.9
//! projected motion field for one tile and runs the decoder's own § 7.12
//! stack, § 7.12 resolution, § 7.11.3 motion compensation, inter residual
//! reconstruction and filter records, so the facade never derives motion,
//! prediction or residual geometry itself.

use core::cell::Cell;
use core::ops::Range;
use std::sync::Arc;

use splot_core::headers::frame::InterpolationFilter as FrameInterpolationFilter;
use splot_core::headers::frame::{FrameHeaderCore, FrameType, TipFrameMode};
use splot_core::headers::sequence::{ChromaFormatIdc, DrlReorder, SequenceHeader};
use splot_core::span::ByteOffset;
use splot_recon::PlaneId as ReconPlaneId;
use splot_recon::{BitDepth, InterpolationFilter as ReconInterpolationFilter};

use splot_decode::codec_shared::prediction::inter::block::filter_records::record_inter_deblock_leaf;
use splot_decode::codec_shared::prediction::inter::block::residual::{
    InterLumaTxTypeMap, push_inter_residual_block, record_inter_residual_chroma_pair,
};
use splot_decode::codec_shared::prediction::inter::block::resolve::{
    CompoundMotionSyntax, InterBlockSyntax, InterMotionSyntax, MvResolutionState,
    ResolvedInterBlock, SingleMotionSyntax, WarpModelSource, compound_motion, compound_mv_stack,
    predict_by_translation_under_integer_mv, resolve_inter_block, resolve_single, single_mode_mv,
    single_mv_stack, warp_motion,
};
use splot_decode::codec_shared::prediction::inter::block::syntax::effective_force_integer_mv;
use splot_decode::codec_shared::prediction::inter::block::{
    BLOCK_8X8, BawpParseInput, CHUNK_64_N4, H_WEDGE_ANGLES, MAX_WARP_REF_CANDIDATES, MI_SIZE,
    QUAD_WEDGE_ANGLES, SINGLE_REF_FRAME0, SIZE_GROUP_LOOKUP, TemporalPrelude,
    WARP_DELTA_NUM_SYMBOLS_LOW, WEDGE_0, WEDGE_90, WEDGE_USED_BY_BSIZE, bawp_signal_allowed,
    block_chroma_subsampling, compound_path, derived_tip_reference_pair, explicit_bawp_context,
    frame_mv_precision, frame_temporal_first, frame_uses_temporal_mvs, global_motion_warp,
    inter_skip_txfm_ctx, interp_filter_no_neighbour_ctx, intrabc as decode_intrabc,
    is_comp_ref_allowed, prediction, residual, resolve, sequence_drl_reorder,
    single_inter_needs_interp_filter, skip_segment_reference, temporal_projection_config,
    tile_neighbour_availability, tip,
};
use splot_decode::codec_shared::prediction::inter::compound::CompoundMode;
use splot_decode::codec_shared::prediction::inter::find_mv_stack::{
    ALL_CANDIDATES, BlockNeighbourContext, BlockPrecisionRecord, CompoundMvCandidate,
    CompoundMvStack, INTRABC_REF_FRAME, LeafRecord, ModeContext, MotionMode, MvBlockContext,
    MvStack, NON_INTER_FLAG_SYNTAX, NeighbourFlagSyntax, NeighbourGridMode, NeighbourMvGrid,
    OrderHintMvContext, RefMvBank, TIP_REF_FRAME, TemporalMotionBlock, TemporalMvContext,
    WarpParamBank, ZERO_NEIGHBOUR_MOTION_VALUES, block_neighbour_ctx, find_mode_ctx_with_tip,
    ref_count_ctx, reference_order_hints, restricted_reference_mask,
};
use splot_decode::codec_shared::prediction::inter::read_mv::MvReadConfig;
use splot_decode::codec_shared::prediction::inter::{
    BawpSyntax, FrameDecodeGeometry, InterBlock, InterIntraPrediction, InterResidual,
    InterResidualBlock, MotionFieldHandle, MotionFieldLayout, MotionVector, PlacedInterBlock,
    ReferenceMetadata, SINGLE_MODE_GLOBALMV, SINGLE_MODE_NEARMV, SINGLE_MODE_NEWMV, mc,
};
use splot_decode::codec_shared::tile::{SbRowWindow, frame_superblock_h4};
use splot_decode::codec_shared::tile_payload::{
    DecodeBlockFrontier, IntraIstSyntax, LumaCoeffBlock, TileBlockDecodedState, TileCdfSelector,
    TileCoeffContextState, TransformTool,
};
pub use splot_decode::encoder_syntax::Bawp;
use splot_decode::error::{DecodeError, DecodeHeaderStateError, Result};

use super::SingleMvs;
use super::samples::{Lists, Samples};

/// The cells of a grid rectangle and the leaf records and models they name,
/// renumbered from 1 and 0 (`0` is absent).
#[derive(Default)]
pub(crate) struct GridEdge {
    rows: Range<usize>,
    cols: Range<usize>,
    cells: Vec<u32>,
    leaves: Vec<LeafRecord>,
    models: Vec<[i32; 6]>,
}

/// The state of an [`EncoderInterTile`] that the leaves of a superblock change.
pub(crate) struct InterSearchState<'a> {
    grid: &'a NeighbourMvGrid,
    warp_bank: &'a WarpParamBank,
    ref_mv_bank: &'a Option<RefMvBank>,
    tip_records: &'a [TemporalMotionBlock],
    before: (usize, usize, usize),
}

#[cfg(debug_assertions)]
impl InterSearchState<'_> {
    /// Whether both states name the same leaves and have equal banks and TIP records.
    pub(crate) fn same(&self, other: &Self) -> bool {
        let (grid, others) = (self.grid.planes(), other.grid.planes());
        self.warp_bank == other.warp_bank
            && self.ref_mv_bank == other.ref_mv_bank
            && self.tip_records == other.tip_records
            && grid.cells == others.cells
            && grid.leaves.len() == others.leaves.len()
            && grid.models == others.models
    }
}

/// Makes `to` equal to `from`; the first `kept` entries are equal already.
fn take_after<T: Copy>(to: &mut Vec<T>, from: &[T], kept: usize) {
    to.truncate(kept);
    to.extend_from_slice(from.get(kept..).unwrap_or_default());
}

/// One published leaf: `(r, c, n4w, n4h)`, the references of an inter leaf,
/// and its resolved motion vectors.
type PublishedLeaf = (
    (usize, usize, usize, usize),
    Option<(i8, Option<i8>)>,
    [MotionVector; 2],
    [Option<[i32; 6]>; 2],
    [bool; 2],
);

/// A saved [`NeighbourMvGrid`] region.
#[derive(Default)]
struct GridCheckpoint {
    leaves: usize,
    models: usize,
    appended: (Vec<LeafRecord>, Vec<[i32; 6]>),
    footprint: Option<(Range<usize>, Range<usize>)>,
    cells: Vec<u32>,
}

#[inline]
fn grid_checkpoint(
    grid: &NeighbourMvGrid,
    (r, c, n4w, n4h): (usize, usize, usize, usize),
    since: Option<&GridCheckpoint>,
    to: &mut GridCheckpoint,
) {
    to.cells.clear();
    to.footprint = grid.raw_footprint(r, c, n4w, n4h);
    let planes = grid.planes();
    if let Some((rows, cols)) = &to.footprint {
        for row in rows.clone() {
            if let Some(saved) = grid
                .raw_row_span(row, cols)
                .and_then(|span| planes.cells.get(span))
            {
                to.cells.extend_from_slice(saved);
            }
        }
    }
    (to.leaves, to.models) = since.map_or((planes.leaves.len(), planes.models.len()), |since| {
        (since.leaves, since.models)
    });
    let leaves = planes.leaves.get(to.leaves..).unwrap_or_default();
    leaves.clone_into(&mut to.appended.0);
    let models = planes.models.get(to.models..).unwrap_or_default();
    models.clone_into(&mut to.appended.1);
}

#[inline]
fn grid_rollback(grid: &mut NeighbourMvGrid, checkpoint: &GridCheckpoint) {
    let planes = grid.planes_mut();
    planes.leaves.truncate(checkpoint.leaves);
    planes.models.truncate(checkpoint.models);
    planes.leaves.extend_from_slice(&checkpoint.appended.0);
    planes.models.extend_from_slice(&checkpoint.appended.1);
    let Some((rows, cols)) = &checkpoint.footprint else {
        return;
    };
    let mut saved = checkpoint.cells.chunks(cols.len());
    for row in rows.clone() {
        if let Some(span) = grid.raw_row_span(row, cols)
            && let (Some(cells), Some(saved)) =
                (grid.planes_mut().cells.get_mut(span), saved.next())
        {
            cells.copy_from_slice(saved);
        }
    }
}

fn grid_edge(grid: &NeighbourMvGrid, rows: Range<usize>, cols: Range<usize>) -> GridEdge {
    let (origin_col, mi_cols) = grid.col_bounds();
    let end = origin_col + mi_cols;
    let cols = cols.start.clamp(origin_col, end)..cols.end.clamp(origin_col, end);
    let mut edge = GridEdge {
        cols: cols.clone(),
        ..GridEdge::default()
    };
    let planes = grid.planes();
    let mut names: Vec<(u32, u32)> = Vec::new();
    for row in rows.clone() {
        let cells = grid
            .raw_row_span(row, &cols)
            .and_then(|span| planes.cells.get(span));
        for index in 0..cols.len() {
            let slot = cells
                .and_then(|cells| cells.get(index).copied())
                .unwrap_or(0);
            let mapped = if slot == 0 {
                0
            } else if let Some(&(_, name)) = names.iter().find(|(old, _)| *old == slot) {
                name
            } else if let Some(mut leaf) = planes.leaves.get(slot as usize).copied() {
                let count = leaf.model_bits().count_ones() as usize;
                let base = leaf.models_index();
                let models = if count == 0 {
                    Some(&[][..])
                } else {
                    planes.models.get(base..base + count)
                };
                let model_base = if count == 0 {
                    Some(0)
                } else {
                    edge.models
                        .len()
                        .checked_add(count)
                        .filter(|&end| end <= LeafRecord::MAX_MODELS + 1)
                        .map(|_| edge.models.len())
                };
                if let (Some(models), Some(model_base)) = (models, model_base) {
                    leaf.set_models_index(model_base);
                    edge.models.extend_from_slice(models);
                    edge.leaves.push(leaf);
                    let name = u32::try_from(edge.leaves.len()).unwrap_or(0);
                    if name != 0 {
                        names.push((slot, name));
                    }
                    name
                } else {
                    0
                }
            } else {
                0
            };
            edge.cells.push(mapped);
        }
    }
    edge.rows = rows;
    edge
}

fn grid_import_edge(grid: &mut NeighbourMvGrid, edge: &GridEdge) {
    let planes = grid.planes_mut();
    let Ok(leaves) = u32::try_from(planes.leaves.len().saturating_sub(1)) else {
        return;
    };
    let models = planes.models.len();
    if models
        .checked_add(edge.models.len())
        .is_none_or(|total| total > LeafRecord::MAX_MODELS + 1)
    {
        return;
    }
    planes.leaves.extend(edge.leaves.iter().map(|leaf| {
        let mut updated = *leaf;
        if updated.model_bits() != 0 {
            updated.set_models_index(leaf.models_index().saturating_add(models));
        }
        updated
    }));
    planes.models.extend_from_slice(&edge.models);
    let mut saved = edge.cells.chunks(edge.cols.len().max(1));
    for row in edge.rows.clone() {
        if let (Some(span), Some(saved)) = (grid.raw_row_span(row, &edge.cols), saved.next())
            && let Some(cells) = grid.planes_mut().cells.get_mut(span)
        {
            for (cell, &name) in cells.iter_mut().zip(saved) {
                *cell = if name == 0 {
                    0
                } else {
                    name.saturating_add(leaves)
                };
            }
        }
    }
}

fn grid_published_leaves(grid: &NeighbourMvGrid) -> impl Iterator<Item = PublishedLeaf> + '_ {
    grid.planes().leaves.iter().skip(1).map(|leaf| {
        (
            (
                leaf.base_r as usize,
                leaf.base_c as usize,
                usize::from(leaf.bw4()),
                usize::from(leaf.bh4()),
            ),
            leaf.inter_refs(),
            [leaf.mv, leaf.mv1],
            grid.splat_models(leaf),
            [0, 1].map(|list| leaf.global_mv_lists() & (1 << list) != 0),
        )
    })
}

mod blend;
mod compound;
mod intrabc;
mod warp;

pub(crate) use blend::{CompoundBlendBits, InterIntraBlendBits};
pub(crate) use compound::{CompoundRefinement, EncoderCompoundMotion, MvdCoding};
pub use compound::{JMVD_AMVD_SCALE_MODES, JMVD_SCALE_MODES};
pub(crate) use warp::{EncoderWarpMotion, EncoderWarpSource, PlacedWarp};

/// The motion of one inter leaf.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EncoderMotion {
    /// A single-reference block (§ 5.20.7.11).
    Single(EncoderSingleMotion),
    /// A compound or skip-mode block (§ 5.20.7.6, § 5.20.7.10).
    Compound(EncoderCompoundMotion),
    /// A `WARPMV` or `WARP_NEWMV` block (§ 5.20.7.11).
    Warp(EncoderWarpMotion),
    /// A § 5.20.5.2 `bru_mode_info()` leaf of a non-active BRU superblock.
    Bru {
        /// `bru_ref` list index.
        ref_frame: i8,
    },
}

impl EncoderMotion {
    /// `(RefFrame[0], RefFrame[1])` as list indices.
    pub(crate) const fn refs(self) -> (i8, Option<i8>) {
        match self {
            Self::Single(single) => (single.ref_frame, None),
            Self::Warp(warp) => (warp.ref_frame, None),
            Self::Compound(compound) => (compound.ref_frames.0, Some(compound.ref_frames.1)),
            Self::Bru { ref_frame } => (ref_frame, None),
        }
    }

    /// Whether the block is a skip-mode block.
    pub(crate) const fn skip_mode(self) -> bool {
        matches!(
            self,
            Self::Compound(EncoderCompoundMotion {
                skip_mode: true,
                ..
            })
        )
    }
}

/// The single-reference choice of one leaf (§ 5.20.7.11).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EncoderSingleMotion {
    /// The reference list index, `ref_frame0`.
    pub(crate) ref_frame: i8,
    /// `SINGLE_MODE_NEARMV`, `SINGLE_MODE_GLOBALMV` or `SINGLE_MODE_NEWMV`.
    pub(crate) mode: u8,
    /// `RefMvIdx`.
    pub(crate) ref_mv_idx: usize,
    /// The signed motion vector difference in 1/8 samples.
    pub(crate) mvd: MotionVector,
    /// `interp_filter`, where the decoder reads it.
    pub(crate) interp: ReconInterpolationFilter,
    /// The block `MvPrecision` of a `NEWMV` coded with
    /// `use_most_probable_precision = 0`; `None` takes `FrameMvPrecision`.
    pub(crate) precision: Option<u8>,
    /// `use_amvd` of a `NEWMV`.
    pub(crate) use_amvd: bool,
    /// `tip_mode`: the block predicts from the TIP frame (§ 7.11.3); its
    /// `ref_frame` is `TIP_REF_FRAME` and its mode `NEARMV` or `NEWMV`.
    pub(crate) tip: bool,
    /// The inter-intra prediction (§ 5.20.7.15) of a block that codes
    /// `inter_intra = 1`.
    pub(crate) interintra: Option<InterIntraPrediction>,
    /// The block adaptive weighted prediction of a block that codes
    /// `use_bawp = 1` (§ 5.20.7.6).
    pub(crate) bawp: Option<Bawp>,
}

/// Whether `motion` predicts from the TIP frame.
const fn is_tip(motion: EncoderMotion) -> bool {
    matches!(
        motion,
        EncoderMotion::Single(EncoderSingleMotion { tip: true, .. })
    )
}

/// The § 8.3.2 contexts of one inter leaf's syntax.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EncoderInterContexts {
    pub(crate) is_inter: usize,
    pub(crate) skip_mode: usize,
    pub(crate) skip: usize,
}

/// A saved [`EncoderInterTile`] region.
#[derive(Default)]
pub(crate) struct EncoderInterCheckpoint {
    grid: GridCheckpoint,
    warp_bank: WarpParamBank,
    ref_mv_bank: Option<RefMvBank>,
    /// The TIP records before the region, and those appended after it that
    /// a rollback puts back, as [`GridCheckpoint`] keeps its leaves.
    tip_records: (usize, Vec<TemporalMotionBlock>),
}

/// The inter residual of one leaf: its transform blocks and their levels.
#[derive(Default)]
pub(crate) struct EncoderInterResidual {
    blocks: Vec<InterResidualBlock>,
    coeffs: Vec<i32>,
}

/// One tile's single-reference inter state.
pub(crate) struct EncoderInterTile {
    grid: NeighbourMvGrid,
    warp_bank: WarpParamBank,
    ref_mv_bank: Option<RefMvBank>,
    /// The projected motion field of a frame with `use_ref_frame_mvs`.
    temporal: Option<Arc<TemporalMvContext>>,
    ref_frame_idx: Vec<u32>,
    ref_facts: compound_path::FrameRefFacts,
    /// The list references with a restricted order hint, one bit each.
    restricted_refs: u8,
    /// The reference list index `skip_segment_ref` (§ 5.20.7.10).
    skip_segment_ref: usize,
    pub(super) order_hints: Vec<Option<u32>>,
    pub(super) current_order_hint: u32,
    temporal_first: bool,
    core: FrameHeaderCore,
    sequence: SequenceHeader,
    precision: u8,
    max_drl_bits_minus_1: u32,
    drl_reorder: DrlReorder,
    /// `reference_select` and `skip_mode_present`.
    compound_tools: (bool, bool),
    /// The first luma 4x4 row and column of the tile.
    tile_start: (usize, usize),
    /// `enable_cwp || enable_masked_compound` and `enable_imp_msk_bld`.
    pub(super) blend_tools: (bool, bool),
    /// `interpolation_filter == SWITCHABLE`.
    interp_switchable: bool,
    num_same_ref_compound: u8,
    /// The reference pairs a compound block can code, derived once.
    compound_pairs: Vec<(i8, i8)>,
    sb_h4: usize,
    mi_rows: usize,
    mi_cols: usize,
    chroma: ChromaFormatIdc,
    qindex: u32,
    bit_depth: BitDepth,
    /// `TipFrameMode == TIP_FRAME_AS_REF` with the TIP reference pair.
    tip_ref_pair: Option<(i8, i8)>,
    /// The § 7.22 records of the published TIP leaves, which the decoder
    /// derives per TIP unit.
    tip_records: Vec<TemporalMotionBlock>,
    /// The grid leaves and models and the TIP records before the superblock.
    before_superblock: (usize, usize, usize),
    /// The unit records a TIP trial derives and drops, kept for reuse.
    tip_trial_records: Vec<TemporalMotionBlock>,
    tip_scratch: Option<Box<tip::TipReconstructScratch>>,
    /// The units of the refined compound leaf the facade last predicted.
    refined: mc::RefinedUnits,
    /// Whether [`Self::predict`] leaves the chroma planes as they are.
    pub(super) luma_only: bool,
    /// Whether this tile belongs to an intra frame with `allow_intrabc`.
    is_intra_frame: bool,
    /// Cached resolution for `(r, c, b_size, motion)` from [`Self::resolve_mvs`]
    /// reused by the immediately following [`Self::predict`].
    last_resolved: Option<LastResolvedInter>,
    /// The § 7.12 stacks that the motions of a leaf read, until the grid mutates.
    stacks: LeafStacks,
    /// The contexts [`Self::mode_ctx`] derived last, until the grid mutates.
    last_mode_ctx: Cell<Option<(MvBlockContext, (BlockNeighbourContext, ModeContext))>>,
    /// The refinement of the last compound choice, its differences and DRL
    /// indices dropped, until the grid mutates.
    last_refinement: Cell<Option<(RefinementKey, CompoundRefinement)>>,
    /// The symbols of the last motion, reused until the grid mutates.
    symbols: Cell<ModeSymbols>,
    /// Per-superblock BRU modes `(modes, sb_cols)` when `use_bru == 1`.
    pub(super) bru_modes: Option<(Arc<[crate::encoder_syntax::BruMode]>, usize)>,
    /// The luma SATD of the predictions at [`Self::score_key`].
    scores: Vec<Option<(ScoreKey, u64)>>,
}

/// The places of the luma SATDs that a tile keeps.
const SCORE_BITS: u32 = 10;

/// What the luma prediction of a block reads besides the frame.
#[derive(Eq, PartialEq)]
pub(crate) struct ScoreKey {
    at: (usize, usize, (usize, usize)),
    refs: (i8, Option<i8>),
    mvs: [MotionVector; 2],
    interp: ReconInterpolationFilter,
    warp_params: [Option<[i32; 6]>; 2],
    blend: mc::CompoundBlend,
    optflow_distances: Option<[i32; 2]>,
    refine: (bool, bool),
}

impl ScoreKey {
    /// The one place of the SATD in [`EncoderInterTile::scores`].
    fn place(&self) -> usize {
        let (row, col, (width, height)) = self.at;
        let [first, second] = self.mvs.map(|mv| (mv.row as u64) << 32 ^ mv.col as u64);
        let at = (row << 32 ^ col << 16 ^ width << 8 ^ height) as u64;
        let mix = |sum: u64, word: u64| {
            (sum ^ word)
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .rotate_left(29)
        };
        let hash = [first, second, at].into_iter().fold(0, mix);
        (hash.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (u64::BITS - SCORE_BITS)) as usize
    }
}

/// Mode symbols in coding order with their values.
#[derive(Default)]
pub(crate) struct ModeSymbols {
    /// The compound choice that codes `list`, its differences dropped.
    of: Option<RefinementKey>,
    pub(crate) list: Vec<(TileCdfSelector, u8)>,
}

type RefinementKey = (usize, usize, (usize, usize), EncoderCompoundMotion);

/// The block of a stack of one list and its `(tip, temporal_first)`.
type ListKey = (MvBlockContext, (bool, bool));

/// The last § 7.12 stacks, each with every candidate.
#[derive(Default)]
struct LeafStacks {
    /// The stacks of one list.
    lists: [Option<(ListKey, MvStack)>; 4],
    /// The entry of `lists` that the next stack replaces.
    next: usize,
    /// The stack of a reference pair, by the block and `temporal_allowed`.
    pair: Option<((MvBlockContext, bool), CompoundMvStack)>,
}

/// `(use_refinemv, refinemv_switchable)` of a leaf, its placed block and its
/// motion vectors.
type ResolvedPlacement = ((bool, bool), PlacedInterBlock, [MotionVector; 2]);

type LastResolvedInter = (
    (usize, usize, (usize, usize), EncoderMotion),
    ResolvedPlacement,
);

impl EncoderInterTile {
    /// The state of the tile over luma 4x4 `rows` and `cols` of the inter
    /// frame `core`, over the references of `reference`; `Err` names a tool
    /// the facade does not model.
    /// `temporal` is the [`encoder_temporal_context`] of the frame.
    pub(crate) fn new(
        sequence: &SequenceHeader,
        core: &FrameHeaderCore,
        reference: &ReferenceMetadata,
        temporal: Option<Arc<TemporalMvContext>>,
        (rows, cols): (core::ops::Range<usize>, core::ops::Range<usize>),
        (qindex, bit_depth): (u32, BitDepth),
    ) -> core::result::Result<Self, &'static str> {
        let (Some(inter), Some(tail)) = (core.inter.as_ref(), core.inter_tail.as_ref()) else {
            return Err("incomplete inter frame header");
        };
        let seq_inter = &sequence.inter;
        let refused = [
            (
                !matches!(
                    inter.interpolation_filter,
                    Some(FrameInterpolationFilter::Eighttap | FrameInterpolationFilter::Switchable)
                ),
                "an interpolation filter other than EIGHTTAP or SWITCHABLE",
            ),
            (
                inter
                    .tip_frame_mode
                    .is_some_and(|mode| mode == TipFrameMode::AsOutput),
                "TIP output",
            ),
            (
                inter.frame_enabled_motion_modes.is_some_and(|modes| {
                    !modes[splot_core::headers::frame::DELTAWARP]
                        && modes[splot_core::headers::frame::LOCALWARP..].contains(&true)
                }),
                "a warp mode without DELTAWARP",
            ),
        ];
        if let Some(&(_, what)) = refused.iter().find(|&&(on, _)| on) {
            return Err(what);
        }
        let ref_frame_idx = inter.ref_frame_idx.to_vec();
        if ref_frame_idx.is_empty() || inter.num_total_refs != Some(ref_frame_idx.len() as u32) {
            return Err("an inter frame without references");
        }
        let sb_h4 = frame_superblock_h4(sequence.partition.seq_sb_size(), false);
        let mut grid = NeighbourMvGrid::default();
        let size = core.frame_size.ok_or("incomplete inter frame header")?;
        let (mi_rows, mi_cols) = (
            (size.height as usize).div_ceil(8) * 2,
            (size.width as usize).div_ceil(8) * 2,
        );
        let tile_start = (rows.start, cols.start);
        grid.reset_for_tile(
            rows,
            cols,
            SbRowWindow::WHOLE_TILE_SB_H4,
            NeighbourGridMode::Motion,
        )
        .map_err(|_| "neighbour grid size")?;
        let current_order_hint = core.display_order_hint().unwrap_or(0);
        let order_hints = reference_order_hints(&ref_frame_idx, &reference.header_state).to_vec();
        let tip_ref_pair = (inter.tip_frame_mode == Some(TipFrameMode::AsRef))
            .then(|| derived_tip_reference_pair(core, &order_hints))
            .flatten()
            .map(|pair| (pair.past_ref, pair.future_ref));
        let temporal_first = frame_temporal_first(
            sequence,
            core,
            &ref_frame_idx,
            reference,
            current_order_hint,
            ref_frame_idx.len(),
        );
        let ref_facts =
            compound_path::FrameRefFacts::new(core, reference, &ref_frame_idx, ref_frame_idx.len());
        let restricted_refs = restricted_reference_mask(&ref_frame_idx, &reference.header_state);
        let skip_segment_ref =
            encoder_skip_segment_ref(core, reference).map_or(0, |(list, _)| list);
        let mut tile = Self {
            ref_facts,
            restricted_refs,
            skip_segment_ref,
            grid,
            warp_bank: WarpParamBank::new(),
            ref_mv_bank: seq_inter.enable_refmvbank.then(RefMvBank::new),
            temporal,
            temporal_first,
            ref_frame_idx,
            order_hints,
            current_order_hint,
            core: core.clone(),
            sequence: sequence.clone(),
            precision: frame_mv_precision(core).map_err(|_| "MV precision")?,
            max_drl_bits_minus_1: inter
                .max_drl_bits_minus_1
                .ok_or("incomplete inter frame tools")?,
            drl_reorder: sequence_drl_reorder(sequence),
            compound_tools: (tail.reference_select, tail.skip_mode_present),
            tile_start,
            blend_tools: (
                seq_inter.enable_cwp || seq_inter.enable_masked_compound,
                seq_inter.enable_imp_msk_bld,
            ),
            interp_switchable: inter.interpolation_filter
                == Some(FrameInterpolationFilter::Switchable),
            num_same_ref_compound: seq_inter.num_same_ref_compound,
            compound_pairs: Vec::new(),
            sb_h4,
            mi_rows,
            mi_cols,
            chroma: sequence.general.chroma_format_idc,
            qindex,
            bit_depth,
            tip_ref_pair,
            tip_records: Vec::new(),
            before_superblock: (0, 0, 0),
            tip_trial_records: Vec::new(),
            tip_scratch: None,
            refined: mc::RefinedUnits::default(),
            luma_only: false,
            is_intra_frame: false,
            last_resolved: None,
            stacks: LeafStacks::default(),
            last_mode_ctx: Cell::new(None),
            last_refinement: Cell::new(None),
            symbols: Cell::default(),
            bru_modes: None,
            scores: Vec::new(),
        };
        tile.compound_pairs = tile.derive_compound_pairs();
        Ok(tile)
    }

    /// Sets `tip_global_wtd_index` and returns the previous value.
    pub(crate) fn set_tip_weight(&mut self, weight: Option<u8>) -> Option<u8> {
        self.core
            .inter
            .as_mut()
            .and_then(|inter| core::mem::replace(&mut inter.tip_global_wtd_index, weight))
    }

    /// The TIP reference pair of a frame whose blocks may predict from TIP.
    pub(crate) const fn tip_ref_pair(&self) -> Option<(i8, i8)> {
        self.tip_ref_pair
    }

    /// Whether a block at `frontier` may code `tip_mode`.
    pub(crate) fn tip_allowed(&self, frontier: &DecodeBlockFrontier) -> bool {
        let (n4w, n4h) = block_size4(frontier);
        self.tip_ref_pair.is_some() && tip::tip_block_allowed(frontier, n4w, n4h)
    }

    /// `NumTotalRefs`.
    pub(crate) fn num_total_refs(&self) -> usize {
        self.ref_frame_idx.len()
    }

    /// Whether SB64 `(r64, c64)` is `BruMode::Inactive` under active BRU.
    pub(super) fn is_bru_inactive(&self, r64: usize, c64: usize) -> bool {
        self.bru_modes.as_ref().is_some_and(|(modes, cols)| {
            modes.get(r64 * *cols + c64) == Some(&crate::encoder_syntax::BruMode::Inactive)
        })
    }

    /// Reference slot index for `ref_frame`.
    pub(crate) fn ref_slot(&self, ref_frame: usize) -> Option<u32> {
        self.ref_frame_idx.get(ref_frame).copied()
    }

    /// Bitmask of active references that lie after the current frame.
    pub(crate) fn ref_backward_mask(&self) -> u16 {
        let mut mask = 0u16;
        for (index, &backward) in self
            .ref_facts
            .backward()
            .iter()
            .take(self.num_total_refs().min(16))
            .enumerate()
        {
            if backward {
                mask |= 1u16 << index;
            }
        }
        mask
    }

    /// `MaxDrlBits - 1`.
    pub(crate) const fn max_drl_bits_minus_1(&self) -> u32 {
        self.max_drl_bits_minus_1
    }

    /// The frame `MvPrecision`.
    pub(crate) const fn precision(&self) -> u8 {
        self.precision
    }

    /// Sets the `CurrentQIndex` the following leaves dequantize and deblock with.
    pub(crate) const fn set_qindex(&mut self, qindex: u32) {
        self.qindex = qindex;
    }

    /// Enters the superblock row holding `row`, before any leaf of it is coded.
    pub(crate) fn enter_superblock(&mut self, row: usize) {
        self.clear_leaf_caches();
        self.grid.enter_sb_row(row);
        let planes = self.grid.planes();
        self.before_superblock = (
            planes.leaves.len(),
            planes.models.len(),
            self.tip_records.len(),
        );
    }

    #[inline]
    fn clear_leaf_caches(&mut self) {
        self.stacks = LeafStacks::default();
        self.last_mode_ctx = Cell::new(None);
        self.last_refinement = Cell::new(None);
        self.symbols.get_mut().of = None;
    }

    /// The neighbour and mode contexts of `block`, derived once until the
    /// grid mutates or `block` changes.
    fn mode_ctx(&self, block: &MvBlockContext) -> (BlockNeighbourContext, ModeContext) {
        if let Some((key, ctx)) = self.last_mode_ctx.get()
            && key == *block
        {
            return ctx;
        }
        let tip_pair = block.ref_frame1.and(self.tip_ref_pair());
        let ctx = (
            block_neighbour_ctx(&self.grid, block),
            find_mode_ctx_with_tip(&self.grid, block, tip_pair),
        );
        self.last_mode_ctx.set(Some((*block, ctx)));
        ctx
    }

    /// The stack of the first reference of `block` with `(tip, temporal_first)`.
    fn list_stack(&mut self, block: &MvBlockContext, flags: (bool, bool)) -> MvStack {
        let block = MvBlockContext {
            ref_frame1: None,
            ..*block
        };
        let key = (block, flags);
        let mut lists = self.stacks.lists.iter().flatten();
        if let Some((_, stack)) = lists.find(|(known, _)| *known == key) {
            return stack.clone();
        }
        let stack = self.with_resolution_state(&block, |state| {
            single_mv_stack(&block, flags.0, flags.1, state, ALL_CANDIDATES)
        });
        let LeafStacks { lists, next, .. } = &mut self.stacks;
        lists[*next] = Some((key, stack.clone()));
        *next = (*next + 1) % lists.len();
        stack
    }

    /// The candidate that the DRL indices of `compound` at `block` name.
    fn compound_candidate(
        &mut self,
        block: &MvBlockContext,
        compound: &CompoundMotionSyntax,
    ) -> CompoundMvCandidate {
        if let Some(indices) = compound.independent_idx {
            let refs = [block.ref_frame0, compound.ref_frame1];
            return CompoundMvCandidate::from_lists([0, 1].map(|list| {
                let block = MvBlockContext {
                    ref_frame0: refs[list],
                    ..*block
                };
                let stack = self.list_stack(&block, (false, compound.temporal_first[list]));
                stack.candidate(usize::from(indices[list]))
            }));
        }
        let (key, idx) = (
            (*block, compound.temporal_allowed),
            usize::from(compound.ref_mv_idx),
        );
        if let Some((known, stack)) = &self.stacks.pair
            && *known == key
        {
            return stack.candidate(idx);
        }
        let stack = self.with_resolution_state(block, |state| {
            compound_mv_stack(block, compound, state, ALL_CANDIDATES)
        });
        let candidate = stack.candidate(idx);
        self.stacks.pair = Some((key, stack));
        candidate
    }

    /// Resets neighbour grids, banks, and records for a reused wavefront row facade.
    pub(crate) fn reset_for_row(
        &mut self,
        rows: core::ops::Range<usize>,
        cols: core::ops::Range<usize>,
        qindex: u32,
    ) -> core::result::Result<(), &'static str> {
        self.last_resolved = None;
        self.clear_leaf_caches();
        self.grid
            .reset_for_tile(
                rows,
                cols,
                SbRowWindow::WHOLE_TILE_SB_H4,
                NeighbourGridMode::Motion,
            )
            .map_err(|_| "neighbour grid size")?;
        self.warp_bank = WarpParamBank::new();
        if let Some(bank) = &mut self.ref_mv_bank {
            *bank = RefMvBank::new();
        }
        self.tip_records.clear();
        self.tip_trial_records.clear();
        self.qindex = qindex;
        Ok(())
    }

    /// Saves the state a leaf inside `footprint` can change; with `since`, an
    /// older live checkpoint, it stays valid after a rollback to `since`. It
    /// takes the place of `unused`.
    pub(crate) fn checkpoint(
        &self,
        footprint: (usize, usize, usize, usize),
        since: Option<&EncoderInterCheckpoint>,
        unused: Option<Box<EncoderInterCheckpoint>>,
    ) -> Box<EncoderInterCheckpoint> {
        let mut to = unused.unwrap_or_default();
        let grid = since.map(|since| &since.grid);
        grid_checkpoint(&self.grid, footprint, grid, &mut to.grid);
        to.warp_bank.clone_from(&self.warp_bank);
        to.ref_mv_bank.clone_from(&self.ref_mv_bank);
        let kept = since.map_or(self.tip_records.len(), |since| since.tip_records.0);
        to.tip_records.0 = kept;
        let appended = self.tip_records.get(kept..).unwrap_or_default();
        appended.clone_into(&mut to.tip_records.1);
        to
    }

    /// The state that the leaves of a superblock change, borrowed for
    /// [`Self::copy_search_state`] on any thread.
    pub(crate) fn search_state(&self) -> InterSearchState<'_> {
        InterSearchState {
            grid: &self.grid,
            warp_bank: &self.warp_bank,
            ref_mv_bank: &self.ref_mv_bank,
            tip_records: &self.tip_records,
            before: self.before_superblock,
        }
    }

    /// Takes the state of `from`, a tile state of the same tile in the
    /// superblock at luma 4x4 row `row` with `qindex`: the grid cells of
    /// `cells`, or all without it.
    pub(crate) fn copy_search_state(
        &mut self,
        from: &InterSearchState<'_>,
        (row, qindex): (usize, u32),
        cells: Option<&[(Range<usize>, Range<usize>)]>,
    ) {
        self.last_resolved = None;
        self.clear_leaf_caches();
        self.grid.enter_sb_row(row);
        let kept = if let Some(cells) = cells {
            for (rows, cols) in cells {
                for row in rows.clone() {
                    let Some((_, cols)) = self.grid.raw_footprint(row, cols.start, cols.len(), 1)
                    else {
                        break;
                    };
                    let Some(span) = self.grid.raw_row_span(row, &cols) else {
                        break;
                    };
                    if let (Some(to), Some(from)) = (
                        self.grid.planes_mut().cells.get_mut(span.clone()),
                        from.grid.planes().cells.get(span),
                    ) {
                        to.copy_from_slice(from);
                    }
                }
            }
            from.before
        } else {
            self.grid
                .planes_mut()
                .cells
                .clone_from(&from.grid.planes().cells);
            (0, 0, 0)
        };
        let (to, planes) = (self.grid.planes_mut(), from.grid.planes());
        take_after(&mut to.leaves, &planes.leaves, kept.0);
        take_after(&mut to.models, &planes.models, kept.1);
        take_after(&mut self.tip_records, from.tip_records, kept.2);
        self.before_superblock = from.before;
        self.qindex = qindex;
    }

    /// The neighbour cells of tile rows `rows` x columns `cols`, for
    /// [`Self::import_edge`] on another tile state of the same tile.
    pub(crate) fn edge(
        &self,
        rows: core::ops::Range<usize>,
        cols: core::ops::Range<usize>,
    ) -> GridEdge {
        grid_edge(&self.grid, rows, cols)
    }

    /// Publishes an [`Self::edge`] of another tile state.
    pub(crate) fn import_edge(&mut self, edge: &GridEdge) {
        self.last_resolved = None;
        self.clear_leaf_caches();
        grid_import_edge(&mut self.grid, edge);
    }

    /// The reference MV bank, for the debug rollback check.
    #[cfg(debug_assertions)]
    pub(crate) const fn ref_mv_bank(&self) -> Option<&RefMvBank> {
        self.ref_mv_bank.as_ref()
    }

    /// The leaf that each grid cell names and the number of leaves, for the debug rollback check.
    #[cfg(debug_assertions)]
    pub(crate) fn grid_debug_state(&self) -> (Vec<u32>, usize) {
        let planes = self.grid.planes();
        (planes.cells.clone(), planes.leaves.len())
    }

    /// The published TIP unit records, for the debug rollback check.
    #[cfg(debug_assertions)]
    pub(crate) fn tip_records(&self) -> &[TemporalMotionBlock] {
        &self.tip_records
    }

    fn copy_banks(&mut self, (warp, ref_mv): (&WarpParamBank, &Option<RefMvBank>)) {
        self.warp_bank.clone_from(warp);
        self.ref_mv_bank.clone_from(ref_mv);
    }

    /// Takes the banks of `from`, a state of the same tile.
    pub(crate) fn copy_search_banks(&mut self, from: &InterSearchState<'_>) {
        self.copy_banks((from.warp_bank, from.ref_mv_bank));
    }

    /// Puts a [`Self::checkpoint`] back. When `kept`, no leaf is planned since,
    /// and only the banks differ: a leaf resets them to read its vectors.
    pub(crate) fn rollback(&mut self, checkpoint: &EncoderInterCheckpoint, kept: bool) {
        self.copy_banks((&checkpoint.warp_bank, &checkpoint.ref_mv_bank));
        if kept {
            return;
        }
        self.last_resolved = None;
        self.clear_leaf_caches();
        grid_rollback(&mut self.grid, &checkpoint.grid);
        self.tip_records.truncate(checkpoint.tip_records.0);
        self.tip_records
            .extend_from_slice(&checkpoint.tip_records.1);
    }

    /// The `is_inter`, `skip_mode` and `skip_txfm` contexts of `frontier`,
    /// whose block codes `skip_mode`.
    pub(crate) fn contexts(
        &self,
        frontier: &DecodeBlockFrontier,
        skip_mode: bool,
    ) -> EncoderInterContexts {
        let block = self.block(frontier, (SINGLE_REF_FRAME0, None));
        let neighbour = block_neighbour_ctx(&self.grid, &block);
        EncoderInterContexts {
            is_inter: neighbour.is_inter_ctx(),
            skip_mode: neighbour.skip_mode_ctx(),
            skip: inter_skip_txfm_ctx(neighbour.skip_ctx(), skip_mode),
        }
    }

    /// The motion vector the decoder resolves for `motion` at `frontier`.
    pub(crate) fn motion_vector(
        &mut self,
        frontier: &DecodeBlockFrontier,
        motion: EncoderSingleMotion,
    ) -> Result<MotionVector> {
        Ok(self.motion_vectors(frontier, EncoderMotion::Single(motion))?[0])
    }

    /// The motion vectors the decoder resolves for `motion` at `frontier`.
    pub(crate) fn motion_vectors(
        &mut self,
        frontier: &DecodeBlockFrontier,
        motion: EncoderMotion,
    ) -> Result<[MotionVector; 2]> {
        let (block, syntax, _) = self.inter_syntax(frontier, motion, true)?;
        Ok(self.resolve_motion(&block, &syntax)?.mv)
    }

    /// The vectors `GLOBALMV`, then `NEARMV` and the `NEWMV` bases of the
    /// first `drls` DRL indices code from list reference `ref_frame` at
    /// `frontier`, and the § 7.12 stack they come from, all from one stack.
    pub(crate) fn single_mvs(
        &mut self,
        frontier: &DecodeBlockFrontier,
        ref_frame: i8,
        drls: usize,
    ) -> SingleMvs {
        let block = self.block(frontier, (ref_frame, None));
        let precision = BlockPrecisionRecord::most_probable(self.precision);
        let tip = ref_frame == TIP_REF_FRAME;
        let temporal_first = !tip && self.temporal_first(ref_frame);
        let stack = self.list_stack(&block, (tip, temporal_first));
        let single = |mode, ref_mv_idx| {
            self.single_syntax(EncoderSingleMotion {
                ref_frame,
                mode,
                ref_mv_idx,
                mvd: MotionVector::ZERO,
                interp: ReconInterpolationFilter::EightTap,
                precision: None,
                use_amvd: false,
                tip,
                interintra: None,
                bawp: None,
            })
        };
        let global = single(SINGLE_MODE_GLOBALMV, 0);
        let mut near0 = single(SINGLE_MODE_NEARMV, 0);
        let mut new0 = single(SINGLE_MODE_NEWMV, 0);
        self.with_resolution_state(&block, |state| SingleMvs {
            global: single_mode_mv(&global, &stack, (precision, false), &block, state),
            near: (0..drls)
                .map(|idx| {
                    near0.ref_mv_idx = idx as u8;
                    single_mode_mv(&near0, &stack, (precision, false), &block, state)
                })
                .collect(),
            new_bases: (0..drls)
                .map(|idx| {
                    new0.ref_mv_idx = idx as u8;
                    single_mode_mv(&new0, &stack, (precision, false), &block, state)
                })
                .collect(),
            stack: stack.candidates().collect(),
        })
    }

    /// Resolves the motion vectors of `motion` at `frontier` for the next
    /// [`Self::predict`] of the leaf.
    pub(crate) fn resolve_mvs(
        &mut self,
        frontier: &DecodeBlockFrontier,
        motion: EncoderMotion,
    ) -> Result<[MotionVector; 2]> {
        let resolved = self.resolve_placed(frontier, motion)?;
        let mvs = resolved.2;
        let key = (frontier.r, frontier.c, block_size4(frontier), motion);
        self.last_resolved = Some((key, resolved));
        Ok(mvs)
    }

    /// Resolves `motion` at `frontier` for the next [`Self::predict`] and
    /// returns the key of its luma prediction; `None` for a prediction that
    /// reads the samples around the block.
    pub(crate) fn score_key(
        &mut self,
        frontier: &DecodeBlockFrontier,
        motion: EncoderMotion,
    ) -> Result<Option<ScoreKey>> {
        self.resolve_mvs(frontier, motion)?;
        let resolved = self.last_resolved.as_ref();
        Ok(resolved.and_then(|((r, c, size, _), (refine, placed, _))| {
            let block = &placed.block;
            (block.interintra.is_none() && !block.bawp.enabled).then_some(ScoreKey {
                at: (*r, *c, *size),
                refs: (block.ref_frame0, block.ref_frame1),
                mvs: [block.mv, block.mv1],
                interp: block.interp,
                warp_params: placed.warp_params,
                blend: block.compound_blend,
                optflow_distances: block.optflow_distances,
                refine: *refine,
            })
        }))
    }

    /// The luma SATD kept for `key`, in place of the next [`Self::predict`].
    pub(crate) fn score(&mut self, key: &ScoreKey) -> Option<u64> {
        let (known, satd) = self.scores.get(key.place())?.as_ref()?;
        if known != key {
            return None;
        }
        self.last_resolved = None;
        Some(*satd)
    }

    /// Keeps the luma SATD `satd` for `key` in place of the one there.
    pub(crate) fn keep_score(&mut self, key: ScoreKey, satd: u64) {
        self.scores.resize_with(1 << SCORE_BITS, || None);
        let place = key.place();
        self.scores[place] = Some((key, satd));
    }

    fn resolve_placed(
        &mut self,
        frontier: &DecodeBlockFrontier,
        motion: EncoderMotion,
    ) -> Result<ResolvedPlacement> {
        let (block, syntax, parsed) = self.inter_syntax(frontier, motion, true)?;
        let refine = refinemv_flags(&syntax.motion);
        let mut resolved = self.resolve_motion(&block, &syntax)?;
        predict_by_translation_under_integer_mv(&syntax, &self.core, &mut resolved);
        let placed = self.placed(frontier, &syntax, parsed, &resolved);
        Ok((refine, placed, resolved.mv))
    }

    /// Predicts `frontier` with `motion` into `samples` (§ 7.11.3) and
    /// returns its motion vectors.
    pub(crate) fn predict(
        &mut self,
        frontier: &DecodeBlockFrontier,
        motion: EncoderMotion,
        samples: &mut Samples,
        block_state: (&TileBlockDecodedState, bool),
    ) -> Result<[MotionVector; 2]> {
        let key = (frontier.r, frontier.c, block_size4(frontier), motion);
        let (refine, mut placed, mvs) = match self.last_resolved.take() {
            Some((resolved_for, resolved)) if resolved_for == key => resolved,
            _ => self.resolve_placed(frontier, motion)?,
        };
        if self.luma_only {
            placed.predict_chroma = false;
            placed.interintra_chroma = false;
        }
        let lists = (&self.ref_frame_idx[..], &self.ref_facts);
        if is_tip(motion) {
            let mut records = core::mem::take(&mut self.tip_trial_records);
            records.clear();
            let predicted = self.tip_motion(&placed, samples, &mut records, true);
            self.tip_trial_records = records;
            predicted?;
        } else if placed.block.interintra.is_some() || placed.block.bawp.enabled {
            samples.predict_inter_blend(&placed, lists, block_state)?;
        } else if refine.0 || placed.block.optflow_distances.is_some() {
            let units = &mut self.refined;
            samples.predict_refined(&placed, lists, refine, units, true)?;
        } else {
            samples.predict_inter(&placed, lists)?;
        }
        Ok(mvs)
    }

    /// Adds `residual` to the predicted `samples` of its leaf; an IntraBC
    /// block (`use_intrabc`) transforms without DDT.
    pub(crate) fn add_residual(
        &self,
        residual: &EncoderInterResidual,
        use_intrabc: bool,
        samples: &mut Samples,
    ) -> Result<()> {
        if residual.is_empty() || residual.coeffs.is_empty() {
            return Ok(());
        }
        let use_ddt = self.sequence.transform_quant_entropy.enable_inter_ddt && !use_intrabc;
        samples.add_inter_residual(&residual.blocks, &residual.coeffs, self.qindex, use_ddt)
    }

    /// Publishes a coded inter leaf: its flags, then its § 7.12 resolution.
    /// Returns the motion vectors the decoder resolves.
    pub(crate) fn publish(
        &mut self,
        frontier: &DecodeBlockFrontier,
        motion: EncoderMotion,
        skip: bool,
        samples: &mut Samples,
    ) -> Result<[MotionVector; 2]> {
        self.last_resolved = None;
        self.clear_leaf_caches();
        let (block, syntax, parsed) = self.inter_syntax(frontier, motion, skip)?;
        let leaf = self.grid.record_flags(
            block.mi_row,
            block.mi_col,
            block.bw4,
            block.bh4,
            syntax.flag_syntax(block.ref_frame0),
        );
        let resolved = self.with_resolution_state(&block, |state| {
            resolve_inter_block(&block, &syntax, leaf, state)
        })?;
        let refined = match syntax.motion {
            InterMotionSyntax::Compound(compound)
                if compound.use_refinemv || compound.use_optflow =>
            {
                Some(compound)
            }
            _ => None,
        };
        let wedge = matches!(syntax.motion, InterMotionSyntax::Compound(_))
            && matches!(syntax.blend, mc::CompoundBlend::Wedge { .. });
        if is_tip(motion) {
            let placed = self.placed(frontier, &syntax, parsed, &resolved);
            let mut records = core::mem::take(&mut self.tip_records);
            let derived = self.tip_motion(&placed, samples, &mut records, false);
            self.tip_records = records;
            derived?;
        } else if refined.is_some() || wedge {
            let placed = self.placed(frontier, &syntax, parsed, &resolved);
            let units = if let Some(compound) = refined {
                if !compound.use_refinemv && placed.block.optflow_distances.is_none() {
                    return Ok(resolved.mv);
                }
                let flags = (compound.use_refinemv, compound.refinemv_switchable);
                let lists = (&self.ref_frame_idx[..], &self.ref_facts);
                samples.predict_refined(&placed, lists, flags, &mut self.refined, false)?;
                Some(&self.refined)
            } else {
                None
            };
            compound_path::append_temporal_motion(
                samples.backend(),
                &mut self.tip_records,
                &self.ref_facts,
                &placed,
                units,
            )?;
        }
        Ok(resolved.mv)
    }

    /// Whether a TIP block of `n4w` by `n4h` 4x4 units predicts in units of
    /// 16x16, not 8x8, samples (§ 7.13.3.1).
    pub(super) fn tip_16x16_units(&self, n4w: usize, n4h: usize) -> bool {
        tip::reference_uses_16x16_units(n4w, n4h, self.sequence.inter.enable_tip_refinemv)
    }

    /// The decoder's § 7.11.3 TIP motion of `placed`, whose unit records it
    /// appends to `records`; with `predict`, also its prediction into
    /// `samples`.
    fn tip_motion(
        &mut self,
        placed: &PlacedInterBlock,
        samples: &mut Samples,
        records: &mut Vec<TemporalMotionBlock>,
        predict: bool,
    ) -> Result<()> {
        let (Some(temporal), Some(pair)) = (self.temporal.as_deref(), self.tip_ref_pair) else {
            return Err(DecodeHeaderStateError::InvalidInterTemporalMotionState.into());
        };
        let plan = tip::TipFramePlan::new(
            samples.info(),
            temporal,
            &self.sequence,
            &self.core,
            &self.ref_frame_idx,
            samples.reference_metadata(),
        )?;
        let lists = (&self.ref_frame_idx[..], &self.ref_facts);
        let tip_scratch = self.tip_scratch.get_or_insert_with(Default::default);
        let output = (&mut **tip_scratch, records);
        samples.predict_tip(placed, lists, (&plan, temporal, pair), output, predict)
    }

    /// The decoder's § 7.12 motion of `syntax`, not published.
    fn resolve_motion(
        &mut self,
        block: &MvBlockContext,
        syntax: &InterBlockSyntax,
    ) -> Result<ResolvedInterBlock> {
        let resolved = match &syntax.motion {
            InterMotionSyntax::Single(single) if single.mode != SINGLE_MODE_GLOBALMV => {
                let stack = self.list_stack(block, (single.tip_ref, single.use_temporal_first));
                let precision = (syntax.precision, syntax.use_amvd);
                let mv = self.with_resolution_state(block, |state| {
                    single_mode_mv(single, &stack, precision, block, state)
                });
                Ok(ResolvedInterBlock {
                    mv: [mv, MotionVector::ZERO],
                    warp_params: [None, None],
                    blend: syntax.blend,
                })
            }
            InterMotionSyntax::Single(single) => Ok(self.with_resolution_state(block, |state| {
                resolve_single(block, syntax, single, state)
            })),
            InterMotionSyntax::Compound(compound) => {
                let candidate = if compound.y_mode == CompoundMode::GlobalGlobal {
                    CompoundMvCandidate::from_lists([MotionVector::ZERO; 2])
                } else {
                    self.compound_candidate(block, compound)
                };
                self.with_resolution_state(block, |state| {
                    compound_motion(block, syntax, compound, || candidate, state)
                })
            }
            InterMotionSyntax::Warp(warp) => {
                let listed = !matches!(warp.source, WarpModelSource::Candidate);
                let stack =
                    listed.then(|| self.list_stack(block, (false, warp.use_temporal_first)));
                self.with_resolution_state(block, |state| {
                    let need = usize::from(warp.ref_mv_idx);
                    let search =
                        || single_mv_stack(block, false, warp.use_temporal_first, state, need);
                    warp_motion(block, syntax, warp, || stack.unwrap_or_else(search), state)
                })
            }
            InterMotionSyntax::Bru => Ok(ResolvedInterBlock {
                mv: [MotionVector::ZERO, MotionVector::ZERO],
                warp_params: [None, None],
                blend: syntax.blend,
            }),
        }?;
        #[cfg(test)]
        {
            let decoded = self.with_resolution_state(block, |state| match &syntax.motion {
                InterMotionSyntax::Single(s) => Ok(resolve_single(block, syntax, s, state)),
                InterMotionSyntax::Compound(c) => {
                    let candidate = || resolve::compound_candidate(block, c, state);
                    compound_motion(block, syntax, c, candidate, state)
                }
                InterMotionSyntax::Warp(w) => {
                    let need = usize::from(w.ref_mv_idx);
                    let stack = || single_mv_stack(block, false, w.use_temporal_first, state, need);
                    warp_motion(block, syntax, w, stack, state)
                }
                InterMotionSyntax::Bru => Ok(ResolvedInterBlock { ..resolved }),
            })?;
            let read = |r: &ResolvedInterBlock| (r.mv, r.warp_params, r.blend);
            assert_eq!(read(&resolved), read(&decoded), "{block:?}: a kept stack");
        }
        Ok(resolved)
    }

    /// The resolution state of a leaf at `block`, with the banks reset for it
    /// as the resolve pass does.
    fn with_resolution_state<R>(
        &mut self,
        block: &MvBlockContext,
        apply: impl FnOnce(&mut MvResolutionState<'_>) -> R,
    ) -> R {
        self.reset_banks(block);
        let temporal = self.temporal.as_deref().map(TemporalMvContext::view);
        let mut state = MvResolutionState::new(
            &mut self.grid,
            &mut self.ref_mv_bank,
            &mut self.warp_bank,
            &self.core,
            temporal.as_ref(),
            OrderHintMvContext::new(
                self.current_order_hint,
                &self.order_hints,
                self.restricted_refs,
            ),
            self.drl_reorder,
            self.max_drl_bits_minus_1,
            self.precision,
            ByteOffset::new(0),
            self.sb_h4,
            self.mi_rows,
            self.mi_cols,
        );
        apply(&mut state)
    }

    /// Resets the banks for a leaf at `block` as the resolve pass does.
    fn reset_banks(&mut self, block: &MvBlockContext) {
        let (sb_h4, inter_frame) = (self.bank_sb_h4(), !self.is_intra_frame);
        if let Some(bank) = &mut self.ref_mv_bank {
            bank.reset_for_leaf(&self.grid, block.mi_row, block.mi_col, sb_h4, inter_frame);
        }
        self.warp_bank
            .reset_for_leaf(&self.grid, block.mi_row, block.mi_col, self.sb_h4);
    }

    /// The frame's `bru_ref` list index when `use_bru == 1`, else `None`.
    pub(crate) fn bru_ref(&self) -> Option<i8> {
        self.core
            .inter
            .as_ref()
            .filter(|inter| inter.use_bru == Some(true))
            .and_then(|inter| inter.bru_ref)
            .and_then(|bru_ref| i8::try_from(bru_ref).ok())
    }

    /// The § 7.22 motion records of the published leaves, in coding order,
    /// which the decoder stores into the frame's motion field. A
    /// single-reference block stores a warp model only as a warp block, and
    /// a warp block of a `force_integer_mv` frame stores its translation
    /// (§ 7.13.3.14). A global list of a compound block stores the global
    /// model, as `is_global_mv_cand` does for each list (§ 7.22).
    pub(crate) fn temporal_records(
        &self,
        backend: splot_core::simd::SimdBackend,
    ) -> Vec<TemporalMotionBlock> {
        if self.is_intra_frame {
            return Vec::new();
        }
        let integer_mv = effective_force_integer_mv(&self.core);
        let mut unit_leaves: Vec<(usize, usize)> = self
            .tip_records
            .iter()
            .map(TemporalMotionBlock::origin8)
            .collect();
        unit_leaves.sort_unstable();
        let mut records = Vec::new();
        for ((r, c, n4w, n4h), refs, mvs, splat, global) in grid_published_leaves(&self.grid) {
            let rect = [r, c, n4w, n4h];
            let Some((ref_frame0, ref_frame1)) = refs else {
                records.push(TemporalMotionBlock::clear(rect));
                continue;
            };
            if ref_frame0 == TIP_REF_FRAME || unit_leaves.binary_search(&(r >> 1, c >> 1)).is_ok() {
                continue;
            }
            let global_warp = |r| global_motion_warp(&self.core, r, integer_mv, n4w, n4h);
            let warp = match (ref_frame1, global) {
                (None, [true, _]) => [global_warp(ref_frame0), None],
                (None, _) if integer_mv => [None, None],
                (Some(ref_frame1), [true, _] | [_, true]) => {
                    [ref_frame0, ref_frame1].map(global_warp)
                }
                _ => splat,
            };
            let refs = self.ref_facts.temporal_refs([Some(ref_frame0), ref_frame1]);
            TemporalMotionBlock::append(backend, &mut records, rect, refs, mvs, warp);
        }
        records.extend_from_slice(&self.tip_records);
        records
    }

    /// The parse record of `motion` at `frontier` coded with `skip_txfm = skip`:
    /// its block, its syntax and its block before resolution.
    pub(super) fn inter_syntax(
        &self,
        frontier: &DecodeBlockFrontier,
        motion: EncoderMotion,
        skip: bool,
    ) -> Result<(MvBlockContext, InterBlockSyntax, InterBlock)> {
        let block = self.block(frontier, motion.refs());
        let mut blend = mc::CompoundBlend::default();
        let mut refinement = CompoundRefinement::default();
        let (syntax, optflow_distances) = match motion {
            EncoderMotion::Single(single) => {
                (InterMotionSyntax::Single(self.single_syntax(single)), None)
            }
            EncoderMotion::Warp(warp) => (
                InterMotionSyntax::Warp(self.warp_syntax(&block, warp)?),
                None,
            ),
            EncoderMotion::Compound(compound) => {
                let syntax;
                refinement = self.compound_refinement(frontier, compound)?;
                (syntax, blend) = self.compound_syntax(&refinement, compound)?;
                let distances = compound_path::compound_optflow_distances(
                    &self.ref_facts,
                    block.ref_frame0,
                    &syntax,
                )?;
                (InterMotionSyntax::Compound(syntax), distances)
            }
            EncoderMotion::Bru { .. } => (InterMotionSyntax::Bru, None),
        };
        let interp = self.interp_filter(frontier, motion, &refinement)?.0;
        let parsed = InterBlock {
            bawp: match motion {
                EncoderMotion::Single(single) => self.bawp_syntax(frontier, single)?,
                EncoderMotion::Compound(_) | EncoderMotion::Warp(_) | EncoderMotion::Bru { .. } => {
                    BawpSyntax::default()
                }
            },
            interintra: match motion {
                EncoderMotion::Single(single) => single.interintra,
                EncoderMotion::Warp(warp) => warp.interintra,
                EncoderMotion::Compound(_) | EncoderMotion::Bru { .. } => None,
            },
            optflow_distances,
            compound_blend: blend,
            ref_frame0: block.ref_frame0,
            ref_frame1: block.ref_frame1,
            mv: MotionVector::ZERO,
            mv1: MotionVector::ZERO,
            interp,
            residual: None,
        };
        let syntax = InterBlockSyntax {
            motion: syntax,
            interp,
            precision: self.block_precision(motion),
            skip,
            use_amvd: match motion {
                EncoderMotion::Single(single) => single.use_amvd,
                EncoderMotion::Compound(compound) => compound.use_amvd,
                EncoderMotion::Warp(_) | EncoderMotion::Bru { .. } => false,
            },
            tip_size_16x16: matches!(motion, EncoderMotion::Single(single) if single.tip)
                && self.tip_16x16_units(block.bw4, block.bh4),
            blend,
        };
        Ok((block, syntax, parsed))
    }

    /// Publishes an intra leaf of an inter frame as the parse and resolve
    /// passes do: its flags, then zero motion.
    pub(crate) fn publish_intra(&mut self, frontier: &DecodeBlockFrontier) {
        if frontier.is_chroma_part() {
            return;
        }
        self.clear_leaf_caches();
        let block = self.block(frontier, (SINGLE_REF_FRAME0, None));
        self.grid.record_flags(
            block.mi_row,
            block.mi_col,
            block.bw4,
            block.bh4,
            NeighbourFlagSyntax {
                interp_filter: interp_filter_no_neighbour_ctx(false) as u8,
                precision: BlockPrecisionRecord::explicit(self.precision),
                ..NON_INTER_FLAG_SYNTAX
            },
        );
        self.reset_banks(&block);
        self.grid.record_motion(
            block.mi_row,
            block.mi_col,
            block.bw4,
            block.bh4,
            ZERO_NEIGHBOUR_MOTION_VALUES,
        );
        let sb_h4 = self.bank_sb_h4();
        if let Some(bank) = &mut self.ref_mv_bank {
            bank.update_count_for_non_inter(
                block.mi_row,
                block.mi_col,
                block.bw4,
                block.bh4,
                sb_h4,
            );
        }
    }

    /// The references of the frame, as [`Samples`] reads them.
    pub(crate) fn lists(&self) -> Lists<'_> {
        (&self.ref_frame_idx, &self.ref_facts)
    }

    /// Records the deblocking and restoration facts of a coded inter leaf.
    pub(crate) fn record_filters(
        &self,
        frontier: &DecodeBlockFrontier,
        (motion, residual): (EncoderMotion, Option<&EncoderInterResidual>),
        (deblock, chroma, tx_skip): (
            &mut Vec<splot_decode::codec_shared::filters::deblock::DeblockBlock>,
            &mut splot_decode::codec_shared::filters::deblock::ChromaDeblockRecords,
            &mut Vec<
                splot_decode::codec_shared::filters::wienerns_lr::WienerNsLrTxSkipTransformRecord,
            >,
        ),
    ) -> Result<()> {
        let (n4w, n4h) = block_size4(frontier);
        let (blocks, range) = residual.map_or((&[][..], None), |residual| {
            (residual.blocks.as_slice(), Some(residual.range()))
        });
        let sub_pu_size = match motion {
            EncoderMotion::Single(single) if single.tip => {
                let units16 = self.tip_16x16_units(n4w, n4h);
                Some(
                    splot_decode::codec_shared::filters::deblock::DeblockSubPuSize::square(
                        if units16 { 16 } else { 8 },
                    ),
                )
            }
            EncoderMotion::Single(_) | EncoderMotion::Warp(_) | EncoderMotion::Bru { .. } => None,
            EncoderMotion::Compound(compound) => {
                let refinement = self.compound_refinement(frontier, compound)?;
                compound_path::compound_deblock_sub_pu_size(
                    refinement.use_optflow,
                    refinement.use_refinemv(),
                    n4w * MI_SIZE,
                    n4h * MI_SIZE,
                )
            }
        };
        record_inter_deblock_leaf(
            frontier,
            range.as_ref(),
            sub_pu_size,
            self.qindex,
            false,
            (deblock, chroma, tx_skip),
            splot_decode::codec_shared::filters::wienerns_lr::FilterRecordNeeds::ALL,
            self.chroma,
            blocks,
        )
    }

    /// Clears the coefficient contexts a skipped leaf covers (§ 5.20.4).
    pub(crate) fn reset_skip_contexts(
        &self,
        frontier: &DecodeBlockFrontier,
        coeff_ctx: &mut TileCoeffContextState,
    ) -> Result<()> {
        let (n4w, n4h) = block_size4(frontier);
        residual::reset_inter_skip_coeff_contexts(
            coeff_ctx,
            frontier,
            n4w,
            n4h,
            block_chroma_subsampling(self.chroma),
        )
    }

    fn block(
        &self,
        frontier: &DecodeBlockFrontier,
        (ref_frame0, ref_frame1): (i8, Option<i8>),
    ) -> MvBlockContext {
        let (bw4, bh4) = block_size4(frontier);
        MvBlockContext {
            mi_row: frontier.r,
            mi_col: frontier.c,
            bw4,
            bh4,
            sb_h4: self.sb_h4,
            ref_frame0,
            ref_frame1,
            mi_rows: self.mi_rows,
            mi_cols: self.mi_cols,
        }
    }

    fn single_syntax(&self, motion: EncoderSingleMotion) -> SingleMotionSyntax {
        SingleMotionSyntax {
            mode: motion.mode,
            tip_ref: motion.tip,
            ref_mv_idx: motion.ref_mv_idx as u8,
            mvd: motion.mvd,
            use_temporal_first: !motion.tip && self.temporal_first(motion.ref_frame),
        }
    }

    /// The single-reference temporal-first priority of list reference `ref_frame`.
    fn temporal_first(&self, ref_frame: i8) -> bool {
        self.temporal_first && self.ref_facts.temporal_near(ref_frame)
    }

    /// The block `parsed` of `syntax`, resolved to `resolved`, placed at
    /// `frontier`.
    fn placed(
        &self,
        frontier: &DecodeBlockFrontier,
        syntax: &InterBlockSyntax,
        mut parsed: InterBlock,
        resolved: &ResolvedInterBlock,
    ) -> PlacedInterBlock {
        resolved.apply(&mut parsed);
        let mut placed = prediction::placed_inter_block_at(
            frontier,
            self.tile_start,
            block_size4(frontier),
            self.chroma != ChromaFormatIdc::Monochrome,
            parsed,
            resolved.warp_params,
        );
        if matches!(syntax.motion, InterMotionSyntax::Compound(_)) {
            placed.interintra_chroma = false;
        }
        placed
    }
}

/// The § 7.9 projected motion field of frame `core` of `sequence` over
/// `reference`, which every tile of the frame shares; `None` without
/// `use_ref_frame_mvs`.
pub(crate) fn encoder_temporal_context(
    backend: splot_core::simd::SimdBackend,
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    reference: &ReferenceMetadata,
    bit_depth: BitDepth,
) -> Result<Option<Arc<TemporalMvContext>>> {
    if !frame_uses_temporal_mvs(core) {
        return Ok(None);
    }
    let geometry = FrameDecodeGeometry::new(core, sequence, bit_depth, false)?;
    let ref_frame_idx = core
        .inter
        .as_ref()
        .map_or(&[][..], |inter| &inter.ref_frame_idx[..]);
    let hints = reference_order_hints(ref_frame_idx, &reference.header_state);
    let (mi_rows, mi_cols) = geometry.mi_dimensions();
    let prelude = TemporalPrelude {
        geometry,
        motion_layout: MotionFieldLayout::new(mi_rows, mi_cols, geometry.sb_h4())
            .ok_or(DecodeHeaderStateError::InvalidInterTemporalMotionState)?,
        current_order_hint: core.display_order_hint().unwrap_or(0),
        config: temporal_projection_config(sequence, core, geometry),
        expected_tip_pair: derived_tip_reference_pair(core, &hints),
    };
    let mut context = TemporalMvContext::empty();
    prelude.run(backend, &mut context, core, ref_frame_idx, reference)?;
    Ok(Some(Arc::new(context)))
}

/// The § 7.22 motion field the decoder stores for frame `core` of `sequence`,
/// coded over `reference`, whose tiles published `records`.
pub(crate) fn encoder_motion_field<'a>(
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    reference: &ReferenceMetadata,
    bit_depth: BitDepth,
    records: impl IntoIterator<Item = &'a [TemporalMotionBlock]>,
) -> Result<MotionFieldHandle> {
    let intra = core.frame_is_intra == Some(true);
    let geometry = FrameDecodeGeometry::new(core, sequence, bit_depth, intra)?;
    let ref_frame_idx = core
        .inter
        .as_ref()
        .map_or(&[][..], |inter| &inter.ref_frame_idx[..]);
    let hints = reference_order_hints(ref_frame_idx, &reference.header_state);
    let mut field = geometry.new_motion_field(&hints, None).ok_or_else(|| {
        DecodeError::from(splot_recon::ReconError::WorkspaceAllocationFailed {
            plane: splot_recon::PlaneId::Y,
            context: "encoder motion field",
        })
    })?;
    for records in records {
        field.record_blocks(records);
    }
    Ok(MotionFieldHandle::settled(field))
}

impl EncoderInterResidual {
    /// Empties the residual for another leaf.
    pub(crate) fn clear(&mut self) {
        self.blocks.clear();
        self.coeffs.clear();
    }

    /// Whether no transform block is held.
    pub(crate) fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Appends one transform block whose row-major adjusted `levels` code `eob`
    /// coefficients with `tx_type`, `Lossless` when `lossless`.
    pub(crate) fn push(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        (plane, x, y, tx_size): (usize, usize, usize, usize),
        levels: &[i32],
        eob: usize,
        (tx_type, use_tcq, lossless): (usize, bool, bool),
        (intra_ist, cctx): (Option<IntraIstSyntax>, u8),
    ) -> Result<()> {
        let plane = [ReconPlaneId::Y, ReconPlaneId::U, ReconPlaneId::V]
            .get(plane)
            .copied()
            .ok_or(DecodeHeaderStateError::InvalidInterResidualCoefficientState)?;
        let coded = if eob == 1 && levels[0] != 0 {
            32.min(levels.len())
        } else {
            crate::kernels::rdoq::coded_len(backend, levels, eob)
        };
        let tool = if cctx != 0 {
            TransformTool::Cctx(cctx)
        } else {
            intra_ist.map_or(TransformTool::None, TransformTool::Ist)
        };
        let start = self.coeffs.len();
        let coeffs = LumaCoeffBlock {
            eob: eob as u16,
            quant_start: start as u32,
            quant_len: coded as u16,
            zero_tail: (levels.len() - coded) as u16,
            ..LumaCoeffBlock::new(tx_type, lossless, use_tcq, false, tool)
        };
        push_inter_residual_block(
            &mut self.blocks,
            plane,
            x / MI_SIZE,
            y / MI_SIZE,
            tx_size,
            coeffs,
        )?;
        self.coeffs.extend_from_slice(&levels[..coded]);
        Ok(())
    }

    /// Links every `cctx != 0` U block in `blocks` to its matching V partner
    /// for joint cross-chroma reconstruction.
    pub(crate) fn link_cctx_pairs(&mut self, blocks: &[super::TransformBlock]) -> Result<()> {
        for (u_index, u) in blocks.iter().enumerate() {
            if u.plane != 1 || u.cctx == 0 {
                continue;
            }
            let v_index = crate::tile_writer::chroma_partner(blocks, u)
                .filter(|&v| v > u_index)
                .ok_or(DecodeHeaderStateError::MissingInterResidualCctxPair)?;
            record_inter_residual_chroma_pair(&mut self.blocks, u_index, v_index)?;
        }
        Ok(())
    }

    pub(crate) fn is_cctx_partner(
        blocks: &[super::TransformBlock],
        tx: &super::TransformBlock,
    ) -> bool {
        tx.plane == 2
            && blocks.iter().any(|u| {
                u.plane == 1 && u.cctx != 0 && (u.x, u.y, u.tx_size) == (tx.x, tx.y, tx.tx_size)
            })
    }

    fn range(&self) -> InterResidual {
        InterResidual::new(0..self.blocks.len())
    }
}

/// The `chroma_inter_tx_type` the decoder reads for the chroma transform at
/// plane position `(x, y)` of `frontier`, after the luma transforms `luma`,
/// each `(x, y, tx_size, tx_type)` in luma samples; with `current_block`
/// the type of the block's first luma transform (the lossless rule of
/// § 5.20.7.29 for an intra frame or a chroma reference in another block).
pub(crate) fn chroma_inter_tx_type(
    frontier: &DecodeBlockFrontier,
    chroma: ChromaFormatIdc,
    luma: impl IntoIterator<Item = (usize, usize, usize, usize)>,
    at: (usize, usize),
    current_block: bool,
) -> Result<usize> {
    let read = (at, current_block);
    LUMA_TX_TYPES.with(|cell| match cell.try_borrow_mut() {
        Ok(mut map) => chroma_tx_type_from(&mut map, frontier, chroma, luma, read),
        Err(_) => chroma_tx_type_from(
            &mut InterLumaTxTypeMap::default(),
            frontier,
            chroma,
            luma,
            read,
        ),
    })
}

std::thread_local! {
    /// The luma type map [`chroma_inter_tx_type`] builds for each chroma
    /// block, kept so its storage is reused.
    static LUMA_TX_TYPES: core::cell::RefCell<InterLumaTxTypeMap> =
        core::cell::RefCell::default();
}

/// [`chroma_inter_tx_type`] with the luma types written into `map`.
fn chroma_tx_type_from(
    map: &mut InterLumaTxTypeMap,
    frontier: &DecodeBlockFrontier,
    chroma: ChromaFormatIdc,
    luma: impl IntoIterator<Item = (usize, usize, usize, usize)>,
    ((x, y), current_block): ((usize, usize), bool),
) -> Result<usize> {
    let (n4w, n4h) = block_size4(frontier);
    map.reset(frontier.r, frontier.c, n4h, n4w)?;
    for (luma_x, luma_y, tx_size, tx_type) in luma {
        map.update(luma_y / MI_SIZE, luma_x / MI_SIZE, tx_size, tx_type)?;
    }
    Ok(map.chroma_inter_tx_type(
        frontier.r,
        frontier.c,
        y / MI_SIZE,
        x / MI_SIZE,
        chroma.subsampling(),
        current_block,
    ))
}

const fn block_size4(frontier: &DecodeBlockFrontier) -> (usize, usize) {
    (
        frontier.b_size.num_4x4_wide(),
        frontier.b_size.num_4x4_high(),
    )
}

/// `(use_refinemv, refinemv_switchable)` of `motion`.
fn refinemv_flags(motion: &InterMotionSyntax) -> (bool, bool) {
    match motion {
        InterMotionSyntax::Compound(compound) => {
            (compound.use_refinemv, compound.refinemv_switchable)
        }
        _ => (false, false),
    }
}

impl EncoderInterTile {
    /// `skip_segment_ref` (§ 5.20.7.10): the reference list index inferred by a
    /// `SEG_LVL_SKIP` or `SEG_LVL_GLOBALMV` block.
    pub(crate) const fn skip_segment_ref(&self) -> usize {
        self.skip_segment_ref
    }

    /// The `TipMode` CDF selector read by § 5.20.7.10 `read_ref_frames()` when
    /// `tip_allowed(frontier)` holds on a non-`skip_mode` block (including
    /// `SEG_LVL_SKIP` and `SEG_LVL_GLOBALMV` blocks).
    #[cold]
    #[inline(never)]
    pub(crate) fn tip_mode_selector(
        &self,
        frontier: &DecodeBlockFrontier,
    ) -> Option<TileCdfSelector> {
        self.tip_allowed(frontier).then(|| {
            let neighbour =
                block_neighbour_ctx(&self.grid, &self.block(frontier, (SINGLE_REF_FRAME0, None)));
            TileCdfSelector::TipMode {
                ctx: neighbour.tip_mode_ctx(),
            }
        })
    }
}

/// `(list_ref_idx, slot)` of the `skip_segment_ref` (§ 5.20.7.10) of inter
/// frame `core` against `reference`, or `None` when `core` has no inter reference
/// list.
#[cold]
#[inline(never)]
pub(crate) fn encoder_skip_segment_ref(
    core: &FrameHeaderCore,
    reference: &ReferenceMetadata,
) -> Option<(usize, u32)> {
    let inter = core.inter.as_ref()?;
    if inter.ref_frame_idx.is_empty() {
        return None;
    }
    let current = core.display_order_hint().unwrap_or(0);
    let list_idx = usize::try_from(skip_segment_reference(
        current,
        &inter.ref_frame_idx,
        &reference.header_state,
    ))
    .ok()?;
    let &slot = inter.ref_frame_idx.get(list_idx)?;
    Some((list_idx, slot))
}
