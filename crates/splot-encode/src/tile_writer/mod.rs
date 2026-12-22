// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Tile writer of key and inter frames.
//!
//! [`KeyFrameTileWriter`] walks each [`SuperblockDecision`] in § 5.20.3.1 syntax
//! order, writes every symbol through [`SymbolEncoder`] with the CDF rows and
//! contexts of the decoder's `encoder_syntax` facade, reconstructs each transform
//! block through the facade, and publishes the coded facts back to it.

pub(crate) mod coeffs;
mod decision;
pub(crate) mod filters;

use core::ops::Range;

use crate::encoder_syntax::{
    AMVD_STEPS, CoeffLevels, EncoderReferences, EncoderSyntaxError, FrameStart, IntraTileSyntax,
    LeafBlock, PartitionNode, RowReferences, TileEnd, TransformBlock, TxPartition, WarpModel,
    only_type,
};
use crate::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig, SymbolSink};
use crate::write::WriteError;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_core::symbol::{CdfUpdateMode, CdfValidationMode};
use splot_recon::{DecodedFrame, ReconError};

pub(crate) use decision::{
    BruMode, CompoundMode, CompoundModes, CompoundType, INTRA_MODES, InterMode, InterModes,
    InterPrediction, IntrabcModes, Ist, LeafChoice, MotionVector, Partition, PartitionTree,
    ResidualCoder, SuperblockDecision, TransformDecision, TxType,
};

/// Output byte cap of one tile; larger than any 4096x2160 tile of 10-bit levels needs.
const MAX_TILE_BYTES: usize = 1 << 28;
/// Symbol-operation cap of one tile.
const MAX_TILE_OPERATIONS: usize = 1 << 30;

/// Every partition type, in `PartitionType` index order.
pub(crate) const PARTITIONS: [Partition; 10] = [
    Partition::None,
    Partition::Horz,
    Partition::Vert,
    Partition::Horz3,
    Partition::Vert3,
    Partition::Horz4A,
    Partition::Horz4B,
    Partition::Vert4A,
    Partition::Vert4B,
    Partition::Split,
];

/// Error from the key-frame tile writer.
#[derive(Debug, thiserror::Error)]
pub(crate) enum TileWriterError {
    #[error("unsupported key-frame tile feature: {0}")]
    Unsupported(&'static str),
    #[error("partition {partition:?} is not codable at ({row4}, {col4}): {reason}")]
    Partition {
        partition: Partition,
        row4: u32,
        col4: u32,
        reason: &'static str,
    },
    #[error("decision shape mismatch: {0}")]
    Shape(&'static str),
    #[error("transform block expects {expected} levels, got {actual}")]
    LevelCount { expected: usize, actual: usize },
    #[error("quantized level {0} exceeds the conformance bound")]
    LevelOutOfRange(i32),
    #[error("all superblocks are already written")]
    TileComplete,
    #[error("the encoder was cancelled")]
    Cancelled,
    #[error("{written} of {total} superblocks written")]
    TileIncomplete { written: usize, total: usize },
    #[error(transparent)]
    Syntax(#[from] EncoderSyntaxError),
    #[error(transparent)]
    Symbol(#[from] WriteError),
    #[error(transparent)]
    Recon(#[from] ReconError),
    #[error(transparent)]
    Kernel(#[from] crate::kernels::KernelError),
}

pub(crate) type Result<T> = core::result::Result<T, TileWriterError>;

/// Writes one tile of a frame, one superblock at a time.
pub(crate) struct KeyFrameTileWriter {
    syntax: IntraTileSyntax,
    symbols: SymbolEncoder,
    tile: usize,
    origin: (usize, usize),
    sb_cols: usize,
    superblocks: usize,
    written: usize,
    filters: filters::TileFilters,
    /// § 5.19 `BruTileActive` of this tile in a `use_bru == 1` frame; `None` without BRU.
    bru_tile_active: Option<bool>,
    scratch: WalkScratch,
}

impl KeyFrameTileWriter {
    /// A writer for tile `tile`, in raster order, of the frame `core` coded
    /// with `seq`, predicting from `refs`.
    #[cfg(test)]
    pub(crate) fn new(
        seq: &SequenceHeader,
        core: &FrameHeaderCore,
        refs: &EncoderReferences,
        tile: usize,
    ) -> Result<Self> {
        Self::with_start(seq, core, refs, &refs.frame_start(core)?, tile)
    }

    /// [`Self::new`] starting from the frame's initial `cdfs`.
    pub(crate) fn with_start(
        seq: &SequenceHeader,
        core: &FrameHeaderCore,
        refs: &EncoderReferences,
        cdfs: &FrameStart,
        tile: usize,
    ) -> Result<Self> {
        let syntax = IntraTileSyntax::with_start(seq, core, refs, cdfs, tile)?;
        let (rows, cols) = syntax.tile_ranges();
        let sb4 = syntax.superblock_size4();
        let update = if core.disable_cdf_update == Some(true) {
            CdfUpdateMode::Disabled
        } else {
            CdfUpdateMode::Enabled
        };
        let config = SymbolEncoderConfig::new()
            .with_cdf_update_mode(update)
            .with_cdf_validation_mode(CdfValidationMode::Trusted)
            .with_max_output_bytes(usize::MAX)
            .with_max_operations(usize::MAX);
        #[cfg(test)]
        if tile == 0 {
            DIP_NEW.with_borrow_mut(std::collections::HashSet::clear);
        }
        let mut symbols = SymbolEncoder::with_config(config);
        symbols.pre_reserve(2048);
        Ok(Self {
            syntax,
            symbols,
            tile,
            origin: (rows.start, cols.start),
            sb_cols: cols.len().div_ceil(sb4),
            superblocks: cols.len().div_ceil(sb4) * rows.len().div_ceil(sb4),
            written: 0,
            filters: filters::TileFilters::new(seq, core, tile)?,
            bru_tile_active: None,
            scratch: WalkScratch::default(),
        })
    }

    /// The facade, for planning decisions.
    pub(crate) const fn syntax(&self) -> &IntraTileSyntax {
        &self.syntax
    }

    /// The index of the tile in raster order.
    pub(crate) const fn tile(&self) -> usize {
        self.tile
    }

    /// The root node of the next superblock of the tile in raster order.
    pub(crate) fn next_superblock_root(&self) -> Option<PartitionNode> {
        (self.written < self.superblocks).then(|| {
            let sb4 = self.syntax.superblock_size4();
            self.syntax.superblock_root(
                self.origin.0 + self.written / self.sb_cols * sb4,
                self.origin.1 + self.written % self.sb_cols * sb4,
            )
        })
    }

    /// The facade, for superblocks coded on several facades.
    pub(crate) const fn syntax_mut(&mut self) -> &mut IntraTileSyntax {
        &mut self.syntax
    }

    /// The `(rows, columns)` of superblocks of the tile.
    pub(crate) const fn superblock_grid(&self) -> (usize, usize) {
        (self.superblocks / self.sb_cols, self.sb_cols)
    }

    /// Moves to the first superblock of superblock row `row`, for a writer
    /// that only commits ([`Self::commit_superblock`]) from there on.
    pub(crate) const fn start_at_row(&mut self, row: usize) {
        self.written = row * self.sb_cols;
    }

    /// Resets per-row syntax state and moves to superblock row `row`, reusing
    /// this writer's tile workspace and scratch allocations.
    pub(crate) fn reset_for_row(
        &mut self,
        row: usize,
        initial_cdfs: Option<&crate::encoder_syntax::SavedTileCdfs>,
    ) -> Result<()> {
        self.syntax.reset_for_row(initial_cdfs)?;
        self.written = row * self.sb_cols;
        Ok(())
    }

    /// Sets the § 5.19 `BruTileActive` flag of this tile for a `use_bru == 1` frame.
    #[cold]
    #[inline(never)]
    pub(crate) const fn set_bru_tile_active(&mut self, active: Option<bool>) {
        self.bru_tile_active = active;
    }

    /// Skips pixel prediction/reconstruction during second-pass filter replay.
    pub(crate) const fn set_skip_pixel_recon(&mut self, skip: bool) {
        self.syntax.set_skip_pixel_recon(skip);
    }

    /// Writes the next superblock. After an error the writer state is partial; drop it.
    #[cfg(test)]
    pub(crate) fn write_superblock(
        &mut self,
        decision: &SuperblockDecision,
        coder: &mut impl ResidualCoder,
    ) -> Result<()> {
        self.code_superblock(decision, coder, true, None)
    }

    /// [`Self::write_superblock`] reusing per-frame held reference planes.
    pub(crate) fn write_superblock_with_refs(
        &mut self,
        decision: &SuperblockDecision,
        coder: &mut impl ResidualCoder,
        row_refs: Option<&RowReferences<'_, u16>>,
    ) -> Result<()> {
        self.code_superblock(decision, coder, true, row_refs)
    }

    /// Codes the next superblock into the facade alone: adapting rates in
    /// place of symbols, and no filter syntax.
    pub(crate) fn commit_superblock(
        &mut self,
        decision: &SuperblockDecision,
        coder: &mut impl ResidualCoder,
    ) -> Result<()> {
        self.code_superblock(decision, coder, false, None)
    }

    /// Single-pass direct superblock write driven by `fast`.
    pub(crate) fn write_fast_superblock<T>(
        &mut self,
        row_refs: Option<&RowReferences<'_, u16>>,
        fast: impl FnOnce(&mut Walk<'_, SymbolEncoder>, PartitionNode) -> Result<T>,
    ) -> Result<T> {
        let root = self
            .next_superblock_root()
            .ok_or(TileWriterError::TileComplete)?;
        self.syntax.begin_superblock(root);
        let mut walk = Walk {
            syntax: &mut self.syntax,
            sink: &mut self.symbols,
            filters: Some(&mut self.filters),
            coded: false,
            row_refs,
            scratch: core::mem::take(&mut self.scratch),
        };
        let out = fast(&mut walk, root);
        self.scratch = walk.scratch;
        self.written += 1;
        out
    }

    fn code_superblock(
        &mut self,
        decision: &SuperblockDecision,
        coder: &mut impl ResidualCoder,
        write: bool,
        row_refs: Option<&RowReferences<'_, u16>>,
    ) -> Result<()> {
        let root = self
            .next_superblock_root()
            .ok_or(TileWriterError::TileComplete)?;
        if let Some(mode) = decision.bru_mode {
            return self.code_bru_superblock(root, decision, mode, coder, write);
        }
        self.syntax.begin_superblock(root);
        self.walk_active_superblock(root, decision, coder, write, row_refs)?;
        self.written += 1;
        Ok(())
    }

    fn walk_active_superblock(
        &mut self,
        root: PartitionNode,
        decision: &SuperblockDecision,
        coder: &mut impl ResidualCoder,
        write: bool,
        row_refs: Option<&RowReferences<'_, u16>>,
    ) -> Result<()> {
        if let Some(segment) = decision.segment {
            self.syntax.set_superblock_segment(segment)?;
        }
        if write {
            if self.syntax.sdp_roots(root).is_none() {
                self.filters
                    .write_lr_units(&mut self.syntax, &mut self.symbols, root)?;
            }
            let mut walk = Walk {
                syntax: &mut self.syntax,
                sink: &mut self.symbols,
                filters: Some(&mut self.filters),
                coded: false,
                row_refs,
                scratch: core::mem::take(&mut self.scratch),
            };
            let out = walk.write_node(root, &decision.tree, coder);
            self.scratch = walk.scratch;
            out
        } else {
            let mut sink = crate::rd::coeff_rate::RateSink::adapting();
            let mut walk = Walk::trial(&mut self.syntax, &mut sink);
            walk.scratch = core::mem::take(&mut self.scratch);
            let out = walk.write_node(root, &decision.tree, coder);
            self.scratch = walk.scratch;
            out
        }
    }

    /// Codes one superblock of a `use_bru == 1` frame: writes `bru_mode` when
    /// `BruTileActive`, records the superblock mode for loop-filter gating,
    /// and for non-active superblocks walks the unread/none partition tree
    /// through § 5.20.5.2 `bru_mode_info()`.
    #[cold]
    #[inline(never)]
    fn code_bru_superblock(
        &mut self,
        root: PartitionNode,
        decision: &SuperblockDecision,
        mode: BruMode,
        coder: &mut impl ResidualCoder,
        write: bool,
    ) -> Result<()> {
        self.syntax.begin_superblock(root);
        if write && self.bru_tile_active == Some(true) {
            self.syntax.write_bru_mode(mode, &mut self.symbols)?;
        }
        self.filters.record_bru_mode(root, mode);
        if mode == BruMode::Active {
            self.walk_active_superblock(root, decision, coder, write, None)?;
        } else {
            if write && self.syntax.sdp_roots(root).is_none() {
                self.filters
                    .write_lr_units(&mut self.syntax, &mut self.symbols, root)?;
            }
            self.write_bru_non_active_node(root, write)?;
        }
        self.written += 1;
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn write_bru_non_active_node(&mut self, node: PartitionNode, write: bool) -> Result<()> {
        if !self.syntax.in_frame(node) {
            return Ok(());
        }
        if let Some(partition) = self.syntax.partition_options(node)?.unread()
            && partition != Partition::None
        {
            for child in self.syntax.children(node, partition)? {
                self.write_bru_non_active_node(child, write)?;
            }
            return Ok(());
        }
        let leaf = self.syntax.leaf(node)?;
        if write {
            self.filters
                .write_bru_leaf_syntax(&mut self.syntax, &mut self.symbols, &leaf)?;
        }
        self.filters.code_bru_leaf(&mut self.syntax, &leaf)?;
        Ok(())
    }

    /// Runs `probe` on the facade at the root of every superblock of the tile
    /// in raster order, before any superblock is written.
    pub(crate) fn probe_superblocks(
        &mut self,
        mut probe: impl FnMut(&mut IntraTileSyntax, PartitionNode) -> Result<()>,
    ) -> Result<()> {
        let sb4 = self.syntax.superblock_size4();
        for index in 0..self.superblocks {
            let root = self.syntax.superblock_root(
                self.origin.0 + index / self.sb_cols * sb4,
                self.origin.1 + index % self.sb_cols * sb4,
            );
            self.syntax.begin_superblock(root);
            probe(&mut self.syntax, root)?;
        }
        Ok(())
    }

    /// Runs `search` on the facade at the start of the next superblock, then
    /// rolls the facade back, so the superblock is still to be written.
    pub(crate) fn search_superblock<T>(
        &mut self,
        search: impl FnOnce(&mut IntraTileSyntax, PartitionNode) -> Result<T>,
    ) -> Result<T> {
        let root = self
            .next_superblock_root()
            .ok_or(TileWriterError::TileComplete)?;
        self.syntax.begin_superblock(root);
        let saved = self.syntax.snapshot(root)?;
        let found = search(&mut self.syntax, root);
        self.syntax.restore(&saved)?;
        found
    }

    /// Plans the following superblocks at the codable qindex nearest
    /// `target`; returns it.
    pub(crate) fn set_superblock_qindex(&mut self, target: u32) -> Result<u32> {
        Ok(self.syntax.set_superblock_qindex(target)?)
    }

    /// Sets the loop-filter choices the following superblocks code.
    pub(crate) fn set_filter_syntax(&mut self, syntax: filters::FilterSyntax) {
        self.filters.set_syntax(syntax);
    }

    /// The `tile_data` bytes and the reconstructed frame.
    #[cfg(test)]
    pub(crate) fn finish(self) -> Result<(Vec<u8>, DecodedFrame<u16>)> {
        let (tile, recon, ..) = self.finish_with_filters()?;
        Ok((tile, recon))
    }

    /// [`Self::finish`] plus the tile's final CDFs, the filter records and the
    /// coded filter choices.
    pub(crate) fn finish_with_filters(
        self,
    ) -> Result<(Vec<u8>, DecodedFrame<u16>, TileEnd, filters::CodedFilters)> {
        if self.written != self.superblocks {
            return Err(TileWriterError::TileIncomplete {
                written: self.written,
                total: self.superblocks,
            });
        }
        #[cfg(test)]
        {
            let (pred_coded, pred_hits) = self.syntax.coded_segment_predictions();
            let ext_coded = self.syntax.coded_ext_segment_ids();
            let mut stats = CODED_EXT_SEG.get();
            stats[2] += pred_coded;
            stats[3] += pred_hits;
            stats[4] += ext_coded;
            CODED_EXT_SEG.set(stats);
        }
        let (recon, cdfs) = self.syntax.finish()?;
        Ok((
            finish_tile_symbols(self.symbols)?,
            recon,
            cdfs,
            self.filters.finish()?,
        ))
    }

    /// Finishes a second-pass filter replay tile without freezing `recon`.
    pub(crate) fn finish_replay(self) -> Result<(Vec<u8>, TileEnd, filters::CodedFilters)> {
        if self.written != self.superblocks {
            return Err(TileWriterError::TileIncomplete {
                written: self.written,
                total: self.superblocks,
            });
        }
        let cdfs = self.syntax.finish_syntax_only();
        Ok((
            finish_tile_symbols(self.symbols)?,
            cdfs,
            self.filters.finish()?,
        ))
    }
}

fn finish_tile_symbols(symbols: SymbolEncoder) -> Result<Vec<u8>> {
    let out = symbols.finish()?;
    if out.operation_count() > MAX_TILE_OPERATIONS {
        return Err(splot_core::write::WriteError::SymbolOperationLimit {
            requested: out.operation_count(),
            limit: MAX_TILE_OPERATIONS,
        }
        .into());
    }
    let bytes = out.into_bytes();
    if bytes.len() > MAX_TILE_BYTES {
        return Err(splot_core::write::WriteError::SymbolOutputTooLarge {
            requested: bytes.len(),
            limit: MAX_TILE_BYTES,
        }
        .into());
    }
    Ok(bytes)
}

#[cfg(test)]
thread_local! {
    /// Compound leaves of the final passes on this thread: weighted
    /// `COMPOUND_AVERAGE`, wedge, difference-weighted, and masked
    /// `NEAR_NEARMV`; then inter-intra leaves, those of them at the left
    /// edge of a tile that does not start the frame, and BAWP leaves.
    pub(crate) static CODED_TYPES: core::cell::Cell<[usize; 7]> =
        const { core::cell::Cell::new([0; 7]) };
}

/// A DIP prediction at a leaf position and size (tests only).
#[cfg(test)]
pub(crate) type DipLeaf = ((usize, usize, usize), crate::encoder_syntax::Dip);

#[cfg(test)]
thread_local! {
    /// Compound leaves of the final passes on this thread: same-reference
    /// `NEAR_NEWMV` and `NEW_NEWMV`, pairs with a reference ranked 4 or
    /// later, `JOINT_NEWMV` with `jmvd_scale_mode > 0`, and adaptive-MVD
    /// compound leaves.
    pub(crate) static CODED_MODES: core::cell::Cell<[usize; 5]> =
        const { core::cell::Cell::new([0; 5]) };
    /// Wedge inter-intra leaves of the final passes on this thread.
    pub(crate) static CODED_WEDGE_INTERINTRA: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
    /// `WARPMV` inter-intra and compound `LOCALWARP` leaves of the final
    /// passes on this thread.
    pub(crate) static CODED_WARP_TOOLS: core::cell::Cell<[usize; 2]> =
        const { core::cell::Cell::new([0; 2]) };
    /// `INTRA_REGION` nodes of the final passes on this thread.
    pub(crate) static CODED_REGIONS: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
    /// Extended segmentation counters of the final passes on this thread:
    /// `[skip_leaves, globalmv_leaves, pred_coded, pred_hits, ext_coded]`.
    pub(crate) static CODED_EXT_SEG: core::cell::Cell<[u64; 5]> =
        const { core::cell::Cell::new([0; 5]) };
    /// Leaves of the final passes on this thread that code explicit CFL
    /// alphas with alpha 0 in one plane.
    pub(crate) static CFL_ZERO_CODED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// IntraBC leaves of the final passes on this thread under 8 samples on
    /// a side, and those of them that code chroma.
    pub(crate) static SMALL_INTRABC: core::cell::Cell<[usize; 2]> =
        const { core::cell::Cell::new([0; 2]) };
    /// IntraBC leaves of the final passes on this thread with a fractional
    /// block vector.
    pub(crate) static QUARTER_INTRABC: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// IntraBC leaves of the final passes on this thread with `morph_pred = 1`.
    pub(crate) static MORPH_INTRABC: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// IntraBC leaves the final passes coded on this thread.
    pub(crate) static CODED_INTRABC: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Intra leaves of the final passes on this thread that code a DIP
    /// prediction that only the wider DIP search offers.
    pub(crate) static DIP_CODED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// SDP trees of the final passes on this thread.
    pub(crate) static SDP_CODED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Intra leaves of the final passes on this thread with DPCM luma and
    /// with DPCM chroma.
    pub(crate) static DPCM_CODED: core::cell::Cell<[usize; 2]> =
        const { core::cell::Cell::new([0; 2]) };
    /// Coded IDTX blocks of lossless inter leaves of the final passes on this
    /// thread: 4x4 luma, larger luma (`lossless_tx_size = 1`), then chroma of
    /// a `lossless_tx_size = 1` leaf, of another leaf at least 8x8, and of a
    /// leaf 4 wide or high (in 4:2:0, a chroma reference in another leaf).
    pub(crate) static LOSSLESS_IDTX_CODED: core::cell::Cell<[usize; 5]> =
        const { core::cell::Cell::new([0; 5]) };
    /// Lossless FSC intra leaves of the final passes on this thread with
    /// `lossless_tx_size` 0 and 1, then lossless inter luma blocks on the FSC
    /// coefficient path.
    pub(crate) static LOSSLESS_FSC_CODED: core::cell::Cell<[usize; 3]> =
        const { core::cell::Cell::new([0; 3]) };
    /// Lossless palette leaves of the final passes on this thread.
    pub(crate) static LOSSLESS_PALETTE_CODED: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
    /// U blocks of lossless IntraBC leaves at least 8x8 with 4x4 units on
    /// this thread's final passes whose type differs from the collocated luma
    /// unit (§ 5.20.7.29: `FrameIsIntra` chroma takes the leaf's first unit).
    pub(crate) static LOSSLESS_INTRABC_CHROMA: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
    /// The DIP predictions that only the wider DIP search offers (a rank
    /// below the best SATD, or a best that loses to the angular SATD), by
    /// leaf position and size.
    pub(crate) static DIP_NEW: core::cell::RefCell<std::collections::HashSet<DipLeaf>> =
        core::cell::RefCell::new(std::collections::HashSet::new());
}

#[cfg(test)]
thread_local! {
    /// Single-reference leaves of the final passes on this thread: TIP
    /// `NEWMV`, BAWP `NEARMV`, BAWP without chroma weighting, TIP `NEWMV`
    /// with `use_amvd`, and TIP `NEARMV`.
    pub(crate) static CODED_SINGLE: core::cell::Cell<[usize; 5]> =
        const { core::cell::Cell::new([0; 5]) };
    /// Non-TIP single `NEWMV` leaves of the final passes on this thread with
    /// an explicit block precision (`flex_mvres`), a precision coarser than
    /// half-pel (`1`-pel, `4`-pel or `8`-pel), and `use_amvd`.
    pub(crate) static CODED_MVD: core::cell::Cell<[usize; 3]> =
        const { core::cell::Cell::new([0; 3]) };
}

/// Adds the coded IDTX `blocks` of a lossless inter leaf of `(width,
/// height)` with `levels` to [`LOSSLESS_IDTX_CODED`].
#[cfg(test)]
fn count_lossless_idtx((w, h): (usize, usize), blocks: &[TransformBlock], levels: &[Vec<i32>]) {
    let large = blocks.iter().any(|tx| tx.plane == 0 && tx.tx_size > 0);
    let mut counts = LOSSLESS_IDTX_CODED.get();
    for (tx, levels) in blocks.iter().zip(levels) {
        if tx.tx_type != TxType::Idtx || levels.iter().all(|&l| l == 0) {
            continue;
        }
        let slot = match (tx.plane, large) {
            (0, _) => usize::from(tx.tx_size > 0),
            (_, true) => 2,
            _ if w.min(h) >= 8 => 3,
            _ => 4,
        };
        counts[slot] += 1;
    }
    LOSSLESS_IDTX_CODED.set(counts);
}

/// Adds the U blocks of a lossless IntraBC leaf of `(width, height)` whose
/// type differs from the collocated luma 4x4 unit to [`LOSSLESS_INTRABC_CHROMA`].
#[cfg(test)]
fn count_intrabc_chroma((w, h): (usize, usize), blocks: &[TransformBlock]) {
    let plane = |p: usize| blocks.iter().filter(move |tx| tx.plane == p);
    if w.min(h) < 8 || blocks.iter().any(|tx| tx.tx_size > 0) {
        return;
    }
    let origin = |p: usize| {
        let x = plane(p).map(|tx| tx.x).min();
        Some((x?, plane(p).map(|tx| tx.y).min()?))
    };
    let (Some((lx, ly)), Some((cx, cy))) = (origin(0), origin(1)) else {
        return;
    };
    let columns = plane(1).filter(|tx| tx.y == cy).count() * 4;
    let rows = plane(1).filter(|tx| tx.x == cx).count() * 4;
    let (sx, sy) = (usize::from(columns < w), usize::from(rows < h));
    let differs = plane(1)
        .filter(|chroma| {
            let (x, y) = (lx + ((chroma.x - cx) << sx), ly + ((chroma.y - cy) << sy));
            plane(0).any(|luma| luma.x == x && luma.y == y && luma.tx_type != chroma.tx_type)
        })
        .count();
    LOSSLESS_INTRABC_CHROMA.set(LOSSLESS_INTRABC_CHROMA.get() + differs);
}

#[cfg(test)]
fn count_coded_type(prediction: InterPrediction, tile_edge: bool, references: usize) {
    let mut warp_tools = CODED_WARP_TOOLS.get();
    match prediction {
        InterPrediction::Warp(modes) => warp_tools[0] += usize::from(modes.interintra.is_some()),
        InterPrediction::Compound(modes) => warp_tools[1] += usize::from(modes.local_warp),
        _ => {}
    }
    CODED_WARP_TOOLS.set(warp_tools);
    if let InterPrediction::Compound(modes) = prediction {
        let mut modes_seen = CODED_MODES.get();
        let same = modes.refs.0 == modes.refs.1;
        modes_seen[0] += usize::from(same && modes.mode == CompoundMode::NearNew);
        modes_seen[1] += usize::from(same && modes.mode == CompoundMode::NewNew);
        modes_seen[2] += usize::from(modes.refs.1 >= 3);
        modes_seen[3] +=
            usize::from(modes.mode == CompoundMode::JointNew && modes.jmvd_scale_mode > 0);
        modes_seen[4] += usize::from(
            modes.amvd
                && !matches!(
                    modes.mode,
                    CompoundMode::NearNear | CompoundMode::GlobalGlobal
                ),
        );
        CODED_MODES.set(modes_seen);
    }
    let mut counts = CODED_TYPES.get();
    if let InterPrediction::Single(single) = prediction {
        let wedge = single.interintra.is_some_and(|ii| ii.wedge.is_some());
        CODED_WEDGE_INTERINTRA.set(CODED_WEDGE_INTERINTRA.get() + usize::from(wedge));
        let mut seen = CODED_SINGLE.get();
        seen[0] += usize::from(single.ref_frame == references && single.mode == InterMode::New);
        seen[1] += usize::from(single.bawp.is_some() && single.mode == InterMode::Near);
        seen[2] += usize::from(single.bawp.is_some_and(|bawp| !bawp.chroma));
        seen[3] += usize::from(single.ref_frame == references && single.amvd);
        seen[4] += usize::from(single.ref_frame == references && single.mode == InterMode::Near);
        CODED_SINGLE.set(seen);
        if single.ref_frame < references && single.mode == InterMode::New {
            let mut mvd = CODED_MVD.get();
            mvd[0] += usize::from(single.precision.is_some());
            mvd[1] += usize::from(
                single
                    .precision
                    .is_some_and(|p| p < crate::encoder_syntax::MV_PRECISION_EIGHTH_PEL - 2),
            );
            mvd[2] += usize::from(single.amvd);
            CODED_MVD.set(mvd);
        }
        counts[4] += usize::from(single.interintra.is_some());
        counts[5] += usize::from(single.interintra.is_some() && tile_edge);
        counts[6] += usize::from(single.bawp.is_some());
        CODED_TYPES.set(counts);
    }
    let InterPrediction::Compound(modes) = prediction else {
        return;
    };
    match modes.blend {
        CompoundType::Average { cwp } => counts[0] += usize::from(cwp > 0),
        CompoundType::Wedge { .. } => counts[1] += 1,
        CompoundType::DiffWeighted { .. } => counts[2] += 1,
    }
    counts[3] += usize::from(
        modes.mode == CompoundMode::NearNear
            && !matches!(modes.blend, CompoundType::Average { .. }),
    );
    CODED_TYPES.set(counts);
}

/// One syntax pass over a tile: the facade, a symbol sink, and the filter
/// state. The final pass codes into the [`SymbolEncoder`] with the filters; an
/// RD trial prices into a rate sink without them, because the filter syntax
/// does not depend on the trial and the filter state does not roll back.
#[derive(Default)]
struct WalkScratch {
    levels: Vec<Vec<i32>>,
    eobs: Vec<usize>,
    predictions: [Vec<u16>; 2],
    coeff_grid: Option<CoeffLevels>,
}

pub(crate) struct Walk<'a, S> {
    pub(crate) syntax: &'a mut IntraTileSyntax,
    pub(crate) sink: &'a mut S,
    filters: Option<&'a mut filters::TileFilters>,
    /// Whether the walk has written a nonzero coefficient.
    pub(crate) coded: bool,
    row_refs: Option<&'a RowReferences<'a, u16>>,
    scratch: WalkScratch,
}

impl<'a, S: SymbolSink> Walk<'a, S> {
    /// A trial pass that skips the filter syntax.
    pub(crate) fn trial(syntax: &'a mut IntraTileSyntax, sink: &'a mut S) -> Self {
        Self {
            syntax,
            sink,
            filters: None,
            coded: false,
            row_refs: None,
            scratch: WalkScratch::default(),
        }
    }

    /// Writes loop-restoration unit syntax for `root` when tile filters are attached.
    pub(crate) fn write_lr_units(&mut self, root: PartitionNode) -> Result<()> {
        if let Some(filters) = self.filters.as_deref_mut() {
            filters.write_lr_units(self.syntax, self.sink, root)?;
        }
        Ok(())
    }

    fn write_node(
        &mut self,
        node: PartitionNode,
        tree: &PartitionTree,
        coder: &mut impl ResidualCoder,
    ) -> Result<()> {
        if !self.syntax.in_frame(node) {
            return Ok(());
        }
        let sdp = self.syntax.sdp_roots(node);
        let partition = match (tree, sdp) {
            (PartitionTree::Sdp { luma, chroma }, Some((luma_root, chroma_root))) => {
                #[cfg(test)]
                if self.filters.is_some() {
                    SDP_CODED.set(SDP_CODED.get() + 1);
                }
                let superblock = node.dimensions()?.0 == self.syntax.superblock_size4() * 4;
                for (root, tree) in [(luma_root, luma), (chroma_root, chroma)] {
                    if superblock && let Some(filters) = self.filters.as_deref_mut() {
                        filters.write_lr_units(self.syntax, self.sink, root)?;
                    }
                    self.write_node(root, tree, coder)?;
                }
                return Ok(());
            }
            (PartitionTree::Leaf(_), None) => Partition::None,
            (PartitionTree::Split { kind, .. } | PartitionTree::Region { kind, .. }, None) => *kind,
            _ => return Err(TileWriterError::Shape("SDP tree at a shared node or none")),
        };
        self.write_partition(node, partition)?;
        self.write_region_type(node, tree)?;
        match tree {
            PartitionTree::Leaf(choice) => {
                let leaf = self.syntax.leaf(node)?;
                #[cfg(feature = "search-observer")]
                coder.written(*choice);
                self.write_leaf(&leaf, *choice, coder, 0..3).map(drop)
            }
            PartitionTree::Split { kind, children } => {
                let calls = self.syntax.children(node, *kind)?;
                if calls.len() != children.len() {
                    return Err(TileWriterError::Shape("child count"));
                }
                for (call, child) in calls.into_iter().zip(children) {
                    self.write_node(call, child, coder)?;
                }
                Ok(())
            }
            PartitionTree::Region { kind, luma, chroma } => {
                #[cfg(test)]
                if self.filters.is_some() {
                    CODED_REGIONS.set(CODED_REGIONS.get() + 1);
                }
                let (calls, chroma_node) = self.syntax.region_children(node, *kind)?;
                if calls.len() != luma.len() {
                    return Err(TileWriterError::Shape("child count"));
                }
                for (call, child) in calls.into_iter().zip(luma) {
                    self.write_node(call, child, coder)?;
                }
                let leaf = self.syntax.leaf(chroma_node)?;
                #[cfg(feature = "search-observer")]
                coder.written(*chroma);
                self.write_leaf(&leaf, *chroma, coder, 0..3).map(drop)
            }
            PartitionTree::Sdp { .. } => Err(TileWriterError::Shape("SDP tree")),
        }
    }

    /// The `region_type` of a non-`NONE` `tree` at `node` that codes one
    /// (§ 5.20.3.1): `INTRA_REGION` for a region, else `MIXED_REGION`.
    pub(crate) fn write_region_type(
        &mut self,
        node: PartitionNode,
        tree: &PartitionTree,
    ) -> Result<()> {
        let (kind, intra) = match tree {
            PartitionTree::Split { kind, .. } => (*kind, false),
            PartitionTree::Region { kind, .. } => (*kind, true),
            _ => return Ok(()),
        };
        if intra || self.syntax.codes_region_type(node, kind)? {
            self.syntax
                .write_region_type(node, kind, intra, self.sink)?;
        }
        Ok(())
    }

    /// The § 5.20.3.2 `read_partition` symbols that select `partition`.
    pub(crate) fn write_partition(
        &mut self,
        node: PartitionNode,
        partition: Partition,
    ) -> Result<()> {
        let options = self.syntax.partition_options(node)?;
        self.write_partition_with_options(node, options, partition)
    }

    pub(crate) fn write_partition_with_options(
        &mut self,
        node: PartitionNode,
        options: crate::encoder_syntax::PartitionOptions,
        partition: Partition,
    ) -> Result<()> {
        self.syntax
            .write_partition_with_options(node, options, partition, self.sink)
            .map_err(|error| match error {
                EncoderSyntaxError::Unsupported(reason) => TileWriterError::Partition {
                    partition,
                    row4: u32::try_from(node.row4()).unwrap_or(u32::MAX),
                    col4: u32::try_from(node.col4()).unwrap_or(u32::MAX),
                    reason,
                },
                error => error.into(),
            })
    }

    /// Codes the blocks of `planes` of `leaf` under `choice`, then writes the
    /// leaf syntax in order: `is_inter`, `cdef_idx`, the modes, the palette
    /// color map, the luma transform partition, and the coefficients of
    /// `planes`. Only a pass over all planes publishes the leaf. An inter leaf codes every plane. Returns
    /// the leaf's transform blocks.
    pub(crate) fn write_leaf_into(
        &mut self,
        leaf: &LeafBlock,
        choice: LeafChoice,
        coder: &mut impl ResidualCoder,
        planes: Range<usize>,
        blocks: &mut Vec<TransformBlock>,
    ) -> Result<()> {
        if let Some(modes) = choice.inter {
            #[cfg(test)]
            if self.filters.is_some() {
                let cols = self.syntax.tile_ranges().1;
                count_coded_type(
                    modes,
                    cols.start > 0 && leaf.col4() == cols.start,
                    self.syntax.reference_count(),
                );
            }
            if self.syntax.dpcm_allowed() {
                self.syntax
                    .set_leaf_lossless_tx_size(choice.lossless_tx_size);
            }
            return self.write_inter_leaf_into(leaf, (modes, choice.tx_partition), coder, blocks);
        }
        self.write_leaf(leaf, choice, coder, planes)?;
        Ok(())
    }

    pub(crate) fn write_leaf(
        &mut self,
        leaf: &LeafBlock,
        choice: LeafChoice,
        coder: &mut impl ResidualCoder,
        planes: Range<usize>,
    ) -> Result<Vec<TransformBlock>> {
        if let Some(modes) = choice.inter {
            #[cfg(test)]
            if self.filters.is_some() {
                let cols = self.syntax.tile_ranges().1;
                count_coded_type(
                    modes,
                    cols.start > 0 && leaf.col4() == cols.start,
                    self.syntax.reference_count(),
                );
            }
            if self.syntax.dpcm_allowed() {
                self.syntax
                    .set_leaf_lossless_tx_size(choice.lossless_tx_size);
            }
            return self.write_inter_leaf(leaf, (modes, choice.tx_partition), coder);
        }
        if let Some(modes) = choice.intrabc {
            if self.syntax.dpcm_allowed() {
                self.syntax
                    .set_leaf_lossless_tx_size(choice.lossless_tx_size);
            }
            return self.write_intrabc_leaf(leaf, (modes, choice.tx_partition), coder);
        }
        let LeafChoice {
            modes,
            tx_partition,
            dpcm,
            ..
        } = choice;
        #[cfg(test)]
        if self.filters.is_some()
            && matches!(modes.uv_mode,
                crate::encoder_syntax::ChromaMode::Cfl { alpha_u, alpha_v }
                    if alpha_u == 0 || alpha_v == 0)
        {
            CFL_ZERO_CODED.set(CFL_ZERO_CODED.get() + 1);
        }
        #[cfg(test)]
        if self.filters.is_some()
            && modes.dip.is_some_and(|dip| {
                DIP_NEW.with_borrow(|set| {
                    set.contains(&((leaf.row4(), leaf.col4(), leaf.block_size()), dip))
                })
            })
        {
            DIP_CODED.set(DIP_CODED.get() + 1);
        }
        #[cfg(test)]
        if self.filters.is_some() {
            let [y, uv] = DPCM_CODED.get();
            DPCM_CODED.set([y + usize::from(dpcm.y), uv + usize::from(dpcm.uv)]);
        }
        #[cfg(test)]
        if self.filters.is_some() && modes.palette.is_some() && self.syntax.dpcm_allowed() {
            LOSSLESS_PALETTE_CODED.set(LOSSLESS_PALETTE_CODED.get() + 1);
        }
        if let Some(palette) = &modes.palette {
            self.syntax
                .set_palette_map(coder.palette_map(leaf, palette)?);
        }
        if self.syntax.dpcm_allowed() {
            self.syntax.set_leaf_dpcm(dpcm);
            self.syntax
                .set_leaf_lossless_tx_size(choice.lossless_tx_size);
        }
        let mut blocks = self
            .syntax
            .plan_leaf_partitioned(leaf, modes, tx_partition)?;
        #[cfg(test)]
        if self.filters.is_some() && modes.fsc && self.syntax.dpcm_allowed() {
            let mut counts = LOSSLESS_FSC_CODED.get();
            counts[usize::from(blocks.iter().any(|tx| tx.plane == 0 && tx.tx_size > 0))] += 1;
            LOSSLESS_FSC_CODED.set(counts);
        }
        let mut levels = core::mem::take(&mut self.scratch.levels);
        for v in &mut levels {
            v.clear();
        }
        if levels.len() < blocks.len() {
            levels.resize_with(blocks.len(), Vec::new);
        }
        let mut block_eobs = core::mem::take(&mut self.scratch.eobs);
        block_eobs.resize(blocks.len(), 0);
        let mut done_arr = [false; 64];
        let mut done_vec = Vec::new();
        let done = if blocks.len() <= done_arr.len() {
            &mut done_arr[..blocks.len()]
        } else {
            done_vec.resize(blocks.len(), false);
            &mut done_vec[..]
        };
        let [mut prediction, mut v_prediction] = core::mem::take(&mut self.scratch.predictions);
        // Luma first: the decoder reconstructs CFL chroma after the whole luma.
        for luma in [true, false] {
            for index in 0..blocks.len() {
                let tx = blocks[index];
                if !planes.contains(&tx.plane) || (tx.plane == 0) != luma || done[index] {
                    continue;
                }
                let needs_pred = coder.needs_prediction();
                if needs_pred {
                    self.syntax.predict_into(index, &mut prediction)?;
                }
                if let Some(v_index) = chroma_partner(&blocks, &tx) {
                    let v = blocks[v_index];
                    if needs_pred {
                        self.syntax.predict_into(v_index, &mut v_prediction)?;
                    }
                    let [u_decision, v_decision] =
                        self.code_chroma_pair(coder, [&tx, &v], [&prediction, &v_prediction])?;
                    blocks[index].cctx = u_decision.cctx;
                    let u_eob = if u_decision.levels.is_empty() {
                        0
                    } else {
                        coeffs::eob(&tx, &u_decision.levels)?
                    };
                    let v_eob = if v_decision.levels.is_empty() {
                        0
                    } else {
                        coeffs::eob(&v, &v_decision.levels)?
                    };
                    block_eobs[index] = u_eob;
                    block_eobs[v_index] = v_eob;
                    if self.syntax.skips_pixel_recon() {
                        self.syntax.publish_unit_only(index)?;
                        self.syntax.publish_unit_only(v_index)?;
                    } else if u_decision.cctx == 0 {
                        self.syntax.reconstruct_as_with_eob(
                            index,
                            &tx,
                            &u_decision.levels,
                            u_eob,
                        )?;
                        self.syntax.reconstruct_as_with_eob(
                            v_index,
                            &v,
                            &v_decision.levels,
                            v_eob,
                        )?;
                    } else {
                        let levels = [u_decision.levels.as_slice(), &v_decision.levels];
                        let u = &blocks[index];
                        self.syntax
                            .reconstruct_cctx_pair([index, v_index], u, levels)?;
                    }
                    coder.reconstructed(self.syntax, &tx)?;
                    coder.reconstructed(self.syntax, &v)?;
                    levels[index] = u_decision.levels;
                    levels[v_index] = v_decision.levels;
                    done[index] = true;
                    done[v_index] = true;
                    continue;
                }
                let decision = if tx.plane == 0 {
                    self.code_luma(coder, &tx, &prediction)?
                } else {
                    code_as(self.syntax, coder, &tx, &prediction)?
                };
                let tx = &mut blocks[index];
                *tx = TransformBlock {
                    tx_type: decision.tx_type,
                    ist: decision.ist,
                    ..*tx
                };
                let eob = if decision.levels.is_empty() || self.syntax.uses_fsc(tx) {
                    None
                } else {
                    Some(coeffs::eob(tx, &decision.levels)?)
                };
                block_eobs[index] = eob.unwrap_or(0);
                if self.syntax.skips_pixel_recon() {
                    self.syntax.publish_unit_only(index)?;
                } else if let Some(eob) = eob {
                    self.syntax
                        .reconstruct_as_with_eob(index, tx, &decision.levels, eob)?;
                } else {
                    self.syntax.reconstruct_as(index, tx, &decision.levels)?;
                }
                coder.reconstructed(self.syntax, tx)?;
                levels[index] = decision.levels;
                done[index] = true;
            }
        }
        self.scratch.predictions = [prediction, v_prediction];
        #[cfg(test)]
        if self.filters.is_some() {
            let mut stats = CODED_EXT_SEG.get();
            stats[0] += u64::from(self.syntax.leaf_segment_skip());
            stats[1] += u64::from(self.syntax.leaf_segment_globalmv());
            CODED_EXT_SEG.set(stats);
        }
        self.syntax.write_segment_id_pre_skip(leaf, self.sink)?;
        self.syntax.write_is_inter(leaf, false, self.sink)?;
        self.syntax.write_use_intrabc(leaf, None, self.sink)?;
        self.syntax.write_segment_id(leaf, false, self.sink)?;
        if let Some(filters) = self.filters.as_deref_mut() {
            filters.write_leaf_syntax(self.syntax, self.sink, leaf, false)?;
        }
        self.syntax.write_intra_modes(leaf, modes, self.sink)?;
        self.syntax.write_palette_tokens(self.sink)?;
        let sink = &mut *self.sink;
        self.syntax
            .code_luma_tx_partition(leaf, tx_partition, |cdf, value| {
                coeffs::write_symbol(sink, cdf, value)
            })?;
        let mut eob_u = 0;
        let mut coeff_grid = self.scratch.coeff_grid.take();
        for ((tx, lvls), eob) in blocks.iter().zip(&levels).zip(&mut block_eobs) {
            if !planes.contains(&tx.plane) {
                *eob = 0;
                continue;
            }
            let known_eob = (!self.syntax.uses_fsc(tx)).then_some(*eob);
            *eob = coeffs::write_coeffs_with_eob_in(
                self.syntax,
                self.sink,
                tx,
                lvls,
                tx.plane == 2 && eob_u != 0,
                known_eob,
                Some(&mut coeff_grid),
            )?;
            if tx.plane == 1 {
                eob_u = *eob;
            }
            self.coded |= *eob > 0;
        }
        self.scratch.coeff_grid = coeff_grid;
        if planes == (0..3) {
            self.syntax.publish_intra_leaf(leaf, modes)?;
            if let Some(filters) = self.filters.as_deref_mut() {
                filters.record_leaf(self.syntax, leaf, &blocks, &block_eobs)?;
            }
        }
        self.scratch.eobs = block_eobs;
        for v in &mut levels {
            v.clear();
        }
        self.scratch.levels = levels;
        Ok(blocks)
    }

    /// Codes the inter leaf `leaf` under `prediction`: its residual over the
    /// motion compensated prediction, then `skip_mode` and `is_inter`,
    /// `skip_txfm`, `cdef_idx`, the reference and mode syntax, the motion
    /// vector differences, `interp_filter`, and the residual. A leaf whose levels are all zero
    /// codes `skip_txfm = 1`.
    fn write_inter_leaf(
        &mut self,
        leaf: &LeafBlock,
        (prediction, tx_partition): (InterPrediction, TxPartition),
        coder: &mut impl ResidualCoder,
    ) -> Result<Vec<TransformBlock>> {
        let mut blocks = Vec::with_capacity(8);
        self.write_inter_leaf_into(leaf, (prediction, tx_partition), coder, &mut blocks)?;
        Ok(blocks)
    }

    fn write_inter_leaf_into(
        &mut self,
        leaf: &LeafBlock,
        (prediction, tx_partition): (InterPrediction, TxPartition),
        coder: &mut impl ResidualCoder,
        blocks: &mut Vec<TransformBlock>,
    ) -> Result<()> {
        let prediction = snap_prediction(self.syntax, leaf, prediction)?;
        self.syntax.plan_inter_leaf_partitioned_into_with_refs(
            leaf,
            prediction,
            tx_partition,
            self.row_refs,
            blocks,
        )?;
        let skip = if self.syntax.leaf_segment_skip() {
            for v in &mut self.scratch.levels {
                v.clear();
            }
            true
        } else {
            self.code_inter_residual_in(leaf, blocks, coder)?
        };
        #[cfg(test)]
        if self.filters.is_some() && self.syntax.dpcm_allowed() {
            count_lossless_idtx(leaf.dimensions()?, blocks, &self.scratch.levels);
            let fsc = blocks.iter().filter(|tx| self.syntax.uses_fsc(tx)).count();
            let mut counts = LOSSLESS_FSC_CODED.get();
            counts[2] += fsc;
            LOSSLESS_FSC_CODED.set(counts);
        }
        #[cfg(test)]
        if self.filters.is_some() {
            let mut stats = CODED_EXT_SEG.get();
            stats[0] += u64::from(self.syntax.leaf_segment_skip());
            stats[1] += u64::from(self.syntax.leaf_segment_globalmv());
            CODED_EXT_SEG.set(stats);
        }
        self.syntax.write_segment_id_pre_skip(leaf, self.sink)?;
        self.syntax.write_is_inter(leaf, true, self.sink)?;
        self.syntax.write_skip_txfm(leaf, skip, self.sink)?;
        self.syntax.write_segment_id(leaf, skip, self.sink)?;
        if let Some(filters) = self.filters.as_deref_mut() {
            filters.write_leaf_syntax(self.syntax, self.sink, leaf, skip)?;
        }
        self.syntax.write_inter_modes_and_mvds(leaf, self.sink)?;
        self.syntax.write_interp_filter(leaf, self.sink)?;
        if !skip {
            let sink = &mut *self.sink;
            self.syntax
                .code_luma_tx_partition(leaf, tx_partition, |cdf, value| {
                    coeffs::write_symbol(sink, cdf, value)
                })?;
            self.write_scratch_residual_with_eobs(blocks)?;
        }
        if let Some(filters) = self.filters.as_deref_mut() {
            filters.record_inter_leaf(self.syntax, leaf, skip)?;
        }
        self.syntax.publish_inter_leaf(leaf, skip)?;
        Ok(())
    }

    /// Codes the IntraBC leaf `leaf` of `modes`: its residual over the copy,
    /// then `use_intrabc` and `skip_txfm`, `cdef_idx`, the IntraBC syntax and
    /// the residual. A leaf whose levels are all zero codes `skip_txfm = 1`.
    fn write_intrabc_leaf(
        &mut self,
        leaf: &LeafBlock,
        (modes, tx_partition): (IntrabcModes, TxPartition),
        coder: &mut impl ResidualCoder,
    ) -> Result<Vec<TransformBlock>> {
        let mut blocks = self.syntax.plan_intrabc_leaf(leaf, modes, tx_partition)?;
        #[cfg(test)]
        if self.filters.is_some() && leaf.dimensions()?.0.min(leaf.dimensions()?.1) < 8 {
            let [small, chroma] = SMALL_INTRABC.get();
            SMALL_INTRABC.set([small + 1, chroma + usize::from(leaf.has_chroma())]);
        }
        #[cfg(test)]
        if self.filters.is_some() && (modes.bv.row | modes.bv.col) & 7 != 0 {
            QUARTER_INTRABC.set(QUARTER_INTRABC.get() + 1);
        }
        #[cfg(test)]
        if self.filters.is_some() {
            CODED_INTRABC.set(CODED_INTRABC.get() + 1);
        }
        #[cfg(test)]
        if self.filters.is_some() && modes.morph {
            MORPH_INTRABC.set(MORPH_INTRABC.get() + 1);
        }
        let skip = self.code_inter_residual_in(leaf, &mut blocks, coder)?;
        #[cfg(test)]
        if self.filters.is_some() && self.syntax.dpcm_allowed() {
            count_lossless_idtx(
                leaf.dimensions()?,
                &blocks,
                &self.scratch.levels[..blocks.len()],
            );
            count_intrabc_chroma(leaf.dimensions()?, &blocks);
        }
        #[cfg(test)]
        if self.filters.is_some() {
            let mut stats = CODED_EXT_SEG.get();
            stats[0] += u64::from(self.syntax.leaf_segment_skip());
            stats[1] += u64::from(self.syntax.leaf_segment_globalmv());
            CODED_EXT_SEG.set(stats);
        }
        self.syntax.write_segment_id_pre_skip(leaf, self.sink)?;
        self.syntax.write_is_inter(leaf, false, self.sink)?;
        self.syntax.write_use_intrabc(leaf, Some(skip), self.sink)?;
        self.syntax.write_segment_id(leaf, skip, self.sink)?;
        if let Some(filters) = self.filters.as_deref_mut() {
            filters.write_leaf_syntax(self.syntax, self.sink, leaf, skip)?;
        }
        self.syntax.write_intrabc_modes(leaf, modes, self.sink)?;
        if !skip {
            let sink = &mut *self.sink;
            self.syntax
                .code_luma_tx_partition(leaf, tx_partition, |cdf, value| {
                    coeffs::write_symbol(sink, cdf, value)
                })?;
            self.write_scratch_residual_with_eobs(&blocks)?;
        }
        if let Some(filters) = self.filters.as_deref_mut() {
            filters.record_inter_leaf(self.syntax, leaf, skip)?;
        }
        self.syntax.publish_intrabc_leaf(leaf, skip)?;
        Ok(blocks)
    }

    /// Codes each planned block of the inter or IntraBC leaf `leaf` over its
    /// prediction and adds the residual; returns the levels and whether all
    /// are zero.
    fn code_inter_residual_in(
        &mut self,
        leaf: &LeafBlock,
        blocks: &mut [TransformBlock],
        coder: &mut impl ResidualCoder,
    ) -> Result<bool> {
        let mut levels = core::mem::take(&mut self.scratch.levels);
        for v in &mut levels {
            v.clear();
        }
        if levels.len() < blocks.len() {
            levels.resize_with(blocks.len(), Vec::new);
        }
        let mut eobs = core::mem::take(&mut self.scratch.eobs);
        eobs.resize(blocks.len(), 0);
        let [mut prediction, v_prediction] = core::mem::take(&mut self.scratch.predictions);
        let dct_fast = coder.prefers_dct_only() && !self.syntax.dpcm_allowed();
        let mut any_non_dct_luma = false;
        let mut skip = true;
        for index in 0..blocks.len() {
            let mut tx = blocks[index];
            if tx.plane > 0 && (!dct_fast || any_non_dct_luma) {
                tx.tx_type = self
                    .syntax
                    .inter_chroma_tx_type(leaf, &blocks[..index], &tx)?;
            }
            let mut known_eob;
            let (tx_type, _, _) = if coder.needs_prediction()
                && (tx.plane > 0
                    || (dct_fast && !self.syntax.uses_tcq(&tx) && !self.syntax.uses_fsc(&tx)))
                && let Some(res) = coder.code_workspace_into(self.syntax, &tx, &mut levels[index])
            {
                let (mut tx_type, _, _) = res?;
                known_eob = coder.take_last_eob();
                if tx.plane == 0 && !levels[index].is_empty() {
                    let coded = TransformBlock { tx_type, ..tx };
                    let eob = match known_eob {
                        Some(eob) => eob,
                        None => coeffs::eob(&coded, &levels[index])?,
                    };
                    if let Some(new_type) = self.syntax.inferred_luma_tx_type(&coded, eob)?
                        && new_type != tx_type
                    {
                        tx_type = new_type;
                        if eob > 0 {
                            let new_tx = TransformBlock {
                                tx_type: new_type,
                                ..tx
                            };
                            (tx_type, _, _) = coder
                                .code_workspace_into(self.syntax, &new_tx, &mut levels[index])
                                .ok_or(TileWriterError::Shape("clipped workspace"))??;
                            known_eob = coder.take_last_eob();
                        } else {
                            known_eob = Some(0);
                        }
                    } else {
                        known_eob = Some(eob);
                    }
                }
                (tx_type, Ist::OFF, 0)
            } else {
                if coder.needs_prediction() {
                    self.syntax.reconstruction_into(&tx, &mut prediction)?;
                }
                let res = if tx.plane == 0 {
                    self.code_luma_into(coder, &tx, &prediction, &mut levels[index])?
                } else {
                    code_as_into(self.syntax, coder, &tx, &prediction, &mut levels[index])?
                };
                known_eob = coder.take_last_eob();
                res
            };
            if tx.plane == 0 && tx_type != TxType::DctDct {
                any_non_dct_luma = true;
            }
            tx.tx_type = tx_type;
            blocks[index] = tx;
            let eob = if levels[index].is_empty() {
                0
            } else if let Some(eob) = known_eob {
                eob
            } else {
                coeffs::eob(&tx, &levels[index])?
            };
            eobs[index] = eob;
            if eob > 0 {
                skip = false;
            }
        }
        self.scratch.predictions = [prediction, v_prediction];
        if !skip {
            self.syntax.reconstruct_inter_with_eobs(
                blocks,
                &levels[..blocks.len()],
                Some(&eobs[..blocks.len()]),
            )?;
        }
        self.scratch.levels = levels;
        self.scratch.eobs = eobs;
        Ok(skip)
    }

    /// Writes the residual coefficients for `blocks` using levels and eobs in `self.scratch`.
    fn write_scratch_residual_with_eobs(&mut self, blocks: &[TransformBlock]) -> Result<()> {
        let levels = core::mem::take(&mut self.scratch.levels);
        let mut eobs = core::mem::take(&mut self.scratch.eobs);
        let mut coeff_grid = self.scratch.coeff_grid.take();
        let mut eob_u = 0;
        for ((tx, lvls), eob) in blocks.iter().zip(&levels).zip(&mut eobs) {
            *eob = coeffs::write_coeffs_with_eob_in(
                self.syntax,
                self.sink,
                tx,
                lvls,
                tx.plane == 2 && eob_u != 0,
                Some(*eob),
                Some(&mut coeff_grid),
            )?;
            if tx.plane == 1 {
                eob_u = *eob;
            }
            self.coded |= *eob > 0;
        }
        self.scratch.coeff_grid = coeff_grid;
        self.scratch.levels = levels;
        self.scratch.eobs = eobs;
        Ok(())
    }

    /// The decisions of U block `u` and V block `v` of one position; a CCTX
    /// the decoder would not read for the final U levels is recoded without.
    fn code_chroma_pair(
        &mut self,
        coder: &mut impl ResidualCoder,
        [u, v]: [&TransformBlock; 2],
        predictions: [&[u16]; 2],
    ) -> Result<[TransformDecision; 2]> {
        let decisions = coder.code_chroma_pair(self.syntax, [u, v], predictions)?;
        let [u_decision, v_decision] = &decisions;
        if u_decision.tx_type != u.tx_type || v_decision.tx_type != v.tx_type {
            return Err(TileWriterError::Unsupported(
                "chroma transform type other than the planned one",
            ));
        }
        let coded = TransformBlock {
            cctx: u_decision.cctx,
            ..*u
        };
        if coded.cctx != 0
            && !self
                .syntax
                .cctx_coded(&coded, coeffs::eob(&coded, &u_decision.levels)?)
        {
            return Ok([
                code_as(self.syntax, coder, u, predictions[0])?,
                code_as(self.syntax, coder, v, predictions[1])?,
            ]);
        }
        Ok(decisions)
    }

    /// The decision of luma block `tx` written into `out`.
    fn code_luma_into(
        &mut self,
        coder: &mut impl ResidualCoder,
        tx: &TransformBlock,
        prediction: &[u16],
        out: &mut Vec<i32>,
    ) -> Result<(TxType, Ist, u8)> {
        let tx_types = if coder.prefers_dct_only()
            && self.syntax.leaf_is_inter()
            && !self.syntax.uses_tcq(tx)
            && !self.syntax.uses_fsc(tx)
        {
            only_type(TxType::DctDct)
        } else {
            self.syntax.allowed_luma_tx_types(tx)?
        };
        let (mut tx_type, mut ist, mut cctx) =
            coder.code_luma_into(self.syntax, tx, prediction, &tx_types, out)?;
        if !tx_types.contains(&tx_type) {
            return Err(TileWriterError::Unsupported(
                "luma transform type outside the offered types",
            ));
        }
        let coded = TransformBlock {
            tx_type,
            ist,
            ..*tx
        };
        if coded.ist != Ist::OFF && !self.syntax.ist_coded(&coded, coeffs::eob(&coded, out)?)? {
            let tx = TransformBlock {
                ist: Ist::OFF,
                ..coded
            };
            (tx_type, ist, cctx) = code_as_into(self.syntax, coder, &tx, prediction, out)?;
        }
        if out.is_empty() {
            tx_type = tx.tx_type;
            return Ok((tx_type, ist, cctx));
        }
        let coded = TransformBlock { tx_type, ..*tx };
        let eob = coeffs::eob(&coded, out)?;
        let inferred = if eob == 0 {
            Some(tx.tx_type)
        } else {
            self.syntax.inferred_luma_tx_type(&coded, eob)?
        };
        match inferred {
            Some(new_type) if new_type != tx_type && eob == 0 => {
                tx_type = new_type;
            }
            Some(new_type) if new_type != tx_type => {
                let tx = TransformBlock {
                    tx_type: new_type,
                    ..*tx
                };
                (tx_type, ist, cctx) = code_as_into(self.syntax, coder, &tx, prediction, out)?;
            }
            _ => {}
        }
        Ok((tx_type, ist, cctx))
    }

    /// The decision of luma block `tx` in a type the decoder reads or infers
    /// for its levels.
    fn code_luma(
        &mut self,
        coder: &mut impl ResidualCoder,
        tx: &TransformBlock,
        prediction: &[u16],
    ) -> Result<TransformDecision> {
        TransformDecision::from_into(|levels| self.code_luma_into(coder, tx, prediction, levels))
    }
}

/// The index of the V block that pairs with U block `u` in `blocks`.
fn chroma_partner(blocks: &[TransformBlock], u: &TransformBlock) -> Option<usize> {
    if u.plane != 1 {
        return None;
    }
    blocks
        .iter()
        .position(|v| v.plane == 2 && (v.x, v.y, v.tx_size) == (u.x, u.y, u.tx_size))
}

/// `prediction` with each coded vector moved onto the lattice of its base. A
/// `LOCALWARP` or `EXTENDWARP` model the leaf cannot code, which a memoized
/// subtree recoded under other neighbours meets, codes the zero `DELTAWARP`;
/// such a compound `LOCALWARP` and a BAWP whose § 7.13.3.25 template no longer
/// fits are dropped.
pub(crate) fn snap_prediction(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    prediction: InterPrediction,
) -> Result<InterPrediction> {
    let step = syntax.mv_step();
    let snapped = match prediction {
        InterPrediction::Single(mut modes) if modes.mode == InterMode::New => {
            let base = syntax.newmv_base(leaf, modes)?;
            let target = modes.mv;
            if modes.amvd {
                modes.mv = snap_amvd(target, base);
            } else {
                let step = syntax.newmv_step(&modes);
                modes.mv = snap_mv(target, base, step);
                if modes.precision.is_some() {
                    modes = derivable_sign(syntax, leaf, modes, step)?;
                }
            }
            InterPrediction::Single(modes)
        }
        InterPrediction::Compound(mut modes) => {
            if modes.local_warp && syntax.compound_bases(leaf, &modes).is_err() {
                modes.local_warp = false;
            }
            if modes.local_warp
                || matches!(
                    modes.mode,
                    CompoundMode::NewNear
                        | CompoundMode::NearNew
                        | CompoundMode::NewNew
                        | CompoundMode::JointNew
                )
            {
                let bases = syntax.compound_bases(leaf, &modes)?;
                for (mv, base) in modes.mvs.iter_mut().zip(bases) {
                    if let Some(base) = base {
                        *mv = if modes.amvd {
                            snap_amvd(*mv, base)
                        } else {
                            snap_mv(*mv, base, step)
                        };
                    }
                }
            }
            InterPrediction::Compound(modes)
        }
        InterPrediction::Warp(mut modes) => {
            let options = syntax.warp_options(leaf, modes.ref_frame)?;
            let reachable = match modes.model {
                WarpModel::Local => options.is_some_and(|options| options.local),
                WarpModel::Extend => options.is_some_and(|options| options.extend),
                _ => true,
            };
            if !reachable {
                modes.model = WarpModel::Delta {
                    high_precision: false,
                    values: [0; 4],
                };
            }
            if let Some(target) = modes.mv {
                let base = syntax.warp_base(leaf, modes)?;
                modes.mv = Some(snap_mv(target, base, syntax.warp_step(&modes)));
            }
            InterPrediction::Warp(modes)
        }
        other => other,
    };
    Ok(match snapped {
        InterPrediction::Single(modes) if !syntax.bawp_fits(leaf, modes)? => {
            InterPrediction::Single(InterModes {
                bawp: None,
                ..modes
            })
        }
        other => other,
    })
}

/// `modes`, whose coarse difference may have its last sign derived from the
/// parity of its magnitudes (§ 5.20.7.13), moved by one `step` to the next
/// lattice vector the decoder reads as coded when the derived sign differs.
fn derivable_sign(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    modes: InterModes,
    step: i32,
) -> Result<InterModes> {
    for (dr, dc) in [(0, 0), (0, 1), (0, -1), (1, 0), (-1, 0)] {
        let moved = InterModes {
            mv: MotionVector {
                row: modes.mv.row + dr * step,
                col: modes.mv.col + dc * step,
            },
            ..modes
        };
        let mut sink = crate::rd::coeff_rate::RateSink::adapting();
        match syntax.price_inter_modes(leaf, InterPrediction::Single(moved), &mut sink) {
            Ok(()) => return Ok(moved),
            Err(EncoderSyntaxError::Unsupported(_)) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(TileWriterError::Unsupported(
        "a NEWMV without a codable derived sign",
    ))
}

/// `mv` moved to the nearest vector `base` plus a multiple of `step` per
/// component, which a `NEWMV` over `base` can code.
pub(crate) fn snap_mv(mv: MotionVector, base: MotionVector, step: i32) -> MotionVector {
    let round = |v: i32, b: i32| b + (v - b + step / 2).div_euclid(step) * step;
    MotionVector {
        row: round(mv.row, base.row),
        col: round(mv.col, base.col),
    }
}

/// `mv` moved to the nearest vector `base` plus, per component, zero or `±`
/// an [`AMVD_STEPS`] entry, which an adaptive-MVD `NEWMV` over `base` codes.
pub(crate) fn snap_amvd(mv: MotionVector, base: MotionVector) -> MotionVector {
    let round = |v: i32, b: i32| {
        let d = v - b;
        let nearest = AMVD_STEPS
            .iter()
            .map(|&step| step * d.signum())
            .chain([0])
            .min_by_key(|&step| ((d - step).abs(), step.abs()))
            .unwrap_or(0);
        b + nearest
    };
    MotionVector {
        row: round(mv.row, base.row),
        col: round(mv.col, base.col),
    }
}

/// The one or two `base + k * step` values bracketing `v`.
fn step_bracket_1d(v: i32, base: i32, step: i32) -> (i32, Option<i32>) {
    let lo = base + (v - base).div_euclid(step) * step;
    (lo, (lo != v).then_some(lo + step))
}

/// The one or two `base` plus zero or `±` [`AMVD_STEPS`] values bracketing `v`.
fn amvd_bracket_1d(v: i32, base: i32) -> (i32, Option<i32>) {
    let d = v - base;
    if d == 0 {
        return (base, None);
    }
    let sign = d.signum();
    let abs = d.abs();
    let mut prev = 0;
    for &step in &AMVD_STEPS {
        if abs == step {
            return (base + sign * step, None);
        }
        if abs < step {
            return (base + sign * prev, Some(base + sign * step));
        }
        prev = step;
    }
    (base + sign * prev, None)
}

/// The 1, 2 or 4 unique lattice vectors bracketing `mv` over `base` for a
/// uniform `step` (`Some(step)`) or adaptive-MVD steps (`None`).
pub(crate) fn bracket_mv(
    mv: MotionVector,
    base: MotionVector,
    step: Option<i32>,
) -> ([MotionVector; 4], usize) {
    let (r0, r1) = match step {
        Some(step) => step_bracket_1d(mv.row, base.row, step),
        None => amvd_bracket_1d(mv.row, base.row),
    };
    let (c0, c1) = match step {
        Some(step) => step_bracket_1d(mv.col, base.col, step),
        None => amvd_bracket_1d(mv.col, base.col),
    };
    let mut out = [MotionVector::default(); 4];
    let mut len = 0;
    for row in [Some(r0), r1].into_iter().flatten() {
        for col in [Some(c0), c1].into_iter().flatten() {
            out[len] = MotionVector { row, col };
            len += 1;
        }
    }
    (out, len)
}

/// `coder.code_into(tx, out)`, checked to use `tx.tx_type`.
fn code_as_into(
    syntax: &mut IntraTileSyntax,
    coder: &mut impl ResidualCoder,
    tx: &TransformBlock,
    prediction: &[u16],
    out: &mut Vec<i32>,
) -> Result<(TxType, Ist, u8)> {
    let (tx_type, ist, cctx) = coder.code_into(syntax, tx, prediction, out)?;
    if tx_type != tx.tx_type || ist != tx.ist || cctx != tx.cctx {
        return Err(TileWriterError::Unsupported(
            "transform type other than the requested one",
        ));
    }
    Ok((tx_type, ist, cctx))
}

/// `coder.code(tx)`, checked to use `tx.tx_type`.
fn code_as(
    syntax: &mut IntraTileSyntax,
    coder: &mut impl ResidualCoder,
    tx: &TransformBlock,
    prediction: &[u16],
) -> Result<TransformDecision> {
    let decision = coder.code(syntax, tx, prediction)?;
    if decision.tx_type != tx.tx_type || decision.ist != tx.ist || decision.cctx != tx.cctx {
        return Err(TileWriterError::Unsupported(
            "transform type other than the requested one",
        ));
    }
    Ok(decision)
}

#[cfg(test)]
mod tests;
