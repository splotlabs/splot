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
pub enum BlockSymbolTraceReadError {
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
        macro_rules! read_cdf {
            ($table:expr, $arr:expr $(, ($idx:expr, $axis:ident))+) => {{
                let row = $table;
                $(let row = checked_row(row, $idx, $arr, CdfSelectorAxis::$axis)?;)+
                read_row(symbols, row)
            }};
        }
        let symbol = match selector {
            TileCdfSelector::UseDpcmY => read_row(symbols, rows.use_dpcm_y()),
            TileCdfSelector::DpcmModeY => read_row(symbols, rows.dpcm_mode_y()),
            TileCdfSelector::UseDpcmUv => read_row(symbols, rows.use_dpcm_uv()),
            TileCdfSelector::DpcmModeUv => read_row(symbols, rows.dpcm_mode_uv()),
            TileCdfSelector::YModeSet => read_row(symbols, rows.y_mode_set()),
            TileCdfSelector::YModeIndex { ctx } => {
                read_cdf!(rows.y_mode_index(), TileCdfArray::YModeIndex, (ctx, Ctx))
            }
            TileCdfSelector::YModeOffset { ctx } => {
                read_cdf!(rows.y_mode_offset(), TileCdfArray::YModeOffset, (ctx, Ctx))
            }
            TileCdfSelector::IsCfl { ctx } => {
                read_cdf!(rows.is_cfl(), TileCdfArray::IsCfl, (ctx, Ctx))
            }
            TileCdfSelector::UvModeCflNotAllowed { ctx } => read_cdf!(
                rows.uv_mode_cfl_not_allowed(),
                TileCdfArray::UvModeCflNotAllowed,
                (ctx, Ctx)
            ),
            TileCdfSelector::UseDip { ctx } => {
                read_cdf!(rows.use_dip(), TileCdfArray::UseDip, (ctx, Ctx))
            }
            TileCdfSelector::DipMode => read_row(symbols, rows.dip_mode()),
            TileCdfSelector::CflIndex => read_row(symbols, rows.cfl_index()),
            TileCdfSelector::CflSign => read_row(symbols, rows.cfl_sign()),
            TileCdfSelector::CflAlpha { ctx } => {
                read_cdf!(rows.cfl_alpha(), TileCdfArray::CflAlpha, (ctx, Ctx))
            }
            TileCdfSelector::CflMhccp => read_row(symbols, rows.cfl_mhccp()),
            TileCdfSelector::CflMhDir { size_group } => read_cdf!(
                rows.cfl_mh_dir(),
                TileCdfArray::CflMhDir,
                (size_group, SizeGroup)
            ),
            TileCdfSelector::PaletteYMode => read_row(symbols, rows.palette_y_mode()),
            TileCdfSelector::PaletteYSize => read_row(symbols, rows.palette_y_size()),
            TileCdfSelector::LosslessTxSize {
                size_group,
                is_inter,
            } => read_cdf!(
                tile.lossless_tx_size(),
                TileCdfArray::LosslessTxSize,
                (size_group, SizeGroup),
                (is_inter, IsInter)
            ),
            TileCdfSelector::BruMode => read_row(symbols, tile.bru_mode()),
            TileCdfSelector::RegionType { ctx } => {
                read_cdf!(tile.region_type(), TileCdfArray::RegionType, (ctx, Ctx))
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
            } => read_cdf!(
                tile.tx_do_partition(),
                TileCdfArray::TxDoPartition,
                (fsc_mode, FscMode),
                (is_inter, IsInter),
                (txfm_split_group, TxfmSplitGroup)
            ),
            TileCdfSelector::Tx2Or3PartitionType {
                fsc_mode,
                is_inter,
                ctx,
            } => read_cdf!(
                tile.tx_2or3_partition_type(),
                TileCdfArray::Tx2Or3PartitionType,
                (fsc_mode, FscMode),
                (is_inter, IsInter),
                (ctx, Ctx)
            ),
            TileCdfSelector::TxPartitionType {
                fsc_mode,
                is_inter,
                ctx,
                reduced,
            } => read_cdf!(
                if reduced {
                    tile.tx_partition_type_reduced()
                } else {
                    tile.tx_partition_type()
                },
                tx_partition_type_array(reduced),
                (fsc_mode, FscMode),
                (is_inter, IsInter),
                (ctx, Ctx)
            ),
            TileCdfSelector::DeltaQ => read_row(symbols, tile.delta_q()),
            TileCdfSelector::UseGdf => read_row(symbols, tile.use_gdf()),
            TileCdfSelector::IntrabcMode => read_row(symbols, tile.intrabc_mode()),
            TileCdfSelector::IntrabcPrecision => read_row(symbols, tile.intrabc_precision()),
            TileCdfSelector::MorphPred { ctx } => {
                read_cdf!(tile.morph_pred(), TileCdfArray::MorphPred, (ctx, Ctx))
            }
            TileCdfSelector::IsInter { ctx } => {
                read_cdf!(rows.is_inter(), TileCdfArray::IsInter, (ctx, Ctx))
            }
            TileCdfSelector::SkipMode { ctx } => {
                read_cdf!(rows.skip_mode(), TileCdfArray::SkipMode, (ctx, Ctx))
            }
            TileCdfSelector::SingleMode { ctx } => {
                read_cdf!(rows.single_mode(), TileCdfArray::SingleMode, (ctx, Ctx))
            }
            TileCdfSelector::CompMode { ctx } => {
                read_cdf!(rows.comp_mode(), TileCdfArray::CompMode, (ctx, Ctx))
            }
            TileCdfSelector::IsJoint { ctx } => {
                read_cdf!(rows.is_joint(), TileCdfArray::IsJoint, (ctx, Ctx))
            }
            TileCdfSelector::CompoundModeNonJoint { ctx } => read_cdf!(
                rows.compound_mode_non_joint(),
                TileCdfArray::CompoundModeNonJoint,
                (ctx, Ctx)
            ),
            TileCdfSelector::CompoundModeSameRefs { ctx } => read_cdf!(
                rows.compound_mode_same_refs(),
                TileCdfArray::CompoundModeSameRefs,
                (ctx, Ctx)
            ),
            TileCdfSelector::CompoundType => read_row(symbols, rows.compound_type()),
            TileCdfSelector::CompGroupIdx { ctx } => {
                read_cdf!(
                    rows.comp_group_idx(),
                    TileCdfArray::CompGroupIdx,
                    (ctx, Ctx)
                )
            }
            TileCdfSelector::CwpIdx { idx } => {
                read_cdf!(rows.cwp_idx(), TileCdfArray::CwpIdx, (idx, Idx))
            }
            TileCdfSelector::DrlMode { idx, ctx } => {
                read_cdf!(
                    rows.drl_mode(),
                    TileCdfArray::DrlMode,
                    (idx, Idx),
                    (ctx, Ctx)
                )
            }
            TileCdfSelector::SingleRef { ctx, ref_idx } => read_cdf!(
                rows.single_ref(),
                TileCdfArray::SingleRef,
                (ctx, Ctx),
                (ref_idx, Ref)
            ),
            TileCdfSelector::CompRef0 { ctx, ref_idx } => read_cdf!(
                rows.comp_ref0(),
                TileCdfArray::CompRef0,
                (ctx, Ctx),
                (ref_idx, Ref)
            ),
            TileCdfSelector::CompRef1 {
                ctx,
                bit_type,
                ref_idx,
            } => read_cdf!(
                rows.comp_ref1(),
                TileCdfArray::CompRef1,
                (ctx, Ctx),
                (bit_type, BitType),
                (ref_idx, Ref)
            ),
            TileCdfSelector::InterpFilter { ctx } => {
                read_cdf!(rows.interp_filter(), TileCdfArray::InterpFilter, (ctx, Ctx))
            }
            TileCdfSelector::UseBawp => read_row(symbols, rows.use_bawp()),
            TileCdfSelector::UseOptflow { ctx } => {
                read_cdf!(rows.use_optflow(), TileCdfArray::UseOptflow, (ctx, Ctx))
            }
            TileCdfSelector::UseRefinemv { ctx } => {
                read_cdf!(rows.use_refinemv(), TileCdfArray::UseRefinemv, (ctx, Ctx))
            }
            TileCdfSelector::UseMostProbablePrecision { ctx } => read_cdf!(
                rows.use_most_probable_precision(),
                TileCdfArray::UseMostProbablePrecision,
                (ctx, Ctx)
            ),
            TileCdfSelector::PbMvPrecision { ctx, frame_ctx } => read_cdf!(
                rows.pb_mv_precision(),
                TileCdfArray::PbMvPrecision,
                (ctx, Ctx),
                (frame_ctx, FrameCtx)
            ),
            TileCdfSelector::IsLongSideDct { is_inter } => read_cdf!(
                rows.is_long_side_dct(),
                TileCdfArray::IsLongSideDct,
                (is_inter, IsInter)
            ),
            TileCdfSelector::IntraTxTypeLong { tx_size_sqr } => read_cdf!(
                rows.intra_tx_type_long(),
                TileCdfArray::IntraTxTypeLong,
                (tx_size_sqr, TxSizeSqr)
            ),
            TileCdfSelector::IntraTxTypeSet1 { tx_size_sqr } => read_cdf!(
                rows.intra_tx_type_set1(),
                TileCdfArray::IntraTxTypeSet1,
                (tx_size_sqr, TxSizeSqr)
            ),
            TileCdfSelector::IntraTxTypeSet2 { tx_size_sqr } => read_cdf!(
                rows.intra_tx_type_set2(),
                TileCdfArray::IntraTxTypeSet2,
                (tx_size_sqr, TxSizeSqr)
            ),
            TileCdfSelector::InterTxTypeLong { ctx, tx_size_sqr } => read_cdf!(
                rows.inter_tx_type_long(),
                TileCdfArray::InterTxTypeLong,
                (ctx, Ctx),
                (tx_size_sqr, TxSizeSqr)
            ),
            TileCdfSelector::InterTxTypeSet1 { ctx, tx_size_sqr } => read_cdf!(
                rows.inter_tx_type_set1(),
                TileCdfArray::InterTxTypeSet1,
                (ctx, Ctx),
                (tx_size_sqr, TxSizeSqr)
            ),
            TileCdfSelector::InterTxTypeSet2 { ctx } => read_cdf!(
                rows.inter_tx_type_set2(),
                TileCdfArray::InterTxTypeSet2,
                (ctx, Ctx)
            ),
            TileCdfSelector::InterTxTypeIndexSet1 { ctx } => read_cdf!(
                rows.inter_tx_type_index_set1(),
                TileCdfArray::InterTxTypeIndexSet1,
                (ctx, Ctx)
            ),
            TileCdfSelector::InterTxTypeIndexSet2 { ctx } => read_cdf!(
                rows.inter_tx_type_index_set2(),
                TileCdfArray::InterTxTypeIndexSet2,
                (ctx, Ctx)
            ),
            TileCdfSelector::InterTxTypeOffsetSet1 { ctx } => read_cdf!(
                rows.inter_tx_type_offset_set1(),
                TileCdfArray::InterTxTypeOffsetSet1,
                (ctx, Ctx)
            ),
            TileCdfSelector::InterTxTypeOffsetSet2 { ctx } => read_cdf!(
                rows.inter_tx_type_offset_set2(),
                TileCdfArray::InterTxTypeOffsetSet2,
                (ctx, Ctx)
            ),
            TileCdfSelector::InterTxTypeSet3 { ctx, tx_size_sqr } => read_cdf!(
                rows.inter_tx_type_set3(),
                TileCdfArray::InterTxTypeSet3,
                (ctx, Ctx),
                (tx_size_sqr, TxSizeSqr)
            ),
            TileCdfSelector::InterTxTypeSet4 { ctx, tx_size_sqr } => read_cdf!(
                rows.inter_tx_type_set4(),
                TileCdfArray::InterTxTypeSet4,
                (ctx, Ctx),
                (tx_size_sqr, TxSizeSqr)
            ),
            TileCdfSelector::SecTxType {
                is_inter,
                tx_size_sqr,
            } => read_cdf!(
                rows.sec_tx_type(),
                TileCdfArray::SecTxType,
                (is_inter, IsInter),
                (tx_size_sqr, TxSizeSqr)
            ),
            TileCdfSelector::SegIdExtFlag { ctx } => {
                read_cdf!(
                    tile.seg_id_ext_flag(),
                    TileCdfArray::SegIdExtFlag,
                    (ctx, Ctx)
                )
            }
            TileCdfSelector::SegmentId { ctx, ext } => read_cdf!(
                if ext {
                    tile.segment_id_ext()
                } else {
                    tile.segment_id()
                },
                TileCdfArray::SegmentId,
                (ctx, Ctx)
            ),
            TileCdfSelector::SegmentIdPredicted { ctx } => read_cdf!(
                tile.segment_id_predicted(),
                TileCdfArray::SegmentIdPredicted,
                (ctx, Ctx)
            ),
            TileCdfSelector::IsWarp { ctx } => {
                read_cdf!(rows.is_warp(), TileCdfArray::IsWarp, (ctx, Ctx))
            }
            TileCdfSelector::WarpMv => read_row(symbols, rows.warp_mv()),
            TileCdfSelector::WarpIdx { ctx } => {
                read_cdf!(rows.warp_idx(), TileCdfArray::WarpIdx, (ctx, Ctx))
            }
            TileCdfSelector::WarpWithMvd => read_row(symbols, rows.warp_with_mvd()),
            TileCdfSelector::WarpPrecision { block_size } => read_cdf!(
                rows.warp_precision(),
                TileCdfArray::WarpPrecision,
                (block_size, BlockSize)
            ),
            TileCdfSelector::WarpDeltaParamLow { index_type } => read_cdf!(
                rows.warp_delta_param_low(),
                TileCdfArray::WarpDeltaParamLow,
                (index_type, IndexType)
            ),
            TileCdfSelector::WarpDeltaParamHigh { index_type } => read_cdf!(
                rows.warp_delta_param_high(),
                TileCdfArray::WarpDeltaParamHigh,
                (index_type, IndexType)
            ),
            TileCdfSelector::WarpDeltaParamSign => read_row(symbols, rows.warp_delta_param_sign()),
            TileCdfSelector::WarpInterIntra { bsize_group } => read_cdf!(
                rows.warp_inter_intra(),
                TileCdfArray::WarpInterIntra,
                (bsize_group, BsizeGroup)
            ),
            TileCdfSelector::WedgeInterIntra => read_row(symbols, rows.wedge_inter_intra()),
            TileCdfSelector::WedgeQuad => read_row(symbols, rows.wedge_quad()),
            TileCdfSelector::WedgeAngle { quad } => {
                read_cdf!(rows.wedge_angle(), TileCdfArray::WedgeAngle, (quad, Quad))
            }
            TileCdfSelector::WedgeDist1 => read_row(symbols, rows.wedge_dist1()),
            TileCdfSelector::WedgeDist2 => read_row(symbols, rows.wedge_dist2()),
            TileCdfSelector::IdentityRowY { ctx } => {
                read_cdf!(
                    rows.identity_row_y(),
                    TileCdfArray::IdentityRowY,
                    (ctx, Ctx)
                )
            }
            TileCdfSelector::UseWienerNs => read_row(symbols, rows.use_wiener_ns()),
            TileCdfSelector::UsePcWiener => read_row(symbols, rows.use_pc_wiener()),
            TileCdfSelector::FlexRestorationType { tool, plane } => read_cdf!(
                rows.flex_restoration_type(),
                TileCdfArray::FlexRestorationType,
                (tool, Tool),
                (plane, Plane)
            ),
            TileCdfSelector::WienerNsLength { plane_ctx } => read_cdf!(
                rows.wiener_ns_length(),
                TileCdfArray::WienerNsLength,
                (plane_ctx, PlaneCtx)
            ),
            TileCdfSelector::WienerNsUvSym => read_row(symbols, rows.wiener_ns_uv_sym()),
            TileCdfSelector::WienerNsBase => read_row(symbols, rows.wiener_ns_base()),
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
    pub fn coeff_rows_mut(&mut self) -> &mut CoeffCdfRows {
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
