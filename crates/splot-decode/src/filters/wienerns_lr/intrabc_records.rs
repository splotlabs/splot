// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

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

use super::selectable_symbol_read_error;
use super::tx_records::{selectable_state_error, symbol_read_error};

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

pub(crate) fn read_intrabc_use_and_skip(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    (intrabc_ctx, skip_ctx): (usize, usize),
    core: &FrameHeaderCore,
    g: IntrabcBlockGeometry,
    tile_offset: ByteOffset,
) -> Result<IntrabcUseSkip> {
    if !intrabc_use_is_coded(core, g) {
        return Ok(IntrabcUseSkip::default());
    }
    if cdfs
        .read_block_symbol(TileCdfSelector::Intrabc { ctx: intrabc_ctx }, symbols)
        .map_err(|e| symbol_read_error(&e, tile_offset, "5.20.5.3"))?
        == 0
    {
        return Ok(IntrabcUseSkip::default());
    }
    let skip_flag = cdfs
        .read_block_symbol(TileCdfSelector::Skip { ctx: skip_ctx }, symbols)
        .map_err(|e| symbol_read_error(&e, tile_offset, "5.20.5.10"))?
        != 0;
    Ok(IntrabcUseSkip {
        use_intrabc: true,
        skip_flag,
    })
}

pub(crate) fn read_pending_intrabc_info(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    morph_pred_ctx: usize,
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    tile_offset: ByteOffset,
) -> Result<PendingIntrabcInfo> {
    let syntax = read_intrabc_info_syntax(cdfs, symbols, sequence, core, tile_offset)?;
    let mvd = (syntax.intrabc_mode == 0)
        .then(|| {
            read_newmv_block_mvd_with_config(
                cdfs,
                symbols,
                tile_offset,
                MvReadConfig::intrabc(syntax.mv_precision),
            )
            .map_err(|_| selectable_symbol_read_error(tile_offset, "5.20.7.20"))
        })
        .transpose()?;
    let morph_pred =
        read_intrabc_morph_pred(cdfs, symbols, morph_pred_ctx, sequence, core, tile_offset)?;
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
    ctx: usize,
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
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
    let err = selectable_state_error;
    let mi_px = |mi: usize| mi.checked_mul(MI_SIZE).ok_or_else(err);
    let last_mi = |starts: &[u32]| {
        starts
            .last()
            .copied()
            .filter(|&v| v > 0)
            .ok_or_else(err)
            .and_then(|v| mi_px(v as usize))
    };
    let frame_size = core.frame_size.ok_or_else(err)?;
    let tile_info = core.tile_info.as_ref().ok_or_else(err)?;
    let storage = PlaneSize::new(
        last_mi(&tile_info.mi_col_starts)?,
        last_mi(&tile_info.mi_row_starts)?,
    )
    .map_err(|_| err())?;
    let (c0, c1) = tile_interval_for_block(&tile_info.mi_col_starts, geometry.col, geometry.n4w)?;
    let (r0, r1) = tile_interval_for_block(&tile_info.mi_row_starts, geometry.row, geometry.n4h)?;
    let tile = PlaneRect::new(mi_px(c0)?, mi_px(r0)?, mi_px(c1 - c0)?, mi_px(r1 - r0)?)
        .map_err(|_| err())?;
    if !tile.is_within(storage) {
        return Err(err());
    }
    let (bx, by, bw, bh) = (
        mi_px(geometry.col)?,
        mi_px(geometry.row)?,
        mi_px(geometry.n4w)?,
        mi_px(geometry.n4h)?,
    );
    let (tile_right, tile_bottom) = (
        tile.x().checked_add(tile.width()).ok_or_else(err)?,
        tile.y().checked_add(tile.height()).ok_or_else(err)?,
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
        .ok_or_else(err)?
        .min(storage.width())
        .min(tile_right);
    let visible_bottom = by
        .checked_add(bh)
        .ok_or_else(err)?
        .min(storage.height())
        .min(tile_bottom);
    if bx < tile.x() || by < tile.y() || bx >= visible_right || by >= visible_bottom {
        return Err(err());
    }
    let target =
        PlaneRect::new(bx, by, visible_right - bx, visible_bottom - by).map_err(|_| err())?;
    let fractional = info.block_mv.row & 7 != 0 || info.block_mv.col & 7 != 0;
    let source = if fractional {
        target
    } else {
        let invalid = || intrabc_invalid_block_vector_error(tile_offset);
        let shift = |base: usize, mv: i32| {
            i32::try_from(base)
                .ok()
                .and_then(|v| v.checked_add(mv >> 3))
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(invalid)
        };
        PlaneRect::new(
            shift(target.x(), info.block_mv.col)?,
            shift(target.y(), info.block_mv.row)?,
            target.width(),
            target.height(),
        )
        .map_err(|_| invalid())?
    };
    let to_i32 = |v: usize| i32::try_from(v).map_err(|_| err());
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
