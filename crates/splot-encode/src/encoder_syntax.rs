// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Encoder-facing syntax facade; not a stable API.
//!
//! [`IntraTileSyntax`] owns one tile's CDF rows, neighbour state, and
//! reconstruction, and hands an encoder the same partition rules, § 8.3.2
//! contexts, CDF rows, and prediction kernels the tile decoder uses. The encoder
//! writes each symbol into the returned row, reconstructs each transform block
//! through the facade, then publishes the coded facts back, so both sides stay
//! in step. An inter frame codes intra and single-reference inter leaves;
//! [`EncoderReferences`] keeps the decoder's reference buffer they predict from.

use core::ops::Range;
use std::sync::Arc;

use crate::frame::by_depth;
use crate::symbol_encoder::SymbolSink;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::{ChromaFormatIdc, SequenceHeader};
use splot_core::simd::SimdBackend;
use splot_core::symbol::Symbol;
use splot_recon::{
    BitDepth, DequantBlockParams, InverseTransform2dOuter, PlaneId, QmFrameLevels, QuantizerDeltas,
    TransformClass, coefficient_scan_slice, tx_class,
};

use splot_decode::codec_shared::tile_payload::cdf::block_context::{IntraYMode, uv_mode_ctx};
use splot_decode::codec_shared::tile_payload::cdf::coeff_context::{
    CoeffBaseContext, CoeffBaseSelection, CoeffBrContext, coeff_base_eob_ctx,
};
use splot_decode::codec_shared::tile_payload::cdf::{
    CoeffBaseRow, CoeffCdfSelector, FrameCdfSubset, TileCdfSelector, TileCdfSubset,
};
use splot_decode::codec_shared::tile_payload::coeff_loop::sign_symbol::{
    CoeffSignReadSource, CoeffSignSourceDeriveConfig, derive_coeff_sign_source,
};
pub(crate) use splot_decode::codec_shared::tile_payload::coeff_loop::visible_max_level;
use splot_decode::codec_shared::tile_payload::coeff_loop::{
    CoeffMaxLevelConfig, CoeffScanEntry, TX_GEOMETRY, coeff_is_low_frequency,
    derive_coeff_max_level, eob_context, tx_class_index,
};
use splot_decode::codec_shared::tile_payload::coeff_state::{
    CoeffContextUpdate, LEVEL_GRID_LEN, LEVEL_GRID_PAD, LEVEL_STRIDE, LevelGrid,
    TileCoeffContextState,
};
use splot_decode::codec_shared::tile_payload::general_intra_residual::{
    ZERO_QUANTIZER_DELTAS, block_recon_params, txb_skip_selector, txb_skip_tx_size_ctx,
};
use splot_decode::codec_shared::tile_payload::intra_joint_modes::TileIntraFactsState;
use splot_decode::codec_shared::tile_payload::mi_size_state::TileMiSizeState;
use splot_decode::codec_shared::tile_payload::partition::{
    PartitionDecisionError, PartitionSymbols, read_partition_decision,
};
use splot_decode::codec_shared::tile_payload::partition_allowed::{
    PartitionDecisionFacts, PartitionTreeType, partition_decision_facts,
};
use splot_decode::codec_shared::tile_payload::partition_traversal::{
    ChromaRefGeometry, DecodeBlockFrontier, ROOT_HAS_CHROMA, SdpPartitionState,
    TilePartitionBounds, TilePartitionCall, TilePartitionFrameFacts, call_in_frame, child_calls,
    decode_block_frontier, decode_block_part, is_intra_sdp_shared_root, partition_allowed_input,
    partition_context_error, partition_context_inputs, updated_chroma_offset, valid_subsize,
};
use splot_decode::codec_shared::tile_payload::tile_frontier::minimal_partition_frame_facts;

mod bru;
mod cctx;
mod coeff_state;
mod coeff_walk;
mod compound;
mod delta_q;
mod dpcm;
mod fsc;
mod inter;
mod intra;
mod intra_plan;
mod intrabc;
mod mv;
mod palette;
mod parity;
mod region;
mod rollback;
mod samples;
pub(crate) use samples::{ReconFrame, ReferenceLuma, Samples, Saved, front};
mod segment;
mod tcq;
mod transform;
mod user_qm;
mod warp;

pub use bru::BruMode;
pub use compound::{COMPOUND_MODES, CompoundTypes, JMVD_AMVD_SCALE_MODES, JMVD_SCALE_MODES};
pub use dpcm::Dpcm;
pub use fsc::FSC_MAX_LEVEL;
pub(crate) use inter::SharedRecon;
pub use inter::{
    AMVD_STEPS, EncoderReferences, INTERP_FILTERS, MV_PRECISION_EIGHTH_PEL, SingleMvs,
};
pub use intra::{Dip, IntraModes, Mrl};
pub(crate) use intrabc::coded_difference;
pub use intrabc::{IntrabcModes, IntrabcVectors};
pub use palette::{PALETTE_COLORS, Palette};
pub use parity::ParityHiding;
use rollback::CdfJournal;
pub use rollback::{SuperblockEdge, SyntaxSnapshot};
pub(crate) use samples::{CompoundBound, CompoundQuery, LumaRect};
pub use splot_decode::codec_shared::prediction::chroma::cfl::{CFL_FILTERS_420, CFL_FILTERS_422};
pub use splot_decode::encoder_syntax::{
    Bawp, BlockEvidenceId, BlockEvidenceTree, ChromaMode, CompoundMode, CompoundModes,
    CompoundType, INTERINTRA_MODES, InterIntra, InterMode, InterModes, InterPrediction, IntraMode,
    MAX_CFL_ALPHA, MAX_CWP_NUM, MotionVector, Partition, TxPartition, TxType, WARP_CANDIDATES,
    WARP_DELTA_HIGH_MAX, WARP_DELTA_LOW_MAX, WarpModel, WarpModes,
};
pub use tcq::{TCQ_STATES, tcq_index, tcq_next_state, tcq_quantizer};
pub(crate) use transform::only_type;
pub use transform::{IST_SETS, Ist, TX_PARTITIONS};
pub use user_qm::EncoderUserQm;
pub use warp::WarpOptions;

mod encoder_leaf;
mod filters;
mod gdf;
pub(crate) use filters::frame_workspace;
pub use filters::{
    CcsoBlockMap, CcsoGrid, CdefIndexMap, CdefSlot, FilterRecorder, LrLayout, LrSourceBlock,
    LrSymbol, LrUnit, LrUnitType, PcWienerClassMap, RestorationSources, apply_loop_filters,
    apply_loop_restoration, ccso_offset, ccso_taps, cdef_unit_grid, merge_tiles,
    pc_wiener_cell_classes,
};
pub use gdf::{GdfBlockMap, GdfFlags, GdfGrid, gdf_errors, gdf_errors_with_recorder};
/// The first tap `(dy, dx, coeff_index)` of each § 7.20.3 luma pair; the partner is `(-dy, -dx)`.
pub use splot_recon::WIENER_NS_CONFIG_Y_PAIRS;
/// The § 7.20.3 chroma taps `(dy, dx, coeff_index)`.
pub use splot_recon::{WIENER_NS_CONFIG_UV, pc_wiener_filter_set_index, pc_wiener_subclass_table};

type BoxedSource = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Error from the encoder syntax facade.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EncoderSyntaxError {
    /// The frame uses a tool the facade does not model.
    #[error("unsupported encoder syntax: {0}")]
    Unsupported(&'static str),
    /// A decoder rule rejected the request.
    #[error("{stage} failed: {source}")]
    Rule {
        /// The failing step.
        stage: &'static str,
        /// The decoder error.
        source: BoxedSource,
    },
    /// A block operation outside the samples of the tile. Unlike
    /// [`Self::Unsupported`], no search skips the candidate for it.
    #[error("tile samples: {0}")]
    Samples(&'static str),
}

fn rule<E: std::error::Error + Send + Sync + 'static>(
    stage: &'static str,
) -> impl FnOnce(E) -> EncoderSyntaxError {
    move |source| EncoderSyntaxError::Rule {
        stage,
        source: Box::new(source),
    }
}

/// Result alias of the facade.
pub type Result<T> = core::result::Result<T, EncoderSyntaxError>;

/// One `decode_partition` call (§ 5.20.3.1).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PartitionNode(TilePartitionCall, ChromaRefGeometry);

impl PartitionNode {
    /// The § 5.20.4.1 chroma reference block of the node.
    const fn chroma_ref(self) -> ChromaRefGeometry {
        self.0.chroma_ref(self.1)
    }

    /// Luma row in 4x4 units.
    #[must_use]
    pub const fn row4(self) -> usize {
        self.0.r()
    }

    /// Luma column in 4x4 units.
    #[must_use]
    pub const fn col4(self) -> usize {
        self.0.c()
    }

    /// § 9.3 block-size index.
    #[must_use]
    pub const fn block_size(self) -> usize {
        self.0.b_size.index()
    }

    /// Luma `(width, height)` in samples.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid block size.
    pub fn dimensions(self) -> Result<(usize, usize)> {
        let size = self.0.b_size;
        Ok((size.width_samples(), size.height_samples()))
    }

    /// Whether the node is in a § 5.20.3.1 `CHROMA_PART` tree.
    #[must_use]
    pub fn is_chroma_part(self) -> bool {
        self.0.tree_type() == PartitionTreeType::ChromaPart
    }

    /// The identity that block evidence gives the node in tile `tile`, in
    /// raster order; `None` for an invalid block size.
    #[must_use]
    pub fn block_id(self, tile: usize) -> Option<BlockEvidenceId> {
        BlockEvidenceId::of_call(tile, self.0)
    }
}

/// The § 5.20.3.2 partitions a node allows and the one its position implies.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PartitionOptions {
    facts: PartitionDecisionFacts,
    implied: Option<Partition>,
}

impl PartitionOptions {
    /// Whether `partition` is in the allowed set.
    #[must_use]
    pub fn allows(self, partition: Partition) -> bool {
        self.facts.allowed().contains(partition)
    }

    /// The `partition_implied` result, before the allowed-set check.
    #[must_use]
    pub const fn implied(self) -> Option<Partition> {
        self.implied
    }

    /// The single partition inferred without reading any partition symbol
    /// (§ 5.20.3.2), matching the decoder's `unread_partition()`.
    #[must_use]
    pub const fn unread(self) -> Option<Partition> {
        self.facts.unread_partition()
    }
}

/// Answers each § 5.20.3.2 partition symbol for `target` and writes it, so
/// the decoder's `read_partition` decides which symbols the target needs.
struct PartitionWriter<'a, S> {
    target: Partition,
    sink: &'a mut S,
    journal: &'a mut CdfJournal,
}

impl From<PartitionDecisionError> for EncoderSyntaxError {
    fn from(err: PartitionDecisionError) -> Self {
        rule("partition")(err)
    }
}

impl<S: SymbolSink> PartitionSymbols for PartitionWriter<'_, S> {
    type Error = EncoderSyntaxError;

    fn flag(
        &mut self,
        _syntax: &'static str,
        selector: TileCdfSelector,
        cdfs: &mut TileCdfSubset,
    ) -> core::result::Result<bool, Self::Error> {
        use Partition as P;
        let target = self.target;
        let value = match selector {
            TileCdfSelector::DoSplit { .. } => target != P::None,
            TileCdfSelector::DoSquareSplit { .. } => target == P::Split,
            TileCdfSelector::RectType { .. } => {
                matches!(target, P::Vert | P::Vert3 | P::Vert4A | P::Vert4B)
            }
            TileCdfSelector::DoExtPartition { .. } => !matches!(target, P::Horz | P::Vert),
            _ => matches!(target, P::Horz4A | P::Horz4B | P::Vert4A | P::Vert4B),
        };
        let (base, _) = cdfs.rows_span();
        let row = cdfs
            .row_mut(selector)
            .map_err(PartitionDecisionError::from)?;
        self.journal.log(base, row);
        self.sink
            .symbol(row, Symbol::new(u8::from(value)))
            .map_err(rule("partition"))?;
        Ok(value)
    }

    fn bit(&mut self) -> core::result::Result<bool, Self::Error> {
        let value = matches!(self.target, Partition::Horz4B | Partition::Vert4B);
        self.sink
            .literal(u32::from(value), 1)
            .map_err(rule("partition"))?;
        Ok(value)
    }
}

/// A `PARTITION_NONE` leaf (§ 5.20.4.1 `decode_block`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LeafBlock {
    call: TilePartitionCall,
    frontier: DecodeBlockFrontier,
}

impl LeafBlock {
    /// Luma row in 4x4 units.
    #[must_use]
    pub const fn row4(&self) -> usize {
        self.frontier.r
    }

    /// Luma column in 4x4 units.
    #[must_use]
    pub const fn col4(&self) -> usize {
        self.frontier.c
    }

    /// § 9.3 block-size index.
    #[must_use]
    pub const fn block_size(&self) -> usize {
        self.frontier.b_size.index()
    }

    /// `HasChroma`: this leaf codes the chroma planes.
    #[must_use]
    pub const fn has_chroma(&self) -> bool {
        self.frontier.has_chroma
    }

    /// Whether the leaf is in a `LUMA_PART` tree: it codes luma alone.
    #[must_use]
    pub const fn is_luma_part(&self) -> bool {
        self.frontier.is_luma_part()
    }

    /// Whether the leaf is in a `CHROMA_PART` tree: it codes the chroma
    /// mode and residual alone, over the collocated luma mode.
    #[must_use]
    pub const fn is_chroma_part(&self) -> bool {
        self.frontier.is_chroma_part()
    }

    /// Luma `(width, height)` in samples.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid block size.
    pub fn dimensions(&self) -> Result<(usize, usize)> {
        PartitionNode(self.call, self.frontier.chroma_ref_geometry()).dimensions()
    }

    /// [`PartitionNode::block_id`] of the leaf's node.
    #[must_use]
    pub fn block_id(&self, tile: usize) -> Option<BlockEvidenceId> {
        BlockEvidenceId::of_call(tile, self.call)
    }

    /// Whether `other` is the same § 5.20.4.1 `decode_block` call: the same
    /// position, size, chroma reference, tree part and region, whatever
    /// partition path reached it.
    #[must_use]
    pub fn same_block(&self, other: &Self) -> bool {
        self.frontier == other.frontier
    }
}

/// One § 5.20.7.24 transform block, in plane samples.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TransformBlock {
    /// A planned block holds the type the decoder infers: `Mode_To_Txfm` for
    /// chroma (§ 5.20.7.29), and `DCT_DCT` for luma, which may code another
    /// type. The coefficient syntax reads the scan and the contexts of this
    /// type.
    pub tx_type: TxType,
    /// Plane index (`0` luma).
    pub plane: usize,
    /// Left sample in the plane.
    pub x: usize,
    /// Top sample in the plane.
    pub y: usize,
    /// § 9.3 transform-size index.
    pub tx_size: usize,
    /// The transform covers the plane residual block.
    pub fills_block: bool,
    /// The secondary transform of an intra luma block; a planned block has none.
    pub ist: Ist,
    /// `cctx_type` of a U block, `0..=6`; a planned block codes none.
    pub cctx: u8,
}

/// The `Level` grid of one transform block (§ 5.20.7.27), in adjusted
/// coordinates, with the scan and the transform class its contexts read.
#[derive(Debug)]
pub struct CoeffLevels {
    width: usize,
    height: usize,
    level_len: usize,
    dirty_len: usize,
    level: Vec<u8>,
    quant_sign: Vec<i8>,
    sign_end: usize,
    class: TransformClass,
    scan: &'static [u16],
    hidden: bool,
    /// `tcqState` before the next level of a TCQ block.
    tcq: Option<usize>,
    nz_pos: Vec<u16>,
    nz_valid: bool,
}

impl CoeffLevels {
    /// A zero grid of `width x height` adjusted coefficients (each `4..=32`)
    /// coded with `tx_type`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid extent.
    pub fn new(width: usize, height: usize, tx_type: TxType) -> Result<Self> {
        let scan = type_scan(width, height, tx_type)?;
        let (level_len, level, quant_sign, sign_end) = Self::take_buffers(height)?;
        Ok(Self {
            width,
            height,
            level_len,
            dirty_len: 0,
            level,
            quant_sign,
            sign_end,
            class: tx_class(tx_type as usize),
            scan,
            hidden: false,
            tcq: None,
            nz_pos: Vec::with_capacity(64),
            nz_valid: false,
        })
    }

    /// A zero grid of the adjusted size and the type of `tx`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for an invalid transform size.
    pub fn for_block(tx: &TransformBlock) -> Result<Self> {
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        Self::new(1 << log2_w.min(5), 1 << log2_h.min(5), tx.tx_type)
    }

    pub(crate) fn take_cached(slot: &mut Option<Self>, tx: &TransformBlock) -> Result<Self> {
        let Some(mut grid) = slot.take() else {
            return Self::for_block(tx);
        };
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let (width, height) = (1 << log2_w.min(5), 1 << log2_h.min(5));
        grid.scan = type_scan(width, height, tx.tx_type)?;
        grid.width = width;
        grid.height = height;
        grid.level_len = LEVEL_STRIDE * (height + LEVEL_GRID_PAD);
        if grid.level.len() == LEVEL_GRID_LEN {
            if let Some(used) = grid.level.get_mut(..grid.dirty_len) {
                used.fill(0);
            }
        } else {
            grid.level.resize(LEVEL_GRID_LEN, 0);
        }
        grid.dirty_len = 0;
        grid.quant_sign.clear();
        grid.class = tx_class(tx.tx_type as usize);
        grid.hidden = false;
        grid.tcq = None;
        grid.nz_pos.clear();
        grid.nz_valid = false;
        Ok(grid)
    }

    /// The § 7.15.4 transform class of this grid.
    #[must_use]
    #[inline]
    pub const fn tx_class(&self) -> TransformClass {
        self.class
    }

    /// The § 5.20.7.30 coefficient scan, as row-major adjusted positions.
    #[must_use]
    #[inline]
    pub const fn scan(&self) -> &'static [u16] {
        self.scan
    }

    /// Codes the levels as a block that hides the parity of its scan index 0
    /// (`isHidden` of § 5.20.7.27), from [`ParityHiding::sum_abs1`].
    pub const fn set_hidden(&mut self, hidden: bool) {
        self.hidden = hidden;
    }

    /// Whether scan index `c` codes `quant >> 1`: the level whose parity the block hides.
    #[must_use]
    #[inline]
    pub const fn hides(&self, c: usize) -> bool {
        self.hidden && c == 0
    }

    /// Codes the levels as TCQ levels ([`IntraTileSyntax::uses_tcq`]) whose
    /// next level is coded in `state`; its quantizer picks the `coeff_base` rows.
    pub const fn set_tcq_state(&mut self, state: usize) {
        self.tcq = Some(state % tcq::TCQ_STATES);
    }

    /// The `tcqState` of [`Self::set_tcq_state`]; `None` for levels without TCQ.
    #[must_use]
    pub const fn tcq_state(&self) -> Option<usize> {
        self.tcq
    }

    /// The `(Level, remainder)` that code the magnitude `coded` at scan index
    /// `c` (`quant >> 1` when [`Self::hides`] `c`): `read_quant` (§ 5.20.7.28)
    /// reads the remainder once `Level` reaches `maxLevel - allowTcq`, and adds
    /// it shifted left by `allowTcq`.
    #[must_use]
    #[inline]
    pub fn split(
        &self,
        c: usize,
        coded: u32,
        is_low_frequency: bool,
        plane: usize,
    ) -> (u32, Option<u32>) {
        let tcq = u32::from(self.tcq.is_some());
        let threshold = self.max_level(c, is_low_frequency, plane) - tcq;
        if coded < threshold {
            return (coded, None);
        }
        let level = threshold + ((coded - threshold) & tcq);
        (level, Some((coded - level) >> tcq))
    }

    /// Copies the levels at scan indices `scan` from `from`, or zeroes them
    /// without `from`. The grids must have one shape.
    pub fn copy_cells(&mut self, from: Option<&Self>, scan: Range<usize>) {
        self.dirty_len = self.level_len;
        let log2_w = self.width.trailing_zeros();
        for &pos in self.scan.get(scan).unwrap_or_default() {
            let pos = usize::from(pos);
            let at = (pos >> log2_w) * LEVEL_STRIDE + (pos & ((1 << log2_w) - 1));
            if let Some(slot) = self.level.get_mut(at) {
                *slot = from
                    .and_then(|from| from.level().get(at).copied())
                    .unwrap_or(0);
            }
        }
    }

    /// The largest scan distance from a coefficient to a level its `coeff_base`
    /// or `coeff_br` context reads (§ 8.3.2): the contexts at scan index `c`
    /// read only scan indices `c + 1..=c + context_reach()`.
    #[must_use]
    pub fn context_reach(&self) -> usize {
        static REACH: std::sync::OnceLock<[[[usize; 3]; 4]; 4]> = std::sync::OnceLock::new();
        let (log2_w, log2_h) = (self.width.trailing_zeros(), self.height.trailing_zeros());
        let class = tx_class_index(self.class);
        let table = REACH.get_or_init(|| {
            core::array::from_fn(|w| {
                core::array::from_fn(|h| {
                    [TxType::DctDct, TxType::HDct, TxType::VDct]
                        .map(|tx_type| scan_reach(4 << w, 4 << h, tx_type))
                })
            })
        });
        table[(log2_w as usize).saturating_sub(2).min(3)]
            [(log2_h as usize).saturating_sub(2).min(3)][class]
    }

    /// The `(width, height)` extent of this grid in adjusted coordinates.
    #[must_use]
    #[inline]
    pub(crate) const fn extent(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// Stores `Level[row][col]`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] outside the grid.
    #[inline]
    pub fn set(&mut self, row: usize, col: usize, level: u32) -> Result<()> {
        let idx = self.grid_index(row, col, "coefficient grid")?;
        self.level[idx] = level.min(u32::from(u8::MAX)) as u8;
        if level > 0 {
            let row_end = (row + 1 + LEVEL_GRID_PAD) * LEVEL_STRIDE;
            if row_end > self.dirty_len {
                self.dirty_len = row_end.min(self.level.len());
            }
        }
        Ok(())
    }

    /// Stores `Level[row][col]` without bounds-checking when caller already validated `(row, col)`.
    #[inline]
    pub(crate) fn clear_nz(&mut self) {
        self.nz_pos.clear();
        self.nz_valid = true;
    }

    #[inline]
    pub(crate) fn push_nz(&mut self, pos: u16) {
        self.nz_pos.push(pos);
    }

    #[inline]
    pub(crate) const fn nz_valid(&self) -> bool {
        self.nz_valid
    }

    #[inline]
    pub(crate) fn nz_positions(&self) -> &[u16] {
        &self.nz_pos
    }

    #[inline]
    pub(crate) fn set_in_bounds(&mut self, row: usize, col: usize, level: u32) {
        let idx = row * LEVEL_STRIDE + col;
        self.level[idx] = level.min(u32::from(u8::MAX)) as u8;
        if level > 0 {
            let row_end = (row + 1 + LEVEL_GRID_PAD) * LEVEL_STRIDE;
            if row_end > self.dirty_len {
                self.dirty_len = row_end.min(self.level.len());
            }
        }
    }

    /// Whether the coefficient at `(row, col)` is low frequency for this grid's
    /// class (`get_lf_limits`, § 5.20.7.27).
    #[must_use]
    #[inline]
    pub fn is_low_frequency(&self, row: usize, col: usize, plane: usize) -> bool {
        coeff_is_low_frequency(CoeffScanEntry::new(0, 0, row, col), plane, self.class)
    }

    /// Whether the sign of a nonzero level at `(row, col)` is a CDF symbol
    /// (`dc_sign` or `dc_sign_horz_vert`) rather than an `L(1)` literal.
    #[must_use]
    #[inline]
    pub fn sign_has_cdf(&self, row: usize, col: usize, plane: usize) -> bool {
        if row > 0 && col > 0 {
            return false;
        }
        let entry = CoeffScanEntry::new(0, 0, row, col);
        matches!(
            derive_coeff_sign_source(entry, 1, self.sign_config(plane)),
            CoeffSignReadSource::Cdf(_)
        )
    }

    /// The sign source of this grid, without the neighbour DC contexts.
    pub(super) const fn sign_config(&self, plane: usize) -> CoeffSignSourceDeriveConfig<'static> {
        CoeffSignSourceDeriveConfig {
            plane,
            plane_type: if plane > 0 { 1 } else { 0 },
            tx_class: self.class,
            is_hidden: self.hidden,
            sum_abs1: 0,
            above_dc: &[],
            left_dc: &[],
            x4: 0,
            y4: 0,
            w4: 0,
            h4: 0,
        }
    }

    /// `maxLevel` of § 5.20.7.27 at scan index `c` of a coefficient that
    /// [`Self::is_low_frequency`] puts in the low-frequency region or not.
    #[must_use]
    #[inline]
    pub fn max_level(&self, c: usize, is_low_frequency: bool, plane: usize) -> u32 {
        if self.hides(c) {
            let entry = CoeffScanEntry::new(c, 0, 0, 0);
            let config = CoeffMaxLevelConfig {
                plane,
                tx_class: self.class,
                is_hidden: true,
            };
            derive_coeff_max_level(entry, config)
        } else {
            visible_max_level(is_low_frequency, plane)
        }
    }
}

/// [`CoeffLevels::context_reach`] of a `width x height` grid coded with `tx_type`.
fn scan_reach(width: usize, height: usize, tx_type: TxType) -> usize {
    let Ok(scan) = type_scan(width, height, tx_type) else {
        return 0;
    };
    let class = tx_class_index(tx_class(tx_type as usize));
    let mut index = vec![0usize; width * height];
    for (c, &pos) in scan.iter().enumerate() {
        if let Some(slot) = index.get_mut(usize::from(pos)) {
            *slot = c;
        }
    }
    let mut reach = 0;
    for (pos, &c) in index.iter().enumerate() {
        let (row, col) = (pos / width, pos % width);
        for [dr, dc] in
            splot_decode::codec_shared::tile_payload::cdf::coeff_context::context_offsets(class)
        {
            let (r, k) = (row + dr, col + dc);
            if r < height && k < width {
                reach = reach.max(index[r * width + k].saturating_sub(c));
            }
        }
    }
    reach
}

/// The § 6.19.7.23 bound: every coded `Quant` magnitude is below it.
pub const MAX_QUANT_MAGNITUDE: u32 =
    splot_decode::codec_shared::tile_payload::coeff_loop::quant_state::MAX_CONFORMING_QUANT_MAGNITUDE;

/// The longest § 5.20.7.28 `golomb_length_bit` prefix the decoder reads.
pub const MAX_GOLOMB_PREFIX_BITS: u32 =
    splot_decode::codec_shared::tile_payload::coeff_loop::read_quant::MAX_EXP_GOLOMB_PREFIX_BITS;

/// The § 5.20.7.30 coefficient scan of `tx` for its type, as row-major adjusted positions.
///
/// # Errors
/// Returns [`EncoderSyntaxError`] for an invalid transform size.
pub fn coefficient_scan(tx: &TransformBlock) -> Result<&'static [u16]> {
    let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
    type_scan(1 << log2_w.min(5), 1 << log2_h.min(5), tx.tx_type)
}

/// The § 5.20.7.30 coefficient scan of a `width x height` adjusted block
/// (each `4..=32`) coded with `tx_type`, as row-major positions.
///
/// # Errors
/// Returns [`EncoderSyntaxError::Rule`] for an invalid extent.
pub fn type_scan(width: usize, height: usize, tx_type: TxType) -> Result<&'static [u16]> {
    coefficient_scan_slice(width, height, tx_class(tx_type as usize))
        .map_err(rule("coefficient scan"))
}

/// The decoder's dequantization and inverse-transform parameters of a DCT block.
///
/// # Errors
/// Returns [`EncoderSyntaxError::Rule`] for an invalid shape.
pub fn dct_recon_params(
    qindex: u32,
    plane: PlaneId,
    log2_width: u32,
    log2_height: u32,
    bit_depth: BitDepth,
) -> Result<(DequantBlockParams, InverseTransform2dOuter)> {
    recon_params(
        qindex,
        plane,
        (log2_width, log2_height),
        (TxType::DctDct, false, false),
        (bit_depth, None, ZERO_QUANTIZER_DELTAS),
    )
}

/// The decoder's dequantization and inverse-transform parameters of a
/// `(log2 width, log2 height)` block of type `tx_type`, whose levels are TCQ
/// levels when `use_tcq` ([`IntraTileSyntax::uses_tcq`]) and whose kernels are
/// DDT kernels when `use_ddt` ([`IntraTileSyntax::uses_ddt`]), in a frame
/// with the quantizer matrices `qm` ([`IntraTileSyntax::quant_matrices`]) and
/// the plane deltas `deltas` ([`IntraTileSyntax::quantizer_deltas`]).
///
/// # Errors
/// Returns [`EncoderSyntaxError::Rule`] for an invalid shape.
pub fn recon_params(
    qindex: u32,
    plane: PlaneId,
    (log2_width, log2_height): (u32, u32),
    (tx_type, use_tcq, use_ddt): (TxType, bool, bool),
    (bit_depth, qm, deltas): (BitDepth, Option<QmFrameLevels>, QuantizerDeltas),
) -> Result<(DequantBlockParams, InverseTransform2dOuter)> {
    recon_params_with_user_qm(
        qindex,
        plane,
        (log2_width, log2_height),
        (tx_type, use_tcq, use_ddt),
        (bit_depth, qm, deltas),
        None,
    )
}

/// [`recon_params`] with optional § 5.13 / § 7.14.4 user-defined quantizer
/// matrices `user_qm` ([`IntraTileSyntax::user_quant_matrices`]) for segment
/// `0`, scoped to the calling thread so parallel tile and wavefront workers
/// stay isolated.
///
/// # Errors
/// Returns [`EncoderSyntaxError::Rule`] for an invalid shape.
pub fn recon_params_with_user_qm(
    qindex: u32,
    plane: PlaneId,
    (log2_width, log2_height): (u32, u32),
    (tx_type, use_tcq, use_ddt): (TxType, bool, bool),
    (bit_depth, qm, deltas): (BitDepth, Option<QmFrameLevels>, QuantizerDeltas),
    user_qm: Option<&EncoderUserQm>,
) -> Result<(DequantBlockParams, InverseTransform2dOuter)> {
    recon_params_for_segment(
        qindex,
        plane,
        (log2_width, log2_height),
        (tx_type, use_tcq, use_ddt),
        (bit_depth, qm, deltas),
        user_qm,
        0,
    )
}

/// [`recon_params_with_user_qm`] for `segment_id` (`0..16`), selecting
/// `SegQMLevel[segment_id][plane]` on transforms up to 8x8 (§ 7.14.4).
///
/// # Errors
/// Returns [`EncoderSyntaxError::Rule`] for an invalid shape.
pub fn recon_params_for_segment(
    qindex: u32,
    plane: PlaneId,
    (log2_width, log2_height): (u32, u32),
    (tx_type, use_tcq, use_ddt): (TxType, bool, bool),
    (bit_depth, qm, deltas): (BitDepth, Option<QmFrameLevels>, QuantizerDeltas),
    user_qm: Option<&EncoderUserQm>,
    segment_id: u8,
) -> Result<(DequantBlockParams, InverseTransform2dOuter)> {
    let seg = usize::from(segment_id);
    if seg >= splot_core::segment::MAX_SEGMENTS {
        return Err(EncoderSyntaxError::Unsupported("segment id"));
    }
    if user_qm.is_some() || seg != 0 {
        return recon_params_for_segment_cold(
            qindex,
            plane,
            (log2_width, log2_height),
            (tx_type, use_tcq, use_ddt),
            (bit_depth, qm, deltas),
            user_qm,
            seg,
        );
    }
    block_recon_params(
        qindex,
        plane,
        (log2_width, log2_height),
        (tx_type as usize, use_tcq, use_ddt),
        (bit_depth, qm, deltas, 0),
    )
    .map_err(rule("recon parameters"))
}

#[cold]
#[inline(never)]
fn recon_params_for_segment_cold(
    qindex: u32,
    plane: PlaneId,
    (log2_width, log2_height): (u32, u32),
    (tx_type, use_tcq, use_ddt): (TxType, bool, bool),
    (bit_depth, qm, deltas): (BitDepth, Option<QmFrameLevels>, QuantizerDeltas),
    user_qm: Option<&EncoderUserQm>,
    segment_id: usize,
) -> Result<(DequantBlockParams, InverseTransform2dOuter)> {
    let _user_qm = EncoderUserQm::install_scope(user_qm);
    block_recon_params(
        qindex,
        plane,
        (log2_width, log2_height),
        (tx_type as usize, use_tcq, use_ddt),
        (bit_depth, qm, deltas, segment_id),
    )
    .map_err(rule("recon parameters"))
}

/// The number of tiles of the frame `core` (§ 5.18.7.2).
#[must_use]
pub fn tile_count(core: &FrameHeaderCore) -> usize {
    core.tile_info
        .as_ref()
        .map_or(1, |info| (info.tile_cols * info.tile_rows) as usize)
}

/// The luma 4x4 rows and columns of tile `tile`, in raster order, of the frame
/// `core`: `MiRowStarts` and `MiColStarts` of § 5.18.7.2.
///
/// # Errors
/// Returns [`EncoderSyntaxError::Unsupported`] without tile info or for a tile
/// the frame does not have.
pub fn tile_ranges(core: &FrameHeaderCore, tile: usize) -> Result<(Range<usize>, Range<usize>)> {
    const NO_TILE: EncoderSyntaxError = EncoderSyntaxError::Unsupported("a tile of the frame");
    let info = core.tile_info.as_ref().ok_or(NO_TILE)?;
    let cols = (info.tile_cols as usize).max(1);
    let span = |starts: &[u32], index: usize| match (starts.get(index), starts.get(index + 1)) {
        (Some(&start), Some(&end)) => Ok(start as usize..end as usize),
        _ => Err(NO_TILE),
    };
    Ok((
        span(&info.mi_row_starts, tile / cols)?,
        span(&info.mi_col_starts, tile % cols)?,
    ))
}

/// The state a frame starts from, shared by its tiles: the CDFs (§ 5.18.2),
/// the projected motion field (§ 7.9) with `use_ref_frame_mvs`, and any active
/// § 5.13 user-defined quantizer matrices.
#[derive(Clone)]
pub struct FrameStart {
    cdfs: std::sync::Arc<FrameCdfSubset>,
    temporal:
        Option<std::sync::Arc<splot_decode::codec_shared::prediction::inter::TemporalMvContext>>,
    user_qm: Option<EncoderUserQm>,
    prev_segment_ids:
        Option<std::sync::Arc<splot_decode::codec_shared::tile_payload::FrameSegmentIdMap>>,
}

impl FrameStart {
    /// Returns a copy of this frame start with § 5.13 user-defined quantizer
    /// matrices attached for every tile and wavefront worker of the frame.
    #[cold]
    #[inline(never)]
    #[must_use]
    pub fn with_user_qm(&self, user_qm: Option<EncoderUserQm>) -> Self {
        Self {
            cdfs: std::sync::Arc::clone(&self.cdfs),
            temporal: self.temporal.clone(),
            user_qm,
            prev_segment_ids: self.prev_segment_ids.clone(),
        }
    }
}

/// The CDFs, § 7.22 motion records, and segment map of a coded tile after its
/// last leaf, which [`EncoderReferences::update`] folds into the saved state of
/// the frame.
pub struct TileEnd {
    cdfs: TileCdfSubset,
    motion: Vec<splot_decode::codec_shared::prediction::inter::TemporalMotionBlock>,
    segment_ids: Option<splot_decode::codec_shared::tile_payload::TileSegmentIdState>,
}

/// Saved initial CDFs of a tile for single-column wavefront row reuse.
pub(crate) struct SavedTileCdfs(TileCdfSubset);

#[derive(Default)]
pub(crate) struct ResidualScratch {
    pub(crate) levels: Vec<Vec<i32>>,
    pub(crate) eobs: Vec<usize>,
    pub(crate) coeff_grid: Option<CoeffLevels>,
}

/// One tile's CDF rows, neighbour state, and reconstruction.
pub struct IntraTileSyntax {
    backend: SimdBackend,
    frame: TilePartitionFrameFacts,
    bounds: TilePartitionBounds,
    chroma: ChromaFormatIdc,
    sb_size4: usize,
    tools: intra::IntraTools,
    pub(crate) samples: Samples,
    recon: intra::Recon,
    cdfs: TileCdfSubset,
    coeff: TileCoeffContextState,
    mi_sizes: TileMiSizeState,
    intra_facts: TileIntraFactsState,
    inter: Option<inter::InterLeafState>,
    journal: CdfJournal,
    sdp: SdpPartitionState,
    tile: (Range<usize>, Range<usize>),
    delta_q: delta_q::DeltaQ,
    segments: Option<segment::Segments>,
    /// The planned leaf may code CCTX.
    cctx_leaf: bool,
    /// The planned intra leaf codes `fsc_mode`.
    fsc_leaf: bool,
    /// The § 7.14.4 DPCM directions of the planned intra leaf's luma and chroma.
    dpcm_leaf: [Option<splot_recon::DpcmDirection>; 2],
    /// The DPCM of the next planned intra leaf of a lossless frame.
    next_dpcm: dpcm::Dpcm,
    /// `lossless_tx_size` of the planned inter leaf of a lossless frame.
    lossless_tx_size_leaf: bool,
    /// `lossless_tx_size` of the next planned inter leaf of a lossless frame.
    next_lossless_tx_size: bool,
    /// The color map of the next palette leaf, then of the planned one.
    palette_map: Vec<u8>,
    /// The color map of one transform block of the planned palette leaf.
    palette_unit: Vec<u8>,
    /// The mode symbols of the last inter leaf priced or written, reused.
    mode_symbols: Vec<(TileCdfSelector, u8)>,
    pub(crate) residual: ResidualScratch,
    /// Skip pixel reconstruction in `Replay` pass when Pass 1 already built
    /// the unfiltered frame and filter recorder.
    skip_pixel_recon: bool,
}

impl IntraTileSyntax {
    /// State for tile `tile`, in raster order, of a key or inter frame coded
    /// with `seq` and `core`; an inter frame predicts from the frames in `refs`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] for skip mode, missing
    /// header facts, a tile the frame does not have, or another tool the facade
    /// does not model, and [`EncoderSyntaxError::Rule`] for state setup failures.
    pub fn new(
        seq: &SequenceHeader,
        core: &FrameHeaderCore,
        refs: &EncoderReferences,
        tile: usize,
    ) -> Result<Self> {
        Self::with_start(seq, core, refs, &refs.frame_start(core)?, tile)
    }

    /// [`Self::new`] for a frame that starts from the `start`
    /// [`EncoderReferences::frame_start`] returned for `core`, so the tiles
    /// of one frame share it.
    ///
    /// # Errors
    /// As [`Self::new`].
    pub fn with_start(
        seq: &SequenceHeader,
        core: &FrameHeaderCore,
        refs: &EncoderReferences,
        start: &FrameStart,
        tile: usize,
    ) -> Result<Self> {
        let base_q_idx = core
            .quantization_params
            .ok_or(EncoderSyntaxError::Unsupported(
                "missing quantization params",
            ))?
            .base_q_idx;
        let frame = minimal_partition_frame_facts(seq, core).map_err(rule("frame facts"))?;
        let (rows, cols) = tile_ranges(core, tile)?;
        let sb_size4 = frame.sb_size().num_4x4_wide();
        let size = core
            .frame_size
            .ok_or(EncoderSyntaxError::Unsupported("missing frame size"))?;
        let size = (size.width as usize, size.height as usize);
        let chroma = seq.general.chroma_format_idc;
        let mut tools = intra::IntraTools::new(seq, core, base_q_idx)?;
        tools.user_qm.clone_from(&start.user_qm);
        let cdfs = start.cdfs.tile_copy();
        let journal = CdfJournal::new(&cdfs);
        let inter = inter::InterLeafState::new(
            seq,
            core,
            refs,
            start.temporal.clone(),
            (rows.clone(), cols.clone()),
            (base_q_idx, tools.bit_depth),
        )?;
        let delta_q = delta_q::DeltaQ::new(core, base_q_idx, tools.bit_depth);
        let segments = segment::Segments::new(
            seq,
            core,
            (rows.clone(), cols.clone()),
            base_q_idx,
            start.prev_segment_ids.clone(),
        )?;
        let backend =
            crate::simd_backend().ok_or(EncoderSyntaxError::Unsupported("SIMD backend"))?;
        let mut coeff = TileCoeffContextState::default();
        coeff
            .reset_for_tile_chroma(rows.clone(), cols.clone(), chroma)
            .map_err(rule("coefficient contexts"))?;
        Ok(Self {
            backend,
            frame,
            bounds: TilePartitionBounds::new(rows.clone(), cols.clone()),
            chroma,
            sb_size4,
            samples: by_depth!(map &refs.state, state => {
                samples::TileSamples::new(size, chroma, tools.bit_depth, backend, Arc::clone(state))?
            }),
            recon: intra::Recon::new(chroma, (rows.clone(), cols.clone()), sb_size4)?,
            tools,
            cdfs,
            coeff,
            mi_sizes: TileMiSizeState::new_for_tile(rows.clone(), cols.clone(), frame.sb_size())
                .map_err(rule("MI-size state"))?,
            intra_facts: frame
                .intra_facts(rows.clone(), cols.clone())
                .map_err(rule("neighbour state"))?,
            inter,
            journal,
            sdp: SdpPartitionState::default(),
            tile: (rows, cols),
            delta_q,
            segments,
            cctx_leaf: false,
            fsc_leaf: false,
            dpcm_leaf: [None; 2],
            next_dpcm: dpcm::Dpcm::OFF,
            lossless_tx_size_leaf: false,
            next_lossless_tx_size: false,
            palette_map: Vec::new(),
            palette_unit: Vec::new(),
            mode_symbols: Vec::new(),
            residual: ResidualScratch::default(),
            skip_pixel_recon: false,
        })
    }

    /// Enables or disables skipping pixel prediction/reconstruction during
    /// second-pass filter replay.
    pub(crate) const fn set_skip_pixel_recon(&mut self, skip: bool) {
        self.skip_pixel_recon = skip;
    }

    /// Whether pixel reconstruction is skipped during second-pass filter replay.
    pub(crate) const fn skips_pixel_recon(&self) -> bool {
        self.skip_pixel_recon
    }

    /// The luma 4x4 rows and columns of this tile.
    #[must_use]
    pub fn tile_ranges(&self) -> (Range<usize>, Range<usize>) {
        self.tile.clone()
    }

    /// Superblock side in 4x4 units.
    #[must_use]
    pub const fn superblock_size4(&self) -> usize {
        self.sb_size4
    }

    /// `MiRows` and `MiCols`.
    #[must_use]
    pub const fn mi_dimensions(&self) -> (usize, usize) {
        (self.frame.mi_rows(), self.frame.mi_cols())
    }

    /// The root node of the superblock at luma 4x4 position `(row4, col4)`.
    #[must_use]
    pub const fn superblock_root(&self, row4: usize, col4: usize) -> PartitionNode {
        let root = TilePartitionCall::root(row4, col4, self.frame.sb_size(), ROOT_HAS_CHROMA);
        PartitionNode(root, root.own_chroma_ref())
    }

    /// Starts coding the superblock of `root`; call once per superblock in raster order.
    pub fn begin_superblock(&mut self, root: PartitionNode) {
        self.journal.clear();
        if root.0.c() == self.tile.1.start {
            self.mi_sizes.enter_sb_row();
        }
        self.recon
            .block_decoded
            .clear_superblock(root.0.r(), root.0.c());
        self.enter_inter_superblock(root.0.r());
        self.begin_delta_q();
    }

    /// Clones the current tile CDF subset so a reused wavefront row can restore it.
    pub(crate) fn save_cdfs(&self) -> SavedTileCdfs {
        SavedTileCdfs(self.cdfs.clone())
    }

    /// Resets per-row syntax state while retaining large tile workspace and scratch buffers.
    pub(crate) fn reset_for_row(&mut self, initial_cdfs: Option<&SavedTileCdfs>) -> Result<()> {
        let (rows, cols) = self.tile.clone();
        let base_q_idx = self.delta_q.base();
        self.tools.scalar_trial = false;
        self.recon.set_leaf(None);
        if let Some(saved) = initial_cdfs {
            self.cdfs.copy_from(&saved.0);
        }
        self.coeff
            .reset_for_tile_chroma(rows.clone(), cols.clone(), self.chroma)
            .map_err(rule("coefficient contexts"))?;
        self.mi_sizes =
            TileMiSizeState::new_for_tile(rows.clone(), cols.clone(), self.frame.sb_size())
                .map_err(rule("MI-size state"))?;
        self.intra_facts = self
            .frame
            .intra_facts(rows.clone(), cols.clone())
            .map_err(rule("neighbour state"))?;
        if let Some(inter) = &mut self.inter {
            inter.reset_for_row(rows.clone(), cols.clone(), base_q_idx as u32)?;
        }
        self.journal.clear();
        self.sdp = SdpPartitionState::default();
        self.delta_q.reset();
        if let Some(segments) = &mut self.segments {
            segments.reset((rows, cols), base_q_idx as u32)?;
        }
        self.apply_qindex(base_q_idx);
        self.cctx_leaf = false;
        self.fsc_leaf = false;
        self.dpcm_leaf = [None; 2];
        self.next_dpcm = dpcm::Dpcm::OFF;
        self.lossless_tx_size_leaf = false;
        self.next_lossless_tx_size = false;
        self.palette_map.clear();
        self.palette_unit.clear();
        self.mode_symbols.clear();
        Ok(())
    }

    /// Whether `node` starts inside the frame; nodes outside code nothing.
    #[must_use]
    pub const fn in_frame(&self, node: PartitionNode) -> bool {
        call_in_frame(&self.frame, node.0)
    }

    /// The `LUMA_PART` and `CHROMA_PART` roots that code `node` in turn when
    /// it is the 64x64 `SHARED_PART` node of an intra frame with `enable_sdp`
    /// (§ 5.20.3.1); `None` codes `node` as one tree.
    #[must_use]
    pub fn sdp_roots(&self, node: PartitionNode) -> Option<(PartitionNode, PartitionNode)> {
        is_intra_sdp_shared_root(&self.frame, node.0).then(|| {
            (
                PartitionNode(node.0.with_tree_type(PartitionTreeType::LumaPart), node.1),
                PartitionNode(node.0.with_tree_type(PartitionTreeType::ChromaPart), node.1),
            )
        })
    }

    /// The partitions `node` allows; the 64x64 `CHROMA_PART` node whose
    /// chroma follows the luma tree allows the luma partition alone (§ 5.20.3.2).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid node.
    pub fn partition_options(&self, node: PartitionNode) -> Result<PartitionOptions> {
        let forced = self.sdp.forced_chroma_partition(&self.frame, node.0);
        let input =
            partition_allowed_input(node.0, &self.frame, forced).map_err(rule("partition"))?;
        partition_decision_facts(input)
            .map(|(facts, implied)| PartitionOptions { facts, implied })
            .map_err(rule("partition"))
    }

    /// Writes the § 5.20.3.2 `read_partition` symbols that select `partition`
    /// for `node`: the decoder's own read runs with each symbol answered for
    /// `partition`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] when `node` cannot code
    /// `partition`, after any symbols the read took, and
    /// [`EncoderSyntaxError::Rule`] for a context or write failure.
    pub fn write_partition(
        &mut self,
        node: PartitionNode,
        partition: Partition,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        let options = self.partition_options(node)?;
        self.write_partition_with_options(node, options, partition, symbols)
    }

    pub fn write_partition_with_options(
        &mut self,
        node: PartitionNode,
        options: PartitionOptions,
        partition: Partition,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        if !options.allows(partition) {
            return Err(EncoderSyntaxError::Unsupported("partition not allowed"));
        }
        let [high, wide] = node.0.b_size.num_4x4();
        self.mi_sizes
            .check_extent(node.0.r(), node.0.c(), high, wide)
            .map_err(rule("partition context"))?;
        let (partition_context, square_context) =
            partition_context_inputs(node.0, self.bounds, &self.mi_sizes)
                .ok_or_else(|| partition_context_error(node.0))
                .map_err(rule("partition context"))?;
        let input = options
            .facts
            .read_partition_decision_input(partition_context, square_context);
        let mut writer = PartitionWriter {
            target: partition,
            sink: symbols,
            journal: &mut self.journal,
        };
        let coded = read_partition_decision(input, &mut self.cdfs, &mut writer)?;
        if coded == partition {
            self.sdp.record_partition(&self.frame, node.0, partition);
            Ok(())
        } else {
            Err(EncoderSyntaxError::Unsupported(
                "the node codes another partition",
            ))
        }
    }

    /// The child nodes of a non-`NONE` partition of `node`, in syntax order.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid partition of `node`.
    pub fn children(
        &self,
        node: PartitionNode,
        partition: Partition,
    ) -> Result<Vec<PartitionNode>> {
        let call = self.with_cfl_in_sdp(node.0, partition);
        let sub_size = valid_subsize(partition, call.b_size).map_err(rule("partition"))?;
        let chroma_offset = updated_chroma_offset(call, partition, sub_size, &self.frame);
        let calls = child_calls(
            call,
            node.chroma_ref(),
            partition,
            sub_size,
            &self.frame,
            chroma_offset,
        )
        .map_err(rule("partition"))?;
        Ok(calls
            .as_slice()
            .iter()
            .zip(calls.chroma_refs())
            .map(|(&call, &inherited)| PartitionNode(call, call.chroma_ref(inherited)))
            .collect())
    }

    /// The leaf block of `node` coded with `PARTITION_NONE`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid node.
    pub fn leaf(&self, node: PartitionNode) -> Result<LeafBlock> {
        let call = self.with_cfl_in_sdp(node.0, Partition::None);
        let chroma_offset = updated_chroma_offset(call, Partition::None, call.b_size, &self.frame);
        let part = decode_block_part(call, &self.intra_facts).map_err(rule("partition"))?;
        let frontier = decode_block_frontier(
            call,
            node.chroma_ref(),
            &self.frame,
            call.b_size,
            chroma_offset,
            part,
        );
        Ok(LeafBlock { call, frontier })
    }

    /// `call` with the `CflAllowedInSdp` that coding `partition` at it sets.
    fn with_cfl_in_sdp(&self, call: TilePartitionCall, partition: Partition) -> TilePartitionCall {
        let mut sdp = self.sdp;
        call.with_cfl_allowed_in_sdp(sdp.record_partition(&self.frame, call, partition))
    }

    /// The `y_mode_set` CDF row.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a CDF table defect.
    pub fn y_mode_set_cdf(&mut self) -> Result<&mut [u16]> {
        self.tile_row(TileCdfSelector::YModeSet)
    }

    /// The `y_mode_index` CDF row of `leaf`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid geometry.
    pub fn y_mode_index_cdf(&mut self, leaf: &LeafBlock) -> Result<&mut [u16]> {
        let ctx = self.intra_neighbours(leaf).y_mode_index_ctx();
        self.tile_row(TileCdfSelector::YModeIndex { ctx })
    }

    /// The `uv_mode` CDF row (CFL not allowed) for a luma mode that is or is not directional.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a CDF table defect.
    pub fn uv_mode_cdf(&mut self, y_mode_directional: bool) -> Result<&mut [u16]> {
        let y_mode = if y_mode_directional {
            IntraYMode::Vertical
        } else {
            IntraYMode::Dc
        };
        self.tile_row(TileCdfSelector::UvModeCflNotAllowed {
            ctx: uv_mode_ctx(y_mode),
        })
    }

    /// The `all_zero` CDF row of `tx`; `eob_u_nonzero` is `EobU != 0` for the V block.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] outside the tile.
    #[inline]
    pub fn txb_skip_cdf(&mut self, tx: &TransformBlock, eob_u_nonzero: bool) -> Result<&mut [u16]> {
        let selector = txb_skip_selector(
            &self.coeff,
            tx.plane,
            tx.tx_size,
            tx_area4(tx)?,
            tx.fills_block,
            eob_u_nonzero,
            usize::from(self.leaf_is_inter() || self.fsc_leaf),
            self.fsc_leaf && self.tools.enable_fsc,
        )
        .map_err(rule("all_zero context"))?;
        self.tile_row(selector)
    }

    /// The `eob_pt_*` CDF row of a transform block of the planned leaf.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] for an invalid transform size.
    #[inline]
    pub fn eob_pt_cdf(&mut self, plane: usize, tx_size: usize) -> Result<&mut [u16]> {
        let tx = TX_GEOMETRY
            .get(tx_size)
            .ok_or(EncoderSyntaxError::Unsupported("transform size"))?;
        self.tile_row(TileCdfSelector::EobPt {
            size: tx.eob_size,
            eob_ctx: eob_context(plane, self.leaf_is_inter()),
        })
    }

    /// The `eob_extra` CDF row.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a CDF table defect.
    #[inline]
    pub fn eob_extra_cdf(&mut self) -> Result<&mut [u16]> {
        self.tile_row(TileCdfSelector::EobExtra {})
    }

    /// The `coeff_base_eob` CDF row for scan index `c` of a block with adjusted width
    /// `1 << adjusted_log2_w` and adjusted height `adjusted_h`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a CDF table defect.
    #[inline]
    pub fn coeff_base_eob_cdf(
        &mut self,
        plane: usize,
        tx_size: usize,
        c: usize,
        (adjusted_log2_w, adjusted_h): (u32, usize),
        is_lf: bool,
    ) -> Result<&mut [u16]> {
        let ctx = coeff_base_eob_ctx(c, adjusted_log2_w, adjusted_h);
        let tx_size = txb_skip_tx_size_ctx(tx_size);
        let selector = match (plane > 0, is_lf) {
            (true, true) => CoeffCdfSelector::BaseLfEobUv { ctx },
            (true, false) => CoeffCdfSelector::BaseEobUv { ctx },
            (false, true) => CoeffCdfSelector::BaseLfEob { tx_size, ctx },
            (false, false) => CoeffCdfSelector::BaseEob { tx_size, ctx },
        };
        let recording = self.journal.is_recording();
        let base = if recording {
            self.cdfs.rows_span().0
        } else {
            0
        };
        let row = self
            .cdfs
            .coeff_rows_mut()
            .row_mut(selector)
            .map_err(rule("coeff_base_eob row"))?;
        if recording {
            self.journal.log(base, row);
        }
        Ok(row)
    }

    /// The `coeff_base` CDF row for the coefficient at adjusted `(row, col)`, scan index `c`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a CDF table defect.
    #[expect(
        clippy::inline_always,
        reason = "measured: coefficient walk must inline CDF context lookup"
    )]
    #[inline(always)]
    pub(super) fn coeff_base_cdf_walk(
        &mut self,
        levels: &CoeffLevels,
        (plane, tx_size_ctx, tx_class, quantizer): (usize, usize, usize, usize),
        (row, col, c): (usize, usize, usize),
        is_lf: bool,
    ) -> Result<&mut [u16]> {
        self.coeff_base_cdf_walk_with_hidden(
            levels,
            (plane, tx_size_ctx, tx_class, quantizer),
            (row, col, c),
            is_lf,
            levels.hides(c),
        )
    }

    #[expect(clippy::inline_always, reason = "hot path of code_coeff_levels")]
    #[inline(always)]
    pub(super) fn coeff_base_cdf_walk_with_hidden(
        &mut self,
        levels: &CoeffLevels,
        (plane, tx_size_ctx, tx_class, quantizer): (usize, usize, usize, usize),
        (row, col, c): (usize, usize, usize),
        is_lf: bool,
        hides: bool,
    ) -> Result<&mut [u16]> {
        let context = CoeffBaseContext {
            row,
            col,
            stride: LEVEL_STRIDE,
            plane,
            is_lf,
            is_hidden: false,
            c,
            tx_class,
        };
        let selection = if hides {
            hidden_base_selection(context, levels.level())
        } else {
            context.select(levels.level())
        };
        let recording = self.journal.is_recording();
        let base = if recording {
            self.cdfs.rows_span().0
        } else {
            0
        };
        let row = match self
            .cdfs
            .coeff_rows_mut()
            .base_row(selection, tx_size_ctx, quantizer)
            .map_err(rule("coeff_base row"))?
        {
            CoeffBaseRow::Base(row) => row.as_mut_slice(),
            CoeffBaseRow::Lf(row) => row.as_mut_slice(),
        };
        if recording {
            self.journal.log(base, row);
        }
        Ok(row)
    }

    #[inline]
    pub(super) fn is_recording_journal(&self) -> bool {
        self.journal.is_recording()
    }

    #[expect(clippy::inline_always, reason = "hot path of code_coeff_levels")]
    #[inline(always)]
    pub(super) fn coeff_base_cdf_walk_unrecorded(
        &mut self,
        levels: &CoeffLevels,
        (plane, tx_size_ctx, tx_class): (usize, usize, usize),
        (row, col, c): (usize, usize, usize),
        is_lf: bool,
    ) -> Result<&mut [u16]> {
        let context = CoeffBaseContext {
            row,
            col,
            stride: LEVEL_STRIDE,
            plane,
            is_lf,
            is_hidden: false,
            c,
            tx_class,
        };
        let selection = context.select(levels.level());
        match self
            .cdfs
            .coeff_rows_mut()
            .base_row(selection, tx_size_ctx, 0)
            .map_err(rule("coeff_base row"))?
        {
            CoeffBaseRow::Base(row) => Ok(row.as_mut_slice()),
            CoeffBaseRow::Lf(row) => Ok(row.as_mut_slice()),
        }
    }

    #[expect(
        clippy::inline_always,
        reason = "measured: HF 2D luma loop fast path avoids LF branching"
    )]
    #[inline(always)]
    pub(super) fn coeff_base_2d_luma_hf_row(
        &mut self,
        levels: &LevelGrid,
        tx_size_ctx: usize,
        row: usize,
        col: usize,
    ) -> Result<&mut [u16]> {
        let base = row.wrapping_mul(LEVEL_STRIDE).wrapping_add(col);
        let mag = if let Some(w) = levels.get(base..base + LEVEL_STRIDE * 2 + 1) {
            u32::from(w[1].min(3))
                + u32::from(w[2].min(3))
                + u32::from(w[LEVEL_STRIDE].min(3))
                + u32::from(w[LEVEL_STRIDE + 1].min(3))
                + u32::from(w[LEVEL_STRIDE * 2].min(3))
        } else {
            let mask = LEVEL_GRID_LEN - 1;
            let at = |offset: usize| u32::from(levels[(base & mask) + (offset & mask)].min(3));
            at(1) + at(2) + at(LEVEL_STRIDE) + at(LEVEL_STRIDE + 1) + at(LEVEL_STRIDE * 2)
        };
        let diag = row + col;
        let offset = if diag >= 8 {
            10
        } else if diag >= 6 {
            5
        } else {
            0
        };
        let ctx = ((mag + 1) >> 1).min(4) as usize + offset;
        match self
            .cdfs
            .coeff_rows_mut()
            .base_row(CoeffBaseSelection::Hf { ctx }, tx_size_ctx, 0)
            .map_err(rule("coeff_base row"))?
        {
            CoeffBaseRow::Base(row) => Ok(row.as_mut_slice()),
            CoeffBaseRow::Lf(row) => Ok(row.as_mut_slice()),
        }
    }

    #[expect(
        clippy::inline_always,
        reason = "measured: coefficient loop must inline 2D luma context derivation"
    )]
    #[inline(always)]
    pub(super) fn coeff_base_2d_luma_row(
        &mut self,
        levels: &[u8; 4096],
        tx_size_ctx: usize,
        (row, col, c): (usize, usize, usize),
        is_lf: bool,
    ) -> Result<&mut [u16]> {
        let base = row.wrapping_mul(LEVEL_STRIDE).wrapping_add(col);
        let limit: u32 = if is_lf { 5 } else { 3 };
        let at = |off: usize| -> u32 { u32::from(levels[(base + off) & 4095]).min(limit) };
        let mag = at(1) + at(LEVEL_STRIDE) + at(LEVEL_STRIDE + 1) + at(2) + at(LEVEL_STRIDE * 2);
        let ctx = ((mag + 1) >> 1) as usize;
        let selection = if is_lf {
            const LF_CAP: [usize; 3] = [8, 6, 4];
            const LF_OFF: [usize; 3] = [0, 9, 16];
            let bucket = if c == 0 {
                0
            } else if row + col < 2 {
                1
            } else {
                2
            };
            let lf_ctx = ctx.min(LF_CAP[bucket]) + LF_OFF[bucket];
            CoeffBaseSelection::Lf { ctx: lf_ctx }
        } else {
            let diag = row + col;
            let hf_ctx = ctx.min(4)
                + if diag < 6 {
                    0
                } else if diag < 8 {
                    5
                } else {
                    10
                };
            CoeffBaseSelection::Hf { ctx: hf_ctx }
        };
        match self
            .cdfs
            .coeff_rows_mut()
            .base_row(selection, tx_size_ctx, 0)
            .map_err(rule("coeff_base row"))?
        {
            CoeffBaseRow::Base(row) => Ok(row.as_mut_slice()),
            CoeffBaseRow::Lf(row) => Ok(row.as_mut_slice()),
        }
    }

    #[expect(
        clippy::inline_always,
        reason = "measured: coefficient loop must inline 2D chroma context derivation"
    )]
    #[inline(always)]
    pub(super) fn coeff_base_2d_chroma_row(
        &mut self,
        levels: &[u8; 4096],
        (plane, row, col): (usize, usize, usize),
        is_lf: bool,
    ) -> Result<&mut [u16]> {
        let base = row.wrapping_mul(LEVEL_STRIDE).wrapping_add(col);
        let limit: u32 = if is_lf { 5 } else { 3 };
        let at = |off: usize| -> u32 { u32::from(levels[(base + off) & 4095]).min(limit) };
        let mag = at(1) + at(LEVEL_STRIDE) + at(LEVEL_STRIDE + 1);
        let ctx2 = ((mag + 1) >> 1).min(3) as usize;
        let uv_ctx = ctx2 + if plane == 1 { 0 } else { 4 };
        let selection = if is_lf {
            CoeffBaseSelection::LfUv { ctx: uv_ctx }
        } else {
            CoeffBaseSelection::Uv { ctx: uv_ctx }
        };
        match self
            .cdfs
            .coeff_rows_mut()
            .base_row(selection, 0, 0)
            .map_err(rule("coeff_base row"))?
        {
            CoeffBaseRow::Base(row) => Ok(row.as_mut_slice()),
            CoeffBaseRow::Lf(row) => Ok(row.as_mut_slice()),
        }
    }

    pub fn coeff_base_cdf(
        &mut self,
        levels: &CoeffLevels,
        plane: usize,
        tx_size: usize,
        (row, col, c): (usize, usize, usize),
        is_lf: bool,
    ) -> Result<&mut [u16]> {
        let tx_size_ctx = txb_skip_tx_size_ctx(tx_size);
        let tx_class = tx_class_index(levels.class);
        let quantizer = levels.tcq.map_or(0, tcq_quantizer);
        self.coeff_base_cdf_walk(
            levels,
            (plane, tx_size_ctx, tx_class, quantizer),
            (row, col, c),
            is_lf,
        )
    }

    /// The `coeff_br` CDF row for the coefficient at adjusted `(row, col)`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a CDF table defect.
    #[inline]
    pub fn coeff_br_cdf(
        &mut self,
        levels: &CoeffLevels,
        plane: usize,
        (row, col): (usize, usize),
        is_lf: bool,
    ) -> Result<&mut [u16]> {
        let ctx = CoeffBrContext {
            row,
            col,
            stride: LEVEL_STRIDE,
            plane,
            is_lf,
            tx_class: tx_class_index(levels.class),
        }
        .ctx(levels.level());
        self.coeff_br_cdf_ctx(plane, is_lf, ctx)
    }

    #[inline]
    pub(crate) fn coeff_br_cdf_origin(&mut self, plane: usize) -> Result<&mut [u16]> {
        self.coeff_br_cdf_ctx(plane, true, 0)
    }

    #[inline]
    fn coeff_br_cdf_ctx(&mut self, plane: usize, is_lf: bool, ctx: usize) -> Result<&mut [u16]> {
        let recording = self.journal.is_recording();
        let base = if recording {
            self.cdfs.rows_span().0
        } else {
            0
        };
        let row = self
            .cdfs
            .coeff_rows_mut()
            .br_row(plane, is_lf, ctx)
            .map_err(rule("coeff_br row"))?;
        if recording {
            self.journal.log(base, row);
        }
        Ok(row)
    }

    /// The CDF row of the sign of the nonzero coefficient at adjusted `(row, col)`
    /// of `tx` coded as `levels`, or `None` when the sign is an `L(1)` literal.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] outside the tile.
    #[inline]
    pub fn sign_cdf(
        &mut self,
        tx: &TransformBlock,
        levels: &CoeffLevels,
        (row, col): (usize, usize),
    ) -> Result<Option<&mut [u16]>> {
        let plane = tx.plane;
        if !levels.sign_has_cdf(row, col, plane) {
            return Ok(None);
        }
        let entry = CoeffScanEntry::new(0, 0, row, col);
        let mut config = levels.sign_config(plane);
        let [x4, y4, w4, h4] = tx_area4(tx)?;
        let context = |error| rule("sign context")(error);
        config.above_dc = self.coeff.above_line(plane).map_err(context)?;
        config.left_dc = self.coeff.left_line(plane).map_err(context)?;
        config.x4 = self.coeff.local_x4(plane, x4).map_err(context)?;
        config.y4 = self.coeff.local_y4(plane, y4).map_err(context)?;
        (config.w4, config.h4) = (w4, h4);
        match derive_coeff_sign_source(entry, 1, config) {
            CoeffSignReadSource::Cdf(selector) => self.tile_row(selector.tile_selector()).map(Some),
            CoeffSignReadSource::None | CoeffSignReadSource::SignBit => Ok(None),
        }
    }

    /// The CDF row of the DC `(0, 0)` sign for `tx` when `eob == 1` and `!hidden`.
    #[inline]
    pub(crate) fn sign_cdf_origin(&mut self, tx: &TransformBlock) -> Result<Option<&mut [u16]>> {
        let plane = tx.plane;
        let entry = CoeffScanEntry::new(0, 0, 0, 0);
        let mut config = CoeffSignSourceDeriveConfig {
            plane,
            plane_type: usize::from(plane > 0),
            tx_class: tx_class(tx.tx_type as usize),
            is_hidden: false,
            sum_abs1: 0,
            above_dc: &[],
            left_dc: &[],
            x4: 0,
            y4: 0,
            w4: 0,
            h4: 0,
        };
        if !matches!(
            derive_coeff_sign_source(entry, 1, config),
            CoeffSignReadSource::Cdf(_)
        ) {
            return Ok(None);
        }
        let [x4, y4, w4, h4] = tx_area4(tx)?;
        let context = |error| rule("sign context")(error);
        config.above_dc = self.coeff.above_line(plane).map_err(context)?;
        config.left_dc = self.coeff.left_line(plane).map_err(context)?;
        config.x4 = self.coeff.local_x4(plane, x4).map_err(context)?;
        config.y4 = self.coeff.local_y4(plane, y4).map_err(context)?;
        (config.w4, config.h4) = (w4, h4);
        match derive_coeff_sign_source(entry, 1, config) {
            CoeffSignReadSource::Cdf(selector) => self.tile_row(selector.tile_selector()).map(Some),
            CoeffSignReadSource::None | CoeffSignReadSource::SignBit => Ok(None),
        }
    }

    /// Records `culLevel` and `dcCategory` of `tx` in the coefficient contexts.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] outside the tile.
    #[inline]
    pub fn record_coefficients(
        &mut self,
        tx: &TransformBlock,
        cul_level: u8,
        dc_category: u8,
    ) -> Result<()> {
        let [x4, y4, w4, h4] = tx_area4(tx)?;
        self.coeff
            .update_after_coeffs(CoeffContextUpdate {
                plane: tx.plane,
                x4,
                y4,
                w4,
                h4,
                cul_level,
                dc_category,
            })
            .map_err(rule("coefficient contexts"))
    }

    #[inline]
    fn logged_row(
        &mut self,
        context: &'static str,
        select: impl FnOnce(
            &mut TileCdfSubset,
        ) -> core::result::Result<
            &mut [u16],
            splot_decode::codec_shared::tile_payload::cdf::TileCdfError,
        >,
    ) -> Result<&mut [u16]> {
        let recording = self.journal.is_recording();
        let base = if recording {
            self.cdfs.rows_span().0
        } else {
            0
        };
        let row = select(&mut self.cdfs).map_err(rule(context))?;
        if recording {
            self.journal.log(base, row);
        }
        Ok(row)
    }

    #[inline]
    fn tile_row(&mut self, selector: TileCdfSelector) -> Result<&mut [u16]> {
        self.logged_row("CDF row", |cdfs| cdfs.row_mut(selector))
    }
}

/// The `coeff_base` row selection of a level whose parity the block hides.
#[inline(never)]
fn hidden_base_selection(context: CoeffBaseContext, level: &LevelGrid) -> CoeffBaseSelection {
    CoeffBaseContext {
        is_hidden: true,
        ..context
    }
    .select(level)
}

/// The `(Tx_Width_Log2, Tx_Height_Log2)` of a § 9.3 transform size.
///
/// # Errors
/// Returns [`EncoderSyntaxError::Unsupported`] for an unknown size.
pub fn tx_log2(tx_size: usize) -> Result<(u32, u32)> {
    use splot_core::tables::conversion::{TX_HEIGHT_LOG2, TX_WIDTH_LOG2};
    match (TX_WIDTH_LOG2.get(tx_size), TX_HEIGHT_LOG2.get(tx_size)) {
        (Some(&w), Some(&h)) => Ok((w as u32, h as u32)),
        _ => Err(EncoderSyntaxError::Unsupported("transform size")),
    }
}

fn tx_area4(tx: &TransformBlock) -> Result<[usize; 4]> {
    let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
    Ok([
        tx.x >> 2,
        tx.y >> 2,
        (1usize << log2_w) >> 2,
        (1usize << log2_h) >> 2,
    ])
}
