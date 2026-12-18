// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 block-symbol CDF rows.

use splot_core::tables::cdf::{
    DEFAULT_CCTX_TYPE_CDF, DEFAULT_CFL_ALPHA_CDF, DEFAULT_CFL_INDEX_CDF, DEFAULT_CFL_MH_DIR_CDF,
    DEFAULT_CFL_MHCCP_CDF, DEFAULT_CFL_SIGN_CDF, DEFAULT_COMP_GROUP_IDX_CDF, DEFAULT_COMP_MODE_CDF,
    DEFAULT_COMP_REF0_CDF, DEFAULT_COMP_REF1_CDF, DEFAULT_COMPOUND_MODE_NON_JOINT_CDF,
    DEFAULT_COMPOUND_MODE_SAME_REFS_CDF, DEFAULT_COMPOUND_TYPE_CDF, DEFAULT_CWP_IDX_CDF,
    DEFAULT_DIP_MODE_CDF, DEFAULT_DPCM_MODE_UV_CDF, DEFAULT_DPCM_MODE_Y_CDF, DEFAULT_DRL_MODE_CDF,
    DEFAULT_EXPLICIT_BAWP_CDF, DEFAULT_EXPLICIT_BAWP_SCALE_CDF, DEFAULT_FLEX_RESTORATION_TYPE_CDF,
    DEFAULT_IDENTITY_ROW_Y_CDF, DEFAULT_INTER_INTRA_CDF, DEFAULT_INTER_INTRA_MODE_CDF,
    DEFAULT_INTER_TX_TYPE_INDEX_SET1_CDF, DEFAULT_INTER_TX_TYPE_INDEX_SET2_CDF,
    DEFAULT_INTER_TX_TYPE_LONG_CDF, DEFAULT_INTER_TX_TYPE_OFFSET_SET1_CDF,
    DEFAULT_INTER_TX_TYPE_OFFSET_SET2_CDF, DEFAULT_INTER_TX_TYPE_SET1_CDF,
    DEFAULT_INTER_TX_TYPE_SET2_CDF, DEFAULT_INTER_TX_TYPE_SET3_CDF, DEFAULT_INTER_TX_TYPE_SET4_CDF,
    DEFAULT_INTERP_FILTER_CDF, DEFAULT_INTRA_TX_TYPE_LONG_CDF, DEFAULT_INTRA_TX_TYPE_SET1_CDF,
    DEFAULT_INTRA_TX_TYPE_SET2_CDF, DEFAULT_IS_CFL_CDF, DEFAULT_IS_INTER_CDF, DEFAULT_IS_JOINT_CDF,
    DEFAULT_IS_LONG_SIDE_DCT_CDF, DEFAULT_IS_WARP_CDF, DEFAULT_JMVD_ADAPTIVE_SCALE_MODE_CDF,
    DEFAULT_JMVD_SCALE_MODE_CDF, DEFAULT_MOST_PROBABLE_STX_SET_ADST_CDF,
    DEFAULT_MOST_PROBABLE_STX_SET_CDF, DEFAULT_PALETTE_SIZE_2_Y_COLOR_CDF,
    DEFAULT_PALETTE_SIZE_3_Y_COLOR_CDF, DEFAULT_PALETTE_SIZE_4_Y_COLOR_CDF,
    DEFAULT_PALETTE_SIZE_5_Y_COLOR_CDF, DEFAULT_PALETTE_SIZE_6_Y_COLOR_CDF,
    DEFAULT_PALETTE_SIZE_7_Y_COLOR_CDF, DEFAULT_PALETTE_SIZE_8_Y_COLOR_CDF,
    DEFAULT_PALETTE_Y_MODE_CDF, DEFAULT_PALETTE_Y_SIZE_CDF, DEFAULT_PB_MV_PRECISION_CDF,
    DEFAULT_SEC_TX_TYPE_CDF, DEFAULT_SINGLE_MODE_CDF, DEFAULT_SINGLE_REF_CDF, DEFAULT_SKIP_CDF,
    DEFAULT_SKIP_DRL_MODE_CDF, DEFAULT_SKIP_MODE_CDF, DEFAULT_TIP_DRL_MODE_CDF,
    DEFAULT_TIP_MODE_CDF, DEFAULT_TIP_PRED_MODE_CDF, DEFAULT_USE_AMVD_CDF, DEFAULT_USE_BAWP_CDF,
    DEFAULT_USE_BAWP_CHROMA_CDF, DEFAULT_USE_DIP_CDF, DEFAULT_USE_DPCM_UV_CDF,
    DEFAULT_USE_DPCM_Y_CDF, DEFAULT_USE_EXTEND_WARP_CDF, DEFAULT_USE_LOCAL_WARP_CDF,
    DEFAULT_USE_MOST_PROBABLE_PRECISION_CDF, DEFAULT_USE_OPTFLOW_CDF, DEFAULT_USE_PC_WIENER_CDF,
    DEFAULT_USE_REFINEMV_CDF, DEFAULT_USE_WIENER_NS_CDF, DEFAULT_UV_MODE_CFL_NOT_ALLOWED_CDF,
    DEFAULT_WARP_DELTA_PARAM_HIGH_CDF, DEFAULT_WARP_DELTA_PARAM_LOW_CDF,
    DEFAULT_WARP_DELTA_PARAM_SIGN_CDF, DEFAULT_WARP_IDX_CDF, DEFAULT_WARP_INTER_INTRA_CDF,
    DEFAULT_WARP_MV_CDF, DEFAULT_WARP_PRECISION_CDF, DEFAULT_WARP_WITH_MVD_CDF,
    DEFAULT_WEDGE_ANGLE_CDF, DEFAULT_WEDGE_DIST1_CDF, DEFAULT_WEDGE_DIST2_CDF,
    DEFAULT_WEDGE_INTER_INTRA_CDF, DEFAULT_WEDGE_QUAD_CDF, DEFAULT_WIENER_NS_BASE_CDF,
    DEFAULT_WIENER_NS_LENGTH_CDF, DEFAULT_WIENER_NS_UV_SYM_CDF, DEFAULT_Y_MODE_INDEX_CDF,
    DEFAULT_Y_MODE_OFFSET_CDF, DEFAULT_Y_MODE_SET_CDF,
};

mod mv;

use self::mv::MvCdfRows;
pub use self::mv::MvCdfSelector;
#[cfg(any(debug_assertions, fuzzing, test))]
use super::cdf_store_valid;
use super::coeff_rows::{CoeffCdfRows, EOB_PLANE_CTXS};
use super::{
    CDF_ROW_LEN, CdfSelectorAxis, CoeffCdfQContext, TileCdfArray, TileCdfError, TileCdfSelector,
    avg_cdf_store, blend_cdf_store, checked_context, scale_cdf_store,
};

macro_rules! block_consts { ($($vis:vis $n:ident = $v:expr;)*) => { $($vis const $n: usize = $v;)* }; }
block_consts! {
    Y_MODE_SET_CDF_ROW_LEN = 5; Y_MODE_INDEX_CONTEXTS = 3; INTRA_MODE_CDF_ROW_LEN = 9;
    Y_MODE_OFFSET_CDF_ROW_LEN = 7; Y_MODE_OFFSET_CONTEXTS = 3; UV_MODE_CONTEXTS = 2;
    CFL_CONTEXTS = 3; DIP_CONTEXTS = 3; DIP_MODE_ROW_LEN = 7; CFL_ALPHA_CONTEXTS = 6;
    CFL_ALPHA_CDF_ROW_LEN = 9; CFL_SIGN_CDF_ROW_LEN = 9; CFL_MH_DIR_GROUPS = 4;
    CFL_MH_DIR_CDF_ROW_LEN = 4; IS_INTER_CONTEXTS = 4; SKIP_MODE_CONTEXTS = 3;
    SKIP_CONTEXTS = 6; SINGLE_MODE_CONTEXTS = 5; WARP_MODE_CONTEXTS = 5; WARP_IDX_CONTEXTS = 3;
    WARP_DELTA_PARAM_CONTEXTS = 2; WARP_DELTA_PARAM_CDF_ROW_LEN = 9; BLOCK_SIZE_CONTEXTS = 29;
    BLOCK_SIZE_GROUPS = 4; INTERINTRA_MODE_ROW_LEN = 5; WEDGE_QUAD_ROW_LEN = 5;
    WEDGE_ANGLE_CONTEXTS = 4; WEDGE_ANGLE_ROW_LEN = 6; WEDGE_DIST1_ROW_LEN = 5;
    WEDGE_DIST2_ROW_LEN = 4; DRL_MODE_IDX_BANKS = 3; DRL_MODE_CONTEXTS = 5; TIP_CONTEXTS = 3;
    REF_CONTEXTS = 3; REFS_PER_FRAME_MINUS_1 = 6; COMP_MODE_CONTEXTS = 5; IS_JOINT_CONTEXTS = 2;
    COMPOUND_MODE_CONTEXTS = 5; pub COMPOUND_MODE_NON_JOINT_CDF_ROW_LEN = 6;
    pub COMPOUND_MODE_SAME_REFS_CDF_ROW_LEN = 5; JMVD_SCALE_MODE_CDF_ROW_LEN = 6;
    JMVD_ADAPTIVE_SCALE_MODE_CDF_ROW_LEN = 4; COMP_GROUP_IDX_CONTEXTS = 12; CWP_IDX_CONTEXTS = 4;
    COMP_REF1_BIT_TYPES = 2; INTERP_FILTER_CONTEXTS = 16; AMVD_MODE_CONTEXTS = 9;
    AMVD_CONTEXTS = 3; USE_OPTFLOW_CONTEXTS = 2; USE_REFINEMV_CONTEXTS = 24;
    MOST_PROBABLE_PRECISION_CONTEXTS = 3; USE_EXTEND_WARP_CONTEXTS = 3;
    USE_LOCAL_WARP_CONTEXTS = 4; PB_MV_PRECISION_CONTEXTS = 2;
    PB_MV_PRECISION_FRAME_CONTEXTS = 3; pub PB_MV_PRECISION_CDF_ROW_LEN = 4;
    BAWP_SCALES_CONTEXTS = 3; WIENER_NS_LENGTH_CONTEXTS = 2; WIENER_NS_BASE_CDF_ROW_LEN = 5;
    INTRA_TX_TYPE_LONG_SIZE_CONTEXTS = 4; INTRA_TX_TYPE_SIZE_CONTEXTS = 3;
    INTRA_TX_TYPE_LONG_ROW_LEN = 5; INTER_TX_TYPE_LONG_EOB_CONTEXTS = 3;
    INTER_TX_TYPE_LONG_SIZE_CONTEXTS = 4; INTER_TX_TYPE_LONG_ROW_LEN = 5;
    INTER_TX_TYPE_EOB_CONTEXTS = 3; INTER_TX_TYPE_SET1_SIZE_CONTEXTS = 2;
    INTER_TX_TYPE_SET1_ROW_LEN = 3; INTER_TX_TYPE_SET2_ROW_LEN = 3;
    INTER_TX_TYPE_INDEX_ROW_LEN = 9; INTER_TX_TYPE_OFFSET_SET1_ROW_LEN = 9;
    INTER_TX_TYPE_OFFSET_SET2_ROW_LEN = 5; INTER_TX_TYPE_SET34_SIZE_CONTEXTS = 4;
    INTER_TX_TYPE_SET3_ROW_LEN = 3; INTER_TX_TYPE_SET4_ROW_LEN = 5;
    INTRA_TX_TYPE_SET1_ROW_LEN = 8; INTRA_TX_TYPE_SET2_ROW_LEN = 3;
    IS_LONG_SIDE_DCT_CONTEXTS = 2; SEC_TX_TYPE_IS_INTER_CONTEXTS = 2;
    SEC_TX_TYPE_TX_SIZE_CONTEXTS = 5; SEC_TX_TYPE_ROW_LEN = 5;
    MOST_PROBABLE_STX_SET_ROW_LEN = 8; MOST_PROBABLE_STX_SET_ADST_ROW_LEN = 5;
    CCTX_TYPE_CDF_ROW_LEN = 8; PALETTE_ROW_FLAG_CONTEXTS = 4; PALETTE_COLOR_CONTEXTS = 5;
}

pub_enums! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum EobPtSize { Pt16, Pt32, Pt64, Pt128, Pt256, Pt512, Pt1024 }
}

cdf_rows! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct BlockCdfRows[BlockCdfElement]() {
        use_dpcm_y: CDF_ROW_LEN = DEFAULT_USE_DPCM_Y_CDF,
        dpcm_mode_y: CDF_ROW_LEN = DEFAULT_DPCM_MODE_Y_CDF,
        use_dpcm_uv: CDF_ROW_LEN = DEFAULT_USE_DPCM_UV_CDF,
        dpcm_mode_uv: CDF_ROW_LEN = DEFAULT_DPCM_MODE_UV_CDF,
        y_mode_set: Y_MODE_SET_CDF_ROW_LEN = DEFAULT_Y_MODE_SET_CDF,
        y_mode_index[Y_MODE_INDEX_CONTEXTS]: INTRA_MODE_CDF_ROW_LEN = DEFAULT_Y_MODE_INDEX_CDF,
        y_mode_offset[Y_MODE_OFFSET_CONTEXTS]: Y_MODE_OFFSET_CDF_ROW_LEN = DEFAULT_Y_MODE_OFFSET_CDF,
        uv_mode_cfl_not_allowed[UV_MODE_CONTEXTS]: INTRA_MODE_CDF_ROW_LEN = DEFAULT_UV_MODE_CFL_NOT_ALLOWED_CDF,
        is_cfl[CFL_CONTEXTS]: CDF_ROW_LEN = DEFAULT_IS_CFL_CDF,
        cfl_index: CDF_ROW_LEN = DEFAULT_CFL_INDEX_CDF,
        cfl_sign: CFL_SIGN_CDF_ROW_LEN = DEFAULT_CFL_SIGN_CDF,
        cfl_alpha[CFL_ALPHA_CONTEXTS]: CFL_ALPHA_CDF_ROW_LEN = DEFAULT_CFL_ALPHA_CDF,
        cfl_mhccp: CDF_ROW_LEN = DEFAULT_CFL_MHCCP_CDF,
        cfl_mh_dir[CFL_MH_DIR_GROUPS]: CFL_MH_DIR_CDF_ROW_LEN = DEFAULT_CFL_MH_DIR_CDF,
        use_dip[DIP_CONTEXTS]: CDF_ROW_LEN = DEFAULT_USE_DIP_CDF,
        dip_mode: DIP_MODE_ROW_LEN = DEFAULT_DIP_MODE_CDF,
        is_inter[IS_INTER_CONTEXTS]: CDF_ROW_LEN = DEFAULT_IS_INTER_CDF,
        skip_mode[SKIP_MODE_CONTEXTS]: CDF_ROW_LEN = DEFAULT_SKIP_MODE_CDF,
        skip[SKIP_CONTEXTS]: CDF_ROW_LEN = DEFAULT_SKIP_CDF,
        single_mode[SINGLE_MODE_CONTEXTS]: 4 = DEFAULT_SINGLE_MODE_CDF,
        is_warp[WARP_MODE_CONTEXTS]: CDF_ROW_LEN = DEFAULT_IS_WARP_CDF,
        warp_mv: CDF_ROW_LEN = DEFAULT_WARP_MV_CDF,
        warp_idx[WARP_IDX_CONTEXTS]: CDF_ROW_LEN = DEFAULT_WARP_IDX_CDF,
        warp_with_mvd: CDF_ROW_LEN = DEFAULT_WARP_WITH_MVD_CDF,
        warp_precision[BLOCK_SIZE_CONTEXTS]: CDF_ROW_LEN = DEFAULT_WARP_PRECISION_CDF,
        warp_delta_param_low[WARP_DELTA_PARAM_CONTEXTS]: WARP_DELTA_PARAM_CDF_ROW_LEN = DEFAULT_WARP_DELTA_PARAM_LOW_CDF,
        warp_delta_param_high[WARP_DELTA_PARAM_CONTEXTS]: WARP_DELTA_PARAM_CDF_ROW_LEN = DEFAULT_WARP_DELTA_PARAM_HIGH_CDF,
        warp_delta_param_sign: CDF_ROW_LEN = DEFAULT_WARP_DELTA_PARAM_SIGN_CDF,
        warp_inter_intra[BLOCK_SIZE_GROUPS]: CDF_ROW_LEN = DEFAULT_WARP_INTER_INTRA_CDF,
        inter_intra[BLOCK_SIZE_GROUPS]: CDF_ROW_LEN = DEFAULT_INTER_INTRA_CDF,
        inter_intra_mode[BLOCK_SIZE_GROUPS]: INTERINTRA_MODE_ROW_LEN = DEFAULT_INTER_INTRA_MODE_CDF,
        wedge_inter_intra: CDF_ROW_LEN = DEFAULT_WEDGE_INTER_INTRA_CDF,
        wedge_quad: WEDGE_QUAD_ROW_LEN = DEFAULT_WEDGE_QUAD_CDF,
        wedge_angle[WEDGE_ANGLE_CONTEXTS]: WEDGE_ANGLE_ROW_LEN = DEFAULT_WEDGE_ANGLE_CDF,
        wedge_dist1: WEDGE_DIST1_ROW_LEN = DEFAULT_WEDGE_DIST1_CDF,
        wedge_dist2: WEDGE_DIST2_ROW_LEN = DEFAULT_WEDGE_DIST2_CDF,
        drl_mode[DRL_MODE_IDX_BANKS][DRL_MODE_CONTEXTS]: CDF_ROW_LEN = DEFAULT_DRL_MODE_CDF,
        skip_drl_mode[DRL_MODE_IDX_BANKS]: CDF_ROW_LEN = DEFAULT_SKIP_DRL_MODE_CDF,
        tip_mode[TIP_CONTEXTS]: CDF_ROW_LEN = DEFAULT_TIP_MODE_CDF,
        tip_pred_mode: CDF_ROW_LEN = DEFAULT_TIP_PRED_MODE_CDF,
        tip_drl_mode[DRL_MODE_IDX_BANKS]: CDF_ROW_LEN = DEFAULT_TIP_DRL_MODE_CDF,
        single_ref[REF_CONTEXTS][REFS_PER_FRAME_MINUS_1]: CDF_ROW_LEN = DEFAULT_SINGLE_REF_CDF,
        comp_mode[COMP_MODE_CONTEXTS]: CDF_ROW_LEN = DEFAULT_COMP_MODE_CDF,
        is_joint[IS_JOINT_CONTEXTS]: CDF_ROW_LEN = DEFAULT_IS_JOINT_CDF,
        jmvd_scale_mode: JMVD_SCALE_MODE_CDF_ROW_LEN = DEFAULT_JMVD_SCALE_MODE_CDF,
        jmvd_adaptive_scale_mode: JMVD_ADAPTIVE_SCALE_MODE_CDF_ROW_LEN = DEFAULT_JMVD_ADAPTIVE_SCALE_MODE_CDF,
        compound_mode_non_joint[COMPOUND_MODE_CONTEXTS]: COMPOUND_MODE_NON_JOINT_CDF_ROW_LEN = DEFAULT_COMPOUND_MODE_NON_JOINT_CDF,
        compound_mode_same_refs[COMPOUND_MODE_CONTEXTS]: COMPOUND_MODE_SAME_REFS_CDF_ROW_LEN = DEFAULT_COMPOUND_MODE_SAME_REFS_CDF,
        compound_type: CDF_ROW_LEN = DEFAULT_COMPOUND_TYPE_CDF,
        comp_group_idx[COMP_GROUP_IDX_CONTEXTS]: CDF_ROW_LEN = DEFAULT_COMP_GROUP_IDX_CDF,
        cwp_idx[CWP_IDX_CONTEXTS]: CDF_ROW_LEN = DEFAULT_CWP_IDX_CDF,
        comp_ref0[REF_CONTEXTS][REFS_PER_FRAME_MINUS_1]: CDF_ROW_LEN = DEFAULT_COMP_REF0_CDF,
        comp_ref1[REF_CONTEXTS][COMP_REF1_BIT_TYPES][REFS_PER_FRAME_MINUS_1]: CDF_ROW_LEN = DEFAULT_COMP_REF1_CDF,
        interp_filter[INTERP_FILTER_CONTEXTS]: 4 = DEFAULT_INTERP_FILTER_CDF,
        use_amvd[AMVD_MODE_CONTEXTS][AMVD_CONTEXTS]: CDF_ROW_LEN = DEFAULT_USE_AMVD_CDF,
        use_optflow[USE_OPTFLOW_CONTEXTS]: CDF_ROW_LEN = DEFAULT_USE_OPTFLOW_CDF,
        use_refinemv[USE_REFINEMV_CONTEXTS]: CDF_ROW_LEN = DEFAULT_USE_REFINEMV_CDF,
        use_extend_warp[USE_EXTEND_WARP_CONTEXTS]: CDF_ROW_LEN = DEFAULT_USE_EXTEND_WARP_CDF,
        use_local_warp[USE_LOCAL_WARP_CONTEXTS]: CDF_ROW_LEN = DEFAULT_USE_LOCAL_WARP_CDF,
        use_most_probable_precision[MOST_PROBABLE_PRECISION_CONTEXTS]: CDF_ROW_LEN = DEFAULT_USE_MOST_PROBABLE_PRECISION_CDF,
        pb_mv_precision[PB_MV_PRECISION_CONTEXTS][PB_MV_PRECISION_FRAME_CONTEXTS]: PB_MV_PRECISION_CDF_ROW_LEN = DEFAULT_PB_MV_PRECISION_CDF,
        use_bawp: CDF_ROW_LEN = DEFAULT_USE_BAWP_CDF,
        use_bawp_chroma: CDF_ROW_LEN = DEFAULT_USE_BAWP_CHROMA_CDF,
        explicit_bawp[BAWP_SCALES_CONTEXTS]: CDF_ROW_LEN = DEFAULT_EXPLICIT_BAWP_CDF,
        explicit_bawp_scale: CDF_ROW_LEN = DEFAULT_EXPLICIT_BAWP_SCALE_CDF,
        use_wiener_ns: CDF_ROW_LEN = DEFAULT_USE_WIENER_NS_CDF,
        use_pc_wiener: CDF_ROW_LEN = DEFAULT_USE_PC_WIENER_CDF,
        flex_restoration_type[3][3]: CDF_ROW_LEN = DEFAULT_FLEX_RESTORATION_TYPE_CDF,
        wiener_ns_length[WIENER_NS_LENGTH_CONTEXTS]: CDF_ROW_LEN = DEFAULT_WIENER_NS_LENGTH_CDF,
        wiener_ns_uv_sym: CDF_ROW_LEN = DEFAULT_WIENER_NS_UV_SYM_CDF,
        wiener_ns_base: WIENER_NS_BASE_CDF_ROW_LEN = DEFAULT_WIENER_NS_BASE_CDF,
        is_long_side_dct[IS_LONG_SIDE_DCT_CONTEXTS]: CDF_ROW_LEN = DEFAULT_IS_LONG_SIDE_DCT_CDF,
        intra_tx_type_long[INTRA_TX_TYPE_LONG_SIZE_CONTEXTS]: INTRA_TX_TYPE_LONG_ROW_LEN = DEFAULT_INTRA_TX_TYPE_LONG_CDF,
        inter_tx_type_long[INTER_TX_TYPE_LONG_EOB_CONTEXTS][INTER_TX_TYPE_LONG_SIZE_CONTEXTS]: INTER_TX_TYPE_LONG_ROW_LEN = DEFAULT_INTER_TX_TYPE_LONG_CDF,
        inter_tx_type_set1[INTER_TX_TYPE_EOB_CONTEXTS][INTER_TX_TYPE_SET1_SIZE_CONTEXTS]: INTER_TX_TYPE_SET1_ROW_LEN = DEFAULT_INTER_TX_TYPE_SET1_CDF,
        inter_tx_type_set2[INTER_TX_TYPE_EOB_CONTEXTS]: INTER_TX_TYPE_SET2_ROW_LEN = DEFAULT_INTER_TX_TYPE_SET2_CDF,
        inter_tx_type_index_set1[INTER_TX_TYPE_EOB_CONTEXTS]: INTER_TX_TYPE_INDEX_ROW_LEN = DEFAULT_INTER_TX_TYPE_INDEX_SET1_CDF,
        inter_tx_type_index_set2[INTER_TX_TYPE_EOB_CONTEXTS]: INTER_TX_TYPE_INDEX_ROW_LEN = DEFAULT_INTER_TX_TYPE_INDEX_SET2_CDF,
        inter_tx_type_offset_set1[INTER_TX_TYPE_EOB_CONTEXTS]: INTER_TX_TYPE_OFFSET_SET1_ROW_LEN = DEFAULT_INTER_TX_TYPE_OFFSET_SET1_CDF,
        inter_tx_type_offset_set2[INTER_TX_TYPE_EOB_CONTEXTS]: INTER_TX_TYPE_OFFSET_SET2_ROW_LEN = DEFAULT_INTER_TX_TYPE_OFFSET_SET2_CDF,
        inter_tx_type_set3[INTER_TX_TYPE_EOB_CONTEXTS][INTER_TX_TYPE_SET34_SIZE_CONTEXTS]: INTER_TX_TYPE_SET3_ROW_LEN = DEFAULT_INTER_TX_TYPE_SET3_CDF,
        inter_tx_type_set4[INTER_TX_TYPE_EOB_CONTEXTS][INTER_TX_TYPE_SET34_SIZE_CONTEXTS]: INTER_TX_TYPE_SET4_ROW_LEN = DEFAULT_INTER_TX_TYPE_SET4_CDF,
        intra_tx_type_set1[INTRA_TX_TYPE_SIZE_CONTEXTS]: INTRA_TX_TYPE_SET1_ROW_LEN = DEFAULT_INTRA_TX_TYPE_SET1_CDF,
        intra_tx_type_set2[INTRA_TX_TYPE_SIZE_CONTEXTS]: INTRA_TX_TYPE_SET2_ROW_LEN = DEFAULT_INTRA_TX_TYPE_SET2_CDF,
        sec_tx_type[SEC_TX_TYPE_IS_INTER_CONTEXTS][SEC_TX_TYPE_TX_SIZE_CONTEXTS]: SEC_TX_TYPE_ROW_LEN = DEFAULT_SEC_TX_TYPE_CDF,
        most_probable_stx_set: MOST_PROBABLE_STX_SET_ROW_LEN = DEFAULT_MOST_PROBABLE_STX_SET_CDF,
        most_probable_stx_set_adst: MOST_PROBABLE_STX_SET_ADST_ROW_LEN = DEFAULT_MOST_PROBABLE_STX_SET_ADST_CDF,
        cctx_type: CCTX_TYPE_CDF_ROW_LEN = DEFAULT_CCTX_TYPE_CDF,
        palette_y_mode: CDF_ROW_LEN = DEFAULT_PALETTE_Y_MODE_CDF,
        palette_y_size: 8 = DEFAULT_PALETTE_Y_SIZE_CDF,
        identity_row_y[PALETTE_ROW_FLAG_CONTEXTS]: 4 = DEFAULT_IDENTITY_ROW_Y_CDF,
        palette_size_2_y_color[PALETTE_COLOR_CONTEXTS]: 3 = DEFAULT_PALETTE_SIZE_2_Y_COLOR_CDF,
        palette_size_3_y_color[PALETTE_COLOR_CONTEXTS]: 4 = DEFAULT_PALETTE_SIZE_3_Y_COLOR_CDF,
        palette_size_4_y_color[PALETTE_COLOR_CONTEXTS]: 5 = DEFAULT_PALETTE_SIZE_4_Y_COLOR_CDF,
        palette_size_5_y_color[PALETTE_COLOR_CONTEXTS]: 6 = DEFAULT_PALETTE_SIZE_5_Y_COLOR_CDF,
        palette_size_6_y_color[PALETTE_COLOR_CONTEXTS]: 7 = DEFAULT_PALETTE_SIZE_6_Y_COLOR_CDF,
        palette_size_7_y_color[PALETTE_COLOR_CONTEXTS]: 8 = DEFAULT_PALETTE_SIZE_7_Y_COLOR_CDF,
        palette_size_8_y_color[PALETTE_COLOR_CONTEXTS]: 9 = DEFAULT_PALETTE_SIZE_8_Y_COLOR_CDF,
        ..
        pub(crate) read_mv: MvCdfRows = MvCdfRows::from_defaults(),
        pub(crate) coeff: CoeffCdfRows = CoeffCdfRows::from_defaults(CoeffCdfQContext::Q0),
    }
}

macro_rules! block_row_slice {
    ($rows:expr, $array:expr $(, ($index:expr, $axis:ident))+) => {{
        let row = $rows;
        $(
            let max_exclusive = row.len();
            let Some(row) = row.get_mut($index) else {
                return Err(TileCdfError::selector_out_of_range($array, CdfSelectorAxis::$axis, $index, max_exclusive));
            };
        )+
        Ok(row.as_mut_slice())
    }};
}

macro_rules! block_row_match {
    (
        $self:ident, $sel:ident;
        flat: { $($fv:ident => $ff:ident),* $(,)? };
        ctx: { $($cv:ident => $cf:ident),* $(,)? };
        indexed: { $($iv:ident { $($f:ident: $ax:ident),+ } => $im:ident),* $(,)? };
        extra: { $($extra:tt)* }
    ) => {
        match $sel {
            $(TileCdfSelector::$fv => Ok($self.$ff().as_mut_slice()),)*
            $(TileCdfSelector::$cv { ctx } => block_row_slice!($self.$cf(), TileCdfArray::$cv, (ctx, Ctx)),)*
            $(TileCdfSelector::$iv { $($f),+ } => block_row_slice!($self.$im(), TileCdfArray::$iv, $(($f, $ax)),+),)*
            $($extra)*
        }
    };
}

impl BlockCdfRows {
    #[expect(
        clippy::inline_always,
        reason = "constant selectors fold into a direct row read"
    )]
    #[inline(always)]
    pub fn row_mut(&mut self, selector: TileCdfSelector) -> Result<&mut [u16], TileCdfError> {
        block_row_match! {
            self, selector;
            flat: {
                UseDpcmY => use_dpcm_y, DpcmModeY => dpcm_mode_y, UseDpcmUv => use_dpcm_uv,
                DpcmModeUv => dpcm_mode_uv, YModeSet => y_mode_set, CflIndex => cfl_index,
                CflSign => cfl_sign, CflMhccp => cfl_mhccp, DipMode => dip_mode, WarpMv => warp_mv,
                WarpWithMvd => warp_with_mvd, WarpDeltaParamSign => warp_delta_param_sign,
                WedgeInterIntra => wedge_inter_intra, WedgeQuad => wedge_quad,
                WedgeDist1 => wedge_dist1, WedgeDist2 => wedge_dist2, TipPredMode => tip_pred_mode,
                JmvdScaleMode => jmvd_scale_mode, JmvdAdaptiveScaleMode => jmvd_adaptive_scale_mode,
                CompoundType => compound_type, UseBawp => use_bawp, UseBawpChroma => use_bawp_chroma,
                ExplicitBawpScale => explicit_bawp_scale, UseWienerNs => use_wiener_ns,
                UsePcWiener => use_pc_wiener, WienerNsUvSym => wiener_ns_uv_sym,
                WienerNsBase => wiener_ns_base, MostProbableStxSet => most_probable_stx_set,
                MostProbableStxSetAdst => most_probable_stx_set_adst, CctxType => cctx_type,
                PaletteYMode => palette_y_mode, PaletteYSize => palette_y_size,
            };
            ctx: {
                YModeIndex => y_mode_index, YModeOffset => y_mode_offset,
                UvModeCflNotAllowed => uv_mode_cfl_not_allowed, IsCfl => is_cfl,
                CflAlpha => cfl_alpha, UseDip => use_dip, IsInter => is_inter,
                SkipMode => skip_mode, Skip => skip, SingleMode => single_mode, IsWarp => is_warp,
                WarpIdx => warp_idx, TipMode => tip_mode, CompMode => comp_mode, IsJoint => is_joint,
                CompoundModeNonJoint => compound_mode_non_joint,
                CompoundModeSameRefs => compound_mode_same_refs, CompGroupIdx => comp_group_idx,
                InterpFilter => interp_filter, UseOptflow => use_optflow, UseRefinemv => use_refinemv,
                UseExtendWarp => use_extend_warp, UseLocalWarp => use_local_warp,
                UseMostProbablePrecision => use_most_probable_precision, ExplicitBawp => explicit_bawp,
                InterTxTypeSet2 => inter_tx_type_set2, InterTxTypeIndexSet1 => inter_tx_type_index_set1,
                InterTxTypeIndexSet2 => inter_tx_type_index_set2,
                InterTxTypeOffsetSet1 => inter_tx_type_offset_set1,
                InterTxTypeOffsetSet2 => inter_tx_type_offset_set2, IdentityRowY => identity_row_y,
            };
            indexed: {
                CflMhDir { size_group: SizeGroup } => cfl_mh_dir,
                WarpPrecision { block_size: BlockSize } => warp_precision,
                WarpDeltaParamLow { index_type: IndexType } => warp_delta_param_low,
                WarpDeltaParamHigh { index_type: IndexType } => warp_delta_param_high,
                WarpInterIntra { bsize_group: BsizeGroup } => warp_inter_intra,
                InterIntra { bsize_group: BsizeGroup } => inter_intra,
                InterIntraMode { bsize_group: BsizeGroup } => inter_intra_mode,
                WedgeAngle { quad: Quad } => wedge_angle,
                DrlMode { idx: Idx, ctx: Ctx } => drl_mode,
                SkipDrlMode { idx: Idx } => skip_drl_mode,
                TipDrlMode { idx: Idx } => tip_drl_mode,
                SingleRef { ctx: Ctx, ref_idx: Ref } => single_ref,
                CwpIdx { idx: Idx } => cwp_idx,
                CompRef0 { ctx: Ctx, ref_idx: Ref } => comp_ref0,
                CompRef1 { ctx: Ctx, bit_type: BitType, ref_idx: Ref } => comp_ref1,
                UseAmvd { index: Index, ctx: Ctx } => use_amvd,
                PbMvPrecision { ctx: Ctx, frame_ctx: FrameCtx } => pb_mv_precision,
                FlexRestorationType { tool: Tool, plane: Plane } => flex_restoration_type,
                WienerNsLength { plane_ctx: PlaneCtx } => wiener_ns_length,
                IsLongSideDct { is_inter: IsInter } => is_long_side_dct,
                IntraTxTypeLong { tx_size_sqr: TxSizeSqr } => intra_tx_type_long,
                InterTxTypeLong { ctx: Ctx, tx_size_sqr: TxSizeSqr } => inter_tx_type_long,
                InterTxTypeSet1 { ctx: Ctx, tx_size_sqr: TxSizeSqr } => inter_tx_type_set1,
                InterTxTypeSet3 { ctx: Ctx, tx_size_sqr: TxSizeSqr } => inter_tx_type_set3,
                InterTxTypeSet4 { ctx: Ctx, tx_size_sqr: TxSizeSqr } => inter_tx_type_set4,
                IntraTxTypeSet1 { tx_size_sqr: TxSizeSqr } => intra_tx_type_set1,
                IntraTxTypeSet2 { tx_size_sqr: TxSizeSqr } => intra_tx_type_set2,
                SecTxType { is_inter: IsInter, tx_size_sqr: TxSizeSqr } => sec_tx_type,
            };
            extra: {
                TileCdfSelector::TxbSkip { plane_type, tx_size, ctx } => block_row_slice!(self.coeff.txb_skip(), TileCdfArray::TxbSkip, (plane_type, PlaneType), (tx_size, TxSize), (ctx, Ctx)),
                TileCdfSelector::VTxbSkip { ctx } => block_row_slice!(self.coeff.v_txb_skip(), TileCdfArray::VTxbSkip, (ctx, Ctx)),
                TileCdfSelector::EobExtra => Ok(self.coeff.eob_extra().as_mut_slice()),
                TileCdfSelector::EobPt { size, eob_ctx } => {
                    let c = checked_context(TileCdfArray::EobPt, CdfSelectorAxis::EobCtx, eob_ctx, EOB_PLANE_CTXS)?;
                    Ok(match size {
                        EobPtSize::Pt16 => self.coeff.eob_pt_16()[c].as_mut_slice(),
                        EobPtSize::Pt32 => self.coeff.eob_pt_32()[c].as_mut_slice(),
                        EobPtSize::Pt64 => self.coeff.eob_pt_64()[c].as_mut_slice(),
                        EobPtSize::Pt128 => self.coeff.eob_pt_128()[c].as_mut_slice(),
                        EobPtSize::Pt256 => self.coeff.eob_pt_256()[c].as_mut_slice(),
                        EobPtSize::Pt512 => self.coeff.eob_pt_512()[c].as_mut_slice(),
                        EobPtSize::Pt1024 => self.coeff.eob_pt_1024()[c].as_mut_slice(),
                    })
                }
                TileCdfSelector::DcSign { plane_type, group, ctx } => block_row_slice!(self.coeff.dc_sign(), TileCdfArray::DcSign, (plane_type, PlaneType), (group, Group), (ctx, Ctx)),
                TileCdfSelector::ReadMv(selector) => self.read_mv.row_mut(selector),
                TileCdfSelector::PaletteYColorIndex { palette_size, ctx } => {
                    let ctx = checked_context(TileCdfArray::PaletteYColorIndex, CdfSelectorAxis::Ctx, ctx, PALETTE_COLOR_CONTEXTS)?;
                    match palette_size {
                        2 => Ok(self.palette_size_2_y_color()[ctx].as_mut_slice()),
                        3 => Ok(self.palette_size_3_y_color()[ctx].as_mut_slice()),
                        4 => Ok(self.palette_size_4_y_color()[ctx].as_mut_slice()),
                        5 => Ok(self.palette_size_5_y_color()[ctx].as_mut_slice()),
                        6 => Ok(self.palette_size_6_y_color()[ctx].as_mut_slice()),
                        7 => Ok(self.palette_size_7_y_color()[ctx].as_mut_slice()),
                        8 => Ok(self.palette_size_8_y_color()[ctx].as_mut_slice()),
                        _ => Err(TileCdfError::selector_out_of_range(TileCdfArray::PaletteYColorIndex, CdfSelectorAxis::PaletteSize, palette_size, 9)),
                    }
                }
                #[cfg(test)]
                TileCdfSelector::Coeff(selector) => self.coeff.row_mut(selector),
                _ => Err(TileCdfError::UnexpectedSelector),
            }
        }
    }
    crate_getters! {
        pub(crate) fn avg_from_tile(&mut self, tile_num: u32, tile: &Self, num_log2: u8) { avg_cdf_store(&mut self.store, &tile.store, &Self::BOUNDS, tile_num, num_log2); self.read_mv.average_from_tile(&tile.read_mv, tile_num, num_log2); self.coeff.avg_from_tile(tile_num, &tile.coeff, num_log2); }
        pub(crate) fn blend(&mut self, primary: &Self, saved: &Self) { blend_cdf_store(&mut self.store, &primary.store, &saved.store, &Self::STATE); self.read_mv.blend(&primary.read_mv, &saved.read_mv); self.coeff.blend(&primary.coeff, &saved.coeff); }
        #[cfg(any(debug_assertions, fuzzing, test))]
        pub(crate) fn rows_valid(&self) -> bool => cdf_store_valid(&self.store, &Self::BOUNDS) && self.read_mv.rows_valid() && self.coeff.rows_valid();
        pub(crate) fn scale_counts_for_frame_end_update(&mut self) { scale_cdf_store(&mut self.store, &Self::STATE); self.read_mv.scale_counts(); self.coeff.scale_counts_for_frame_end_update(); }
    }
}
