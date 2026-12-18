// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Coefficient base/base-EOB/base-range and IDTX CDF rows.

use splot_core::tables::cdf::{
    DEFAULT_COEFF_BASE_BOB_CDF, DEFAULT_COEFF_BASE_CDF, DEFAULT_COEFF_BASE_EOB_CDF,
    DEFAULT_COEFF_BASE_EOB_UV_CDF, DEFAULT_COEFF_BASE_IDTX_CDF, DEFAULT_COEFF_BASE_LF_CDF,
    DEFAULT_COEFF_BASE_LF_EOB_CDF, DEFAULT_COEFF_BASE_LF_EOB_UV_CDF, DEFAULT_COEFF_BASE_LF_UV_CDF,
    DEFAULT_COEFF_BASE_PH_CDF, DEFAULT_COEFF_BASE_UV_CDF, DEFAULT_COEFF_BR_CDF,
    DEFAULT_COEFF_BR_IDTX_CDF, DEFAULT_COEFF_BR_LF_CDF, DEFAULT_COEFF_BR_UV_CDF,
    DEFAULT_DC_SIGN_CDF, DEFAULT_EOB_EXTRA_CDF, DEFAULT_EOB_PT_16_CDF, DEFAULT_EOB_PT_32_CDF,
    DEFAULT_EOB_PT_64_CDF, DEFAULT_EOB_PT_128_CDF, DEFAULT_EOB_PT_256_CDF, DEFAULT_EOB_PT_512_CDF,
    DEFAULT_EOB_PT_1024_CDF, DEFAULT_IDTX_SIGN_CDF, DEFAULT_TXB_SKIP_CDF, DEFAULT_V_TXB_SKIP_CDF,
};

use super::block_read::row_at;
#[cfg(any(debug_assertions, fuzzing, test))]
use super::cdf_store_valid;
use super::coeff_context::CoeffBaseSelection;
use super::util::checked_context;
use super::{
    CDF_ROW_LEN, CdfSelectorAxis, CoeffCdfQContext, TileCdfArray, TileCdfError, avg_cdf_store,
    blend_cdf_store, scale_cdf_store,
};

macro_rules! coeff_consts { ($($vis:vis $n:ident = $v:expr;)*) => { $($vis const $n: usize = $v;)* }; }
coeff_consts! {
    pub(super) EOB_PLANE_CTXS = 3; pub(super) PLANE_TYPES = 2; pub(super) TX_SIZE_CONTEXTS = 5;
    TXB_SKIP_CONTEXTS = 10; V_TXB_SKIP_CONTEXTS = 12; pub(super) DC_SIGN_GROUPS = 2;
    DC_SIGN_CONTEXTS = 3; FSC_TX_SIZE_CONTEXTS = 3; COEFF_BASE_CONTEXTS = 20;
    COEFF_BASE_PH_CONTEXTS = 5; COEFF_BASE_TCQ_CONTEXTS = 2; COEFF_BASE_UV_CONTEXTS = 12;
    COEFF_BASE_EOB_CONTEXTS = 4; COEFF_BASE_BOB_CONTEXTS = 3; COEFF_BASE_LF_CONTEXTS = 33;
    COEFF_BASE_LF_UV_CONTEXTS = 12; IDTX_SIG_COEF_CONTEXTS = 7; COEFF_BR_CONTEXTS = 7;
    COEFF_BR_LF_CONTEXTS = 14; COEFF_BR_UV_CONTEXTS = 4; IDTX_LEVEL_CONTEXTS = 7;
    IDTX_SIGN_CONTEXTS = 9; COEFF_BASE_ROW_LEN = 5; COEFF_BASE_EOB_ROW_LEN = 4;
    COEFF_BASE_BOB_ROW_LEN = 4; COEFF_BASE_LF_ROW_LEN = 7; COEFF_BASE_LF_EOB_ROW_LEN = 6;
    pub(crate) COEFF_BR_ROW_LEN = 5; IDTX_SIGN_ROW_LEN = 3;
}

pub_enums! {
    /// Coefficient CDF selector (hot decode uses typed `CoeffLevelRows` accessors).
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum CoeffCdfSelector {
        #[cfg(test)] Base { tx_size: usize, ctx: usize, tcq_ctx: usize },
        #[cfg(test)] BasePh { ctx: usize },
        #[cfg(test)] BaseUv { ctx: usize },
        #[cfg(test)] BaseLf { tx_size: usize, ctx: usize, tcq_ctx: usize },
        #[cfg(test)] BaseLfUv { ctx: usize },
        BaseEob { tx_size: usize, ctx: usize }, BaseEobUv { ctx: usize },
        BaseBob { tx_size_ctx: usize, ctx: usize }, BaseIdtx { tx_size_ctx: usize, ctx: usize },
        BaseLfEob { tx_size: usize, ctx: usize }, BaseLfEobUv { ctx: usize },
        #[cfg(test)] Br { ctx: usize },
        #[cfg(test)] BrUv { ctx: usize },
        #[cfg(test)] BrLf { ctx: usize },
        BrIdtx { tx_size_ctx: usize, ctx: usize }, IdtxSign { tx_size_ctx: usize, ctx: usize },
    }
}

cdf_rows! {
    /// Coefficient CDF rows initialized from `Default_*_Cdf` for q context `q`.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct CoeffCdfRows[CoeffCdfElement](q: CoeffCdfQContext) {
        txb_skip[PLANE_TYPES][TX_SIZE_CONTEXTS][TXB_SKIP_CONTEXTS]: CDF_ROW_LEN = DEFAULT_TXB_SKIP_CDF[q.index()],
        v_txb_skip[V_TXB_SKIP_CONTEXTS]: CDF_ROW_LEN = DEFAULT_V_TXB_SKIP_CDF[q.index()],
        eob_extra: CDF_ROW_LEN = DEFAULT_EOB_EXTRA_CDF[q.index()],
        eob_pt_16[EOB_PLANE_CTXS]: 6 = DEFAULT_EOB_PT_16_CDF[q.index()],
        eob_pt_32[EOB_PLANE_CTXS]: 7 = DEFAULT_EOB_PT_32_CDF[q.index()],
        eob_pt_64[EOB_PLANE_CTXS]: 8 = DEFAULT_EOB_PT_64_CDF[q.index()],
        eob_pt_128[EOB_PLANE_CTXS]: 9 = DEFAULT_EOB_PT_128_CDF[q.index()],
        eob_pt_256[EOB_PLANE_CTXS]: 9 = DEFAULT_EOB_PT_256_CDF[q.index()],
        eob_pt_512[EOB_PLANE_CTXS]: 9 = DEFAULT_EOB_PT_512_CDF[q.index()],
        eob_pt_1024[EOB_PLANE_CTXS]: 9 = DEFAULT_EOB_PT_1024_CDF[q.index()],
        dc_sign[PLANE_TYPES][DC_SIGN_GROUPS][DC_SIGN_CONTEXTS]: CDF_ROW_LEN = DEFAULT_DC_SIGN_CDF[q.index()],
        coeff_base[TX_SIZE_CONTEXTS][COEFF_BASE_CONTEXTS][COEFF_BASE_TCQ_CONTEXTS]: COEFF_BASE_ROW_LEN = DEFAULT_COEFF_BASE_CDF[q.index()],
        coeff_base_ph[COEFF_BASE_PH_CONTEXTS]: COEFF_BASE_ROW_LEN = DEFAULT_COEFF_BASE_PH_CDF[q.index()],
        coeff_base_uv[COEFF_BASE_UV_CONTEXTS]: COEFF_BASE_ROW_LEN = DEFAULT_COEFF_BASE_UV_CDF[q.index()],
        coeff_base_lf[TX_SIZE_CONTEXTS][COEFF_BASE_LF_CONTEXTS][COEFF_BASE_TCQ_CONTEXTS]: COEFF_BASE_LF_ROW_LEN = DEFAULT_COEFF_BASE_LF_CDF[q.index()],
        coeff_base_lf_uv[COEFF_BASE_LF_UV_CONTEXTS]: COEFF_BASE_LF_ROW_LEN = DEFAULT_COEFF_BASE_LF_UV_CDF[q.index()],
        coeff_base_eob[TX_SIZE_CONTEXTS][COEFF_BASE_EOB_CONTEXTS]: COEFF_BASE_EOB_ROW_LEN = DEFAULT_COEFF_BASE_EOB_CDF[q.index()],
        coeff_base_eob_uv[COEFF_BASE_EOB_CONTEXTS]: COEFF_BASE_EOB_ROW_LEN = DEFAULT_COEFF_BASE_EOB_UV_CDF[q.index()],
        coeff_base_bob[FSC_TX_SIZE_CONTEXTS][COEFF_BASE_BOB_CONTEXTS]: COEFF_BASE_BOB_ROW_LEN = DEFAULT_COEFF_BASE_BOB_CDF[q.index()],
        coeff_base_idtx[FSC_TX_SIZE_CONTEXTS][IDTX_SIG_COEF_CONTEXTS]: COEFF_BASE_ROW_LEN = DEFAULT_COEFF_BASE_IDTX_CDF[q.index()],
        coeff_base_lf_eob[TX_SIZE_CONTEXTS][COEFF_BASE_EOB_CONTEXTS]: COEFF_BASE_LF_EOB_ROW_LEN = DEFAULT_COEFF_BASE_LF_EOB_CDF[q.index()],
        coeff_base_lf_eob_uv[COEFF_BASE_EOB_CONTEXTS]: COEFF_BASE_LF_EOB_ROW_LEN = DEFAULT_COEFF_BASE_LF_EOB_UV_CDF[q.index()],
        coeff_br[COEFF_BR_CONTEXTS]: COEFF_BR_ROW_LEN = DEFAULT_COEFF_BR_CDF[q.index()],
        coeff_br_uv[COEFF_BR_UV_CONTEXTS]: COEFF_BR_ROW_LEN = DEFAULT_COEFF_BR_UV_CDF[q.index()],
        coeff_br_lf[COEFF_BR_LF_CONTEXTS]: COEFF_BR_ROW_LEN = DEFAULT_COEFF_BR_LF_CDF[q.index()],
        coeff_br_idtx[FSC_TX_SIZE_CONTEXTS][IDTX_LEVEL_CONTEXTS]: COEFF_BR_ROW_LEN = DEFAULT_COEFF_BR_IDTX_CDF[q.index()],
        idtx_sign[FSC_TX_SIZE_CONTEXTS][IDTX_SIGN_CONTEXTS]: IDTX_SIGN_ROW_LEN = DEFAULT_IDTX_SIGN_CDF[q.index()],
        ..
    }
}

/// The CDF row of a derived non-EOB base context.
pub enum CoeffBaseRow<'a> {
    Base(&'a mut [u16; COEFF_BASE_ROW_LEN]),
    Lf(&'a mut [u16; COEFF_BASE_LF_ROW_LEN]),
}

/// Coefficient rows paired with one checked transform-size context.
pub struct CoeffLevelRows<'a> {
    pub(crate) cdf: &'a mut CoeffCdfRows,
    pub(crate) tx_size: usize,
}

type BaseRows = [[[u16; COEFF_BASE_ROW_LEN]; COEFF_BASE_TCQ_CONTEXTS]; COEFF_BASE_CONTEXTS];
type BaseLfRows = [[[u16; COEFF_BASE_LF_ROW_LEN]; COEFF_BASE_TCQ_CONTEXTS]; COEFF_BASE_LF_CONTEXTS];

impl CoeffLevelRows<'_> {
    crate_getters! {
        pub(crate) fn reborrow(&mut self) -> CoeffLevelRows<'_> => CoeffLevelRows { cdf: self.cdf, tx_size: self.tx_size };
        pub(crate) fn base(&mut self) -> &mut BaseRows => row_at(self.cdf.coeff_base(), self.tx_size);
        pub(crate) fn base_lf(&mut self) -> &mut BaseLfRows => row_at(self.cdf.coeff_base_lf(), self.tx_size);
        pub(crate) fn base_eob(&mut self) -> &mut [[u16; COEFF_BASE_EOB_ROW_LEN]; COEFF_BASE_EOB_CONTEXTS] => row_at(self.cdf.coeff_base_eob(), self.tx_size);
        pub(crate) fn base_lf_eob(&mut self) -> &mut [[u16; COEFF_BASE_LF_EOB_ROW_LEN]; COEFF_BASE_EOB_CONTEXTS] => row_at(self.cdf.coeff_base_lf_eob(), self.tx_size);
    }
}

impl<'a> CoeffLevelRows<'a> {
    #[inline]
    pub(crate) fn base_row(
        self,
        sel: CoeffBaseSelection,
        tcq_ctx: usize,
    ) -> Result<CoeffBaseRow<'a>, TileCdfError> {
        use {CoeffBaseRow as R, CoeffBaseSelection as S, TileCdfArray as A};
        let (cdf, ts, tcq) = (self.cdf, self.tx_size, tcq_ctx & 1);
        Ok(match sel {
            S::Hf { ctx } => {
                R::Base(&mut row2(row_at(cdf.coeff_base(), ts), A::CoeffBase, ctx)?[tcq])
            }
            S::Ph { ctx } => R::Base(row2(cdf.coeff_base_ph(), A::CoeffBasePh, ctx)?),
            S::Uv { ctx } => R::Base(row2(cdf.coeff_base_uv(), A::CoeffBaseUv, ctx)?),
            S::Lf { ctx } => {
                R::Lf(&mut row2(row_at(cdf.coeff_base_lf(), ts), A::CoeffBaseLf, ctx)?[tcq])
            }
            S::LfUv { ctx } => R::Lf(row2(cdf.coeff_base_lf_uv(), A::CoeffBaseLfUv, ctx)?),
        })
    }
    #[inline]
    pub(crate) fn br_row(
        self,
        plane: usize,
        is_lf: bool,
        ctx: usize,
    ) -> Result<&'a mut [u16; COEFF_BR_ROW_LEN], TileCdfError> {
        if plane > 0 {
            row2(self.cdf.coeff_br_uv(), TileCdfArray::CoeffBrUv, ctx)
        } else if is_lf {
            row2(self.cdf.coeff_br_lf(), TileCdfArray::CoeffBrLf, ctx)
        } else {
            row2(self.cdf.coeff_br(), TileCdfArray::CoeffBr, ctx)
        }
    }
}

impl CoeffCdfRows {
    crate_getters! {
        pub fn base_row(&mut self, sel: CoeffBaseSelection, tx_size: usize, tcq_ctx: usize) -> Result<CoeffBaseRow<'_>, TileCdfError> => self.level_rows(tx_size)?.base_row(sel, tcq_ctx);
        pub fn br_row(&mut self, plane: usize, is_lf: bool, ctx: usize) -> Result<&mut [u16; COEFF_BR_ROW_LEN], TileCdfError> => self.level_rows(0)?.br_row(plane, is_lf, ctx);
        pub(crate) fn level_rows(&mut self, tx_size: usize) -> Result<CoeffLevelRows<'_>, TileCdfError> => Ok(CoeffLevelRows { cdf: self, tx_size: checked_tx_size(TileCdfArray::CoeffBase, tx_size)? });
        pub(crate) fn avg_from_tile(&mut self, tile_num: u32, tile: &Self, num_log2: u8) => avg_cdf_store(&mut self.store, &tile.store, &Self::BOUNDS, tile_num, num_log2);
        pub(crate) fn blend(&mut self, primary: &Self, saved: &Self) => blend_cdf_store(&mut self.store, &primary.store, &saved.store, &Self::STATE);
        #[cfg(any(debug_assertions, fuzzing, test))]
        pub(crate) fn rows_valid(&self) -> bool => cdf_store_valid(&self.store, &Self::BOUNDS);
        pub(crate) fn scale_counts_for_frame_end_update(&mut self) => scale_cdf_store(&mut self.store, &Self::STATE);
    }
    #[inline]
    pub fn row_mut(&mut self, selector: CoeffCdfSelector) -> Result<&mut [u16], TileCdfError> {
        use {CoeffCdfSelector as S, TileCdfArray as A};
        Ok(match selector {
            #[cfg(test)]
            S::Base {
                tx_size,
                ctx,
                tcq_ctx,
            } => row4(self.coeff_base(), A::CoeffBase, [tx_size, ctx, tcq_ctx])?.as_mut_slice(),
            #[cfg(test)]
            S::BasePh { ctx } => row2(self.coeff_base_ph(), A::CoeffBasePh, ctx)?.as_mut_slice(),
            #[cfg(test)]
            S::BaseUv { ctx } => row2(self.coeff_base_uv(), A::CoeffBaseUv, ctx)?.as_mut_slice(),
            #[cfg(test)]
            S::BaseLf {
                tx_size,
                ctx,
                tcq_ctx,
            } => row4(
                self.coeff_base_lf(),
                A::CoeffBaseLf,
                [tx_size, ctx, tcq_ctx],
            )?
            .as_mut_slice(),
            #[cfg(test)]
            S::BaseLfUv { ctx } => {
                row2(self.coeff_base_lf_uv(), A::CoeffBaseLfUv, ctx)?.as_mut_slice()
            }
            S::BaseEob { tx_size, ctx } => {
                row_tx_ctx(self.coeff_base_eob(), A::CoeffBaseEob, tx_size, ctx)?
            }
            S::BaseEobUv { ctx } => {
                row2(self.coeff_base_eob_uv(), A::CoeffBaseEobUv, ctx)?.as_mut_slice()
            }
            S::BaseBob { tx_size_ctx, ctx } => {
                row_fsc_ctx(self.coeff_base_bob(), A::CoeffBaseBob, tx_size_ctx, ctx)?
            }
            S::BaseIdtx { tx_size_ctx, ctx } => {
                row_fsc_ctx(self.coeff_base_idtx(), A::CoeffBaseIdtx, tx_size_ctx, ctx)?
            }
            S::BaseLfEob { tx_size, ctx } => {
                row_tx_ctx(self.coeff_base_lf_eob(), A::CoeffBaseLfEob, tx_size, ctx)?
            }
            S::BaseLfEobUv { ctx } => {
                row2(self.coeff_base_lf_eob_uv(), A::CoeffBaseLfEobUv, ctx)?.as_mut_slice()
            }
            #[cfg(test)]
            S::Br { ctx } => row2(self.coeff_br(), A::CoeffBr, ctx)?.as_mut_slice(),
            #[cfg(test)]
            S::BrUv { ctx } => row2(self.coeff_br_uv(), A::CoeffBrUv, ctx)?.as_mut_slice(),
            #[cfg(test)]
            S::BrLf { ctx } => row2(self.coeff_br_lf(), A::CoeffBrLf, ctx)?.as_mut_slice(),
            S::BrIdtx { tx_size_ctx, ctx } => {
                row_fsc_ctx(self.coeff_br_idtx(), A::CoeffBrIdtx, tx_size_ctx, ctx)?
            }
            S::IdtxSign { tx_size_ctx, ctx } => {
                row_fsc_ctx(self.idtx_sign(), A::IdtxSign, tx_size_ctx, ctx)?
            }
        })
    }
}

#[inline]
fn row2<T, const C: usize>(
    rows: &mut [T; C],
    arr: TileCdfArray,
    ctx: usize,
) -> Result<&mut T, TileCdfError> {
    Ok(&mut rows[checked_context(arr, CdfSelectorAxis::Ctx, ctx, C)?])
}
#[inline]
fn row_tx_ctx<const L: usize, const C: usize>(
    rows: &mut [[[u16; L]; C]; TX_SIZE_CONTEXTS],
    arr: TileCdfArray,
    ts: usize,
    ctx: usize,
) -> Result<&mut [u16], TileCdfError> {
    Ok(row2(&mut rows[checked_tx_size(arr, ts)?], arr, ctx)?.as_mut_slice())
}
#[inline]
fn row_fsc_ctx<const L: usize, const C: usize>(
    rows: &mut [[[u16; L]; C]; FSC_TX_SIZE_CONTEXTS],
    arr: TileCdfArray,
    ts: usize,
    ctx: usize,
) -> Result<&mut [u16], TileCdfError> {
    let idx = checked_context(arr, CdfSelectorAxis::TxSizeCtx, ts, FSC_TX_SIZE_CONTEXTS)?;
    Ok(row2(&mut rows[idx], arr, ctx)?.as_mut_slice())
}
#[cfg(test)]
type TcqRows<const L: usize, const C: usize> =
    [[[[u16; L]; COEFF_BASE_TCQ_CONTEXTS]; C]; TX_SIZE_CONTEXTS];
#[cfg(test)]
fn row4<const L: usize, const C: usize>(
    rows: &mut TcqRows<L, C>,
    arr: TileCdfArray,
    [ts, ctx, tcq]: [usize; 3],
) -> Result<&mut [u16; L], TileCdfError> {
    let ts = checked_tx_size(arr, ts)?;
    let ctx = checked_context(arr, CdfSelectorAxis::Ctx, ctx, C)?;
    let tcq = checked_context(arr, CdfSelectorAxis::TcqCtx, tcq, COEFF_BASE_TCQ_CONTEXTS)?;
    Ok(&mut rows[ts][ctx][tcq])
}
crate_getters! {
    fn checked_tx_size(arr: TileCdfArray, ts: usize) -> Result<usize, TileCdfError> => checked_context(arr, CdfSelectorAxis::TxSize, ts, TX_SIZE_CONTEXTS);
}
