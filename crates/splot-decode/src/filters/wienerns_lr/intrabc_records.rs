// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::ops::Range;

use splot_core::headers::frame::{FrameHeaderCore, MvPrecision};
use splot_core::headers::sequence::SequenceHeader;
use splot_core::span::ByteOffset;
use splot_core::symbol::SymbolDecoder;
use splot_recon::{PlaneRect, PlaneSize};

use crate::bitstream::tile_payload::{
    BlockSize, DecodeBlockFrontier, TileCdfSelector, TileCdfSubset,
};
use crate::error::{DecodeError, Result};
use crate::prediction::inter::mv_scaling::{PlaneScaling, derive_plane_scaling};
use crate::prediction::inter::{
    MotionVector,
    read_mv::{
        MV_PRECISION_ONE_PEL, MV_PRECISION_QUARTER_PEL, MvReadConfig, lower_mv_precision,
        mv_clamp_to_integer, read_newmv_block_mvd_with_config,
    },
};
use crate::tile::SbRowWindow;

use super::intrabc_ref_mv_stack::{
    SpatialIntrabcProbes, SpatialScanGeometry, capture_spatial_intrabc_probes,
};
use super::tx_records::{selectable_state_error, symbol_read_error};
use super::{frame_sb_size4, selectable_symbol_read_error};

const BLOCK_64X64: usize = 12;
const MI_SIZE: usize = 4;
pub(super) fn intrabc_invalid_block_vector_error(tile_offset: ByteOffset) -> DecodeError {
    crate::pipeline::malformed_tile_payload(
        tile_offset,
        "6.19.7.12",
        "IntraBC block vector fails the is_mv_valid conformance check",
    )
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IntrabcUseSkip {
    pub use_intrabc: bool,
    pub skip_flag: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntrabcBlockPrelude {
    pub(crate) use_intrabc: bool,
    pub(crate) is_inter: bool,
    pub(crate) skip_flag: bool,
    pub(crate) morph_pred: bool,
}

impl IntrabcBlockPrelude {
    pub const fn from_use_skip(use_skip: IntrabcUseSkip) -> Self {
        Self {
            use_intrabc: use_skip.use_intrabc,
            is_inter: use_skip.use_intrabc,
            skip_flag: use_skip.skip_flag,
            morph_pred: false,
        }
    }

    pub(crate) const fn mark_inter(mut self) -> Self {
        self.is_inter = true;
        self
    }

    #[must_use]
    pub const fn with_morph_pred(mut self, morph_pred: bool) -> Self {
        self.morph_pred = morph_pred;
        self
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntrabcBlockGeometry {
    row: usize,
    col: usize,
    b_size: usize,
    is_chroma_part: bool,
    mixed_region: bool,
    n4w: usize,
    n4h: usize,
}

impl IntrabcBlockGeometry {
    pub fn from_frontier(frontier: &DecodeBlockFrontier, n4w: usize, n4h: usize) -> Self {
        Self {
            row: frontier.r,
            col: frontier.c,
            b_size: frontier.b_size.index(),
            is_chroma_part: frontier.is_chroma_part(),
            mixed_region: frontier.is_mixed_region(),
            n4w,
            n4h,
        }
    }

    pub(crate) fn from_chroma_ref(row: usize, col: usize, b_size: BlockSize) -> Self {
        Self {
            row,
            col,
            b_size: b_size.index(),
            is_chroma_part: false,
            mixed_region: true,
            n4w: b_size.num_4x4_wide(),
            n4h: b_size.num_4x4_high(),
        }
    }

    #[cfg(test)]
    pub(crate) const fn for_test(
        row: usize,
        col: usize,
        b_size: usize,
        is_chroma_part: bool,
        mixed_region: bool,
        n4w: usize,
        n4h: usize,
    ) -> Self {
        Self {
            row,
            col,
            b_size,
            is_chroma_part,
            mixed_region,
            n4w,
            n4h,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntrabcInfo {
    pub morph_pred: bool,
    pub block_mv: MotionVector,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct IntrabcPredictionGeometry {
    pub(crate) scaling: PlaneScaling,
    pub(crate) fractional: bool,
    pub(crate) source: PlaneRect,
    pub(crate) target: PlaneRect,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct IntrabcInfoSyntax {
    intrabc_mode: usize,
    ref_selection: IntrabcRefSelection,
    mv_precision: u8,
}

/// Parser-bounded § 5.20.5.4 reference-BV selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntrabcRefSelection {
    index: u8,
    max_bvp_drl_bits_minus_1: u8,
}

impl IntrabcRefSelection {
    pub const fn new(max_bvp_drl_bits_minus_1: u32, index: usize) -> Option<Self> {
        if max_bvp_drl_bits_minus_1 > 2 || index > max_bvp_drl_bits_minus_1 as usize + 1 {
            return None;
        }
        Some(Self {
            index: index as u8,
            max_bvp_drl_bits_minus_1: max_bvp_drl_bits_minus_1 as u8,
        })
    }

    pub(crate) const fn index(self) -> usize {
        self.index as usize
    }

    pub(crate) const fn max_count(self) -> usize {
        self.max_bvp_drl_bits_minus_1 as usize + 2
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PendingIntrabcInfo {
    syntax: IntrabcInfoSyntax,
    mvd: Option<MotionVector>,
    morph_pred: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TileIntrabcPreludeState {
    enabled: bool,
    mi_rows: usize,
    mi_cols: usize,
    origin_row: usize,
    origin_col: usize,
    tile_rows: usize,
    tile_cols: usize,
    sb_size4: usize,
    window: SbRowWindow,
    values: Vec<IntrabcGridCell>,
}

/// One 4x4 cell: its block's flags in the low byte and base column above
/// them, so that a run of cells fills as one `u32` pattern.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IntrabcGridCell(u32);

impl IntrabcGridCell {
    const CODED: u8 = 1 << 0;
    const USE_INTRABC: u8 = 1 << 1;
    const IS_INTER: u8 = 1 << 2;
    const SKIP: u8 = 1 << 3;
    const MORPH_PRED: u8 = 1 << 4;

    fn new(prelude: IntrabcBlockPrelude, base_col: usize) -> Result<Self> {
        let base_col = u32::try_from(base_col)
            .ok()
            .filter(|&col| col < 1 << 24)
            .ok_or_else(selectable_state_error)?;
        let flags = Self::CODED
            | (u8::from(prelude.use_intrabc) * Self::USE_INTRABC)
            | (u8::from(prelude.is_inter) * Self::IS_INTER)
            | (u8::from(prelude.skip_flag) * Self::SKIP)
            | (u8::from(prelude.morph_pred) * Self::MORPH_PRED);
        Ok(Self((base_col << 8) | u32::from(flags)))
    }

    const fn contains(self, flag: u8) -> bool {
        self.0 & flag as u32 != 0
    }
}

impl TileIntrabcPreludeState {
    #[cfg(test)]
    pub(crate) fn new_for_tile(
        frame_mi_size: (usize, usize),
        tile_rows: Range<usize>,
        tile_cols: Range<usize>,
        sequence: &SequenceHeader,
        frame_is_intra_only: bool,
        enabled: bool,
    ) -> Result<Self> {
        let mut state = Self::default();
        state.reset_for_tile(
            frame_mi_size,
            tile_rows,
            tile_cols,
            sequence,
            frame_is_intra_only,
            enabled,
        )?;
        Ok(state)
    }

    pub fn reset_for_tile(
        &mut self,
        frame_mi_size: (usize, usize),
        tile_rows: Range<usize>,
        tile_cols: Range<usize>,
        sequence: &SequenceHeader,
        frame_is_intra_only: bool,
        enabled: bool,
    ) -> Result<()> {
        let (mi_rows, mi_cols) = frame_mi_size;
        let rows = tile_rows.end.saturating_sub(tile_rows.start);
        let cols = tile_cols.end.saturating_sub(tile_cols.start);
        let sb_size4 = frame_sb_size4(sequence, frame_is_intra_only)?;
        let window = SbRowWindow::new(rows, sb_size4);
        let values_len = if enabled {
            window
                .plane_rows()
                .checked_mul(cols)
                .ok_or_else(selectable_state_error)?
        } else {
            0
        };
        self.values.clear();
        self.values.resize(values_len, IntrabcGridCell::default());
        self.enabled = enabled;
        self.mi_rows = mi_rows;
        self.mi_cols = mi_cols;
        self.origin_row = tile_rows.start;
        self.origin_col = tile_cols.start;
        self.tile_rows = rows;
        self.tile_cols = cols;
        self.sb_size4 = sb_size4;
        self.window = window;
        Ok(())
    }

    pub fn record_block(
        &mut self,
        row: usize,
        col: usize,
        n4w: usize,
        n4h: usize,
        prelude: IntrabcBlockPrelude,
    ) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let value = IntrabcGridCell::new(prelude, col)?;
        let rows = row..row
            .checked_add(n4h)
            .ok_or_else(selectable_state_error)?
            .min(self.origin_row.saturating_add(self.tile_rows));
        let cols = col..col
            .checked_add(n4w)
            .ok_or_else(selectable_state_error)?
            .min(self.origin_col.saturating_add(self.tile_cols));
        if !cols.is_empty() {
            if let Some(slide) = self
                .window
                .enter(rows.start.saturating_sub(self.origin_row))
            {
                slide.apply(&mut self.values, self.tile_cols, IntrabcGridCell::default());
            }
            for r in rows {
                let Some(start) = self.index(r, cols.start)? else {
                    continue;
                };
                let end = start
                    .checked_add(cols.len())
                    .ok_or_else(selectable_state_error)?;
                self.values
                    .get_mut(start..end)
                    .ok_or_else(selectable_state_error)?
                    .fill(value);
            }
        }
        Ok(())
    }

    pub fn intrabc_ctx(&self, row: usize, col: usize, n4w: usize, n4h: usize) -> Result<usize> {
        self.neighbor_context(row, col, n4w, n4h, IntrabcGridCell::USE_INTRABC, true)
    }

    pub fn skip_ctx(&self, row: usize, col: usize, n4w: usize, n4h: usize) -> Result<usize> {
        self.neighbor_context(row, col, n4w, n4h, IntrabcGridCell::SKIP, false)
    }

    pub fn morph_pred_ctx(&self, row: usize, col: usize, n4w: usize, n4h: usize) -> Result<usize> {
        self.neighbor_context(row, col, n4w, n4h, IntrabcGridCell::MORPH_PRED, true)
    }

    fn neighbor_context(
        &self,
        row: usize,
        col: usize,
        n4w: usize,
        n4h: usize,
        flag: u8,
        same_sb_row: bool,
    ) -> Result<usize> {
        if !self.enabled || n4w == 0 || n4h == 0 {
            return Err(selectable_state_error());
        }
        let bottom_row = row
            .checked_add(n4h - 1)
            .ok_or_else(selectable_state_error)?;
        let right_col = col
            .checked_add(n4w - 1)
            .ok_or_else(selectable_state_error)?;
        let candidates = [
            col.checked_sub(1).map(|c| (bottom_row, c)),
            row.checked_sub(1).map(|r| (r, right_col)),
            col.checked_sub(1).map(|c| (row, c)),
            row.checked_sub(1).map(|r| (r, col)),
        ];
        let mut ctx = 0usize;
        let mut accepted = 0usize;
        for (r, c) in candidates.into_iter().flatten() {
            if !self.is_inside(r, c)
                || (same_sb_row && !crate::tile::same_superblock_row(r, row, self.sb_size4))
            {
                continue;
            }
            if self
                .index(r, c)?
                .and_then(|i| self.values.get(i).copied())
                .filter(|v| v.contains(IntrabcGridCell::CODED))
                .is_some_and(|v| v.contains(flag))
            {
                ctx += 1;
            }
            accepted += 1;
            if accepted == 2 {
                break;
            }
        }
        Ok(ctx.min(2))
    }

    /// Plane index of a tile position, `None` while its row is unpublished.
    fn index(&self, row: usize, col: usize) -> Result<Option<usize>> {
        if !self.is_inside(row, col) {
            return Err(selectable_state_error());
        }
        let plane_row = self
            .window
            .checked_plane_row(row - self.origin_row)
            .map_err(|_| selectable_state_error())?;
        Ok(plane_row.map(|plane_row| plane_row * self.tile_cols + (col - self.origin_col)))
    }

    fn is_inside(&self, row: usize, col: usize) -> bool {
        row >= self.origin_row
            && col >= self.origin_col
            && row < self.origin_row.saturating_add(self.tile_rows)
            && col < self.origin_col.saturating_add(self.tile_cols)
    }

    /// Moves the window to the superblock row holding `row` before its first
    /// leaf, so that [`Self::checkpoint`] sees the rows that leaf writes.
    pub fn enter_sb_row(&mut self, row: usize) {
        if !self.enabled || row < self.origin_row {
            return;
        }
        if let Some(slide) = self.window.enter(row - self.origin_row) {
            slide.apply(&mut self.values, self.tile_cols, IntrabcGridCell::default());
        }
    }

    /// Cell index for `(row, col)` if currently mapped inside the sliding window.
    #[inline]
    pub fn cell_index(&self, row: usize, col: usize) -> Option<usize> {
        self.is_inside(row, col)
            .then(|| self.window.plane_row(row - self.origin_row))
            .flatten()
            .map(|plane_row| plane_row * self.tile_cols + (col - self.origin_col))
    }

    /// Raw cell storage of the active sliding window.
    #[inline]
    pub fn cells(&self) -> &[IntrabcGridCell] {
        &self.values
    }

    /// Mutable raw cell storage of the active sliding window.
    #[inline]
    pub fn cells_mut(&mut self) -> &mut [IntrabcGridCell] {
        &mut self.values
    }

    /// Whether a probe read a row the window had already reused.
    pub(crate) fn window_violated(&self) -> bool {
        self.window.violated()
    }

    pub fn capture_spatial_intrabc_probes(&self, g: IntrabcBlockGeometry) -> SpatialIntrabcProbes {
        capture_spatial_intrabc_probes(
            SpatialScanGeometry {
                mi_row: g.row,
                mi_col: g.col,
                n4w: g.n4w,
                n4h: g.n4h,
                mi_rows: self.mi_rows,
                mi_cols: self.mi_cols,
                sb_size4: self.sb_size4,
            },
            |row, col| self.coded_cell(row, col).is_some(),
            |row, col| self.block_base_col_at(row, col),
        )
    }

    pub fn block_base_col_at(&self, row: usize, col: usize) -> Option<usize> {
        self.coded_cell(row, col).map(|v| (v.0 >> 8) as usize)
    }

    fn coded_cell(&self, row: usize, col: usize) -> Option<IntrabcGridCell> {
        let index = self.cell_index(row, col)?;
        self.values
            .get(index)
            .copied()
            .filter(|v| v.contains(IntrabcGridCell::CODED))
    }
}

pub(crate) fn read_intrabc_use_and_skip(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    state: &TileIntrabcPreludeState,
    neighbour_ctxs: Option<(usize, usize)>,
    core: &FrameHeaderCore,
    geometry: IntrabcBlockGeometry,
    tile_offset: ByteOffset,
) -> Result<IntrabcUseSkip> {
    if !intrabc_use_is_coded(core, geometry) {
        return Ok(IntrabcUseSkip::default());
    }
    let intrabc_ctx = match neighbour_ctxs {
        Some((intrabc_ctx, _)) => intrabc_ctx,
        None => state.intrabc_ctx(geometry.row, geometry.col, geometry.n4w, geometry.n4h)?,
    };
    let use_intrabc = cdfs
        .read_block_symbol(TileCdfSelector::Intrabc { ctx: intrabc_ctx }, symbols)
        .map_err(|error| symbol_read_error(&error, tile_offset, "5.20.5.3"))?
        != 0;
    if !use_intrabc {
        return Ok(IntrabcUseSkip::default());
    }
    let skip_ctx = match neighbour_ctxs {
        Some((_, skip_ctx)) => skip_ctx,
        None => state.skip_ctx(geometry.row, geometry.col, geometry.n4w, geometry.n4h)?,
    };
    let skip_flag = cdfs
        .read_block_symbol(TileCdfSelector::Skip { ctx: skip_ctx }, symbols)
        .map_err(|error| symbol_read_error(&error, tile_offset, "5.20.5.10"))?
        != 0;
    Ok(IntrabcUseSkip {
        use_intrabc: true,
        skip_flag,
    })
}

pub(crate) fn read_pending_intrabc_info(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    state: &TileIntrabcPreludeState,
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    geometry: IntrabcBlockGeometry,
    tile_offset: ByteOffset,
) -> Result<PendingIntrabcInfo> {
    let syntax = read_intrabc_info_syntax(cdfs, symbols, sequence, core, tile_offset)?;
    let mvd = if syntax.intrabc_mode == 0 {
        Some(
            read_newmv_block_mvd_with_config(
                cdfs,
                symbols,
                tile_offset,
                MvReadConfig::intrabc(syntax.mv_precision),
            )
            .map_err(|_| selectable_symbol_read_error(tile_offset, "5.20.7.20"))?,
        )
    } else {
        None
    };
    let morph_pred =
        read_intrabc_morph_pred(cdfs, symbols, state, sequence, core, geometry, tile_offset)?;
    Ok(PendingIntrabcInfo {
        syntax,
        mvd,
        morph_pred,
    })
}

pub(crate) fn resolve_pending_intrabc_info(
    pending: PendingIntrabcInfo,
    pred_mv: MotionVector,
) -> IntrabcInfo {
    let syntax = pending.syntax;
    let block_mv = match pending.mvd {
        Some(diff) => {
            let pred_mv = if syntax.mv_precision == MV_PRECISION_ONE_PEL {
                lower_mv_precision(syntax.mv_precision, pred_mv)
            } else {
                pred_mv
            };
            MotionVector {
                row: mv_clamp_to_integer(pred_mv.row + diff.row),
                col: mv_clamp_to_integer(pred_mv.col + diff.col),
            }
        }
        None => pred_mv,
    };
    IntrabcInfo {
        morph_pred: pending.morph_pred,
        block_mv,
    }
}

impl PendingIntrabcInfo {
    pub(crate) const fn ref_selection(self) -> IntrabcRefSelection {
        self.syntax.ref_selection
    }

    #[cfg(feature = "block-evidence")]
    pub(crate) const fn precision(self) -> u8 {
        self.syntax.mv_precision
    }

    #[cfg(feature = "block-evidence")]
    pub(crate) const fn difference(self) -> Option<MotionVector> {
        self.mvd
    }

    pub(crate) const fn morph_pred(self) -> bool {
        self.morph_pred
    }
}

fn read_intrabc_info_syntax(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    tile_offset: ByteOffset,
) -> Result<IntrabcInfoSyntax> {
    let force_integer_mv = resolve_intrabc_force_integer_mv(core)?;
    let max_bvp_drl_bits_minus_1 = max_bvp_drl_bits_minus_1(sequence, core)?;
    let m = usize::try_from(max_bvp_drl_bits_minus_1)
        .ok()
        .and_then(|bits| bits.checked_add(1))
        .ok_or_else(selectable_state_error)?;
    let intrabc_mode = cdfs
        .read_block_symbol(TileCdfSelector::IntrabcMode, symbols)
        .map(usize::from)
        .map_err(|error| symbol_read_error(&error, tile_offset, "5.20.5.4"))?;
    let mut ref_mv_idx = 0usize;
    for idx in 0..m {
        if symbols
            .read_literal(1)
            .map_err(|_| selectable_symbol_read_error(tile_offset, "5.20.5.4"))?
            == 0
        {
            ref_mv_idx = idx;
            break;
        }
        ref_mv_idx = idx.checked_add(1).ok_or_else(selectable_state_error)?;
    }
    let quarter = !force_integer_mv
        && (intrabc_mode != 0
            || cdfs
                .read_block_symbol(TileCdfSelector::IntrabcPrecision, symbols)
                .map_err(|error| symbol_read_error(&error, tile_offset, "5.20.5.4"))?
                != 0);
    let mv_precision = if quarter {
        MV_PRECISION_QUARTER_PEL
    } else {
        MV_PRECISION_ONE_PEL
    };
    let ref_selection = IntrabcRefSelection::new(max_bvp_drl_bits_minus_1, ref_mv_idx)
        .ok_or_else(selectable_state_error)?;
    Ok(IntrabcInfoSyntax {
        intrabc_mode,
        ref_selection,
        mv_precision,
    })
}

fn resolve_intrabc_force_integer_mv(core: &FrameHeaderCore) -> Result<bool> {
    if let Some(force) = core
        .force_integer_mv
        .or_else(|| core.inter.as_ref()?.force_integer_mv)
    {
        return Ok(force);
    }
    match core.inter.as_ref().and_then(|i| i.mv_precision) {
        Some(MvPrecision::OnePel) => Ok(true),
        Some(MvPrecision::HalfPel | MvPrecision::QuarterPel | MvPrecision::EighthPel) => Ok(false),
        _ => Err(selectable_state_error()),
    }
}

fn read_intrabc_morph_pred(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    state: &TileIntrabcPreludeState,
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    geometry: IntrabcBlockGeometry,
    tile_offset: ByteOffset,
) -> Result<bool> {
    if core.frame_is_intra != Some(true)
        || core.allow_screen_content_tools != Some(true)
        || !sequence
            .inter
            .as_ref()
            .is_some_and(|inter| inter.enable_bawp)
    {
        return Ok(false);
    }
    let ctx = state.morph_pred_ctx(geometry.row, geometry.col, geometry.n4w, geometry.n4h)?;
    Ok(cdfs
        .read_block_symbol(TileCdfSelector::MorphPred { ctx }, symbols)
        .map_err(|error| symbol_read_error(&error, tile_offset, "5.20.5.4"))?
        != 0)
}

pub(crate) fn derive_intrabc_luma_prediction_geometry(
    core: &FrameHeaderCore,
    geometry: IntrabcBlockGeometry,
    chroma_mi: Option<(usize, usize)>,
    info: IntrabcInfo,
    tile_offset: ByteOffset,
) -> Result<IntrabcPredictionGeometry> {
    let mi_px = |mi: usize| mi.checked_mul(MI_SIZE).ok_or_else(selectable_state_error);
    let last_mi = |starts: &[u32]| {
        starts
            .last()
            .copied()
            .filter(|&v| v > 0)
            .ok_or_else(selectable_state_error)
            .and_then(|v| mi_px(v as usize))
    };
    let frame_size = core.frame_size.ok_or_else(selectable_state_error)?;
    let tile_info = core.tile_info.as_ref().ok_or_else(selectable_state_error)?;
    let storage = PlaneSize::new(
        last_mi(&tile_info.mi_col_starts)?,
        last_mi(&tile_info.mi_row_starts)?,
    )
    .map_err(|_| selectable_state_error())?;
    let (c0, c1) = tile_interval_for_block(&tile_info.mi_col_starts, geometry.col, geometry.n4w)?;
    let (r0, r1) = tile_interval_for_block(&tile_info.mi_row_starts, geometry.row, geometry.n4h)?;
    let tile = PlaneRect::new(mi_px(c0)?, mi_px(r0)?, mi_px(c1 - c0)?, mi_px(r1 - r0)?)
        .map_err(|_| selectable_state_error())?;
    if !tile.is_within(storage) {
        return Err(selectable_state_error());
    }
    let (bx, by, bw, bh) = (
        mi_px(geometry.col)?,
        mi_px(geometry.row)?,
        mi_px(geometry.n4w)?,
        mi_px(geometry.n4h)?,
    );
    let (tile_right, tile_bottom) = (
        tile.x()
            .checked_add(tile.width())
            .ok_or_else(selectable_state_error)?,
        tile.y()
            .checked_add(tile.height())
            .ok_or_else(selectable_state_error)?,
    );
    if !super::intrabc_mv_valid::source_within_tile(
        (geometry.row, geometry.col),
        (bw, bh),
        chroma_mi,
        [tile.y(), tile.x(), tile_bottom, tile_right],
        [info.block_mv.row, info.block_mv.col],
    ) {
        return Err(intrabc_invalid_block_vector_error(tile_offset));
    }
    let visible_right = bx
        .checked_add(bw)
        .ok_or_else(selectable_state_error)?
        .min(storage.width())
        .min(tile_right);
    let visible_bottom = by
        .checked_add(bh)
        .ok_or_else(selectable_state_error)?
        .min(storage.height())
        .min(tile_bottom);
    if bx < tile.x() || by < tile.y() || bx >= visible_right || by >= visible_bottom {
        return Err(selectable_state_error());
    }
    let target = PlaneRect::new(bx, by, visible_right - bx, visible_bottom - by)
        .map_err(|_| selectable_state_error())?;
    let fractional = info.block_mv.row & 7 != 0 || info.block_mv.col & 7 != 0;
    let source = if fractional {
        target
    } else {
        let invalid = || intrabc_invalid_block_vector_error(tile_offset);
        let shift_coord = |base: usize, mv: i32| {
            i32::try_from(base)
                .ok()
                .and_then(|v| v.checked_add(mv >> 3))
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(invalid)
        };
        PlaneRect::new(
            shift_coord(target.x(), info.block_mv.col)?,
            shift_coord(target.y(), info.block_mv.row)?,
            target.width(),
            target.height(),
        )
        .map_err(|_| invalid())?
    };
    let to_i32 = |v: usize| i32::try_from(v).map_err(|_| selectable_state_error());
    let (fw, fh) = (
        to_i32(frame_size.width as usize)?,
        to_i32(frame_size.height as usize)?,
    );
    let scaling = derive_plane_scaling(
        to_i32(bx)?,
        to_i32(by)?,
        info.block_mv.row,
        info.block_mv.col,
        0,
        0,
        fw,
        fh,
        fw,
        fh,
    )
    .with_reference_storage(storage, 0, 0);
    Ok(IntrabcPredictionGeometry {
        scaling,
        fractional,
        source,
        target,
    })
}

pub(super) fn tile_interval_for_block(
    starts: &[u32],
    block_start: usize,
    block_len: usize,
) -> Result<(usize, usize)> {
    block_start
        .checked_add(block_len)
        .ok_or_else(selectable_state_error)?;
    starts
        .windows(2)
        .find_map(|w| {
            let (s, e) = (w[0] as usize, w[1] as usize);
            (block_start >= s && block_start < e).then_some((s, e))
        })
        .ok_or_else(selectable_state_error)
}

pub fn intrabc_use_coded(
    core: &FrameHeaderCore,
    frontier: &DecodeBlockFrontier,
    n4w: usize,
    n4h: usize,
) -> bool {
    intrabc_use_is_coded(
        core,
        IntrabcBlockGeometry::from_frontier(frontier, n4w, n4h),
    )
}

fn intrabc_use_is_coded(core: &FrameHeaderCore, g: IntrabcBlockGeometry) -> bool {
    frame_allows_intrabc(core)
        && (core.frame_is_intra != Some(false) || g.mixed_region)
        && !g.is_chroma_part
        && g.n4w <= 64 / MI_SIZE
        && g.n4h <= 64 / MI_SIZE
        && g.b_size != BLOCK_64X64
}

pub fn frame_allows_intrabc(core: &FrameHeaderCore) -> bool {
    core.allow_intrabc == Some(true)
        || core
            .inter
            .as_ref()
            .is_some_and(|inter| inter.allow_intrabc == Some(true))
}

/// Whether `frame_allows_intrabc` holds with the local area enabled (§ 5.18.3.4).
pub(crate) fn frame_allows_local_intrabc(core: &FrameHeaderCore) -> bool {
    frame_allows_intrabc(core)
        && core.intrabc.and_then(|params| params.allow_local_intrabc) != Some(false)
}

pub fn max_bvp_drl_bits_minus_1(sequence: &SequenceHeader, core: &FrameHeaderCore) -> Result<u32> {
    let inter = sequence.inter.as_ref().ok_or_else(selectable_state_error)?;
    let seq_max = inter.seq_max_bvp_drl_bits_minus_1;
    let coded = core
        .intrabc
        .as_ref()
        .and_then(|params| params.max_bvp_drl_bits_minus_1)
        .or_else(|| {
            core.inter
                .as_ref()
                .and_then(|inter| inter.max_bvp_drl_bits_minus_1)
        });
    Ok(coded.map_or(seq_max, |coded| coded + u32::from(coded >= seq_max)))
}

#[cfg(test)]
#[path = "intrabc_records_tests.rs"]
mod tests;
