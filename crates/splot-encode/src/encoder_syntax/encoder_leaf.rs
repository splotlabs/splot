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
use splot_recon::{
    BitDepth, CurrentFrameSurface, CurrentFrameWorkspace,
    InterpolationFilter as ReconInterpolationFilter,
};

use splot_decode::codec_shared::prediction::inter::block::filter_records::record_inter_deblock_leaf;
use splot_decode::codec_shared::prediction::inter::block::residual::{
    InterLumaTxTypeMap, push_inter_residual_block,
};
use splot_decode::codec_shared::prediction::inter::block::resolve::{
    InterBlockSyntax, InterMotionSyntax, MvResolutionState, ResolvedInterBlock, SingleMotionSyntax,
    compound_motion, near_near_mvs, predict_by_translation_under_integer_mv, resolve_inter_block,
    resolve_single, single_mode_mv, single_mv_stack, warp_motion,
};
use splot_decode::codec_shared::prediction::inter::block::syntax::effective_force_integer_mv;
use splot_decode::codec_shared::prediction::inter::block::{
    BLOCK_8X8, BawpParseInput, CHUNK_64_N4, H_WEDGE_ANGLES, MAX_WARP_REF_CANDIDATES, MI_SIZE,
    QUAD_WEDGE_ANGLES, SINGLE_REF_FRAME0, SIZE_GROUP_LOOKUP, TemporalPrelude,
    WARP_DELTA_NUM_SYMBOLS_LOW, WEDGE_0, WEDGE_90, WEDGE_USED_BY_BSIZE, bawp_signal_allowed,
    block_chroma_subsampling, compound_path, derived_tip_reference_pair, explicit_bawp_context,
    frame_mv_precision, frame_temporal_first, frame_uses_temporal_mvs, global_motion_warp,
    inter_skip_txfm_ctx, interintra, interp_filter_no_neighbour_ctx, intrabc as decode_intrabc,
    is_comp_ref_allowed, prediction, residual, resolve, sequence_drl_reorder,
    single_inter_needs_interp_filter, skip_segment_reference, temporal_projection_config,
    tile_neighbour_availability, tip,
};
use splot_decode::codec_shared::prediction::inter::compound::CompoundMode;
use splot_decode::codec_shared::prediction::inter::find_mv_stack::{
    ALL_CANDIDATES, BlockNeighbourContext, BlockPrecisionRecord, INTRABC_REF_FRAME, LeafRecord,
    ModeContext, MotionMode, MvBlockContext, MvStack, NON_INTER_FLAG_SYNTAX, NeighbourFlagSyntax,
    NeighbourGridMode, NeighbourMvGrid, OrderHintMvContext, RefMvBank, TIP_REF_FRAME,
    TemporalMotionBlock, TemporalMvContext, WarpParamBank, ZERO_NEIGHBOUR_MOTION_VALUES,
    block_neighbour_ctx, find_mode_ctx_with_tip, ref_count_ctx, reference_order_hints,
    restricted_reference_mask,
};
use splot_decode::codec_shared::prediction::inter::read_mv::MvReadConfig;
use splot_decode::codec_shared::prediction::inter::{
    BawpSyntax, FrameDecodeGeometry, InterBlock, InterIntraPrediction, InterReferenceState,
    InterResidual, InterResidualBlock, MotionFieldHandle, MotionFieldLayout, MotionVector,
    PlacedInterBlock, ReferenceMetadata, RowReferences, SINGLE_MODE_GLOBALMV, SINGLE_MODE_NEARMV,
    SINGLE_MODE_NEWMV, add_inter_residual_u16, hold_reference_slot, hold_row_references, mc,
};
use splot_decode::codec_shared::tile::{SbRowWindow, frame_superblock_h4};
use splot_decode::codec_shared::tile_payload::{
    DecodeBlockFrontier, IntraIstSyntax, LumaCoeffBlock, TileBlockDecodedState, TileCdfSelector,
    TileCoeffContextState, TransformTool,
};
pub use splot_decode::encoder_syntax::Bawp;
use splot_decode::error::{DecodeError, DecodeHeaderStateError, Result};

use super::SingleMvs;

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
) -> GridCheckpoint {
    let mut cells = Vec::new();
    let footprint = grid.raw_footprint(r, c, n4w, n4h);
    let planes = grid.planes();
    if let Some((rows, cols)) = &footprint {
        for row in rows.clone() {
            if let Some(saved) = grid
                .raw_row_span(row, cols)
                .and_then(|span| planes.cells.get(span))
            {
                cells.extend_from_slice(saved);
            }
        }
    }
    let (leaves, models) = since.map_or((planes.leaves.len(), planes.models.len()), |since| {
        (since.leaves, since.models)
    });
    GridCheckpoint {
        leaves,
        models,
        appended: (
            planes.leaves.get(leaves..).unwrap_or_default().to_vec(),
            planes.models.get(models..).unwrap_or_default().to_vec(),
        ),
        footprint,
        cells,
    }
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
    reference: InterReferenceState<u16>,
    ref_frame_idx: Vec<u32>,
    ref_facts: compound_path::FrameRefFacts,
    order_hints: Vec<Option<u32>>,
    current_order_hint: u32,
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
    blend_tools: (bool, bool),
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
    interintra_scratch: interintra::InterIntraScratch<u16>,
    /// `TipFrameMode == TIP_FRAME_AS_REF` with the TIP reference pair.
    tip_ref_pair: Option<(i8, i8)>,
    /// The § 7.22 records of the published TIP leaves, which the decoder
    /// derives per TIP unit.
    tip_records: Vec<TemporalMotionBlock>,
    /// The unit records a TIP trial derives and drops, kept for reuse.
    tip_trial_records: Vec<TemporalMotionBlock>,
    tip_scratch: tip::TipReconstructScratch,
    /// The units of the refined compound leaf the facade last predicted.
    refined: mc::RefinedUnits,
    /// Whether [`Self::predict_with_refs`] leaves the chroma planes as they are.
    pub(super) luma_only: bool,
    /// Whether this tile belongs to an intra frame with `allow_intrabc`.
    is_intra_frame: bool,
    /// Cached resolution for `(r, c, b_size, motion)` from `resolve_mvs_with_refs`
    /// reused by the immediately following `predict_with_refs`.
    last_resolved: Option<LastResolvedInter>,
    /// Cached single-ref § 7.12 MV stacks for `(mi_row, mi_col, bw4, bh4, ref_frame, tip, temporal_first)`
    /// reused across `single_mvs` (e.g. ref 0 + ref 1) and `resolve_motion` until the grid mutates.
    last_single_stack: [Option<(SingleStackKey, MvStack)>; 2],
    /// The contexts [`Self::mode_ctx`] derived last, until the grid mutates.
    last_mode_ctx: Cell<Option<(MvBlockContext, (BlockNeighbourContext, ModeContext))>>,
    /// The refinement of the last compound choice, its differences and DRL
    /// indices dropped, until the grid mutates.
    last_refinement: Cell<Option<(RefinementKey, CompoundRefinement)>>,
}

type RefinementKey = (usize, usize, (usize, usize), EncoderCompoundMotion);

type SingleStackKey = (usize, usize, usize, usize, i8, bool, bool);

type LastResolvedInter = (
    (usize, usize, (usize, usize), EncoderMotion),
    (bool, bool, bool),
    PlacedInterBlock,
    [MotionVector; 2],
);

impl EncoderInterTile {
    /// The state of the tile over luma 4x4 `rows` and `cols` of the inter
    /// frame `core`, over the references in `reference`; `Err` names a tool
    /// the facade does not model.
    /// `temporal` is the [`encoder_temporal_context`] of the frame.
    pub(crate) fn new(
        sequence: &SequenceHeader,
        core: &FrameHeaderCore,
        reference: InterReferenceState<u16>,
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
            &reference,
            current_order_hint,
            ref_frame_idx.len(),
        );
        let ref_facts = compound_path::FrameRefFacts::new(
            core,
            &reference,
            &ref_frame_idx,
            ref_frame_idx.len(),
        );
        let mut tile = Self {
            ref_facts,
            grid,
            warp_bank: WarpParamBank::new(),
            ref_mv_bank: seq_inter.enable_refmvbank.then(RefMvBank::new),
            temporal,
            temporal_first,
            ref_frame_idx,
            order_hints,
            current_order_hint,
            reference,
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
            interintra_scratch: interintra::InterIntraScratch::default(),
            tip_ref_pair,
            tip_records: Vec::new(),
            tip_trial_records: Vec::new(),
            tip_scratch: tip::TipReconstructScratch::default(),
            refined: mc::RefinedUnits::default(),
            luma_only: false,
            is_intra_frame: false,
            last_resolved: None,
            last_single_stack: [None, None],
            last_mode_ctx: Cell::new(None),
            last_refinement: Cell::new(None),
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
    }

    #[inline]
    fn clear_leaf_caches(&mut self) {
        self.last_single_stack = [None, None];
        self.last_mode_ctx = Cell::new(None);
        self.last_refinement = Cell::new(None);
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

    #[inline]
    fn take_single_stack(&mut self, key: &SingleStackKey) -> Option<MvStack> {
        for slot in &mut self.last_single_stack {
            if slot.as_ref().is_some_and(|(k, _)| k == key) {
                return slot.take().map(|(_, stack)| stack);
            }
        }
        None
    }

    #[inline]
    fn store_single_stack(&mut self, key: SingleStackKey, stack: MvStack) {
        let prev = self.last_single_stack[0].take();
        self.last_single_stack = [Some((key, stack)), prev];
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
    /// older live checkpoint, it stays valid after a rollback to `since`.
    pub(crate) fn checkpoint(
        &self,
        footprint: (usize, usize, usize, usize),
        since: Option<&EncoderInterCheckpoint>,
    ) -> EncoderInterCheckpoint {
        let kept = since.map_or(self.tip_records.len(), |since| since.tip_records.0);
        EncoderInterCheckpoint {
            grid: grid_checkpoint(&self.grid, footprint, since.map(|since| &since.grid)),
            warp_bank: self.warp_bank.clone(),
            ref_mv_bank: self.ref_mv_bank.clone(),
            tip_records: (
                kept,
                self.tip_records.get(kept..).unwrap_or_default().to_vec(),
            ),
        }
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

    /// The published TIP unit records, for the debug rollback check.
    #[cfg(debug_assertions)]
    pub(crate) fn tip_records(&self) -> &[TemporalMotionBlock] {
        &self.tip_records
    }

    /// Puts a [`Self::checkpoint`] back.
    pub(crate) fn rollback(&mut self, checkpoint: &EncoderInterCheckpoint) {
        self.last_resolved = None;
        self.clear_leaf_caches();
        grid_rollback(&mut self.grid, &checkpoint.grid);
        self.warp_bank.clone_from(&checkpoint.warp_bank);
        self.ref_mv_bank.clone_from(&checkpoint.ref_mv_bank);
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

    /// The vectors the decoder resolves for each `NEAR_NEARMV` motion of
    /// `motions` at `frontier`, which share one reference pair, from one
    /// paired stack and one stack per list; `None` for a motion the block
    /// cannot code.
    pub(crate) fn near_near_vectors(
        &mut self,
        frontier: &DecodeBlockFrontier,
        coded: &[([usize; 2], EncoderCompoundMotion)],
    ) -> Vec<([usize; 2], [MotionVector; 2])> {
        let mut block = None;
        let mut syntaxes = Vec::with_capacity(coded.len());
        for &(drl, motion) in coded {
            if let Ok((parsed_block, syntax, _)) =
                self.inter_syntax(frontier, EncoderMotion::Compound(motion), true)
            {
                block.get_or_insert(parsed_block);
                syntaxes.push((drl, syntax));
            }
        }
        let Some(block) = block else {
            return Vec::new();
        };
        self.with_resolution_state(&block, |state| near_near_mvs(&block, &syntaxes, state))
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
        let key: SingleStackKey = (
            block.mi_row,
            block.mi_col,
            block.bw4,
            block.bh4,
            ref_frame,
            tip,
            temporal_first,
        );
        let cached = self.take_single_stack(&key);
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
        let (result, stack) = self.with_resolution_state(&block, |state| {
            let stack = cached.unwrap_or_else(|| {
                single_mv_stack(&block, tip, temporal_first, state, ALL_CANDIDATES)
            });
            let result = SingleMvs {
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
            };
            (result, stack)
        });
        self.store_single_stack(key, stack);
        result
    }

    /// Predicts `frontier` with `motion` into `workspace` (§ 7.11.3) and
    /// returns its motion vectors.
    pub(crate) fn predict(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        frontier: &DecodeBlockFrontier,
        motion: EncoderMotion,
        workspace: &mut CurrentFrameWorkspace<u16>,
        block_state: (&TileBlockDecodedState, bool),
    ) -> Result<[MotionVector; 2]> {
        self.predict_with_refs(backend, frontier, motion, workspace, block_state, None)
    }

    pub(crate) fn resolve_mvs_with_refs(
        &mut self,
        frontier: &DecodeBlockFrontier,
        motion: EncoderMotion,
    ) -> Result<[MotionVector; 2]> {
        let (block, syntax, parsed) = self.inter_syntax(frontier, motion, true)?;
        let refine = refinemv_flags(&syntax.motion);
        let mut resolved = self.resolve_motion(&block, &syntax)?;
        predict_by_translation_under_integer_mv(&syntax, &self.core, &mut resolved);
        let mvs = resolved.mv;
        let placed = self.placed(frontier, &syntax, parsed, &resolved);
        self.last_resolved = Some((
            (frontier.r, frontier.c, block_size4(frontier), motion),
            refine,
            placed,
            mvs,
        ));
        Ok(mvs)
    }

    pub(crate) fn predict_with_refs(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        frontier: &DecodeBlockFrontier,
        motion: EncoderMotion,
        workspace: &mut CurrentFrameWorkspace<u16>,
        (block_decoded, enable_ibp): (&TileBlockDecodedState, bool),
        cached_refs: Option<&RowReferences<'_, u16>>,
    ) -> Result<[MotionVector; 2]> {
        let cache_key = (frontier.r, frontier.c, block_size4(frontier), motion);
        let (refine, mut placed, mvs) = match self.last_resolved.take() {
            Some((key, refine, placed, mvs)) if key == cache_key => (refine, placed, mvs),
            _ => {
                let (block, syntax, parsed) = self.inter_syntax(frontier, motion, true)?;
                let refine = refinemv_flags(&syntax.motion);
                let mut resolved = self.resolve_motion(&block, &syntax)?;
                predict_by_translation_under_integer_mv(&syntax, &self.core, &mut resolved);
                let mvs = resolved.mv;
                let placed = self.placed(frontier, &syntax, parsed, &resolved);
                (refine, placed, mvs)
            }
        };
        if self.luma_only {
            placed.predict_chroma = false;
            placed.interintra_chroma = false;
        }
        if is_tip(motion) {
            let mut records = core::mem::take(&mut self.tip_trial_records);
            records.clear();
            let predicted = self.tip_motion_with_refs(
                backend,
                &placed,
                workspace,
                &mut records,
                true,
                cached_refs,
            );
            self.tip_trial_records = records;
            predicted?;
            return Ok(mvs);
        }
        if placed.block.interintra.is_some() || placed.block.bawp.enabled {
            let mut scratch = core::mem::take(&mut self.interintra_scratch);
            let local_refs;
            let row_refs = if let Some(refs) = cached_refs {
                refs
            } else {
                local_refs = self.held_references(&placed.block);
                &local_refs
            };
            let predicted = prediction::reconstruct_placed_inter_block(
                backend,
                &mut scratch,
                workspace,
                &placed,
                block_decoded,
                (&self.ref_frame_idx, row_refs),
                &self.reference,
                self.bit_depth,
                enable_ibp,
                ByteOffset::new(0),
            );
            self.interintra_scratch = scratch;
            predicted?;
            return Ok(mvs);
        }
        if refine.0 || placed.block.optflow_distances.is_some() {
            let mut units = core::mem::take(&mut self.refined);
            let predicted = self.predict_refined_with_refs(
                backend,
                &placed,
                refine,
                workspace,
                &mut units,
                true,
                cached_refs,
            );
            self.refined = units;
            predicted?;
            return Ok(mvs);
        }
        let local_refs;
        let row_refs = if let Some(refs) = cached_refs {
            refs
        } else {
            local_refs = self.held_references(&placed.block);
            &local_refs
        };
        prediction::reconstruct_pure_inter_block_u16(
            backend,
            &mut CurrentFrameSurface::Frame(workspace),
            &placed,
            (&self.ref_frame_idx, row_refs),
            &self.reference,
        )?;
        Ok(mvs)
    }

    /// Adds `residual` to the predicted samples of `frontier` in `workspace`;
    /// an IntraBC block (`use_intrabc`) transforms without DDT.
    pub(crate) fn add_residual(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        residual: &EncoderInterResidual,
        use_intrabc: bool,
        workspace: &mut CurrentFrameWorkspace<u16>,
    ) -> Result<()> {
        if residual.is_empty() || residual.coeffs.is_empty() {
            return Ok(());
        }
        add_inter_residual_u16(
            backend,
            &mut CurrentFrameSurface::Frame(workspace),
            &residual.range(),
            &residual.blocks,
            &residual.coeffs,
            self.qindex,
            true,
            self.sequence.transform_quant_entropy.enable_inter_ddt && !use_intrabc,
            self.bit_depth,
        )
    }

    /// Publishes a coded inter leaf: its flags, then its § 7.12 resolution.
    /// Returns the motion vectors the decoder resolves.
    pub(crate) fn publish(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        frontier: &DecodeBlockFrontier,
        motion: EncoderMotion,
        skip: bool,
        workspace: &mut CurrentFrameWorkspace<u16>,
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
            let derived = self.tip_motion(backend, &placed, workspace, &mut records, false);
            self.tip_records = records;
            derived?;
        } else if let Some(compound) = refined {
            let refine = (
                compound.use_refinemv,
                compound.refinemv_switchable,
                compound.use_optflow,
            );
            let placed = self.placed(frontier, &syntax, parsed, &resolved);
            if refine.0 || placed.block.optflow_distances.is_some() {
                let mut units = core::mem::take(&mut self.refined);
                let derived = self
                    .predict_refined(backend, &placed, refine, workspace, &mut units, false)
                    .and_then(|()| self.append_compound_records(backend, &placed, Some(&units)));
                self.refined = units;
                derived?;
            }
        } else if wedge {
            let placed = self.placed(frontier, &syntax, parsed, &resolved);
            self.append_compound_records(backend, &placed, None)?;
        }
        Ok(resolved.mv)
    }

    /// Appends the § 7.22 temporal records of a refined or wedge compound block.
    fn append_compound_records(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        placed: &PlacedInterBlock,
        motion: Option<&mc::RefinedUnits>,
    ) -> Result<()> {
        compound_path::append_temporal_motion(
            backend,
            &mut self.tip_records,
            &self.ref_facts,
            placed,
            motion,
        )
    }

    /// Whether a TIP block of `n4w` by `n4h` 4x4 units predicts in units of
    /// 16x16, not 8x8, samples (§ 7.13.3.1).
    pub(super) fn tip_16x16_units(&self, n4w: usize, n4h: usize) -> bool {
        tip::reference_uses_16x16_units(n4w, n4h, self.sequence.inter.enable_tip_refinemv)
    }

    /// The decoder's refined motion of the compound block `placed` with
    /// `(use_refinemv, refinemv_switchable, _)` into `units`; with `predict`,
    /// also its prediction into `workspace`.
    fn predict_refined(
        &self,
        backend: splot_core::simd::SimdBackend,
        placed: &PlacedInterBlock,
        flags: (bool, bool, bool),
        workspace: &mut CurrentFrameWorkspace<u16>,
        units: &mut mc::RefinedUnits,
        predict: bool,
    ) -> Result<()> {
        self.predict_refined_with_refs(backend, placed, flags, workspace, units, predict, None)
    }

    #[allow(clippy::too_many_arguments, reason = "borrows the state in parts")]
    fn predict_refined_with_refs(
        &self,
        backend: splot_core::simd::SimdBackend,
        placed: &PlacedInterBlock,
        (use_refinemv, switchable, _): (bool, bool, bool),
        workspace: &mut CurrentFrameWorkspace<u16>,
        units: &mut mc::RefinedUnits,
        predict: bool,
        cached_refs: Option<&RowReferences<'_, u16>>,
    ) -> Result<()> {
        let local_refs;
        let row_refs = if let Some(refs) = cached_refs {
            refs
        } else {
            local_refs = self.held_references(&placed.block);
            &local_refs
        };
        prediction::predict_refined_inter_block_u16(
            backend,
            &mut CurrentFrameSurface::Frame(workspace),
            units,
            placed,
            (use_refinemv, switchable),
            ((&self.ref_frame_idx, row_refs), &self.reference),
            predict,
        )
    }

    /// The planes of the references `block` predicts from.
    #[inline]
    pub(super) fn held_references(&self, block: &InterBlock) -> RowReferences<'_, u16> {
        hold_row_references(
            &self.reference,
            (&self.ref_frame_idx, &self.ref_facts),
            |list| list == block.ref_frame0 || Some(list) == block.ref_frame1,
        )
    }

    /// The decoder's § 7.11.3 TIP motion of `placed`, whose unit records it
    /// appends to `records`; with `predict`, also its prediction into
    /// `workspace`.
    fn tip_motion(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        placed: &PlacedInterBlock,
        workspace: &mut CurrentFrameWorkspace<u16>,
        records: &mut Vec<TemporalMotionBlock>,
        predict: bool,
    ) -> Result<()> {
        self.tip_motion_with_refs(backend, placed, workspace, records, predict, None)
    }

    fn tip_motion_with_refs(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        placed: &PlacedInterBlock,
        workspace: &mut CurrentFrameWorkspace<u16>,
        records: &mut Vec<TemporalMotionBlock>,
        predict: bool,
        cached_refs: Option<&RowReferences<'_, u16>>,
    ) -> Result<()> {
        let temporal = self
            .temporal
            .clone()
            .ok_or(DecodeHeaderStateError::InvalidInterTemporalMotionState)?;
        let mut sink = CurrentFrameSurface::Frame(workspace);
        let local_refs;
        let held = if let Some(refs) = cached_refs {
            refs
        } else {
            local_refs = hold_row_references(
                &self.reference,
                (&self.ref_frame_idx, &self.ref_facts),
                |_| true,
            );
            &local_refs
        };
        let frame = tip::TipFramePlan::new(
            sink.info(),
            &temporal,
            &self.sequence,
            &self.core,
            &self.ref_frame_idx,
            &self.reference,
        )?;
        let references = frame.row_references((&self.ref_frame_idx, held), &self.reference)?;
        tip::predict_block_u16(
            backend,
            &mut self.tip_scratch,
            &mut sink,
            records,
            predict,
            placed,
            &frame,
            &temporal,
            references,
        )
    }

    /// The decoder's § 7.12 motion of `syntax`, not published.
    fn resolve_motion(
        &mut self,
        block: &MvBlockContext,
        syntax: &InterBlockSyntax,
    ) -> Result<ResolvedInterBlock> {
        if let InterMotionSyntax::Single(single) = &syntax.motion
            && single.mode != SINGLE_MODE_GLOBALMV
        {
            let key: SingleStackKey = (
                block.mi_row,
                block.mi_col,
                block.bw4,
                block.bh4,
                block.ref_frame0,
                single.tip_ref,
                single.use_temporal_first,
            );
            let hit_slot = self
                .last_single_stack
                .iter()
                .position(|slot| slot.as_ref().is_some_and(|(k, _)| *k == key));
            if let Some(slot) = hit_slot
                && let Some((_, stack)) = self.last_single_stack[slot].take()
            {
                let mv = self.with_resolution_state(block, |state| {
                    single_mode_mv(
                        single,
                        &stack,
                        (syntax.precision, syntax.use_amvd),
                        block,
                        state,
                    )
                });
                self.store_single_stack(key, stack);
                return Ok(ResolvedInterBlock {
                    mv: [mv, MotionVector::ZERO],
                    warp_params: [None, None],
                    blend: syntax.blend,
                });
            }
        }
        self.with_resolution_state(block, |state| match &syntax.motion {
            InterMotionSyntax::Single(single) => Ok(resolve_single(block, syntax, single, state)),
            InterMotionSyntax::Compound(compound) => {
                compound_motion(block, syntax, compound, state)
            }
            InterMotionSyntax::Warp(warp) => warp_motion(block, syntax, warp, state),
            InterMotionSyntax::Bru => Ok(ResolvedInterBlock {
                mv: [MotionVector::ZERO, MotionVector::ZERO],
                warp_params: [None, None],
                blend: syntax.blend,
            }),
        })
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
                restricted_reference_mask(&self.ref_frame_idx, &self.reference.header_state),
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
            warp_params: [None, None],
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

    /// Calls `read` with the plane view and the § 7.11.3.3 parameters that
    /// predict the luma rectangle `(x, y, w, h)` from `ref_frame` with `mv`
    /// and `filter`.
    pub(crate) fn with_luma_subpel<R>(
        &self,
        ref_frame: i8,
        rect: (usize, usize, usize, usize),
        (mv, filter): (MotionVector, ReconInterpolationFilter),
        read: impl FnOnce(&splot_recon::PlaneSlice<'_, u16>, &splot_recon::SubpelPredictParams) -> R,
    ) -> Result<R> {
        let slot = self
            .ref_frame_idx
            .get(usize::try_from(ref_frame).unwrap_or(usize::MAX))
            .copied()
            .ok_or(DecodeHeaderStateError::InvalidInterReferenceMap)?;
        let held = hold_reference_slot(&self.reference, slot)?;
        let scalings = self
            .ref_facts
            .scalings(ref_frame)
            .ok_or(DecodeHeaderStateError::InvalidInterReferenceMap)?;
        let planes = held.samples(scalings);
        let (view, _, params) = mc::plane_prediction(
            self.frame_info()?,
            &planes,
            ReconPlaneId::Y,
            mc::McBlockRect::from_luma_rect(rect.0, rect.1, rect.2, rect.3),
            mv,
            filter,
            0,
            0,
            ByteOffset::new(0),
        )?;
        Ok(read(view, &params))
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

    fn frame_info(&self) -> Result<splot_recon::DecodedFrameInfo> {
        let size = self
            .core
            .frame_size
            .ok_or(DecodeHeaderStateError::InvalidBlockGeometry)?;
        let (width, height) = (size.width as usize, size.height as usize);
        let info = splot_recon::PlaneSize::new(width, height)
            .and_then(|plane| {
                splot_recon::DecodedFrameInfo::new(
                    splot_recon::OutputIndex::new(0),
                    self.bit_depth,
                    splot_recon::PixelFormat::from_av2_chroma_format_idc(self.chroma.get())?,
                    plane,
                    splot_recon::PlaneRect::new(0, 0, width, height)?,
                )
            })
            .and_then(|info| {
                info.with_storage_luma_size(splot_recon::PlaneSize::new(
                    self.mi_cols * 4,
                    self.mi_rows * 4,
                )?)
            })?;
        Ok(info)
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
        (plane, x, y, tx_size): (usize, usize, usize, usize),
        levels: &[i32],
        eob: usize,
        (tx_type, use_tcq, lossless): (usize, bool, bool),
        intra_ist: Option<IntraIstSyntax>,
    ) -> Result<()> {
        let plane = [ReconPlaneId::Y, ReconPlaneId::U, ReconPlaneId::V]
            .get(plane)
            .copied()
            .ok_or(DecodeHeaderStateError::InvalidInterResidualCoefficientState)?;
        let coded = if eob == 0 {
            0
        } else if eob == 1 && levels[0] != 0 {
            32.min(levels.len())
        } else {
            levels
                .iter()
                .rposition(|&q| q != 0)
                .map_or(0, |last| (last + 1).next_multiple_of(32).min(levels.len()))
        };
        let start = self.coeffs.len();
        let coeffs = LumaCoeffBlock {
            eob: eob as u16,
            quant_start: start as u32,
            quant_len: coded as u16,
            zero_tail: (levels.len() - coded) as u16,
            ..LumaCoeffBlock::new(
                tx_type,
                lossless,
                use_tcq,
                false,
                intra_ist.map_or(TransformTool::None, TransformTool::Ist),
            )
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

/// `(use_refinemv, refinemv_switchable, use_optflow)` of `motion`.
fn refinemv_flags(motion: &InterMotionSyntax) -> (bool, bool, bool) {
    match motion {
        InterMotionSyntax::Compound(compound) => (
            compound.use_refinemv,
            compound.refinemv_switchable,
            compound.use_optflow,
        ),
        _ => (false, false, false),
    }
}

impl EncoderInterTile {
    /// `skip_segment_ref` (§ 5.20.7.10): the reference list index inferred by a
    /// `SEG_LVL_SKIP` or `SEG_LVL_GLOBALMV` block.
    #[cold]
    #[inline(never)]
    pub(crate) fn skip_segment_ref(&self) -> usize {
        usize::try_from(skip_segment_reference(
            self.current_order_hint,
            &self.ref_frame_idx,
            &self.reference.header_state,
        ))
        .unwrap_or(0)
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
/// frame `core` against `state`, or `None` when `core` has no inter reference
/// list.
#[cold]
#[inline(never)]
pub(crate) fn encoder_skip_segment_ref(
    core: &FrameHeaderCore,
    state: &InterReferenceState<u16>,
) -> Option<(usize, u32)> {
    let inter = core.inter.as_ref()?;
    if inter.ref_frame_idx.is_empty() {
        return None;
    }
    let current = core.display_order_hint().unwrap_or(0);
    let list_idx = usize::try_from(skip_segment_reference(
        current,
        &inter.ref_frame_idx,
        &state.header_state,
    ))
    .ok()?;
    let &slot = inter.ref_frame_idx.get(list_idx)?;
    Some((list_idx, slot))
}
