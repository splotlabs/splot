// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Encoder-facing loop-filter facade (deblocking, CDEF, CCSO, loop
//! restoration); not a stable API.
//!
//! - [`FilterRecorder`] keeps the per-transform records the decoder's walk keeps.
//!   Call [`FilterRecorder::record_leaf`] once per coded leaf, after the leaf's
//!   residual is coded, with every transform block of the leaf in § 5.20.7.23
//!   order and the `eob` of each.
//! - [`CdefIndexMap`] is the tile's `cdef_idx` state of § 5.20.10.1: it names the
//!   leaf that codes each 64x64 index and the `cdef_index0` context.
//! - [`LrLayout`] lists the § 5.20.10.4 restoration units of each superblock.
//! - [`CcsoBlockMap`] is the tile's `ccso_blk` state of § 5.20.10.2, and
//!   [`CcsoGrid`] the frame's CCSO unit grid.
//! - [`apply_loop_filters`] runs the decoder's own § 7.2 filter chain on a frame,
//!   and [`apply_loop_restoration`] runs loop restoration alone on a
//!   `(deblocked, post-CDEF/CCSO)` pair (§ 7.20.2,
//!   `docs/spec/av2/1.0.0/07-decoding-process.md`).
//! - [`GdfBlockMap`](super::GdfBlockMap) is the tile's `use_gdf` state of
//!   § 5.20.10.3, and [`GdfGrid`](super::GdfGrid) the frame's GDF unit grid.
//! - [`merge_tiles`] puts the tiles of a frame, each coded by its own facade,
//!   into one reconstruction.

use std::sync::Arc;

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_core::tile::MI_SIZE_LOG2;
use splot_parallel::WorkerPool;
use splot_recon::{
    CurrentFrameWorkspace, DecodedFrame, FramePlaneSamples, FrameRef, PlaneId, PlanePool,
    PlaneRect, ReconSample,
};

use super::{
    EncoderSyntaxError, FrameStart, GdfFlags, IntraTileSyntax, LeafBlock, PartitionNode, Result,
    TransformBlock, rule, tile_count, tile_ranges, tx_log2,
};
use splot_decode::codec_shared::CodecSample;
use splot_decode::codec_shared::filters::ccso::{CCSO_OFFSET, CcsoUnitGrid, ccso_sample_offsets};
use splot_decode::codec_shared::filters::deblock::{ChromaDeblockRecords, DeblockBlock};
use splot_decode::codec_shared::filters::wienerns_lr::tx_records::CdefState;
use splot_decode::codec_shared::filters::wienerns_lr::tx_records::ccso::CcsoState;
use splot_decode::codec_shared::filters::wienerns_lr::{
    FrameFilterRecords, WienerNsLrTxSkipTransformRecord,
};
use splot_decode::codec_shared::tile_payload::cdf::TileCdfSelector;
use splot_decode::codec_shared::tile_payload::partition_traversal::{
    LrUnitRestorationType, ROOT_HAS_CHROMA, TilePartitionBounds, TilePartitionCall,
    TilePartitionFrameFacts, pc_wiener_unit_source_blocks, superblock_lr_units,
};
use splot_decode::codec_shared::tile_payload::tile_frontier::minimal_partition_frame_facts;

/// `cdef_idx` units are 64x64 luma samples, 16 4x4 units a side (§ 5.20.10.1).
const CDEF_UNIT_MI: usize = 16;

impl IntraTileSyntax {
    /// The `cdef_index0` CDF row for context `ctx` (§ 5.20.10.1).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid context.
    pub fn cdef_index0_cdf(&mut self, ctx: usize) -> Result<&mut [u16]> {
        self.tile_row(TileCdfSelector::CdefIndex0 { ctx })
    }

    /// The `cdef_index_minus_1` CDF row for `CdefStrengths` sets (§ 5.20.10.1).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a count outside `3..=8`.
    pub fn cdef_index_minus1_cdf(&mut self, strengths: usize) -> Result<&mut [u16]> {
        self.tile_row(TileCdfSelector::CdefIndexMinus1 { strengths })
    }

    /// The CDF row of the `read_lr_unit` symbol `symbol` (§ 5.20.10.5).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid tool or plane.
    pub fn lr_symbol_cdf(&mut self, symbol: LrSymbol) -> Result<&mut [u16]> {
        self.tile_row(symbol.selector())
    }

    /// The `ccso_blk` CDF row of `plane` for context `ctx` (§ 5.20.10.2).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid plane or context.
    pub fn ccso_blk_cdf(&mut self, plane: usize, ctx: usize) -> Result<&mut [u16]> {
        self.tile_row(TileCdfSelector::CcsoBlk { plane, ctx })
    }
}

impl FrameStart {
    /// Copies of the `ccso_blk` CDF rows of `0..planes` across all four
    /// contexts that every tile of the frame starts from (§ 5.20.10.2).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid plane or context,
    /// or [`EncoderSyntaxError::Unsupported`] for an unexpected row length.
    pub fn ccso_blk_cdfs(&self, planes: usize) -> Result<Vec<[[u16; 3]; 4]>> {
        let mut cdfs = self.cdfs.tile_copy();
        let mut out = Vec::with_capacity(planes);
        for plane in 0..planes {
            let mut rows = [[0u16; 3]; 4];
            for (ctx, dst) in rows.iter_mut().enumerate() {
                let row = cdfs
                    .row_mut(TileCdfSelector::CcsoBlk { plane, ctx })
                    .map_err(rule("CDF row"))?;
                let slice: &[u16; 3] = (&*row).try_into().map_err(|_| {
                    EncoderSyntaxError::Unsupported("unexpected ccso_blk CDF row length")
                })?;
                *dst = *slice;
            }
            out.push(rows);
        }
        Ok(out)
    }
}

impl FrameStart {
    /// Copies of the `cdef_index0` CDF rows by context, then of the
    /// `cdef_index_minus_1` CDF rows of `3..=8` strength sets, that every tile
    /// of the frame starts from (§ 5.20.10.1).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid row.
    pub fn cdef_index_cdfs(&self) -> Result<Vec<Vec<u16>>> {
        let mut cdfs = self.cdfs.tile_copy();
        let mut rows = Vec::with_capacity(10);
        for ctx in 0..4 {
            let row = cdfs.row_mut(TileCdfSelector::CdefIndex0 { ctx });
            rows.push(row.map_err(rule("CDF row"))?.to_vec());
        }
        for strengths in 3..=8 {
            let row = cdfs.row_mut(TileCdfSelector::CdefIndexMinus1 { strengths });
            rows.push(row.map_err(rule("CDF row"))?.to_vec());
        }
        Ok(rows)
    }
}

impl FrameStart {
    /// A copy of the CDF row of `symbol` that every tile of the frame starts
    /// from (§ 5.20.10.5).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid tool or plane.
    pub fn lr_symbol_cdf(&self, symbol: LrSymbol) -> Result<Vec<u16>> {
        let mut cdfs = self.cdfs.tile_copy();
        let row = cdfs.row_mut(symbol.selector()).map_err(rule("CDF row"))?;
        Ok(row.to_vec())
    }
}

/// A `read_lr_unit` symbol (§ 5.20.10.5).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum LrSymbol {
    /// `use_pc_wiener` of a `RESTORE_PC_WIENER` plane.
    UsePcWiener,
    /// `use_wiener_ns` of a `RESTORE_WIENER_NONSEP` plane.
    UseWienerNs,
    /// `flex_restoration_type` of `tool` (`0` or `1`) of a `RESTORE_SWITCHABLE` plane.
    Flex {
        /// The tool the symbol selects when it is `1`.
        tool: usize,
        /// The index of the `RESTORE_SWITCHABLE` plane.
        plane: usize,
    },
}

impl LrSymbol {
    const fn selector(self) -> TileCdfSelector {
        match self {
            Self::UsePcWiener => TileCdfSelector::UsePcWiener,
            Self::UseWienerNs => TileCdfSelector::UseWienerNs,
            Self::Flex { tool, plane } => TileCdfSelector::FlexRestorationType { tool, plane },
        }
    }
}

/// The restoration a unit applies (§ 5.20.10.5 `LrType`), other than `RESTORE_NONE`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum LrUnitType {
    /// `RESTORE_PC_WIENER`.
    PcWiener,
    /// `RESTORE_WIENER_NONSEP` with the frame filters.
    WienerNs,
}

/// The CCSO unit grid of a frame (§ 5.18.7.12): units of
/// `1 << luma_size_log2` luma samples in raster order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CcsoGrid {
    /// `CcsoLumaSizeLog2`.
    pub luma_size_log2: u32,
    /// Unit rows.
    pub rows: usize,
    /// Unit columns.
    pub cols: usize,
}

impl CcsoGrid {
    /// The grid of the frame `core` coded with `seq`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] or
    /// [`EncoderSyntaxError::Rule`] for missing frame facts.
    pub fn new(seq: &SequenceHeader, core: &FrameHeaderCore) -> Result<Self> {
        let missing =
            EncoderSyntaxError::Unsupported("a CCSO grid without tile_info() or FrameIsIntra");
        let luma_size_log2 = core.ccso_luma_size_log2(seq).ok_or(missing)?;
        let shift = luma_size_log2 - MI_SIZE_LOG2;
        let frame = minimal_partition_frame_facts(seq, core).map_err(rule("frame facts"))?;
        Ok(Self {
            luma_size_log2,
            rows: frame.mi_rows().div_ceil(1 << shift),
            cols: frame.mi_cols().div_ceil(1 << shift),
        })
    }
}

/// `CcsoFilterOffset` of `ccso_offset_idx` at `ccso_scale_idx` (§ 5.18.7.12),
/// or `None` outside `0..8`.
#[must_use]
pub fn ccso_offset(offset_idx: u8, scale_idx: u8) -> Option<i32> {
    CCSO_OFFSET
        .get(usize::from(offset_idx))
        .map(|&offset| offset * (i32::from(scale_idx) + 1))
}

/// The luma taps `(dx, dy)` of `cls0` and `cls1` for `ccso_ext_filter` (§ 7.19.1).
///
/// # Errors
/// Returns [`EncoderSyntaxError::Rule`] for a filter outside `0..7`.
pub fn ccso_taps(ext_filter: u8) -> Result<[(isize, isize); 2]> {
    ccso_sample_offsets(ext_filter).map_err(rule("ccso_ext_filter"))
}

/// The `ccso_blk` state of one tile of a frame (§ 5.20.10.2), filled in
/// coding order.
pub struct CcsoBlockMap {
    state: CcsoState,
    tile_col_start: usize,
}

impl CcsoBlockMap {
    /// An empty map for tile `tile` of the frame `core` coded with `seq`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for missing frame facts or a tile the
    /// frame does not have. A plane with `sb_reuse_ccso` codes no `ccso_blk`
    /// ([`Self::ctx`] is `None`).
    pub fn new(seq: &SequenceHeader, core: &FrameHeaderCore, tile: usize) -> Result<Self> {
        let frame = minimal_partition_frame_facts(seq, core).map_err(rule("frame facts"))?;
        let (rows, cols) = tile_ranges(core, tile)?;
        let tile_col_start = cols.start;
        let state = CcsoState::new(
            frame.mi_rows(),
            frame.mi_cols(),
            seq,
            core,
            Default::default(),
        )
        .and_then(|state| state.try_for_tile(rows, cols, None))
        .map_err(rule("CCSO state"))?;
        Ok(Self {
            state,
            tile_col_start,
        })
    }

    /// The `(unitRow, unitCol)` whose `ccso_blk` `leaf` codes, if any.
    #[must_use]
    pub fn unit(&self, leaf: &LeafBlock) -> Option<(usize, usize)> {
        self.state.unit_at(leaf.row4(), leaf.col4())
    }

    /// The units of the tile in raster order, which is their coding order:
    /// a unit is never smaller than a superblock.
    #[must_use]
    pub fn units(&self) -> Vec<(usize, usize)> {
        self.state.window.units().collect()
    }

    /// The `ccso_blk` context of `plane` at `unit`, or `None` when the plane
    /// codes no flag.
    #[must_use]
    pub fn ctx(&self, plane: usize, unit: (usize, usize)) -> Option<usize> {
        self.state.blk_ctx(plane, unit, self.tile_col_start)
    }

    /// Stores `ccso_blk` of `plane` at `unit` after it is coded.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a unit outside the tile.
    pub fn set(&mut self, plane: usize, unit: (usize, usize), on: bool) -> Result<()> {
        self.state
            .set_block_value(plane, unit.0, unit.1, u8::from(on))
            .map_err(rule("ccso_blk"))
    }

    /// Resets every `ccso_blk` cell of `plane` in this tile back to its
    /// initial value (`0`) so the map can be reused across search candidates.
    pub fn clear_plane(&mut self, plane: usize) {
        for (row, col) in self.state.window.units() {
            let _ = self.state.set_block_value(plane, row, col, 0);
        }
    }
}

/// The `cdef_idx` syntax of a frame (§ 5.20.10.1) for one value of
/// `cdef_on_skip_txfm_frame_enable`.
#[derive(Clone)]
pub(crate) struct CdefLayout {
    /// The 64x64 units at which a leaf codes an index, in coding order.
    pub(crate) order: Vec<usize>,
    /// For each unit in raster order the one whose index it takes, which is
    /// another one in a leaf larger than 64x64, or `None` for no index.
    pub(crate) units: Vec<Option<usize>>,
}

/// The deblocking and loop-restoration records of every coded transform block.
#[derive(Clone)]
pub struct FilterRecorder {
    pub(crate) backend: Option<splot_core::simd::SimdBackend>,
    qindex: u32,
    subsampling: (u32, u32),
    cdef_grid: (usize, usize),
    cdef: [CdefLayout; 2],
    deblock_blocks: Vec<DeblockBlock>,
    chroma_blocks: ChromaDeblockRecords,
    tx_skip: Vec<WienerNsLrTxSkipTransformRecord>,
    bru_modes: Vec<(usize, usize, u8)>,
    lossless_spans: Vec<(usize, usize, usize, usize, u8)>,
    /// The storage for the filtered frames.
    pub(crate) pool: Arc<PlanePool>,
}

impl FilterRecorder {
    /// An empty recorder for the frame `core` coded with `seq`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] without quantization params.
    pub fn new(seq: &SequenceHeader, core: &FrameHeaderCore) -> Result<Self> {
        Self::with_backend(seq, core, crate::simd_backend())
    }

    pub(crate) fn with_backend(
        seq: &SequenceHeader,
        core: &FrameHeaderCore,
        backend: Option<splot_core::simd::SimdBackend>,
    ) -> Result<Self> {
        let qindex = core
            .quantization_params
            .ok_or(EncoderSyntaxError::Unsupported(
                "missing quantization params",
            ))?
            .base_q_idx;
        let (sub_x, sub_y) = seq.general.chroma_format_idc.subsampling();
        let frame_facts = minimal_partition_frame_facts(seq, core).map_err(rule("frame facts"))?;
        let cdef_grid = cdef_unit_grid((frame_facts.mi_rows(), frame_facts.mi_cols()));
        Ok(Self {
            backend,
            qindex,
            subsampling: (u32::from(sub_x), u32::from(sub_y)),
            cdef_grid,
            cdef: [(); 2].map(|()| CdefLayout {
                order: Vec::new(),
                units: vec![None; cdef_grid.0 * cdef_grid.1],
            }),
            deblock_blocks: Vec::new(),
            chroma_blocks: ChromaDeblockRecords::new(),
            tx_skip: Vec::new(),
            bru_modes: Vec::new(),
            lossless_spans: Vec::new(),
            pool: Arc::default(),
        })
    }

    /// Records the `cdef_idx` of `leaf`, coded with `skip_txfm = skip`, as
    /// § 5.20.10.1 codes it: at the first unit of the leaf if that has none yet,
    /// and for every unit that the leaf covers.
    fn record_cdef(&mut self, leaf: &LeafBlock, skip: bool) {
        if leaf.is_chroma_part() {
            return;
        }
        let (rows, cols) = self.cdef_grid;
        let (row, col) = (leaf.row4() / CDEF_UNIT_MI, leaf.col4() / CDEF_UNIT_MI);
        let size = leaf.frontier.b_size;
        let bottom = rows.min(row + size.num_4x4_high().div_ceil(CDEF_UNIT_MI));
        let right = cols.min(col + size.num_4x4_wide().div_ceil(CDEF_UNIT_MI));
        let first = row * cols + col;
        for layout in &mut self.cdef[usize::from(skip)..] {
            if layout.units.get(first) == Some(&None) {
                layout.order.push(first);
                for row in row..bottom {
                    layout.units[row * cols + col..row * cols + right].fill(Some(first));
                }
            }
        }
    }

    /// The `cdef_idx` syntax of the frame, with an index for skipped blocks
    /// when `on_skip`.
    pub(crate) fn cdef_layout(&self, on_skip: bool) -> &CdefLayout {
        &self.cdef[usize::from(on_skip)]
    }

    /// The `cdef_indices` for a frame with a single CDEF strength set
    /// (`cdef_bits == 0`): every 64x64 unit with an index uses set `0`.
    pub(crate) fn single_set_cdef_indices(&self, on_skip: bool) -> Vec<Option<usize>> {
        let units = &self.cdef_layout(on_skip).units;
        units.iter().map(|unit| unit.map(|_| 0)).collect()
    }

    /// Whether any coded luma or chroma block carries a sub-prediction-unit deblocking size.
    pub(crate) fn has_sub_pu_edges(&self) -> bool {
        self.deblock_blocks.iter().any(|b| b.sub_pu_size.is_some())
            || self.chroma_blocks.iter().any(|b| b.sub_pu_size.is_some())
    }

    /// Builds immutable § 7.17 deblocking facts reused across deblock trials.
    pub(crate) fn deblock_facts_cache(
        &self,
        seq: &SequenceHeader,
        core: &FrameHeaderCore,
        allow_df_sub_pu: bool,
    ) -> Result<splot_decode::codec_shared::filters::deblock::DeblockFactsCache> {
        let frame_facts = minimal_partition_frame_facts(seq, core).map_err(rule("frame facts"))?;
        let bru_modes = self.bru_mode_map(seq, core)?;
        splot_decode::codec_shared::filters::deblock::DeblockFactsCache::new(
            &self.deblock_blocks,
            &self.chroma_blocks,
            frame_facts.mi_rows(),
            frame_facts.mi_cols(),
            seq.general.chroma_format_idc,
            allow_df_sub_pu,
            bru_modes,
            core.tile_info.clone(),
            seq.filter.disable_loopfilters_across_tiles,
        )
        .map_err(rule("deblock facts"))
    }

    /// Packs 3-bit CDEF block masks per 8x8 block in raster order:
    /// bit 0 (`0x01`) `!luma_lossless && bru_active`,
    /// bit 1 (`0x02`) `(mask & 0x01 != 0) && !chroma_lossless`,
    /// bit 2 (`0x04`) `all_4x4_skipped`.
    pub(crate) fn cdef_block_mask(
        &self,
        seq: &SequenceHeader,
        core: &FrameHeaderCore,
        (mi_rows, mi_cols): (usize, usize),
    ) -> Result<Vec<u8>> {
        let (b_rows, b_cols) = (mi_rows.div_ceil(2), mi_cols.div_ceil(2));
        let mut masks = vec![0x07u8; b_rows * b_cols];
        let set_rect = |masks: &mut [u8],
                        (r, c, n4h, n4w): (usize, usize, usize, usize),
                        update: &dyn Fn(&mut u8)| {
            if r >= mi_rows || c >= mi_cols || n4h == 0 || n4w == 0 {
                return;
            }
            let r_end = r.saturating_add(n4h).min(mi_rows).div_ceil(2);
            let c_end = c.saturating_add(n4w).min(mi_cols).div_ceil(2);
            for br in r / 2..r_end {
                if let Some(row) = masks.get_mut(br * b_cols + c / 2..br * b_cols + c_end) {
                    for cell in row {
                        update(cell);
                    }
                }
            }
        };
        if core.inter.as_ref().and_then(|inter| inter.use_bru) == Some(true) {
            let facts = minimal_partition_frame_facts(seq, core).map_err(rule("frame facts"))?;
            let _ = build_bru_mode_map(&facts, &self.bru_modes)?;
            let sb4 = facts.sb_size().num_4x4_wide();
            for &(row4, col4, mode) in &self.bru_modes {
                let active = mode == super::BruMode::Active as u8;
                set_rect(&mut masks, (row4, col4, sb4, sb4), &|m| {
                    *m = if active { *m | 0x03 } else { *m & !0x03 };
                });
            }
        }
        if core
            .lossless_info
            .as_ref()
            .is_some_and(|info| info.has_lossless_segment)
        {
            for block in self.deblock_blocks.iter().filter(|b| b.lossless()) {
                set_rect(&mut masks, block.rect_mi(), &|m| *m &= !0x03);
            }
            for block in self.chroma_blocks.iter().filter(|b| b.lossless()) {
                set_rect(&mut masks, block.rect_mi(), &|m| *m &= !0x02);
            }
        }
        for tx in self.tx_skip.iter().filter(|tx| !tx.skip_flag) {
            set_rect(
                &mut masks,
                (
                    usize::from(tx.row),
                    usize::from(tx.col),
                    usize::from(tx.rows),
                    usize::from(tx.cols),
                ),
                &|m| *m &= !0x04,
            );
        }
        Ok(masks)
    }

    /// Whether a block has `skip` equal to `skipped`.
    pub(crate) fn has_blocks(&self, skipped: bool) -> bool {
        self.tx_skip.iter().any(|tx| tx.skip_flag == skipped)
    }

    #[cfg(test)]
    pub(crate) fn test_records_mut(
        &mut self,
    ) -> (
        &mut Vec<DeblockBlock>,
        &mut ChromaDeblockRecords,
        &mut Vec<WienerNsLrTxSkipTransformRecord>,
    ) {
        (
            &mut self.deblock_blocks,
            &mut self.chroma_blocks,
            &mut self.tx_skip,
        )
    }

    /// Records one coded leaf: `transforms` are all its transform blocks in
    /// § 5.20.7.23 order and `eobs[i]` is the `eob` of `transforms[i]`. Call it
    /// before [`IntraTileSyntax::publish_intra_leaf`], which ends the segment of the leaf.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] when the slices differ in length
    /// or a transform size is unknown.
    pub fn record_leaf(
        &mut self,
        syntax: &IntraTileSyntax,
        leaf: &LeafBlock,
        transforms: &[TransformBlock],
        eobs: &[usize],
    ) -> Result<()> {
        if transforms.len() != eobs.len() {
            return Err(EncoderSyntaxError::Unsupported(
                "one eob per transform block",
            ));
        }
        self.record_cdef(leaf, false);
        let lossless = syntax.qindex() == 0;
        if lossless {
            self.record_lossless_leaf(leaf);
        }
        let mut recorder = splot_decode::codec_shared::residual::pipeline::DeblockRecorder {
            needs: splot_decode::codec_shared::filters::wienerns_lr::FilterRecordNeeds::ALL,
            blocks: &mut self.deblock_blocks,
            chroma_blocks: &mut self.chroma_blocks,
            tx_skip_records: &mut self.tx_skip,
            block_r: leaf.row4(),
            block_c: leaf.col4(),
            chroma_subsampling: self.subsampling,
            qindex: syntax.qindex() as u16,
            lossless,
        };
        for (tx, &eob) in transforms.iter().zip(eobs) {
            if tx.plane == 0 {
                let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
                recorder.record_luma_unit(
                    tx.y / 4,
                    tx.x / 4,
                    (1 << log2_w) / 4,
                    (1 << log2_h) / 4,
                    tx.tx_size,
                    eob,
                );
            } else if tx.plane == 1 {
                recorder.record_chroma_unit(PlaneId::U, tx.x, tx.y, tx.tx_size);
            }
        }
        Ok(())
    }

    /// Adds the records of `other`, a later tile of the same frame.
    pub fn append(&mut self, mut other: Self) {
        for (layout, other) in self.cdef.iter_mut().zip(&mut other.cdef) {
            layout.order.append(&mut other.order);
            for (unit, &other) in layout.units.iter_mut().zip(&other.units) {
                *unit = unit.or(other);
            }
        }
        self.deblock_blocks.append(&mut other.deblock_blocks);
        self.chroma_blocks.append(&mut other.chroma_blocks);
        self.tx_skip.append(&mut other.tx_skip);
        self.bru_modes.append(&mut other.bru_modes);
        self.lossless_spans.append(&mut other.lossless_spans);
    }

    /// Builds and validates the § 7.2 [`BruModeMap`] for `core` when
    /// `use_bru == 1`; returns `Ok(None)` otherwise.
    #[cold]
    #[inline(never)]
    pub(super) fn bru_mode_map(
        &self,
        seq: &SequenceHeader,
        core: &FrameHeaderCore,
    ) -> Result<Option<std::sync::Arc<splot_decode::codec_shared::filters::bru::BruModeMap>>> {
        if core.inter.as_ref().and_then(|inter| inter.use_bru) == Some(true) {
            let frame_facts =
                minimal_partition_frame_facts(seq, core).map_err(rule("frame facts"))?;
            Ok(Some(build_bru_mode_map(&frame_facts, &self.bru_modes)?))
        } else {
            Ok(None)
        }
    }

    /// Validates BRU regions and returns `(sb_samples, sb_cols, active)` for
    /// `use_bru == 1` frames (`None` otherwise), where `active` marks whether
    /// each superblock is `BRU_ACTIVE` or unset in raster order.
    #[cold]
    #[inline(never)]
    pub(crate) fn bru_active_superblocks(
        &self,
        seq: &SequenceHeader,
        core: &FrameHeaderCore,
    ) -> Result<Option<(usize, usize, Vec<bool>)>> {
        if core.inter.as_ref().and_then(|inter| inter.use_bru) != Some(true) {
            return Ok(None);
        }
        let frame_facts = minimal_partition_frame_facts(seq, core).map_err(rule("frame facts"))?;
        let _ = build_bru_mode_map(&frame_facts, &self.bru_modes)?;
        let sb4 = frame_facts.sb_size().num_4x4_wide();
        let sb_cols = frame_facts.mi_cols().div_ceil(sb4);
        let sb_rows = frame_facts.mi_rows().div_ceil(sb4);
        let mut active = vec![true; sb_rows * sb_cols];
        for &(row4, col4, mode) in &self.bru_modes {
            if let Some(cell) = active.get_mut((row4 / sb4) * sb_cols + col4 / sb4) {
                *cell = mode == super::BruMode::Active as u8;
            }
        }
        Ok(Some((sb4 * 4, sb_cols, active)))
    }

    fn record_lossless_leaf(&mut self, leaf: &LeafBlock) {
        if !leaf.is_chroma_part() {
            let [n4h, n4w] = leaf.frontier.b_size.num_4x4();
            self.lossless_spans
                .push((leaf.row4(), leaf.col4(), n4h, n4w, LR_MASK_LOSSLESS_LUMA));
        }
        if leaf.has_chroma() {
            let cref = leaf.frontier.chroma_ref_geometry();
            let [cn4h, cn4w] = cref.size().num_4x4();
            self.lossless_spans
                .push((cref.row(), cref.col(), cn4h, cn4w, LR_MASK_LOSSLESS_CHROMA));
        }
    }

    /// Builds optional § 7.20.2 BRU stripe and lossless block masks for
    /// loop-restoration statistics accumulation (`None` when neither applies).
    pub(crate) fn lr_sample_mask(
        &self,
        seq: &SequenceHeader,
        core: &FrameHeaderCore,
    ) -> Result<Option<LrSampleMask>> {
        let use_bru = core.inter.as_ref().and_then(|inter| inter.use_bru) == Some(true);
        let has_lossless_seg = core
            .lossless_info
            .as_ref()
            .is_some_and(|info| info.has_lossless_segment);
        let has_lossless = !self.lossless_spans.is_empty()
            || (has_lossless_seg
                && (self.deblock_blocks.iter().any(DeblockBlock::lossless)
                    || self.chroma_blocks.iter().any(DeblockBlock::lossless)));
        if !use_bru && !has_lossless {
            return Ok(None);
        }
        let facts = minimal_partition_frame_facts(seq, core).map_err(rule("frame facts"))?;
        let (mi_rows, mi_cols, sb4) = (
            facts.mi_rows(),
            facts.mi_cols(),
            facts.sb_size().num_4x4_wide(),
        );
        let (sb_shift, sb_cols) = (sb4.ilog2(), mi_cols.div_ceil(sb4));
        let (bru_active, tile_row_end) =
            if let Some((_, _, active)) = self.bru_active_superblocks(seq, core)? {
                let mut row_end = vec![mi_rows; mi_rows];
                for tile in 0..tile_count(core) {
                    let (rows, _) = tile_ranges(core, tile)?;
                    row_end[rows.start.min(mi_rows)..rows.end.min(mi_rows)].fill(rows.end);
                }
                (Some(active), row_end)
            } else {
                (None, Vec::new())
            };
        let mut lossless = Vec::new();
        let mut lossless_bits = 0u8;
        if has_lossless {
            lossless.resize(mi_rows * mi_cols, 0);
            let mut mark = |(r, c, h, w): (usize, usize, usize, usize), bit: u8| {
                let r_end = r.saturating_add(h).min(mi_rows);
                let c_end = c.saturating_add(w).min(mi_cols);
                if r >= r_end || c >= c_end {
                    return;
                }
                lossless_bits |= bit;
                for row in r..r_end {
                    for cell in &mut lossless[row * mi_cols + c..row * mi_cols + c_end] {
                        *cell |= bit;
                    }
                }
            };
            for &(r, c, h, w, bit) in &self.lossless_spans {
                mark((r, c, h, w), bit);
            }
            if has_lossless_seg {
                for block in self.deblock_blocks.iter().filter(|b| b.lossless()) {
                    mark(block.rect_mi(), LR_MASK_LOSSLESS_LUMA);
                }
                for block in self.chroma_blocks.iter().filter(|b| b.lossless()) {
                    mark(block.rect_mi(), LR_MASK_LOSSLESS_CHROMA);
                }
            }
        }
        Ok(Some(LrSampleMask {
            mi_rows,
            mi_cols,
            sb_shift,
            sb_cols,
            bru_active,
            tile_row_end,
            lossless,
            lossless_bits,
        }))
    }

    /// Records the § 5.20.2.1 `bru_mode` of the superblock at `(row4, col4)`.
    #[cold]
    #[inline(never)]
    pub fn record_bru_mode(&mut self, row4: usize, col4: usize, mode: super::BruMode) {
        self.bru_modes.push((row4, col4, mode as u8));
    }

    /// Records a § 5.20.5.2 BRU leaf (`bru_mode != BRU_ACTIVE`) while segment 0
    /// and `base_q_idx` are still active inside [`IntraTileSyntax::code_bru_leaf`].
    #[cold]
    #[inline(never)]
    pub(super) fn record_bru_leaf(
        &mut self,
        syntax: &IntraTileSyntax,
        leaf: &LeafBlock,
    ) -> Result<()> {
        if syntax.qindex() == 0 {
            self.record_lossless_leaf(leaf);
        }
        syntax.record_bru_filters(
            leaf,
            (
                &mut self.deblock_blocks,
                &mut self.chroma_blocks,
                &mut self.tx_skip,
            ),
        )
    }

    /// Records the planned inter leaf `leaf` of `syntax`, coded with `skip_txfm
    /// = skip`; call it before [`IntraTileSyntax::publish_inter_leaf`].
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] without a planned inter leaf.
    pub fn record_inter_leaf(
        &mut self,
        syntax: &IntraTileSyntax,
        leaf: &LeafBlock,
        skip: bool,
    ) -> Result<()> {
        self.record_cdef(leaf, skip);
        if syntax.qindex() == 0 {
            self.record_lossless_leaf(leaf);
        }
        syntax.record_inter_filters(
            leaf,
            skip,
            (
                &mut self.deblock_blocks,
                &mut self.chroma_blocks,
                &mut self.tx_skip,
            ),
        )
    }
}

/// Bit flag in [`LrSampleMask`] for lossless luma 4x4 MI cells.
pub(crate) const LR_MASK_LOSSLESS_LUMA: u8 = 1;
/// Bit flag in [`LrSampleMask`] for lossless chroma 4x4 MI cells.
pub(crate) const LR_MASK_LOSSLESS_CHROMA: u8 = 2;

/// Per-frame BRU stripe and lossless block masks for loop-restoration
/// normal-equation accumulation (§ 7.20.2).
#[derive(Clone)]
pub(crate) struct LrSampleMask {
    mi_rows: usize,
    mi_cols: usize,
    sb_shift: u32,
    sb_cols: usize,
    bru_active: Option<Vec<bool>>,
    tile_row_end: Vec<usize>,
    lossless: Vec<u8>,
    lossless_bits: u8,
}

impl LrSampleMask {
    pub(crate) fn has_lossless(&self, plane_bit: u8) -> bool {
        (self.lossless_bits & plane_bit) != 0
    }

    pub(crate) fn is_lossless(&self, mi_row: usize, mi_col: usize, plane_bit: u8) -> bool {
        !self.lossless.is_empty()
            && mi_row < self.mi_rows
            && mi_col < self.mi_cols
            && (self.lossless[mi_row * self.mi_cols + mi_col] & plane_bit) != 0
    }

    pub(crate) fn lr_stripe_active(&self, mi_row: usize, mi_col: usize) -> bool {
        let Some(active) = self.bru_active.as_deref() else {
            return true;
        };
        let tile_end = self
            .tile_row_end
            .get(mi_row)
            .copied()
            .unwrap_or(self.mi_rows);
        let anchor_row = tile_end.saturating_sub(1).min(((mi_row + 2) >> 4) << 4);
        let sb_row = anchor_row >> self.sb_shift;
        let sb_col = mi_col >> self.sb_shift;
        active
            .get(sb_row * self.sb_cols + sb_col)
            .copied()
            .unwrap_or(true)
    }

    /// Splits `block` into active § 7.20.2 BRU stripe/superblock sub-blocks
    /// (dropping inactive BRU regions without sample copies).
    pub(crate) fn active_bru_blocks(
        &self,
        block: LrSourceBlock,
        (sub_x, sub_y): (usize, usize),
        out: &mut Vec<LrSourceBlock>,
    ) {
        const MI_SIZE: usize = 4;
        if self.bru_active.is_none() {
            out.push(block);
            return;
        }
        let sb_w = (((1usize << self.sb_shift) * MI_SIZE) >> sub_x).max(1);
        let (end_x, end_y) = (
            block.rect.x() + block.rect.width(),
            block.rect.y() + block.rect.height(),
        );
        let mut cur_y = block.rect.y();
        while cur_y < end_y {
            let cur_mi = (cur_y << sub_y) / MI_SIZE;
            let next_y = ((((((cur_mi + 2) >> 4) + 1) * 16 - 2) * MI_SIZE) >> sub_y)
                .min(end_y)
                .max(cur_y + 1);
            let (mut cur_x, mut active_start) = (block.rect.x(), None);
            let mut push = |sx, ex| {
                if let Ok(rect) = PlaneRect::new(sx, cur_y, ex - sx, next_y - cur_y) {
                    out.push(LrSourceBlock {
                        rect,
                        bounds: block.bounds,
                    });
                }
            };
            while cur_x < end_x {
                let next_x = ((cur_x / sb_w + 1) * sb_w).min(end_x);
                if self.lr_stripe_active(cur_mi, (cur_x << sub_x) / MI_SIZE) {
                    active_start.get_or_insert(cur_x);
                } else if let Some(sx) = active_start.take() {
                    push(sx, cur_x);
                }
                cur_x = next_x;
            }
            if let Some(sx) = active_start {
                push(sx, end_x);
            }
            cur_y = next_y;
        }
    }
}

/// A leaf that codes `cdef_idx` (§ 5.20.10.1).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CdefSlot {
    /// `CdefStrengths`; `1` codes no symbol.
    pub strengths: usize,
    /// The `cdef_index0` context.
    pub ctx: usize,
    /// Row of the 64x64 unit.
    pub unit_row: usize,
    /// Column of the 64x64 unit.
    pub unit_col: usize,
}

/// The `cdef_idx[][]` state of one tile of a frame, filled in coding order.
pub struct CdefIndexMap {
    state: CdefState,
    strengths: usize,
    skip_codes_index: bool,
    rows: usize,
    cols: usize,
    origin: (usize, usize),
}

impl CdefIndexMap {
    /// An empty map for tile `tile` of the frame `core` coded with `seq`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for missing frame facts or a tile the
    /// frame does not have.
    pub fn new(seq: &SequenceHeader, core: &FrameHeaderCore, tile: usize) -> Result<Self> {
        let (tile_rows, tile_cols) = tile_ranges(core, tile)?;
        let frame = minimal_partition_frame_facts(seq, core).map_err(rule("frame facts"))?;
        let strengths = core
            .cdef_params
            .as_ref()
            .filter(|cdef| cdef.cdef_frame_enable)
            .and_then(|cdef| cdef.cdef_strengths)
            .map_or(0, usize::from);
        let (rows, cols) = cdef_unit_grid((frame.mi_rows(), frame.mi_cols()));
        Ok(Self {
            state: CdefState::new_reusing(
                frame.mi_rows(),
                frame.mi_cols(),
                seq,
                core.frame_is_intra == Some(true),
                Vec::new(),
            )
            .map_err(rule("cdef state"))?,
            strengths,
            skip_codes_index: core
                .cdef_params
                .as_ref()
                .is_none_or(|cdef| cdef.cdef_on_skip_txfm_frame_enable != Some(false)),
            rows,
            cols,
            origin: (tile_rows.start, tile_cols.start),
        })
    }

    /// The slot `leaf` codes with `skip_txfm = skip`, or `None` when CDEF is
    /// off, the frame codes no index for a skipped block, or its unit has an index.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a leaf outside the frame.
    pub fn slot(&self, leaf: &LeafBlock, skip: bool) -> Result<Option<CdefSlot>> {
        if self.strengths == 0 || (skip && !self.skip_codes_index) {
            return Ok(None);
        }
        let (r, c) = (leaf.row4(), leaf.col4());
        let (unit_row, unit_col) = (r / CDEF_UNIT_MI, c / CDEF_UNIT_MI);
        if self
            .state
            .value(unit_row, unit_col)
            .map_err(rule("cdef_idx"))?
            .is_some()
        {
            return Ok(None);
        }
        let ctx = self
            .state
            .cdef_index0_ctx_at(r, c, self.origin.0, self.origin.1)
            .map_err(rule("cdef_index0 context"))?;
        Ok(Some(CdefSlot {
            strengths: self.strengths,
            ctx,
            unit_row,
            unit_col,
        }))
    }

    /// Stores `index` for every unit `leaf` covers, after its slot is coded.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] for an index outside the
    /// strength sets, and [`EncoderSyntaxError::Rule`] for an invalid leaf.
    pub fn set(&mut self, leaf: &LeafBlock, index: usize) -> Result<()> {
        if index >= self.strengths {
            return Err(EncoderSyntaxError::Unsupported("cdef_idx out of range"));
        }
        let size = leaf.frontier.b_size;
        let n4w = size.num_4x4_wide();
        let n4h = size.num_4x4_high();
        self.state
            .fill_units(leaf.row4(), leaf.col4(), n4w, n4h, index)
            .map_err(rule("cdef_idx"))
    }

    /// The `(rows, cols)` of the 64x64 unit grid.
    #[must_use]
    pub const fn grid(&self) -> (usize, usize) {
        (self.rows, self.cols)
    }

    /// The coded `cdef_idx` per unit in raster order, `None` where none is coded.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a corrupt state.
    pub fn into_indices(self) -> Result<Vec<Option<usize>>> {
        Ok(self
            .state
            .into_grid()
            .map_err(rule("cdef_idx"))?
            .into_values()
            .into_iter()
            .map(|value| {
                (value != splot_decode::codec_shared::filters::cdef::CDEF_UNIT_UNSET)
                    .then_some(usize::from(value))
            })
            .collect())
    }
}

/// The `(rows, cols)` of the 64x64 `cdef_idx` grid of `(MiRows, MiCols)`.
#[must_use]
pub const fn cdef_unit_grid((mi_rows, mi_cols): (usize, usize)) -> (usize, usize) {
    (
        mi_rows.div_ceil(CDEF_UNIT_MI),
        mi_cols.div_ceil(CDEF_UNIT_MI),
    )
}

/// One `read_lr_unit` call (§ 5.20.10.5).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct LrUnit {
    /// The tile that codes the unit, in raster order.
    pub tile: usize,
    /// Plane index.
    pub plane: usize,
    /// `unitRow`.
    pub row: usize,
    /// `unitCol`.
    pub col: usize,
}

/// One block of a restoration unit: the plane samples it filters and the
/// § 7.20.2 bounds (`LumaStartX` to `LumaStripeEndY`) its source samples obey.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LrSourceBlock {
    /// The filtered samples, in plane coordinates.
    pub rect: PlaneRect,
    /// The source bounds of the block's stripe.
    pub bounds: splot_recon::LoopRestorationSourceBounds,
}

/// The restoration-unit layout of one tile of a frame. A `RESTORE_WIENER_NONSEP`
/// or `RESTORE_SWITCHABLE` plane must code `frame_filters_on = 1`, so a unit codes
/// its type only.
pub struct LrLayout {
    frame: TilePartitionFrameFacts,
    bounds: TilePartitionBounds,
    tile: usize,
    rows: core::ops::Range<usize>,
    cols: core::ops::Range<usize>,
}

impl LrLayout {
    /// The layout of tile `tile` of the frame `core` coded with `seq`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for missing frame facts or a tile the
    /// frame does not have.
    pub fn new(seq: &SequenceHeader, core: &FrameHeaderCore, tile: usize) -> Result<Self> {
        let frame = minimal_partition_frame_facts(seq, core).map_err(rule("frame facts"))?;
        let (rows, cols) = tile_ranges(core, tile)?;
        let bounds = TilePartitionBounds::new(rows.clone(), cols.clone());
        Ok(Self {
            frame,
            bounds,
            tile,
            rows,
            cols,
        })
    }

    /// The layouts of every tile of the frame `core`, in tile order.
    ///
    /// # Errors
    /// As [`Self::new`].
    pub fn tiles(seq: &SequenceHeader, core: &FrameHeaderCore) -> Result<Vec<Self>> {
        (0..tile_count(core))
            .map(|tile| Self::new(seq, core, tile))
            .collect()
    }

    /// The units `read_lr` codes at superblock `root`, in syntax order.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid root.
    pub fn units(&self, root: PartitionNode) -> Result<Vec<LrUnit>> {
        Ok(superblock_lr_units(self.frame, root.0, self.bounds)
            .map_err(rule("read_lr"))?
            .into_iter()
            .map(|(plane, row, col, _)| LrUnit {
                tile: self.tile,
                plane,
                row,
                col,
            })
            .collect())
    }

    /// The units of every superblock of the tile, in coding order.
    ///
    /// # Errors
    /// As [`Self::units`].
    pub fn all_units(&self) -> Result<Vec<LrUnit>> {
        let sb4 = self.frame.sb_size().num_4x4_wide();
        let mut units = Vec::new();
        for row4 in self.rows.clone().step_by(sb4) {
            for col4 in self.cols.clone().step_by(sb4) {
                let root =
                    TilePartitionCall::root(row4, col4, self.frame.sb_size(), ROOT_HAS_CHROMA);
                units.extend(self.units(PartitionNode(root, root.own_chroma_ref()))?);
            }
        }
        Ok(units)
    }

    /// The blocks a unit of the tile filters in a frame `info`, clipped to its
    /// storage size (the `MiCols * MI_SIZE` by `MiRows * MI_SIZE` samples the
    /// decoder's restoration filters from), each with the § 7.20.2 source
    /// bounds of its stripe, as the decoder's restoration reads them.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a unit outside the tile or a block
    /// outside the frame.
    pub fn unit_sources(
        &self,
        unit: LrUnit,
        info: splot_recon::DecodedFrameInfo,
    ) -> Result<Vec<LrSourceBlock>> {
        let luma = info.storage_luma_size();
        let format = info.pixel_format();
        let (sub_x, sub_y) = match unit.plane {
            0 => (0, 0),
            _ => (format.subsampling_x(), format.subsampling_y()),
        };
        self.unit_blocks(unit)?
            .into_iter()
            .map(|block| {
                let block = splot_decode::codec_shared::filters::wienerns_lr::recon::clipped_lr_source_block(
                    &block,
                    luma.width().div_ceil(1 << sub_x),
                    luma.height().div_ceil(1 << sub_y),
                    luma.width(),
                    luma.height(),
                )
                .map_err(rule("restoration unit"))?;
                Ok(LrSourceBlock {
                    rect: PlaneRect::new(block.x, block.y, block.width, block.height)
                        .map_err(rule("restoration unit"))?,
                    bounds: splot_decode::codec_shared::filters::wienerns_lr::wienerns_lr_source_block_bounds(
                        &block, sub_x, sub_y,
                    ),
                })
            })
            .collect()
    }

    /// The blocks of `unit` with their § 7.20.1 geometry, which does not
    /// depend on the unit's type; each is marked PC-Wiener.
    fn unit_blocks(
        &self,
        unit: LrUnit,
    ) -> Result<Vec<splot_decode::codec_shared::tile_payload::WienerNsLrSourceBlock>> {
        if unit.tile != self.tile {
            return Err(EncoderSyntaxError::Unsupported(
                "a restoration unit of another tile",
            ));
        }
        pc_wiener_unit_source_blocks(self.frame, self.bounds, unit.plane, unit.row, unit.col)
            .map_err(rule("restoration unit"))
    }

    fn source_blocks(
        &self,
        unit: LrUnit,
        kind: LrUnitType,
    ) -> Result<Vec<splot_decode::codec_shared::tile_payload::WienerNsLrSourceBlock>> {
        let mut blocks = self.unit_blocks(unit)?;
        if kind == LrUnitType::WienerNs {
            for block in &mut blocks {
                block.restoration_type = LrUnitRestorationType::WienerNonsep;
            }
        }
        Ok(blocks)
    }
}

/// Runs the decoder's deblocking, CDEF, and loop-restoration chain (§ 7.2) of
/// the frame `core` on `frame`, as a decoder of the same tile would.
///
/// `cdef_indices` holds `cdef_idx` per 64x64 unit in raster order (see
/// [`cdef_unit_grid`]), or is empty when no unit codes one; `ccso_blocks[p]`
/// holds `ccso_blk` of plane `p` per [`CcsoGrid`] unit in raster order, or is
/// empty when every unit is off; `gdf` holds the `use_gdf` flags of a frame
/// that enables GDF (`None` or no flags: every unit is off); `lr_on` lists the
/// restoring units and their type. The threads of `workers`, or without them
/// this one, filter the frame, with the same result.
///
/// # Errors
/// Returns [`EncoderSyntaxError::Rule`] when a filter stage rejects its inputs.
pub fn apply_loop_filters<T: CodecSample>(
    seq: &SequenceHeader,
    core: &FrameHeaderCore,
    recorder: &FilterRecorder,
    frame: &DecodedFrame<T>,
    (cdef_indices, ccso_blocks, gdf): (&[Option<usize>], &[Vec<u8>], Option<GdfFlags<'_>>),
    lr_on: &[(LrUnit, LrUnitType)],
    workers: Option<&WorkerPool>,
) -> Result<DecodedFrame<T>> {
    let (backend, sink) = prepare_filter_sink(
        seq,
        core,
        recorder,
        frame,
        (cdef_indices, ccso_blocks, gdf),
        lr_on,
    )?;
    T::filter_frame(
        backend,
        sink,
        Arc::new(core.clone()),
        seq.filter.disable_loopfilters_across_tiles,
        splot_decode::codec_shared::pipeline::deblock_quant_deltas(seq, core),
        workers,
    )
    .map_err(rule("loop filters"))
}

/// The § 7.20.2 (`docs/spec/av2/1.0.0/07-decoding-process.md`) source frames
/// of [`apply_loop_restoration`].
#[derive(Clone, Copy)]
pub struct RestorationSources<'a, T: ReconSample> {
    /// Deblocked frame read for the two rows past each restoration stripe and
    /// for lossless samples.
    pub deblocked: &'a DecodedFrame<T>,
    /// Post-CDEF/CCSO frame read inside each restoration stripe.
    pub filtered: &'a DecodedFrame<T>,
}

/// Runs the decoder's loop restoration (§ 7.20,
/// `docs/spec/av2/1.0.0/07-decoding-process.md`) alone on `sources.filtered`,
/// the CDEF and CCSO output, while taking the § 7.20.2 source samples past
/// each restoration stripe (and any lossless samples) from `sources.deblocked`.
/// `workers` is as in [`apply_loop_filters`].
///
/// # Errors
/// Returns [`EncoderSyntaxError::Unsupported`] when `sources.deblocked` and
/// `sources.filtered` differ in sample geometry, or [`EncoderSyntaxError::Rule`]
/// when loop restoration rejects its inputs.
pub fn apply_loop_restoration<T: CodecSample>(
    seq: &SequenceHeader,
    core: &FrameHeaderCore,
    recorder: &FilterRecorder,
    sources: RestorationSources<'_, T>,
    lr_on: &[(LrUnit, LrUnitType)],
    workers: Option<&WorkerPool>,
) -> Result<DecodedFrame<T>> {
    let (a, b) = (sources.deblocked.info(), sources.filtered.info());
    if a.bit_depth() != b.bit_depth()
        || a.pixel_format() != b.pixel_format()
        || a.coded_luma_size() != b.coded_luma_size()
        || a.storage_luma_size() != b.storage_luma_size()
    {
        return Err(EncoderSyntaxError::Unsupported(
            "restoration source frames differ in geometry",
        ));
    }
    let (backend, sink) = prepare_filter_sink(
        seq,
        core,
        recorder,
        sources.filtered,
        (&[], &[], None),
        lr_on,
    )?;
    T::restore_frame(
        backend,
        sink,
        core.clone(),
        seq.filter.disable_loopfilters_across_tiles,
        sources.deblocked,
        workers,
    )
    .map_err(rule("loop restoration"))
}

/// A workspace over storage from `pool` with the samples of `frame`, and the
/// backend that filled it.
pub(crate) fn frame_workspace<T: ReconSample>(
    backend: Option<splot_core::simd::SimdBackend>,
    frame: &DecodedFrame<T>,
    pool: &Arc<PlanePool>,
) -> Result<(splot_core::simd::SimdBackend, CurrentFrameWorkspace<T>)> {
    let backend = backend.ok_or(EncoderSyntaxError::Unsupported("SIMD backend"))?;
    let mut spare = FramePlaneSamples::default().with_pool(Some(pool));
    let mut workspace =
        CurrentFrameWorkspace::new_recycled_for_frame(frame.info(), &mut spare, true)
            .map_err(rule("workspace"))?;
    let whole = (0, 0, usize::MAX, usize::MAX);
    copy_luma_rect(backend, &mut workspace, &frame.as_frame_ref(), whole)?;
    Ok((backend, workspace))
}

type PreparedFilterInputs = (
    FrameFilterRecords,
    splot_decode::codec_shared::filters::cdef::CdefUnitGrid,
    Option<Arc<splot_decode::codec_shared::filters::ccso::CcsoUnitGrid>>,
    Option<splot_decode::codec_shared::filters::gdf::GdfBlockGrid>,
    Option<splot_decode::codec_shared::filters::gdf::GdfReferenceContext>,
);

#[inline(never)]
fn prepare_filter_inputs(
    seq: &SequenceHeader,
    core: &FrameHeaderCore,
    recorder: &FilterRecorder,
    (cdef_indices, ccso_blocks, gdf): (&[Option<usize>], &[Vec<u8>], Option<GdfFlags<'_>>),
    lr_on: &[(LrUnit, LrUnitType)],
) -> Result<PreparedFilterInputs> {
    let layouts = LrLayout::tiles(seq, core)?;
    let mut lr_source_blocks = Vec::new();
    for &(unit, kind) in lr_on {
        let layout = layouts
            .get(unit.tile)
            .ok_or(EncoderSyntaxError::Unsupported(
                "a restoration unit of another tile",
            ))?;
        lr_source_blocks.extend(layout.source_blocks(unit, kind)?);
    }
    let frame_facts = minimal_partition_frame_facts(seq, core).map_err(rule("frame facts"))?;
    let (rows, cols) = cdef_unit_grid((frame_facts.mi_rows(), frame_facts.mi_cols()));
    let cdef_indices: Vec<u8> = if cdef_indices.is_empty() {
        vec![splot_decode::codec_shared::filters::cdef::CDEF_UNIT_UNSET; rows * cols]
    } else {
        cdef_indices
            .iter()
            .map(|&value| match value {
                None => Ok(splot_decode::codec_shared::filters::cdef::CDEF_UNIT_UNSET),
                Some(index) => u8::try_from(index)
                    .ok()
                    .filter(|&index| {
                        index != splot_decode::codec_shared::filters::cdef::CDEF_UNIT_UNSET
                    })
                    .ok_or(EncoderSyntaxError::Unsupported("cdef_idx out of range")),
            })
            .collect::<Result<Vec<u8>>>()?
    };
    let cdef_grid =
        splot_decode::codec_shared::filters::cdef::CdefUnitGrid::new(rows, cols, cdef_indices)
            .map_err(rule("cdef_idx grid"))?;
    let bru_modes = if core
        .inter
        .as_ref()
        .is_some_and(|inter| inter.use_bru == Some(true))
    {
        Some(build_bru_mode_map(&frame_facts, &recorder.bru_modes)?)
    } else {
        None
    };
    let mut records = FrameFilterRecords::default();
    records.deblock_blocks.clone_from(&recorder.deblock_blocks);
    records
        .chroma_deblock_blocks
        .clone_from(&recorder.chroma_blocks);
    records.tx_skip_records.clone_from(&recorder.tx_skip);
    records.lr_source_blocks = lr_source_blocks;
    records.bru_modes = bru_modes;
    let ccso_grid = ccso_unit_grid(seq, core, ccso_blocks)?.map(Arc::new);
    let (gdf_grid, gdf_reference) = GdfFlags::decoder_inputs(gdf, seq, core)?;
    Ok((records, cdef_grid, ccso_grid, gdf_grid, gdf_reference))
}

fn prepare_filter_sink<T: ReconSample>(
    seq: &SequenceHeader,
    core: &FrameHeaderCore,
    recorder: &FilterRecorder,
    frame: &DecodedFrame<T>,
    flags: (&[Option<usize>], &[Vec<u8>], Option<GdfFlags<'_>>),
    lr_on: &[(LrUnit, LrUnitType)],
) -> Result<(
    splot_core::simd::SimdBackend,
    splot_decode::codec_shared::filters::wienerns_lr::recon::WienerNsLrReconSink<T>,
)> {
    let (records, cdef_grid, ccso_grid, gdf_grid, gdf_reference) =
        prepare_filter_inputs(seq, core, recorder, flags, lr_on)?;
    let (backend, workspace) = frame_workspace(recorder.backend, frame, &recorder.pool)?;
    let luma = frame.coded_luma_size();
    let mut sink = splot_decode::codec_shared::filters::wienerns_lr::recon_final_filter_sink(
        workspace,
        luma.width(),
        luma.height(),
        frame.bit_depth(),
    );
    sink.set_filter_records(records);
    sink.set_cdef_grid(Some(cdef_grid));
    sink.set_ccso_grid(ccso_grid);
    sink.set_cfl_ds_filter_index(seq.intra.cfl_ds_filter_index);
    sink.set_gdf_grid(gdf_grid);
    sink.set_gdf_reference_context(gdf_reference);
    Ok((backend, sink))
}

#[cold]
#[inline(never)]
fn build_bru_mode_map(
    frame_facts: &splot_decode::codec_shared::tile_payload::partition_traversal::TilePartitionFrameFacts,
    modes: &[(usize, usize, u8)],
) -> Result<Arc<splot_decode::codec_shared::filters::bru::BruModeMap>> {
    let map = splot_decode::codec_shared::filters::bru::BruModeMap::new(
        frame_facts.mi_rows(),
        frame_facts.mi_cols(),
        frame_facts.sb_size().num_4x4_wide(),
    )
    .ok_or(EncoderSyntaxError::Unsupported("BRU mode map geometry"))?;
    for &(row4, col4, mode) in modes {
        map.set(row4, col4, mode);
    }
    map.validate_regions(|row4, col4| {
        splot_decode::codec_shared::pipeline::malformed_tile_payload(
            splot_core::span::ByteOffset::new((row4 * 4) as u64 + col4 as u64),
            "7.2",
            "Invalid BRU superblock region.",
        )
    })
    .map_err(rule("BRU region validation"))?;
    Ok(Arc::new(map))
}

/// The decoder's CCSO grid of the frame `core` with `blocks`, or `None` when
/// the frame codes no CCSO.
pub(super) fn ccso_unit_grid(
    seq: &SequenceHeader,
    core: &FrameHeaderCore,
    blocks: &[Vec<u8>],
) -> Result<Option<CcsoUnitGrid>> {
    let Some(params) = core
        .ccso_params
        .as_ref()
        .filter(|params| params.ccso_frame_flag == Some(true))
    else {
        return Ok(None);
    };
    let grid = CcsoGrid::new(seq, core)?;
    let cells = grid.rows * grid.cols;
    let mut planes: [Vec<u8>; 3] = Default::default();
    for (plane, target) in planes.iter_mut().enumerate() {
        *target = match blocks.get(plane) {
            Some(values) if values.len() == cells => values.clone(),
            Some(values) if !values.is_empty() => {
                return Err(EncoderSyntaxError::Unsupported(
                    "ccso_blk grid of another size",
                ));
            }
            _ => vec![0; cells],
        };
    }
    let enabled =
        core::array::from_fn(|plane| params.planes.get(plane).is_some_and(|p| p.ccso_planes));
    CcsoUnitGrid::new(
        true,
        grid.luma_size_log2 - MI_SIZE_LOG2,
        enabled,
        planes,
        grid.rows,
        grid.cols,
    )
    .map(Some)
    .map_err(rule("CCSO grid"))
}

const IDENTITY_PC_WIENER_CLASSES: [u8; splot_recon::PC_WIENER_LUT_CLASSES] = {
    let mut table = [0u8; splot_recon::PC_WIENER_LUT_CLASSES];
    let mut i = 0;
    while i < splot_recon::PC_WIENER_LUT_CLASSES {
        table[i] = i as u8;
        i += 1;
    }
    table
};

/// The § 7.20.4 PC-Wiener class `cls` of every 4x4 luma cell of the frame
/// `core`, row by row over `(MiRows, MiCols)`, as its loop restoration
/// classifies the luma of `filtered`, the CDEF and CCSO output. The § 7.20.2
/// source samples past a stripe come from `deblocked`, the frame before CDEF.
///
/// # Errors
/// Returns [`EncoderSyntaxError::Rule`] when the transform records do not
/// cover the frame or a classification step rejects its inputs.
pub fn pc_wiener_cell_classes<T: ReconSample>(
    seq: &SequenceHeader,
    core: &FrameHeaderCore,
    recorder: &FilterRecorder,
    (deblocked, filtered): (&DecodedFrame<T>, &DecodedFrame<T>),
) -> Result<PcWienerClassMap> {
    let facts = minimal_partition_frame_facts(seq, core).map_err(rule("frame facts"))?;
    let (mi_rows, mi_cols) = (facts.mi_rows(), facts.mi_cols());
    let grid =
        splot_decode::codec_shared::filters::wienerns_lr::derive_wienerns_lr_tx_skip_grid_reusing(
            mi_rows,
            mi_cols,
            &recorder.tx_skip,
            Vec::new(),
        )
        .map_err(rule("LrTxSkip grid"))?;
    let no_luma = EncoderSyntaxError::Unsupported("a frame without luma");
    let inside = filtered.plane(PlaneId::Y).ok_or(no_luma)?;
    let outside = deblocked
        .plane(PlaneId::Y)
        .ok_or(EncoderSyntaxError::Unsupported("a frame without luma"))?;
    let (stride, storage) = (inside.stride_samples(), inside.storage_size());
    let outside_stride = outside.stride_samples();
    let (inside, outside) = (inside.samples(), outside.samples());
    let across = seq.filter.disable_loopfilters_across_tiles;
    let backend = recorder
        .backend
        .ok_or(EncoderSyntaxError::Unsupported("SIMD backend"))?;
    let mut scratch = splot_recon::PcWienerClassifyScratch::default();
    let mut cell_out = Vec::new();
    let mut window = Vec::new();
    let mut classes = vec![0u8; mi_rows * mi_cols];
    for tile in 0..tile_count(core) {
        let (rows, cols) = tile_ranges(core, tile)?;
        let (start_x, end_x, start_y, end_y) = if across {
            (
                cols.start * 4,
                cols.end * 4 - 1,
                rows.start * 4,
                rows.end * 4 - 1,
            )
        } else {
            (0, mi_cols * 4 - 1, 0, mi_rows * 4 - 1)
        };
        let mut base = rows.start * 4;
        while base < rows.end * 4 + 8 {
            let stripe_start = base.checked_sub(8).map_or(start_y, |y| y.max(start_y));
            let stripe_end = end_y.min(base + 55);
            let top = stripe_start.max(rows.start * 4);
            let bottom = (stripe_end + 1).min(rows.end * 4);
            base += 64;
            if bottom <= top {
                continue;
            }
            for block_x in (cols.start * 4..cols.end * 4).step_by(64) {
                let block_end_x = (cols.end * 4 - 1).min(block_x + 63);
                let cell_cols = (block_end_x + 1 - block_x) / 4;
                let cell_rows = (bottom - top) / 4;
                let params = splot_recon::PcWienerClassifyParams {
                    x: block_x as isize,
                    y: top as isize,
                    bit_depth: filtered.bit_depth(),
                    base_q_idx: recorder.qindex,
                    block_start_x: block_x,
                    block_end_x,
                    luma_stripe_start_y: stripe_start,
                    luma_stripe_end_y: stripe_end,
                    tile_start_y: rows.start * 4,
                    tile_end_y: rows.end * 4 - 1,
                };
                let radius = splot_recon::PC_WIENER_CLASSIFY_READ_RADIUS;
                let origin_x = block_x as isize - radius as isize;
                let origin_y = top as isize - radius as isize;
                let win_w = (block_end_x + 1 - block_x) + 2 * radius;
                let win_h = (bottom - top) + 2 * radius;
                let left = radius.saturating_sub(block_x - start_x);
                let first = block_x
                    .saturating_sub(radius)
                    .max(start_x)
                    .min(storage.width() - 1);
                let last = (block_end_x + radius).min(end_x).min(storage.width() - 1);
                let source = (0..win_h).map(|dy| {
                    let sy = ((origin_y + dy as isize).max(start_y as isize) as usize)
                        .min(end_y)
                        .clamp(stripe_start.saturating_sub(2), stripe_end + 2)
                        .min(storage.height() - 1);
                    let (src, row_stride) = if (stripe_start..=stripe_end).contains(&sy) {
                        (inside, stride)
                    } else {
                        (outside, outside_stride)
                    };
                    let base_idx = sy * row_stride;
                    &src[base_idx + first..=base_idx + last]
                });
                let row_ptrs: Vec<&[T]> = if last - first + 1 == win_w {
                    source.collect()
                } else {
                    window.clear();
                    window.reserve(win_w * win_h);
                    for row in source {
                        let end = window.len() + win_w;
                        window.resize(window.len() + left, row[0]);
                        window.extend_from_slice(row);
                        window.resize(end, row[row.len() - 1]);
                    }
                    window.chunks_exact(win_w).collect()
                };
                let rows = splot_recon::CheckedRows::new_with(backend, &row_ptrs, params.bit_depth)
                    .map_err(rule("PC-Wiener classes"))?;
                let cells = splot_recon::pc_wiener_classify_grid_padded_classes_into_with(
                    backend,
                    &params,
                    cell_cols,
                    cell_rows,
                    (rows, 0, origin_x, origin_y),
                    |run| grid.run(run.row, run.col, run.len),
                    &IDENTITY_PC_WIENER_CLASSES,
                    &mut scratch,
                    &mut cell_out,
                )
                .map_err(rule("PC-Wiener classes"))?;
                for (dy, row) in cells.chunks_exact(cell_cols).enumerate() {
                    let start = (top / 4 + dy) * mi_cols + block_x / 4;
                    classes[start..start + cell_cols].copy_from_slice(row);
                }
            }
        }
    }
    Ok(PcWienerClassMap {
        classes,
        cols: mi_cols,
    })
}

/// The § 7.20.4 PC-Wiener class of every 4x4 luma cell of a frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PcWienerClassMap {
    classes: Vec<u8>,
    cols: usize,
}

impl PcWienerClassMap {
    /// The class of the cell that holds luma sample `(x, y)`, or `None`
    /// outside the frame.
    #[must_use]
    pub fn class(&self, x: usize, y: usize) -> Option<u8> {
        (x >> 2 < self.cols)
            .then(|| self.classes.get((y >> 2) * self.cols + (x >> 2)).copied())
            .flatten()
    }
}

/// The reconstruction of the frame `core` whose tile `t` holds the samples of
/// `tiles[t]`, each tile coded by its own facade. The first tile takes the
/// samples of the others.
///
/// # Errors
/// Returns [`EncoderSyntaxError`] when the frame has another tile count or the
/// tiles differ in geometry.
pub fn merge_tiles<T: ReconSample>(
    core: &FrameHeaderCore,
    tiles: Vec<CurrentFrameWorkspace<T>>,
) -> Result<DecodedFrame<T>> {
    merge_tiles_with(crate::simd_backend(), core, tiles)
}
pub(crate) fn merge_tiles_with<T: ReconSample>(
    backend: Option<splot_core::simd::SimdBackend>,
    core: &FrameHeaderCore,
    tiles: Vec<CurrentFrameWorkspace<T>>,
) -> Result<DecodedFrame<T>> {
    let count = tiles.len();
    let mut tiles = tiles.into_iter();
    let mut workspace = tiles
        .next()
        .filter(|_| count == tile_count(core))
        .ok_or(EncoderSyntaxError::Unsupported("one frame per tile"))?;
    let backend = backend.ok_or(EncoderSyntaxError::Unsupported("SIMD backend"))?;
    for (tile, other) in (1..).zip(tiles) {
        let (rows, cols) = tile_ranges(core, tile)?;
        copy_luma_rect(
            backend,
            &mut workspace,
            &other.as_frame_ref().map_err(rule("tile"))?,
            (
                cols.start * 4,
                rows.start * 4,
                cols.len() * 4,
                rows.len() * 4,
            ),
        )?;
    }
    workspace.freeze(backend).map_err(rule("frame"))
}

/// Copies the samples of `frame` over the luma rectangle `(x, y, width,
/// height)`, and the chroma rectangles under it, into `workspace`.
fn copy_luma_rect<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    frame: &FrameRef<'_, T>,
    (x, y, width, height): (usize, usize, usize, usize),
) -> Result<()> {
    let format = frame.info().pixel_format();
    let chroma = (
        u32::from(format.subsampling_x()),
        u32::from(format.subsampling_y()),
    );
    for (id, (shift_x, shift_y)) in [
        (PlaneId::Y, (0, 0)),
        (PlaneId::U, chroma),
        (PlaneId::V, chroma),
    ] {
        let Some(plane) = frame.plane(id) else {
            continue;
        };
        let size = plane.storage_size();
        let (left, top) = (x >> shift_x, y >> shift_y);
        let right = x
            .saturating_add(width)
            .div_ceil(1 << shift_x)
            .min(size.width());
        let bottom = y
            .saturating_add(height)
            .div_ceil(1 << shift_y)
            .min(size.height());
        if right <= left || bottom <= top {
            continue;
        }
        let rect = PlaneRect::new(left, top, right - left, bottom - top).map_err(rule("plane"))?;
        let stride = plane.stride_samples();
        workspace
            .write_rect_with(
                backend,
                id,
                rect,
                &plane.samples()[top * stride + left..],
                stride,
            )
            .map_err(rule("plane"))?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "filters_tests.rs"]
mod tests;
