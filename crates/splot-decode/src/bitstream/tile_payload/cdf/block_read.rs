// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 block-symbol `S()` reads.

use splot_core::Error as CoreError;
use splot_core::symbol::{Symbol, SymbolDecoder};

use super::util::tx_partition_type_array;
use super::{
    BlockCdfRows, CdfSelectorAxis, CoeffCdfRows, TileCdfArray, TileCdfError, TileCdfSelector,
    TileCdfSubset,
};

#[derive(Clone, Copy, Debug, thiserror::Error)]
pub(crate) enum BlockSymbolTraceReadError {
    #[error("block-symbol trace CDF selection failed: {0}")]
    Cdf(#[from] TileCdfError),
    #[error("block-symbol trace read failed: {0}")]
    Symbol(#[from] CoreError),
}

impl TileCdfSubset {
    #[expect(
        clippy::inline_always,
        reason = "constant selectors fold into a direct row read"
    )]
    #[inline(always)]
    pub(crate) fn read_block_symbol_trace(
        &mut self,
        selector: TileCdfSelector,
        symbol_decoder: &mut SymbolDecoder<'_>,
    ) -> Result<Symbol, BlockSymbolTraceReadError> {
        let row = self.rows.row_mut(selector)?;
        #[cfg(feature = "block-evidence")]
        if symbol_decoder.observes_entropy() {
            annotate_symbol(symbol_decoder, selector);
        }
        match symbol_decoder.read_trusted_row(row) {
            Some(symbol) => Ok(Symbol::new(symbol as u8)),
            None => Ok(symbol_decoder.read_symbol_u16(row)?),
        }
    }

    /// [`Self::read_block_symbol_trace`] with the inter mode-info rows read
    /// through [`read_row`], so a constant selector reads a fixed-arity row.
    #[expect(
        clippy::inline_always,
        reason = "constant selectors fold into a direct row read"
    )]
    #[inline(always)]
    pub(crate) fn read_block_symbol(
        &mut self,
        selector: TileCdfSelector,
        symbols: &mut SymbolDecoder<'_>,
    ) -> Result<u8, BlockSymbolTraceReadError> {
        #[cfg(feature = "block-evidence")]
        if symbols.observes_entropy() {
            annotate_symbol(symbols, selector);
        }
        let tile = &mut self.rows;
        let rows = &mut tile.block;
        let symbol = match selector {
            TileCdfSelector::UseDpcmY => read_row(symbols, rows.use_dpcm_y()),
            TileCdfSelector::DpcmModeY => read_row(symbols, rows.dpcm_mode_y()),
            TileCdfSelector::UseDpcmUv => read_row(symbols, rows.use_dpcm_uv()),
            TileCdfSelector::DpcmModeUv => read_row(symbols, rows.dpcm_mode_uv()),
            TileCdfSelector::YModeSet => read_row(symbols, rows.y_mode_set()),
            TileCdfSelector::YModeIndex { ctx } => {
                let row = checked_row(
                    rows.y_mode_index(),
                    ctx,
                    TileCdfArray::YModeIndex,
                    CdfSelectorAxis::Ctx,
                )?;
                read_row(symbols, row)
            }
            TileCdfSelector::YModeOffset { ctx } => {
                let row = checked_row(
                    rows.y_mode_offset(),
                    ctx,
                    TileCdfArray::YModeOffset,
                    CdfSelectorAxis::Ctx,
                )?;
                read_row(symbols, row)
            }
            TileCdfSelector::IsCfl { ctx } => {
                let row = checked_row(
                    rows.is_cfl(),
                    ctx,
                    TileCdfArray::IsCfl,
                    CdfSelectorAxis::Ctx,
                )?;
                read_row(symbols, row)
            }
            TileCdfSelector::UvModeCflNotAllowed { ctx } => {
                let row = checked_row(
                    rows.uv_mode_cfl_not_allowed(),
                    ctx,
                    TileCdfArray::UvModeCflNotAllowed,
                    CdfSelectorAxis::Ctx,
                )?;
                read_row(symbols, row)
            }
            TileCdfSelector::UseDip { ctx } => {
                let row = checked_row(
                    rows.use_dip(),
                    ctx,
                    TileCdfArray::UseDip,
                    CdfSelectorAxis::Ctx,
                )?;
                read_row(symbols, row)
            }
            TileCdfSelector::DipMode => read_row(symbols, rows.dip_mode()),
            TileCdfSelector::CflIndex => read_row(symbols, rows.cfl_index()),
            TileCdfSelector::CflSign => read_row(symbols, rows.cfl_sign()),
            TileCdfSelector::CflAlpha { ctx } => {
                let row = checked_row(
                    rows.cfl_alpha(),
                    ctx,
                    TileCdfArray::CflAlpha,
                    CdfSelectorAxis::Ctx,
                )?;
                read_row(symbols, row)
            }
            TileCdfSelector::CflMhccp => read_row(symbols, rows.cfl_mhccp()),
            TileCdfSelector::CflMhDir { size_group } => {
                let row = checked_row(
                    rows.cfl_mh_dir(),
                    size_group,
                    TileCdfArray::CflMhDir,
                    CdfSelectorAxis::SizeGroup,
                )?;
                read_row(symbols, row)
            }
            TileCdfSelector::PaletteYMode => read_row(symbols, rows.palette_y_mode()),
            TileCdfSelector::PaletteYSize => read_row(symbols, rows.palette_y_size()),
            TileCdfSelector::LosslessTxSize {
                size_group,
                is_inter,
            } => {
                let group = checked_row(
                    tile.lossless_tx_size(),
                    size_group,
                    TileCdfArray::LosslessTxSize,
                    CdfSelectorAxis::SizeGroup,
                )?;
                let row = checked_row(
                    group,
                    is_inter,
                    TileCdfArray::LosslessTxSize,
                    CdfSelectorAxis::IsInter,
                )?;
                read_row(symbols, row)
            }
            TileCdfSelector::BruMode => read_row(symbols, tile.bru_mode()),
            TileCdfSelector::RegionType { ctx } => {
                let row = checked_row(
                    tile.region_type(),
                    ctx,
                    TileCdfArray::RegionType,
                    CdfSelectorAxis::Ctx,
                )?;
                read_row(symbols, row)
            }
            TileCdfSelector::Skip { ctx } => read_row(symbols, row_at(rows.skip(), ctx)),
            TileCdfSelector::FscMode { ctx, bsize_group } => {
                read_row(symbols, row_at(row_at(tile.fsc_mode(), ctx), bsize_group))
            }
            TileCdfSelector::MrlIndex { ctx } => read_row(symbols, row_at(tile.mrl_index(), ctx)),
            TileCdfSelector::MrlSecIndex { ctx } => {
                read_row(symbols, row_at(tile.mrl_sec_index(), ctx))
            }
            TileCdfSelector::Intrabc { ctx } => read_row(symbols, row_at(tile.intrabc(), ctx)),
            TileCdfSelector::CdefIndex0 { ctx } => {
                read_row(symbols, row_at(tile.cdef_index0(), ctx))
            }
            TileCdfSelector::UseAmvd { index, ctx } => {
                read_row(symbols, row_at(row_at(rows.use_amvd(), index), ctx))
            }
            TileCdfSelector::ExplicitBawp { ctx } => {
                read_row(symbols, row_at(rows.explicit_bawp(), ctx))
            }
            TileCdfSelector::ExplicitBawpScale => read_row(symbols, rows.explicit_bawp_scale()),
            TileCdfSelector::UseBawpChroma => read_row(symbols, rows.use_bawp_chroma()),
            TileCdfSelector::UseExtendWarp { ctx } => {
                read_row(symbols, row_at(rows.use_extend_warp(), ctx))
            }
            TileCdfSelector::UseLocalWarp { ctx } => {
                read_row(symbols, row_at(rows.use_local_warp(), ctx))
            }
            TileCdfSelector::SkipDrlMode { idx } => {
                read_row(symbols, row_at(rows.skip_drl_mode(), idx))
            }
            TileCdfSelector::TipDrlMode { idx } => {
                read_row(symbols, row_at(rows.tip_drl_mode(), idx))
            }
            TileCdfSelector::TxDoPartition {
                fsc_mode,
                is_inter,
                txfm_split_group,
            } => read_checked_3d(
                symbols,
                tile.tx_do_partition(),
                (fsc_mode, CdfSelectorAxis::FscMode),
                (is_inter, CdfSelectorAxis::IsInter),
                (txfm_split_group, CdfSelectorAxis::TxfmSplitGroup),
                TileCdfArray::TxDoPartition,
            )?,
            TileCdfSelector::Tx2Or3PartitionType {
                fsc_mode,
                is_inter,
                ctx,
            } => read_checked_3d(
                symbols,
                tile.tx_2or3_partition_type(),
                (fsc_mode, CdfSelectorAxis::FscMode),
                (is_inter, CdfSelectorAxis::IsInter),
                (ctx, CdfSelectorAxis::Ctx),
                TileCdfArray::Tx2Or3PartitionType,
            )?,
            TileCdfSelector::TxPartitionType {
                fsc_mode,
                is_inter,
                ctx,
                reduced,
            } => {
                let array = tx_partition_type_array(reduced);
                let table = if reduced {
                    tile.tx_partition_type_reduced()
                } else {
                    tile.tx_partition_type()
                };
                read_checked_3d(
                    symbols,
                    table,
                    (fsc_mode, CdfSelectorAxis::FscMode),
                    (is_inter, CdfSelectorAxis::IsInter),
                    (ctx, CdfSelectorAxis::Ctx),
                    array,
                )?
            }
            TileCdfSelector::DeltaQ => read_row(symbols, tile.delta_q()),
            TileCdfSelector::UseGdf => read_row(symbols, tile.use_gdf()),
            TileCdfSelector::IntrabcMode => read_row(symbols, tile.intrabc_mode()),
            TileCdfSelector::IntrabcPrecision => read_row(symbols, tile.intrabc_precision()),
            TileCdfSelector::MorphPred { ctx } => read_checked_1d(
                symbols,
                tile.morph_pred(),
                ctx,
                TileCdfArray::MorphPred,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::IsInter { ctx } => read_checked_1d(
                symbols,
                rows.is_inter(),
                ctx,
                TileCdfArray::IsInter,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::SkipMode { ctx } => read_checked_1d(
                symbols,
                rows.skip_mode(),
                ctx,
                TileCdfArray::SkipMode,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::SingleMode { ctx } => read_checked_1d(
                symbols,
                rows.single_mode(),
                ctx,
                TileCdfArray::SingleMode,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::CompMode { ctx } => read_checked_1d(
                symbols,
                rows.comp_mode(),
                ctx,
                TileCdfArray::CompMode,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::IsJoint { ctx } => read_checked_1d(
                symbols,
                rows.is_joint(),
                ctx,
                TileCdfArray::IsJoint,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::CompoundModeNonJoint { ctx } => read_checked_1d(
                symbols,
                rows.compound_mode_non_joint(),
                ctx,
                TileCdfArray::CompoundModeNonJoint,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::CompoundModeSameRefs { ctx } => read_checked_1d(
                symbols,
                rows.compound_mode_same_refs(),
                ctx,
                TileCdfArray::CompoundModeSameRefs,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::CompoundType => read_row(symbols, rows.compound_type()),
            TileCdfSelector::CompGroupIdx { ctx } => read_checked_1d(
                symbols,
                rows.comp_group_idx(),
                ctx,
                TileCdfArray::CompGroupIdx,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::CwpIdx { idx } => read_checked_1d(
                symbols,
                rows.cwp_idx(),
                idx,
                TileCdfArray::CwpIdx,
                CdfSelectorAxis::Idx,
            )?,
            TileCdfSelector::DrlMode { idx, ctx } => read_checked_2d(
                symbols,
                rows.drl_mode(),
                (idx, CdfSelectorAxis::Idx),
                (ctx, CdfSelectorAxis::Ctx),
                TileCdfArray::DrlMode,
            )?,
            TileCdfSelector::SingleRef { ctx, ref_idx } => read_checked_2d(
                symbols,
                rows.single_ref(),
                (ctx, CdfSelectorAxis::Ctx),
                (ref_idx, CdfSelectorAxis::Ref),
                TileCdfArray::SingleRef,
            )?,
            TileCdfSelector::CompRef0 { ctx, ref_idx } => read_checked_2d(
                symbols,
                rows.comp_ref0(),
                (ctx, CdfSelectorAxis::Ctx),
                (ref_idx, CdfSelectorAxis::Ref),
                TileCdfArray::CompRef0,
            )?,
            TileCdfSelector::CompRef1 {
                ctx,
                bit_type,
                ref_idx,
            } => read_checked_3d(
                symbols,
                rows.comp_ref1(),
                (ctx, CdfSelectorAxis::Ctx),
                (bit_type, CdfSelectorAxis::BitType),
                (ref_idx, CdfSelectorAxis::Ref),
                TileCdfArray::CompRef1,
            )?,
            TileCdfSelector::InterpFilter { ctx } => read_checked_1d(
                symbols,
                rows.interp_filter(),
                ctx,
                TileCdfArray::InterpFilter,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::UseBawp => read_row(symbols, rows.use_bawp()),
            TileCdfSelector::UseOptflow { ctx } => read_checked_1d(
                symbols,
                rows.use_optflow(),
                ctx,
                TileCdfArray::UseOptflow,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::UseRefinemv { ctx } => read_checked_1d(
                symbols,
                rows.use_refinemv(),
                ctx,
                TileCdfArray::UseRefinemv,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::UseMostProbablePrecision { ctx } => read_checked_1d(
                symbols,
                rows.use_most_probable_precision(),
                ctx,
                TileCdfArray::UseMostProbablePrecision,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::PbMvPrecision { ctx, frame_ctx } => read_checked_2d(
                symbols,
                rows.pb_mv_precision(),
                (ctx, CdfSelectorAxis::Ctx),
                (frame_ctx, CdfSelectorAxis::FrameCtx),
                TileCdfArray::PbMvPrecision,
            )?,
            TileCdfSelector::IsLongSideDct { is_inter } => read_checked_1d(
                symbols,
                rows.is_long_side_dct(),
                is_inter,
                TileCdfArray::IsLongSideDct,
                CdfSelectorAxis::IsInter,
            )?,
            TileCdfSelector::IntraTxTypeLong { tx_size_sqr } => read_checked_1d(
                symbols,
                rows.intra_tx_type_long(),
                tx_size_sqr,
                TileCdfArray::IntraTxTypeLong,
                CdfSelectorAxis::TxSizeSqr,
            )?,
            TileCdfSelector::IntraTxTypeSet1 { tx_size_sqr } => read_checked_1d(
                symbols,
                rows.intra_tx_type_set1(),
                tx_size_sqr,
                TileCdfArray::IntraTxTypeSet1,
                CdfSelectorAxis::TxSizeSqr,
            )?,
            TileCdfSelector::IntraTxTypeSet2 { tx_size_sqr } => read_checked_1d(
                symbols,
                rows.intra_tx_type_set2(),
                tx_size_sqr,
                TileCdfArray::IntraTxTypeSet2,
                CdfSelectorAxis::TxSizeSqr,
            )?,
            TileCdfSelector::InterTxTypeLong { ctx, tx_size_sqr } => read_checked_2d(
                symbols,
                rows.inter_tx_type_long(),
                (ctx, CdfSelectorAxis::Ctx),
                (tx_size_sqr, CdfSelectorAxis::TxSizeSqr),
                TileCdfArray::InterTxTypeLong,
            )?,
            TileCdfSelector::InterTxTypeSet1 { ctx, tx_size_sqr } => read_checked_2d(
                symbols,
                rows.inter_tx_type_set1(),
                (ctx, CdfSelectorAxis::Ctx),
                (tx_size_sqr, CdfSelectorAxis::TxSizeSqr),
                TileCdfArray::InterTxTypeSet1,
            )?,
            TileCdfSelector::InterTxTypeSet2 { ctx } => read_checked_1d(
                symbols,
                rows.inter_tx_type_set2(),
                ctx,
                TileCdfArray::InterTxTypeSet2,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::InterTxTypeIndexSet1 { ctx } => read_checked_1d(
                symbols,
                rows.inter_tx_type_index_set1(),
                ctx,
                TileCdfArray::InterTxTypeIndexSet1,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::InterTxTypeIndexSet2 { ctx } => read_checked_1d(
                symbols,
                rows.inter_tx_type_index_set2(),
                ctx,
                TileCdfArray::InterTxTypeIndexSet2,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::InterTxTypeOffsetSet1 { ctx } => read_checked_1d(
                symbols,
                rows.inter_tx_type_offset_set1(),
                ctx,
                TileCdfArray::InterTxTypeOffsetSet1,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::InterTxTypeOffsetSet2 { ctx } => read_checked_1d(
                symbols,
                rows.inter_tx_type_offset_set2(),
                ctx,
                TileCdfArray::InterTxTypeOffsetSet2,
                CdfSelectorAxis::Ctx,
            )?,
            TileCdfSelector::InterTxTypeSet3 { ctx, tx_size_sqr } => read_checked_2d(
                symbols,
                rows.inter_tx_type_set3(),
                (ctx, CdfSelectorAxis::Ctx),
                (tx_size_sqr, CdfSelectorAxis::TxSizeSqr),
                TileCdfArray::InterTxTypeSet3,
            )?,
            TileCdfSelector::InterTxTypeSet4 { ctx, tx_size_sqr } => read_checked_2d(
                symbols,
                rows.inter_tx_type_set4(),
                (ctx, CdfSelectorAxis::Ctx),
                (tx_size_sqr, CdfSelectorAxis::TxSizeSqr),
                TileCdfArray::InterTxTypeSet4,
            )?,
            TileCdfSelector::SecTxType {
                is_inter,
                tx_size_sqr,
            } => read_checked_2d(
                symbols,
                rows.sec_tx_type(),
                (is_inter, CdfSelectorAxis::IsInter),
                (tx_size_sqr, CdfSelectorAxis::TxSizeSqr),
                TileCdfArray::SecTxType,
            )?,
            selector => {
                return self
                    .read_block_symbol_trace(selector, symbols)
                    .map(Symbol::get);
            }
        };
        Ok(symbol as u8)
    }

    /// The luma palette colour index of context `ctx` (§ 8.3.2), read once
    /// per pixel of a palette block.
    pub(crate) fn read_palette_y_color(
        &mut self,
        palette_size: usize,
        ctx: usize,
        symbols: &mut SymbolDecoder<'_>,
    ) -> Result<u8, BlockSymbolTraceReadError> {
        let rows = &mut self.rows.block;
        let symbol = match palette_size {
            2 => read_row(symbols, row_at(rows.palette_size_2_y_color(), ctx)),
            3 => read_row(symbols, row_at(rows.palette_size_3_y_color(), ctx)),
            4 => read_row(symbols, row_at(rows.palette_size_4_y_color(), ctx)),
            5 => read_row(symbols, row_at(rows.palette_size_5_y_color(), ctx)),
            6 => read_row(symbols, row_at(rows.palette_size_6_y_color(), ctx)),
            7 => read_row(symbols, row_at(rows.palette_size_7_y_color(), ctx)),
            8 => read_row(symbols, row_at(rows.palette_size_8_y_color(), ctx)),
            _ => {
                let selector = TileCdfSelector::PaletteYColorIndex { palette_size, ctx };
                return self
                    .read_block_symbol_trace(selector, symbols)
                    .map(Symbol::get);
            }
        };
        Ok(symbol as u8)
    }

    #[inline]
    pub(crate) fn block_rows_mut(&mut self) -> &mut BlockCdfRows {
        &mut self.rows.block
    }

    #[inline]
    pub(crate) fn coeff_rows_mut(&mut self) -> &mut CoeffCdfRows {
        &mut self.rows.block.coeff
    }
}

#[cfg(feature = "block-evidence")]
#[cold]
fn annotate_symbol(symbols: &SymbolDecoder<'_>, selector: TileCdfSelector) {
    use splot_core::symbol::EntropySyntax;

    let (key, context, values) = match selector {
        TileCdfSelector::Skip { ctx } => ("skip", "ctx", [ctx as u16, 0, 0]),
        TileCdfSelector::Intrabc { ctx } => ("intrabc", "ctx", [ctx as u16, 0, 0]),
        TileCdfSelector::UseDip { ctx } => ("use_dip", "ctx", [ctx as u16, 0, 0]),
        TileCdfSelector::UseAmvd { index, ctx } => {
            ("use_amvd", "index,ctx", [index as u16, ctx as u16, 0])
        }
        TileCdfSelector::MrlIndex { ctx } => ("mrl_index", "ctx", [ctx as u16, 0, 0]),
        TileCdfSelector::MrlSecIndex { ctx } => ("mrl_sec_index", "ctx", [ctx as u16, 0, 0]),
        TileCdfSelector::IsCfl { ctx } => ("is_cfl", "ctx", [ctx as u16, 0, 0]),
        TileCdfSelector::FscMode { ctx, bsize_group } => (
            "fsc_mode",
            "ctx,bsize_group",
            [ctx as u16, bsize_group as u16, 0],
        ),
        TileCdfSelector::UseExtendWarp { ctx } => ("use_extend_warp", "ctx", [ctx as u16, 0, 0]),
        TileCdfSelector::UseLocalWarp { ctx } => ("use_local_warp", "ctx", [ctx as u16, 0, 0]),
        TileCdfSelector::UseDpcmY => ("use_dpcm_y", "", [0; 3]),
        TileCdfSelector::UseDpcmUv => ("use_dpcm_uv", "", [0; 3]),
        TileCdfSelector::SecTxType {
            is_inter,
            tx_size_sqr,
        } => (
            "sec_tx_type",
            "is_inter,tx_size_sqr",
            [is_inter as u16, tx_size_sqr as u16, 0],
        ),
        _ => return,
    };
    symbols.annotate_entropy(EntropySyntax::new(key, context, values));
}

/// A trusted read of a decoder-owned row in the tile's update mode.
#[expect(clippy::inline_always, reason = "measured: per-block symbol read")]
#[inline(always)]
pub(crate) fn read_row<const L: usize>(
    symbols: &mut SymbolDecoder<'_>,
    row: &mut [u16; L],
) -> usize {
    symbols.read_trusted(row) as usize
}

#[expect(clippy::inline_always, reason = "measured: per-block symbol read")]
#[inline(always)]
fn checked_row<T>(
    rows: &mut [T],
    actual: usize,
    array: TileCdfArray,
    index_name: CdfSelectorAxis,
) -> Result<&mut T, BlockSymbolTraceReadError> {
    let max_exclusive = rows.len();
    let Some(row) = rows.get_mut(actual) else {
        return Err(BlockSymbolTraceReadError::Cdf(
            TileCdfError::selector_out_of_range(array, index_name, actual, max_exclusive),
        ));
    };
    Ok(row)
}

#[expect(clippy::inline_always, reason = "measured: per-block symbol read")]
#[inline(always)]
fn read_checked_1d<const L: usize>(
    symbols: &mut SymbolDecoder<'_>,
    rows: &mut [[u16; L]],
    index: usize,
    array: TileCdfArray,
    axis: CdfSelectorAxis,
) -> Result<usize, BlockSymbolTraceReadError> {
    let row = checked_row(rows, index, array, axis)?;
    Ok(read_row(symbols, row))
}

#[expect(clippy::inline_always, reason = "measured: per-block symbol read")]
#[inline(always)]
fn read_checked_2d<const L: usize, const INNER: usize>(
    symbols: &mut SymbolDecoder<'_>,
    rows: &mut [[[u16; L]; INNER]],
    (i0, a0): (usize, CdfSelectorAxis),
    (i1, a1): (usize, CdfSelectorAxis),
    array: TileCdfArray,
) -> Result<usize, BlockSymbolTraceReadError> {
    let bank = checked_row(rows, i0, array, a0)?;
    read_checked_1d(symbols, bank, i1, array, a1)
}

#[expect(clippy::inline_always, reason = "measured: per-block symbol read")]
#[inline(always)]
fn read_checked_3d<const L: usize, const MID: usize, const INNER: usize>(
    symbols: &mut SymbolDecoder<'_>,
    rows: &mut [[[[u16; L]; INNER]; MID]],
    (i0, a0): (usize, CdfSelectorAxis),
    (i1, a1): (usize, CdfSelectorAxis),
    (i2, a2): (usize, CdfSelectorAxis),
    array: TileCdfArray,
) -> Result<usize, BlockSymbolTraceReadError> {
    let mid = checked_row(rows, i0, array, a0)?;
    read_checked_2d(symbols, mid, (i1, a1), (i2, a2), array)
}

/// `rows[ctx]` with the context clamped into the array: every context the
/// decoder derives is in range, so the clamp only keeps the read panic-free.
#[expect(clippy::inline_always, reason = "measured: per-symbol row")]
#[inline(always)]
pub(crate) fn row_at<T, const C: usize>(rows: &mut [T; C], ctx: usize) -> &mut T {
    &mut rows[ctx.min(C - 1)]
}

#[cfg(test)]
#[path = "block_read_tests.rs"]
mod tests;
