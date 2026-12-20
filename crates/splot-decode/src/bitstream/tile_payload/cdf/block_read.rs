// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 block-symbol `S()` reads.

use splot_core::Error as CoreError;
use splot_core::symbol::{Symbol, SymbolDecoder};

use super::util::tx_partition_type_array;
use super::{
    BlockCdfRows, CdfSelectorAxis, CoeffCdfRows, TileCdfArray, TileCdfError, TileCdfRows,
    TileCdfSelector, TileCdfSubset,
};

error_enums! {
    #[derive(Clone, Copy, Debug, thiserror::Error)]
    pub enum BlockSymbolTraceReadError {
        #[error("block-symbol trace CDF selection failed: {0}")] Cdf(#[from] TileCdfError),
        #[error("block-symbol trace read failed: {0}")] Symbol(#[from] CoreError),
    }
}

macro_rules! read_cdf {
    ($symbols:expr, $table:expr, $arr:expr $(, ($idx:expr, $axis:ident))+) => {{
        let row = $table;
        $(let row = checked_row(row, $idx, $arr, CdfSelectorAxis::$axis)?;)+
        read_row($symbols, row)
    }};
}

macro_rules! dispatch_block_read {
    (
        $self:ident, $sel:ident, $syms:ident, $tile:ident, $rows:ident;
        flat_rows: { $($frv:ident => $frf:ident),* $(,)? };
        flat_tile: { $($ftv:ident => $ftf:ident),* $(,)? };
        ctx_rows: { $($crv:ident => $crf:ident),* $(,)? };
        ctx_tile: { $($ctv:ident => $ctf:ident),* $(,)? };
        clamp1_rows: { $($u1rv:ident { $u1rf:ident } => $u1rm:ident),* $(,)? };
        clamp1_tile: { $($u1tv:ident { $u1tf:ident } => $u1tm:ident),* $(,)? };
        clamp2: { $($u2v:ident { $u2a:ident, $u2b:ident } => $u2base:ident . $u2m:ident),* $(,)? };
        idx: { $($iv:ident { $($f:ident: $ax:ident),+ } => $ibase:ident . $im:ident),* $(,)? };
        extra: { $($extra:tt)* }
    ) => {
        match $sel {
            $(TileCdfSelector::$frv => read_row($syms, $rows.$frf()),)*
            $(TileCdfSelector::$ftv => read_row($syms, $tile.$ftf()),)*
            $(TileCdfSelector::$crv { ctx } => read_cdf!($syms, $rows.$crf(), TileCdfArray::$crv, (ctx, Ctx)),)*
            $(TileCdfSelector::$ctv { ctx } => read_cdf!($syms, $tile.$ctf(), TileCdfArray::$ctv, (ctx, Ctx)),)*
            $(TileCdfSelector::$u1rv { $u1rf } => read_row($syms, row_at($rows.$u1rm(), $u1rf)),)*
            $(TileCdfSelector::$u1tv { $u1tf } => read_row($syms, row_at($tile.$u1tm(), $u1tf)),)*
            $(TileCdfSelector::$u2v { $u2a, $u2b } => read_row($syms, row_at(row_at($u2base.$u2m(), $u2a), $u2b)),)*
            $(TileCdfSelector::$iv { $($f),+ } => read_cdf!($syms, $ibase.$im(), TileCdfArray::$iv, $(($f, $ax)),+),)*
            $($extra)*
        }
    };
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

    /// Reads a block symbol through [`read_row`] so constant selectors read fixed-arity rows.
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
        let symbol = dispatch_block_read! {
            self, selector, symbols, tile, rows;
            flat_rows: {
                UseDpcmY => use_dpcm_y, DpcmModeY => dpcm_mode_y, UseDpcmUv => use_dpcm_uv,
                DpcmModeUv => dpcm_mode_uv, YModeSet => y_mode_set, DipMode => dip_mode,
                CflIndex => cfl_index, CflSign => cfl_sign, CflMhccp => cfl_mhccp,
                PaletteYMode => palette_y_mode, PaletteYSize => palette_y_size,
                ExplicitBawpScale => explicit_bawp_scale, UseBawpChroma => use_bawp_chroma,
                CompoundType => compound_type, UseBawp => use_bawp, WarpMv => warp_mv,
                WarpWithMvd => warp_with_mvd, WarpDeltaParamSign => warp_delta_param_sign,
                WedgeInterIntra => wedge_inter_intra, WedgeQuad => wedge_quad,
                WedgeDist1 => wedge_dist1, WedgeDist2 => wedge_dist2,
            };
            flat_tile: {
                LosslessInterTxType => lossless_inter_tx_type,
                BruMode => bru_mode, DeltaQ => delta_q, UseGdf => use_gdf,
                IntrabcMode => intrabc_mode, IntrabcPrecision => intrabc_precision,
            };
            ctx_rows: {
                YModeIndex => y_mode_index, YModeOffset => y_mode_offset, IsCfl => is_cfl,
                UvModeCflNotAllowed => uv_mode_cfl_not_allowed, UseDip => use_dip,
                CflAlpha => cfl_alpha, IsInter => is_inter, SkipMode => skip_mode,
                SingleMode => single_mode, CompMode => comp_mode, IsJoint => is_joint,
                CompoundModeNonJoint => compound_mode_non_joint,
                CompoundModeSameRefs => compound_mode_same_refs, CompGroupIdx => comp_group_idx,
                InterpFilter => interp_filter, UseOptflow => use_optflow, UseRefinemv => use_refinemv,
                UseMostProbablePrecision => use_most_probable_precision,
                InterTxTypeSet2 => inter_tx_type_set2, InterTxTypeIndexSet1 => inter_tx_type_index_set1,
                InterTxTypeIndexSet2 => inter_tx_type_index_set2,
                InterTxTypeOffsetSet1 => inter_tx_type_offset_set1,
                InterTxTypeOffsetSet2 => inter_tx_type_offset_set2, IsWarp => is_warp,
                WarpIdx => warp_idx, IdentityRowY => identity_row_y,
            };
            ctx_tile: {
                RegionType => region_type, MorphPred => morph_pred,
                SegIdExtFlag => seg_id_ext_flag, SegmentIdPredicted => segment_id_predicted,
            };
            clamp1_rows: {
                Skip { ctx } => skip, ExplicitBawp { ctx } => explicit_bawp,
                UseExtendWarp { ctx } => use_extend_warp, UseLocalWarp { ctx } => use_local_warp,
                SkipDrlMode { idx } => skip_drl_mode, TipDrlMode { idx } => tip_drl_mode,
            };
            clamp1_tile: {
                MrlIndex { ctx } => mrl_index, MrlSecIndex { ctx } => mrl_sec_index,
                Intrabc { ctx } => intrabc, CdefIndex0 { ctx } => cdef_index0,
            };
            clamp2: {
                FscMode { ctx, bsize_group } => tile.fsc_mode,
                UseAmvd { index, ctx } => rows.use_amvd,
            };
            idx: {
                CflMhDir { size_group: SizeGroup } => rows.cfl_mh_dir,
                LosslessTxSize { size_group: SizeGroup, is_inter: IsInter } => tile.lossless_tx_size,
                TxDoPartition { fsc_mode: FscMode, is_inter: IsInter, txfm_split_group: TxfmSplitGroup } => tile.tx_do_partition,
                Tx2Or3PartitionType { fsc_mode: FscMode, is_inter: IsInter, ctx: Ctx } => tile.tx_2or3_partition_type,
                CwpIdx { idx: Idx } => rows.cwp_idx,
                DrlMode { idx: Idx, ctx: Ctx } => rows.drl_mode,
                SingleRef { ctx: Ctx, ref_idx: Ref } => rows.single_ref,
                CompRef0 { ctx: Ctx, ref_idx: Ref } => rows.comp_ref0,
                CompRef1 { ctx: Ctx, bit_type: BitType, ref_idx: Ref } => rows.comp_ref1,
                PbMvPrecision { ctx: Ctx, frame_ctx: FrameCtx } => rows.pb_mv_precision,
                IsLongSideDct { is_inter: IsInter } => rows.is_long_side_dct,
                IntraTxTypeLong { tx_size_sqr: TxSizeSqr } => rows.intra_tx_type_long,
                IntraTxTypeSet1 { tx_size_sqr: TxSizeSqr } => rows.intra_tx_type_set1,
                IntraTxTypeSet2 { tx_size_sqr: TxSizeSqr } => rows.intra_tx_type_set2,
                InterTxTypeLong { ctx: Ctx, tx_size_sqr: TxSizeSqr } => rows.inter_tx_type_long,
                InterTxTypeSet1 { ctx: Ctx, tx_size_sqr: TxSizeSqr } => rows.inter_tx_type_set1,
                InterTxTypeSet3 { ctx: Ctx, tx_size_sqr: TxSizeSqr } => rows.inter_tx_type_set3,
                InterTxTypeSet4 { ctx: Ctx, tx_size_sqr: TxSizeSqr } => rows.inter_tx_type_set4,
                SecTxType { is_inter: IsInter, tx_size_sqr: TxSizeSqr } => rows.sec_tx_type,
                WarpPrecision { block_size: BlockSize } => rows.warp_precision,
                WarpDeltaParamLow { index_type: IndexType } => rows.warp_delta_param_low,
                WarpDeltaParamHigh { index_type: IndexType } => rows.warp_delta_param_high,
                WarpInterIntra { bsize_group: BsizeGroup } => rows.warp_inter_intra,
                WedgeAngle { quad: Quad } => rows.wedge_angle,
            };
            extra: {
                TileCdfSelector::TxPartitionType { fsc_mode, is_inter, ctx, reduced } => read_cdf!(
                    symbols,
                    if reduced { tile.tx_partition_type_reduced() } else { tile.tx_partition_type() },
                    tx_partition_type_array(reduced),
                    (fsc_mode, FscMode), (is_inter, IsInter), (ctx, Ctx)
                ),
                TileCdfSelector::SegmentId { ctx, ext } => read_cdf!(
                    symbols,
                    if ext { tile.segment_id_ext() } else { tile.segment_id() },
                    TileCdfArray::SegmentId,
                    (ctx, Ctx)
                ),
                selector => return self.read_block_symbol_trace(selector, symbols).map(Symbol::get),
            }
        };
        Ok(symbol as u8)
    }

    /// Reads the luma palette colour index of context `ctx` (§ 8.3.2).
    pub(crate) fn read_palette_y_color(
        &mut self,
        palette_size: usize,
        ctx: usize,
        symbols: &mut SymbolDecoder<'_>,
    ) -> Result<u8, BlockSymbolTraceReadError> {
        let rows = &mut self.rows.block;
        let sym = match palette_size {
            2 => symbols.read_trusted(row_at(rows.palette_size_2_y_color(), ctx)),
            3 => symbols.read_trusted(row_at(rows.palette_size_3_y_color(), ctx)),
            4 => symbols.read_trusted(row_at(rows.palette_size_4_y_color(), ctx)),
            5 => symbols.read_trusted(row_at(rows.palette_size_5_y_color(), ctx)),
            6 => symbols.read_trusted(row_at(rows.palette_size_6_y_color(), ctx)),
            7 => symbols.read_trusted(row_at(rows.palette_size_7_y_color(), ctx)),
            8 => symbols.read_trusted(row_at(rows.palette_size_8_y_color(), ctx)),
            _ => {
                let sel = TileCdfSelector::PaletteYColorIndex { palette_size, ctx };
                return self.read_block_symbol_trace(sel, symbols).map(Symbol::get);
            }
        };
        Ok(sym as u8)
    }

    crate_getters! {
        pub(crate) fn tile_rows_mut(&mut self) -> &mut TileCdfRows => &mut self.rows;
        pub(crate) fn block_rows_mut(&mut self) -> &mut BlockCdfRows => &mut self.rows.block;
        pub fn coeff_rows_mut(&mut self) -> &mut CoeffCdfRows => &mut self.rows.block.coeff;
    }
}

#[cfg(feature = "block-evidence")]
#[cold]
fn annotate_symbol(symbols: &SymbolDecoder<'_>, selector: TileCdfSelector) {
    use {TileCdfSelector as S, splot_core::symbol::EntropySyntax};
    let (key, context, values) = match selector {
        S::Skip { ctx } => ("skip", "ctx", [ctx as u16, 0, 0]),
        S::Intrabc { ctx } => ("intrabc", "ctx", [ctx as u16, 0, 0]),
        S::UseDip { ctx } => ("use_dip", "ctx", [ctx as u16, 0, 0]),
        S::UseAmvd { index, ctx } => ("use_amvd", "index,ctx", [index as u16, ctx as u16, 0]),
        S::MrlIndex { ctx } => ("mrl_index", "ctx", [ctx as u16, 0, 0]),
        S::MrlSecIndex { ctx } => ("mrl_sec_index", "ctx", [ctx as u16, 0, 0]),
        S::IsCfl { ctx } => ("is_cfl", "ctx", [ctx as u16, 0, 0]),
        S::FscMode { ctx, bsize_group } => (
            "fsc_mode",
            "ctx,bsize_group",
            [ctx as u16, bsize_group as u16, 0],
        ),
        S::UseExtendWarp { ctx } => ("use_extend_warp", "ctx", [ctx as u16, 0, 0]),
        S::UseLocalWarp { ctx } => ("use_local_warp", "ctx", [ctx as u16, 0, 0]),
        S::UseDpcmY => ("use_dpcm_y", "", [0; 3]),
        S::UseDpcmUv => ("use_dpcm_uv", "", [0; 3]),
        S::SecTxType {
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

/// Trusted read of a decoder-owned row in the tile's update mode.
#[cfg_attr(target_arch = "x86_64", inline(never))]
#[cfg_attr(all(not(debug_assertions), target_arch = "aarch64"), inline)]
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
    axis: CdfSelectorAxis,
) -> Result<&mut T, BlockSymbolTraceReadError> {
    let max_ex = rows.len();
    rows.get_mut(actual)
        .ok_or_else(|| TileCdfError::selector_out_of_range(array, axis, actual, max_ex).into())
}

/// `rows[ctx]` with `ctx` clamped into bounds.
#[expect(clippy::inline_always, reason = "measured: per-symbol row")]
#[inline(always)]
pub(crate) fn row_at<T, const C: usize>(rows: &mut [T; C], ctx: usize) -> &mut T {
    &mut rows[ctx.min(C - 1)]
}

#[cfg(test)]
#[path = "block_read_tests.rs"]
mod tests;
