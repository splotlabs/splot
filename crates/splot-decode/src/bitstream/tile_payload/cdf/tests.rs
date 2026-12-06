// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use splot_core::span::ByteOffset;
use splot_core::symbol::{CDF_COUNT_SHIFT, SymbolDecoder, SymbolDecoderConfig};
use splot_core::tables::cdf::{
    DEFAULT_CCTX_TYPE_CDF, DEFAULT_CFL_ALPHA_CDF, DEFAULT_CFL_INDEX_CDF, DEFAULT_CFL_MH_DIR_CDF,
    DEFAULT_CFL_MHCCP_CDF, DEFAULT_CFL_SIGN_CDF, DEFAULT_COEFF_BASE_BOB_CDF,
    DEFAULT_COEFF_BASE_CDF, DEFAULT_COEFF_BASE_EOB_CDF, DEFAULT_COEFF_BASE_EOB_UV_CDF,
    DEFAULT_COEFF_BASE_IDTX_CDF, DEFAULT_COEFF_BASE_LF_CDF, DEFAULT_COEFF_BASE_LF_EOB_CDF,
    DEFAULT_COEFF_BASE_LF_EOB_UV_CDF, DEFAULT_COEFF_BASE_LF_UV_CDF, DEFAULT_COEFF_BASE_PH_CDF,
    DEFAULT_COEFF_BASE_UV_CDF, DEFAULT_COEFF_BR_CDF, DEFAULT_COEFF_BR_IDTX_CDF,
    DEFAULT_COEFF_BR_LF_CDF, DEFAULT_COEFF_BR_UV_CDF, DEFAULT_COMP_GROUP_IDX_CDF,
    DEFAULT_COMP_MODE_CDF, DEFAULT_COMP_REF0_CDF, DEFAULT_COMP_REF1_CDF,
    DEFAULT_COMPOUND_MODE_NON_JOINT_CDF, DEFAULT_COMPOUND_TYPE_CDF, DEFAULT_CWP_IDX_CDF,
    DEFAULT_DC_SIGN_CDF, DEFAULT_DELTA_Q_CDF, DEFAULT_DIP_MODE_CDF, DEFAULT_EOB_EXTRA_CDF,
    DEFAULT_EOB_PT_16_CDF, DEFAULT_EOB_PT_32_CDF, DEFAULT_EOB_PT_64_CDF, DEFAULT_EOB_PT_128_CDF,
    DEFAULT_EOB_PT_256_CDF, DEFAULT_EOB_PT_512_CDF, DEFAULT_EOB_PT_1024_CDF,
    DEFAULT_FLEX_RESTORATION_TYPE_CDF, DEFAULT_FSC_MODE_CDF, DEFAULT_IDTX_SIGN_CDF,
    DEFAULT_INTRA_TX_TYPE_LONG_CDF, DEFAULT_INTRA_TX_TYPE_SET1_CDF, DEFAULT_INTRA_TX_TYPE_SET2_CDF,
    DEFAULT_IS_CFL_CDF, DEFAULT_IS_JOINT_CDF, DEFAULT_IS_LONG_SIDE_DCT_CDF,
    DEFAULT_JMVD_ADAPTIVE_SCALE_MODE_CDF, DEFAULT_JMVD_SCALE_MODE_CDF,
    DEFAULT_LOSSLESS_INTER_TX_TYPE_CDF, DEFAULT_MORPH_PRED_CDF,
    DEFAULT_MOST_PROBABLE_STX_SET_ADST_CDF, DEFAULT_MOST_PROBABLE_STX_SET_CDF,
    DEFAULT_MRL_INDEX_CDF, DEFAULT_MRL_SEC_INDEX_CDF, DEFAULT_PALETTE_Y_MODE_CDF,
    DEFAULT_SEC_TX_TYPE_CDF, DEFAULT_SKIP_DRL_MODE_CDF, DEFAULT_SKIP_MODE_CDF,
    DEFAULT_TIP_DRL_MODE_CDF, DEFAULT_TIP_MODE_CDF, DEFAULT_TIP_PRED_MODE_CDF,
    DEFAULT_TX_2OR3_PARTITION_TYPE_CDF, DEFAULT_TX_DO_PARTITION_CDF, DEFAULT_TX_PARTITION_TYPE_CDF,
    DEFAULT_TX_PARTITION_TYPE_REDUCED_CDF, DEFAULT_TXB_SKIP_CDF, DEFAULT_USE_DIP_CDF,
    DEFAULT_USE_OPTFLOW_CDF, DEFAULT_USE_PC_WIENER_CDF, DEFAULT_USE_WIENER_NS_CDF,
    DEFAULT_UV_MODE_CFL_NOT_ALLOWED_CDF, DEFAULT_V_TXB_SKIP_CDF, DEFAULT_WIENER_NS_BASE_CDF,
    DEFAULT_WIENER_NS_LENGTH_CDF, DEFAULT_WIENER_NS_UV_SYM_CDF, DEFAULT_Y_MODE_INDEX_CDF,
    DEFAULT_Y_MODE_SET_CDF,
};

use super::block_rows::*;

#[test]
fn default_banks_hold_valid_rows() {
    assert!(DEFAULT_TILE_CDF_ROWS.rows_valid());
    assert!(DEFAULT_COEFF_CDF_ROWS.iter().all(CoeffCdfRows::rows_valid));
    let mut rows = DEFAULT_TILE_CDF_ROWS;
    rows.use_gdf()[0] = CDF_PROB_SCALE as u16 + 1;
    assert!(!rows.rows_valid());
}

#[test]
fn coeff_cdf_q_context_boundaries_select_expected_contexts() {
    for (base_q_idx, q) in [
        (0, 0),
        (90, 0),
        (91, 1),
        (140, 1),
        (141, 2),
        (190, 2),
        (191, 3),
        (u32::MAX, 3),
    ] {
        assert_eq!(CoeffCdfQContext::from_base_q_idx(base_q_idx).index(), q);
    }
}

/// One `base_q_idx` of each coefficient CDF q context.
const Q_CONTEXT_BASE_Q_IDX: [u32; 4] = [0, 91, 141, 191];

fn tile_for_q_context(q: usize) -> TileCdfSubset {
    FrameCdfSubset::default_for_base_q(Q_CONTEXT_BASE_Q_IDX[q]).tile_copy()
}

fn coeff(selector: CoeffCdfSelector) -> TileCdfSelector {
    TileCdfSelector::Coeff(selector)
}

fn assert_selector_out_of_range(
    tile: &mut TileCdfSubset,
    selector: TileCdfSelector,
    array: TileCdfArray,
    index_name: &'static str,
    actual: usize,
    max_exclusive: usize,
) {
    let error = tile.with_row_mut(selector, |row| row.to_vec()).unwrap_err();
    match error {
        TileCdfError::SelectorOutOfRange {
            array: got_array,
            index_name: got_name,
            actual: got_actual,
            max_exclusive: got_max,
        } => {
            assert_eq!(got_array, array, "{selector:?}");
            assert_eq!(got_name.as_str(), index_name, "{selector:?}");
            assert_eq!(got_actual as usize, actual, "{selector:?}");
            assert_eq!(got_max as usize, max_exclusive, "{selector:?}");
        }
        other => panic!("expected SelectorOutOfRange for {selector:?}, got {other:?}"),
    }
}

#[test]
fn tile_cdf_error_stays_compact() {
    assert!(core::mem::size_of::<TileCdfError>() <= 16);
}

#[test]
fn flex_restoration_type_selector_loads_defaults_and_checks_tool_and_plane() {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();

    for (tool, planes) in DEFAULT_FLEX_RESTORATION_TYPE_CDF.iter().enumerate() {
        for (plane, expected) in planes.iter().enumerate() {
            assert_eq!(
                tile.with_row_mut(
                    TileCdfSelector::FlexRestorationType { tool, plane },
                    |row| row.to_vec()
                )
                .unwrap(),
                expected.as_slice(),
                "flex restoration tool {tool} plane {plane}"
            );
        }
    }
    assert_selector_out_of_range(
        &mut tile,
        TileCdfSelector::FlexRestorationType { tool: 3, plane: 0 },
        TileCdfArray::FlexRestorationType,
        "tool",
        3,
        3,
    );
    assert_selector_out_of_range(
        &mut tile,
        TileCdfSelector::FlexRestorationType { tool: 0, plane: 3 },
        TileCdfArray::FlexRestorationType,
        "plane",
        3,
        3,
    );
}

fn expected_blend_prob(current: u16, saved: u16) -> u16 {
    (CDF_PROB_SCALE
        - (((CDF_PROB_SCALE - u32::from(saved)) + 7 * (CDF_PROB_SCALE - u32::from(current)) + 4)
            >> 3)) as u16
}

fn expected_blend_count(current: u16, saved: u16) -> u16 {
    ((u32::from(saved) + 7 * u32::from(current) + 4) >> 3) as u16
}

#[test]
fn frame_cdf_subset_blends_saved_rows() {
    let mut frame = FrameCdfSubset::from_defaults();
    let mut saved = FrameCdfSubset::from_defaults();
    *frame.rows.delta_q() = [
        9000,
        12_000,
        15_000,
        18_000,
        21_000,
        24_000,
        27_000,
        30 + (12 << CDF_COUNT_SHIFT),
        0,
    ];
    *saved.rows.delta_q() = [
        11_000,
        13_000,
        17_000,
        19_000,
        22_000,
        26_000,
        28_000,
        31 + (28 << CDF_COUNT_SHIFT),
        0,
    ];
    frame.rows.block.tip_mode()[1] = [10_000, 28 + (9 << CDF_COUNT_SHIFT), 0];
    saved.rows.block.tip_mode()[1] = [14_000, 30 + (32 << CDF_COUNT_SHIFT), 0];

    let original_delta_q = *frame.rows.delta_q();
    let saved_delta_q = *saved.rows.delta_q();
    let original_tip = frame.rows.block.tip_mode()[1];
    let saved_tip = saved.rows.block.tip_mode()[1];
    frame.blend_from_saved(&saved);

    for i in 0..DELTA_Q_CDF_ROW_LEN - 2 {
        assert_eq!(
            frame.rows.delta_q()[i],
            expected_blend_prob(original_delta_q[i], saved_delta_q[i]),
            "delta_q probability index {i}"
        );
    }
    assert_eq!(
        frame.rows.delta_q()[DELTA_Q_CDF_ROW_LEN - 2],
        30 + (expected_blend_count(12, 28) << CDF_COUNT_SHIFT)
    );
    assert_eq!(frame.rows.delta_q()[DELTA_Q_CDF_ROW_LEN - 1], 0);
    assert_eq!(
        frame.rows.block.tip_mode()[1][0],
        expected_blend_prob(original_tip[0], saved_tip[0])
    );
    assert_eq!(
        frame.rows.block.tip_mode()[1][1..],
        [28 + (expected_blend_count(9, 32) << CDF_COUNT_SHIFT), 0]
    );
}

#[test]
fn default_bank_holds_the_coefficient_rows_of_its_q_context() {
    for (q, base_q_idx) in Q_CONTEXT_BASE_Q_IDX.into_iter().enumerate() {
        let mut frame = FrameCdfSubset::default_for_base_q(base_q_idx);
        let block = &mut frame.rows.block;
        assert_eq!(*block.coeff.txb_skip(), DEFAULT_TXB_SKIP_CDF[q], "q {q}");
        assert_eq!(*block.coeff.dc_sign(), DEFAULT_DC_SIGN_CDF[q], "q {q}");
        assert_eq!(
            *block.coeff.eob_pt_1024(),
            DEFAULT_EOB_PT_1024_CDF[q],
            "q {q}"
        );
        assert_eq!(
            *block.coeff.coeff_base(),
            DEFAULT_COEFF_BASE_CDF[q],
            "q {q}"
        );
        assert_eq!(*block.coeff.idtx_sign(), DEFAULT_IDTX_SIGN_CDF[q], "q {q}");
        assert_eq!(*block.y_mode_set(), DEFAULT_Y_MODE_SET_CDF, "q {q}");
    }
}

#[test]
fn frame_cdf_subset_copies_generated_defaults_without_aliasing() {
    let mut frame = FrameCdfSubset::from_defaults();
    assert_eq!(*frame.rows.do_split(), DEFAULT_DO_SPLIT_CDF);
    assert_eq!(*frame.rows.do_ext_partition(), DEFAULT_DO_EXT_PARTITION_CDF);
    assert_eq!(*frame.rows.do_square_split(), DEFAULT_DO_SQUARE_SPLIT_CDF);
    assert_eq!(*frame.rows.rect_type(), DEFAULT_RECT_TYPE_CDF);
    assert_eq!(
        *frame.rows.do_uneven_4way_partition(),
        DEFAULT_DO_UNEVEN_4WAY_PARTITION_CDF
    );
    assert_eq!(*frame.rows.tx_do_partition(), DEFAULT_TX_DO_PARTITION_CDF);
    assert_eq!(
        *frame.rows.tx_2or3_partition_type(),
        DEFAULT_TX_2OR3_PARTITION_TYPE_CDF
    );
    assert_eq!(
        *frame.rows.tx_partition_type(),
        DEFAULT_TX_PARTITION_TYPE_CDF
    );
    assert_eq!(
        *frame.rows.tx_partition_type_reduced(),
        DEFAULT_TX_PARTITION_TYPE_REDUCED_CDF
    );
    assert_eq!(
        *frame.rows.lossless_inter_tx_type(),
        DEFAULT_LOSSLESS_INTER_TX_TYPE_CDF
    );
    assert_eq!(*frame.rows.delta_q(), DEFAULT_DELTA_Q_CDF);
    assert_eq!(*frame.rows.morph_pred(), DEFAULT_MORPH_PRED_CDF);
    assert_eq!(*frame.rows.fsc_mode(), DEFAULT_FSC_MODE_CDF);
    assert_eq!(*frame.rows.mrl_index(), DEFAULT_MRL_INDEX_CDF);
    assert_eq!(*frame.rows.mrl_sec_index(), DEFAULT_MRL_SEC_INDEX_CDF);
    assert_eq!(*frame.rows.block.y_mode_set(), DEFAULT_Y_MODE_SET_CDF);
    assert_eq!(*frame.rows.block.y_mode_index(), DEFAULT_Y_MODE_INDEX_CDF);
    assert_eq!(*frame.rows.block.coeff.txb_skip(), DEFAULT_TXB_SKIP_CDF[0]);
    assert_eq!(
        *frame.rows.block.intra_tx_type_set1(),
        DEFAULT_INTRA_TX_TYPE_SET1_CDF
    );
    assert_eq!(
        *frame.rows.block.intra_tx_type_set2(),
        DEFAULT_INTRA_TX_TYPE_SET2_CDF
    );
    assert_eq!(
        *frame.rows.block.intra_tx_type_long(),
        DEFAULT_INTRA_TX_TYPE_LONG_CDF
    );
    assert_eq!(
        *frame.rows.block.is_long_side_dct(),
        DEFAULT_IS_LONG_SIDE_DCT_CDF
    );
    assert_eq!(*frame.rows.block.sec_tx_type(), DEFAULT_SEC_TX_TYPE_CDF);
    assert_eq!(
        *frame.rows.block.most_probable_stx_set(),
        DEFAULT_MOST_PROBABLE_STX_SET_CDF
    );
    assert_eq!(
        *frame.rows.block.most_probable_stx_set_adst(),
        DEFAULT_MOST_PROBABLE_STX_SET_ADST_CDF
    );
    assert_eq!(*frame.rows.block.cctx_type(), DEFAULT_CCTX_TYPE_CDF);
    assert_eq!(
        *frame.rows.block.uv_mode_cfl_not_allowed(),
        DEFAULT_UV_MODE_CFL_NOT_ALLOWED_CDF
    );
    assert_eq!(*frame.rows.block.is_cfl(), DEFAULT_IS_CFL_CDF);
    assert_eq!(*frame.rows.block.cfl_index(), DEFAULT_CFL_INDEX_CDF);
    assert_eq!(*frame.rows.block.cfl_sign(), DEFAULT_CFL_SIGN_CDF);
    assert_eq!(*frame.rows.block.cfl_alpha(), DEFAULT_CFL_ALPHA_CDF);
    assert_eq!(*frame.rows.block.cfl_mhccp(), DEFAULT_CFL_MHCCP_CDF);
    assert_eq!(*frame.rows.block.cfl_mh_dir(), DEFAULT_CFL_MH_DIR_CDF);
    assert_eq!(*frame.rows.block.use_dip(), DEFAULT_USE_DIP_CDF);
    assert_eq!(*frame.rows.block.dip_mode(), DEFAULT_DIP_MODE_CDF);
    assert_eq!(
        *frame.rows.block.palette_y_mode(),
        DEFAULT_PALETTE_Y_MODE_CDF
    );
    assert_eq!(
        *frame.rows.block.coeff.v_txb_skip(),
        DEFAULT_V_TXB_SKIP_CDF[0]
    );
    assert_eq!(
        *frame.rows.block.coeff.eob_extra(),
        DEFAULT_EOB_EXTRA_CDF[0]
    );
    assert_eq!(*frame.rows.block.comp_mode(), DEFAULT_COMP_MODE_CDF);
    assert_eq!(*frame.rows.block.is_joint(), DEFAULT_IS_JOINT_CDF);
    assert_eq!(
        *frame.rows.block.compound_mode_non_joint(),
        DEFAULT_COMPOUND_MODE_NON_JOINT_CDF
    );
    assert_eq!(*frame.rows.block.compound_type(), DEFAULT_COMPOUND_TYPE_CDF);
    assert_eq!(
        *frame.rows.block.comp_group_idx(),
        DEFAULT_COMP_GROUP_IDX_CDF
    );
    assert_eq!(*frame.rows.block.cwp_idx(), DEFAULT_CWP_IDX_CDF);
    assert_eq!(*frame.rows.block.comp_ref0(), DEFAULT_COMP_REF0_CDF);
    assert_eq!(*frame.rows.block.comp_ref1(), DEFAULT_COMP_REF1_CDF);
    assert_eq!(*frame.rows.block.tip_mode(), DEFAULT_TIP_MODE_CDF);
    assert_eq!(*frame.rows.block.tip_pred_mode(), DEFAULT_TIP_PRED_MODE_CDF);
    assert_eq!(*frame.rows.block.tip_drl_mode(), DEFAULT_TIP_DRL_MODE_CDF);
    assert_eq!(*frame.rows.block.use_wiener_ns(), DEFAULT_USE_WIENER_NS_CDF);
    assert_eq!(*frame.rows.block.use_pc_wiener(), DEFAULT_USE_PC_WIENER_CDF);
    assert_eq!(
        *frame.rows.block.flex_restoration_type(),
        DEFAULT_FLEX_RESTORATION_TYPE_CDF
    );
    assert_eq!(
        *frame.rows.block.wiener_ns_length(),
        DEFAULT_WIENER_NS_LENGTH_CDF
    );
    assert_eq!(
        *frame.rows.block.wiener_ns_uv_sym(),
        DEFAULT_WIENER_NS_UV_SYM_CDF
    );
    assert_eq!(
        *frame.rows.block.wiener_ns_base(),
        DEFAULT_WIENER_NS_BASE_CDF
    );

    let mut tile = frame.tile_copy();
    tile.rows.do_split()[0][0][0] = 1234;
    tile.rows.do_ext_partition()[0][4][0] = 5678;
    tile.rows.rect_type()[1][63][0] = 3456;
    tile.rows.do_uneven_4way_partition()[0][8][0] = 9012;

    assert_eq!(frame.rows.do_split()[0][0], DEFAULT_DO_SPLIT_CDF[0][0]);
    assert_eq!(
        frame.rows.do_ext_partition()[0][4],
        DEFAULT_DO_EXT_PARTITION_CDF[0][4]
    );
    assert_eq!(
        frame.rows.do_uneven_4way_partition()[0][8],
        DEFAULT_DO_UNEVEN_4WAY_PARTITION_CDF[0][8]
    );
    assert_eq!(frame.rows.rect_type()[1][63], DEFAULT_RECT_TYPE_CDF[1][63]);
    assert_ne!(
        tile.with_row_mut(
            TileCdfSelector::DoSplit {
                plane_start: 0,
                ctx: 0
            },
            |row| row.to_vec()
        )
        .unwrap(),
        DEFAULT_DO_SPLIT_CDF[0][0].as_slice()
    );
    assert_ne!(
        tile.with_row_mut(
            TileCdfSelector::DoExtPartition {
                plane_start: 0,
                ctx: 4
            },
            |row| row.to_vec()
        )
        .unwrap(),
        DEFAULT_DO_EXT_PARTITION_CDF[0][4].as_slice()
    );
    assert_ne!(
        tile.with_row_mut(
            TileCdfSelector::RectType {
                plane_start: 1,
                ctx: 63
            },
            |row| row.to_vec()
        )
        .unwrap(),
        DEFAULT_RECT_TYPE_CDF[1][63].as_slice()
    );
    assert_ne!(
        tile.with_row_mut(
            TileCdfSelector::DoUneven4WayPartition {
                plane_start: 0,
                ctx: 8
            },
            |row| row.to_vec()
        )
        .unwrap(),
        DEFAULT_DO_UNEVEN_4WAY_PARTITION_CDF[0][8].as_slice()
    );
}

#[test]
fn cfl_cdf_selectors_match_generated_defaults_and_check_bounds() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();

    assert_eq!(
        tile.with_row_mut(TileCdfSelector::CflIndex, |row| row.to_vec())
            .unwrap(),
        DEFAULT_CFL_INDEX_CDF.as_slice()
    );
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::CflSign, |row| row.to_vec())
            .unwrap(),
        DEFAULT_CFL_SIGN_CDF.as_slice()
    );
    for (ctx, expected) in DEFAULT_CFL_ALPHA_CDF.iter().enumerate() {
        assert_eq!(
            tile.with_row_mut(TileCdfSelector::CflAlpha { ctx }, |row| row.to_vec())
                .unwrap(),
            expected.as_slice(),
            "cfl_alpha ctx {ctx}"
        );
    }
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::CflMhccp, |row| row.to_vec())
            .unwrap(),
        DEFAULT_CFL_MHCCP_CDF.as_slice()
    );
    for (size_group, expected) in DEFAULT_CFL_MH_DIR_CDF.iter().enumerate() {
        assert_eq!(
            tile.with_row_mut(TileCdfSelector::CflMhDir { size_group }, |row| row.to_vec())
                .unwrap(),
            expected.as_slice(),
            "cfl_mh_dir size_group {size_group}"
        );
    }
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::PaletteYMode, |row| row.to_vec())
            .unwrap(),
        DEFAULT_PALETTE_Y_MODE_CDF.as_slice()
    );

    assert_selector_out_of_range(
        &mut tile,
        TileCdfSelector::CflAlpha { ctx: 6 },
        TileCdfArray::CflAlpha,
        "ctx",
        6,
        6,
    );
    assert_selector_out_of_range(
        &mut tile,
        TileCdfSelector::CflMhDir { size_group: 4 },
        TileCdfArray::CflMhDir,
        "size_group",
        4,
        4,
    );
}

#[test]
fn dip_cdf_selectors_match_generated_defaults_and_check_bounds() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();

    for (ctx, expected) in DEFAULT_USE_DIP_CDF.iter().enumerate() {
        assert_eq!(
            tile.with_row_mut(TileCdfSelector::UseDip { ctx }, |row| row.to_vec())
                .unwrap(),
            expected.as_slice(),
            "use_dip ctx {ctx}"
        );
    }
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::DipMode, |row| row.to_vec())
            .unwrap(),
        DEFAULT_DIP_MODE_CDF.as_slice()
    );
    assert_selector_out_of_range(
        &mut tile,
        TileCdfSelector::UseDip { ctx: 3 },
        TileCdfArray::UseDip,
        "ctx",
        3,
        3,
    );
}

#[test]
fn compound_inter_cdf_selectors_load_defaults_and_bound_contexts() {
    let mut frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();

    for (ctx, expected) in DEFAULT_COMP_MODE_CDF.iter().enumerate() {
        assert_eq!(
            tile.with_row_mut(TileCdfSelector::CompMode { ctx }, |row| row.to_vec())
                .unwrap(),
            expected.as_slice(),
            "comp_mode ctx {ctx}"
        );
    }
    for (ctx, expected) in DEFAULT_IS_JOINT_CDF.iter().enumerate() {
        assert_eq!(
            tile.with_row_mut(TileCdfSelector::IsJoint { ctx }, |row| row.to_vec())
                .unwrap(),
            expected.as_slice(),
            "is_joint ctx {ctx}"
        );
    }
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::JmvdScaleMode, |row| row.to_vec())
            .unwrap(),
        DEFAULT_JMVD_SCALE_MODE_CDF.as_slice()
    );
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::JmvdAdaptiveScaleMode, |row| row.to_vec())
            .unwrap(),
        DEFAULT_JMVD_ADAPTIVE_SCALE_MODE_CDF.as_slice()
    );
    for (ctx, expected) in DEFAULT_COMPOUND_MODE_NON_JOINT_CDF.iter().enumerate() {
        assert_eq!(
            tile.with_row_mut(TileCdfSelector::CompoundModeNonJoint { ctx }, |row| row
                .to_vec())
                .unwrap(),
            expected.as_slice(),
            "compound_mode_non_joint ctx {ctx}"
        );
    }
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::CompoundType, |row| row.to_vec())
            .unwrap(),
        DEFAULT_COMPOUND_TYPE_CDF.as_slice()
    );
    for (ctx, expected) in DEFAULT_COMP_GROUP_IDX_CDF.iter().enumerate() {
        assert_eq!(
            tile.with_row_mut(TileCdfSelector::CompGroupIdx { ctx }, |row| row.to_vec())
                .unwrap(),
            expected.as_slice(),
            "comp_group_idx ctx {ctx}"
        );
    }
    for (idx, expected) in DEFAULT_CWP_IDX_CDF.iter().enumerate() {
        assert_eq!(
            tile.with_row_mut(TileCdfSelector::CwpIdx { idx }, |row| row.to_vec())
                .unwrap(),
            expected.as_slice(),
            "cwp_idx idx {idx}"
        );
    }
    for (ctx, expected) in DEFAULT_USE_OPTFLOW_CDF.iter().enumerate() {
        assert_eq!(
            tile.with_row_mut(TileCdfSelector::UseOptflow { ctx }, |row| row.to_vec())
                .unwrap(),
            expected.as_slice(),
            "use_optflow ctx {ctx}"
        );
    }
    for (ctx, ref_rows) in DEFAULT_COMP_REF0_CDF.iter().enumerate() {
        for (ref_idx, expected) in ref_rows.iter().enumerate() {
            assert_eq!(
                tile.with_row_mut(TileCdfSelector::CompRef0 { ctx, ref_idx }, |row| row
                    .to_vec())
                    .unwrap(),
                expected.as_slice(),
                "comp_ref0 ctx {ctx} ref {ref_idx}"
            );
        }
    }
    for (ctx, bit_banks) in DEFAULT_COMP_REF1_CDF.iter().enumerate() {
        for (bit_type, ref_rows) in bit_banks.iter().enumerate() {
            for (ref_idx, expected) in ref_rows.iter().enumerate() {
                assert_eq!(
                    tile.with_row_mut(
                        TileCdfSelector::CompRef1 {
                            ctx,
                            bit_type,
                            ref_idx
                        },
                        |row| row.to_vec()
                    )
                    .unwrap(),
                    expected.as_slice(),
                    "comp_ref1 ctx {ctx} bit_type {bit_type} ref {ref_idx}"
                );
            }
        }
    }
    for (ctx, expected) in DEFAULT_TIP_MODE_CDF.iter().enumerate() {
        assert_eq!(
            tile.with_row_mut(TileCdfSelector::TipMode { ctx }, |row| row.to_vec())
                .unwrap(),
            expected.as_slice(),
            "tip_mode ctx {ctx}"
        );
    }
    for (idx, expected) in DEFAULT_SKIP_DRL_MODE_CDF.iter().enumerate() {
        assert_eq!(
            tile.with_row_mut(TileCdfSelector::SkipDrlMode { idx }, |row| row.to_vec())
                .unwrap(),
            expected.as_slice(),
            "skip_drl_mode idx {idx}"
        );
    }
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::TipPredMode, |row| row.to_vec())
            .unwrap(),
        DEFAULT_TIP_PRED_MODE_CDF.as_slice()
    );
    for (idx, expected) in DEFAULT_TIP_DRL_MODE_CDF.iter().enumerate() {
        assert_eq!(
            tile.with_row_mut(TileCdfSelector::TipDrlMode { idx }, |row| row.to_vec())
                .unwrap(),
            expected.as_slice(),
            "tip_drl_mode idx {idx}"
        );
    }
    for (ctx, expected) in DEFAULT_SKIP_MODE_CDF.iter().enumerate() {
        assert_eq!(
            tile.with_row_mut(TileCdfSelector::SkipMode { ctx }, |row| row.to_vec())
                .unwrap(),
            expected.as_slice(),
            "skip_mode ctx {ctx}"
        );
    }

    tile.with_row_mut(TileCdfSelector::CompMode { ctx: 0 }, |row| row[0] = 12_345)
        .unwrap();
    assert_eq!(
        frame.rows.block.comp_mode()[0],
        DEFAULT_COMP_MODE_CDF[0],
        "tile_copy mutation must not alias frame defaults"
    );

    let error_cases = [
        (
            TileCdfSelector::CompMode { ctx: 5 },
            TileCdfArray::CompMode,
            "ctx",
            5,
            5,
        ),
        (
            TileCdfSelector::IsJoint { ctx: 2 },
            TileCdfArray::IsJoint,
            "ctx",
            2,
            2,
        ),
        (
            TileCdfSelector::CompoundModeNonJoint { ctx: 5 },
            TileCdfArray::CompoundModeNonJoint,
            "ctx",
            5,
            5,
        ),
        (
            TileCdfSelector::CompGroupIdx { ctx: 12 },
            TileCdfArray::CompGroupIdx,
            "ctx",
            12,
            12,
        ),
        (
            TileCdfSelector::CwpIdx { idx: 4 },
            TileCdfArray::CwpIdx,
            "idx",
            4,
            4,
        ),
        (
            TileCdfSelector::CompRef0 { ctx: 3, ref_idx: 0 },
            TileCdfArray::CompRef0,
            "ctx",
            3,
            3,
        ),
        (
            TileCdfSelector::CompRef1 {
                ctx: 3,
                bit_type: 0,
                ref_idx: 0,
            },
            TileCdfArray::CompRef1,
            "ctx",
            3,
            3,
        ),
        (
            TileCdfSelector::SkipDrlMode { idx: 3 },
            TileCdfArray::SkipDrlMode,
            "idx",
            3,
            3,
        ),
        (
            TileCdfSelector::TipDrlMode { idx: 3 },
            TileCdfArray::TipDrlMode,
            "idx",
            3,
            3,
        ),
        (
            TileCdfSelector::TipMode { ctx: 3 },
            TileCdfArray::TipMode,
            "ctx",
            3,
            3,
        ),
        (
            TileCdfSelector::SkipMode { ctx: 3 },
            TileCdfArray::SkipMode,
            "ctx",
            3,
            3,
        ),
    ];
    for (selector, array, index_name, actual, max_exclusive) in error_cases {
        assert_selector_out_of_range(
            &mut tile,
            selector,
            array,
            index_name,
            actual,
            max_exclusive,
        );
    }
}

#[test]
fn selector_returns_rows_and_bounds_errors() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    let row = tile
        .with_row_mut(
            TileCdfSelector::DoSplit {
                plane_start: 0,
                ctx: 0,
            },
            |row| row.to_vec(),
        )
        .unwrap();
    assert_eq!(row, DEFAULT_DO_SPLIT_CDF[0][0].as_slice());
    assert_eq!(row.len(), CDF_ROW_LEN);

    let row = tile
        .with_row_mut(
            TileCdfSelector::DoExtPartition {
                plane_start: 1,
                ctx: 63,
            },
            |row| row.to_vec(),
        )
        .unwrap();
    assert_eq!(row, DEFAULT_DO_EXT_PARTITION_CDF[1][63].as_slice());

    let row = tile
        .with_row_mut(
            TileCdfSelector::DoUneven4WayPartition {
                plane_start: 1,
                ctx: 63,
            },
            |row| row.to_vec(),
        )
        .unwrap();
    assert_eq!(row, DEFAULT_DO_UNEVEN_4WAY_PARTITION_CDF[1][63].as_slice());

    let row = tile
        .with_row_mut(
            TileCdfSelector::RectType {
                plane_start: 1,
                ctx: 63,
            },
            |row| row.to_vec(),
        )
        .unwrap();
    assert_eq!(row, DEFAULT_RECT_TYPE_CDF[1][63].as_slice());

    let row = tile
        .with_row_mut(
            TileCdfSelector::DoSquareSplit {
                plane_start: 0,
                ctx: 0,
            },
            |row| row.to_vec(),
        )
        .unwrap();
    assert_eq!(row, DEFAULT_DO_SQUARE_SPLIT_CDF[0][0].as_slice());

    let row = tile
        .with_row_mut(TileCdfSelector::LosslessInterTxType, |row| row.to_vec())
        .unwrap();
    assert_eq!(row, DEFAULT_LOSSLESS_INTER_TX_TYPE_CDF.as_slice());

    let err = tile
        .with_row_mut(
            TileCdfSelector::DoSquareSplit {
                plane_start: 1,
                ctx: 0,
            },
            |_| (),
        )
        .unwrap_err();
    assert_eq!(
        err,
        TileCdfError::selector_out_of_range(
            TileCdfArray::DoSquareSplit,
            CdfSelectorAxis::PlaneStart,
            1,
            1
        )
    );

    let err = tile
        .with_row_mut(
            TileCdfSelector::DoSplit {
                plane_start: 0,
                ctx: 64,
            },
            |row| row.to_vec(),
        )
        .unwrap_err();
    assert_eq!(
        err,
        TileCdfError::selector_out_of_range(TileCdfArray::DoSplit, CdfSelectorAxis::Ctx, 64, 64)
    );

    let err = tile
        .with_row_mut(
            TileCdfSelector::DoExtPartition {
                plane_start: 2,
                ctx: 0,
            },
            |row| row.to_vec(),
        )
        .unwrap_err();
    assert_eq!(
        err,
        TileCdfError::selector_out_of_range(
            TileCdfArray::DoExtPartition,
            CdfSelectorAxis::PlaneStart,
            2,
            2
        )
    );

    let err = tile
        .with_row_mut(
            TileCdfSelector::RectType {
                plane_start: 2,
                ctx: 0,
            },
            |_| (),
        )
        .unwrap_err();
    assert_eq!(
        err,
        TileCdfError::selector_out_of_range(
            TileCdfArray::RectType,
            CdfSelectorAxis::PlaneStart,
            2,
            2
        )
    );

    let err = tile
        .with_row_mut(
            TileCdfSelector::RectType {
                plane_start: 0,
                ctx: 64,
            },
            |row| row.to_vec(),
        )
        .unwrap_err();
    assert_eq!(
        err,
        TileCdfError::selector_out_of_range(TileCdfArray::RectType, CdfSelectorAxis::Ctx, 64, 64)
    );

    let err = tile
        .with_row_mut(
            TileCdfSelector::DoUneven4WayPartition {
                plane_start: 0,
                ctx: 64,
            },
            |_| (),
        )
        .unwrap_err();
    assert_eq!(
        err,
        TileCdfError::selector_out_of_range(
            TileCdfArray::DoUneven4WayPartition,
            CdfSelectorAxis::Ctx,
            64,
            64
        )
    );
}

#[test]
fn selected_row_hands_off_to_symbol_decoder_update_modes() {
    let frame = FrameCdfSubset::from_defaults();
    let selectors = [
        TileCdfSelector::DoSplit {
            plane_start: 0,
            ctx: 0,
        },
        TileCdfSelector::DoExtPartition {
            plane_start: 0,
            ctx: 4,
        },
        TileCdfSelector::DoSquareSplit {
            plane_start: 0,
            ctx: 0,
        },
        TileCdfSelector::RectType {
            plane_start: 0,
            ctx: 4,
        },
        TileCdfSelector::DoUneven4WayPartition {
            plane_start: 0,
            ctx: 8,
        },
    ];
    let payload = [0x80, 0x00];

    for selector in selectors {
        let mut enabled = frame.tile_copy();
        let before = enabled.with_row_mut(selector, |row| row.to_vec()).unwrap();
        let mut symbol = SymbolDecoder::with_base_and_config(
            &payload,
            ByteOffset::new(0),
            SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled),
        )
        .unwrap();
        enabled
            .read_partition_entry_symbol(selector, &mut symbol)
            .unwrap();
        assert_ne!(
            enabled.with_row_mut(selector, |row| row.to_vec()).unwrap(),
            before.as_slice()
        );

        let mut disabled = frame.tile_copy();
        let before = disabled.with_row_mut(selector, |row| row.to_vec()).unwrap();
        let mut symbol = SymbolDecoder::with_base_and_config(
            &payload,
            ByteOffset::new(0),
            SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
        )
        .unwrap();
        disabled
            .read_partition_entry_symbol(selector, &mut symbol)
            .unwrap();
        assert_eq!(
            disabled.with_row_mut(selector, |row| row.to_vec()).unwrap(),
            before.as_slice()
        );
    }
}

#[test]
fn cdf_save_policy_matches_spec() {
    let single = tile_cdf_save_policy(TileCdfPolicyInput::new(1, 1, false, false, 0), 0).unwrap();
    assert_eq!(single.num_log2, 0);
    assert!(single.copy_cdf);
    assert!(!single.avg_cdf);

    let avg = tile_cdf_save_policy(TileCdfPolicyInput::new(2, 2, true, true, 0), 2).unwrap();
    assert_eq!(avg.num_log2, 2);
    assert!(avg.avg_cdf);
    assert!(!avg.copy_cdf);

    let not_averaged =
        tile_cdf_save_policy(TileCdfPolicyInput::new(16, 1, true, true, 0), 8).unwrap();
    assert_eq!(not_averaged.num_log2, 3);
    assert!(!not_averaged.avg_cdf);

    let context = tile_cdf_save_policy(TileCdfPolicyInput::new(2, 2, false, false, 3), 3).unwrap();
    assert!(context.copy_cdf);

    assert!(matches!(
        tile_cdf_save_policy(TileCdfPolicyInput::new(u32::MAX, 2, false, false, 0), 0),
        Err(TileCdfError::TileCountOverflow { .. })
    ));
    assert!(matches!(
        tile_cdf_save_policy(TileCdfPolicyInput::new(2, 2, false, false, 4), 0),
        Err(TileCdfError::ContextUpdateTileOutOfRange { .. })
    ));
}

#[test]
fn saved_copy_and_average_are_exact_for_supported_subset() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    tile.rows.do_split()[0][0] = [20_000, 7 + (4 << 7), 0];
    tile.rows.do_ext_partition()[0][4] = [22_000, 5 + (8 << 7), 0];
    tile.rows.do_square_split()[0][0] = [21_000, 6 + (2 << 7), 0];
    tile.rows.rect_type()[1][63] = [24_000, 3 + (16 << 7), 0];
    tile.rows.do_uneven_4way_partition()[0][8] = [23_000, 4 + (12 << 7), 0];
    *tile.rows.block.y_mode_set() = [20_000, 21_000, 22_000, 9 + (8 << 7), 0];
    tile.rows.block.y_mode_index()[0] = [
        20_000,
        21_000,
        22_000,
        23_000,
        24_000,
        25_000,
        26_000,
        11 + (12 << 7),
        0,
    ];
    tile.rows.block.y_mode_offset()[0] =
        [20_000, 21_000, 22_000, 23_000, 24_000, 11 + (12 << 7), 0];
    *tile.rows.block.jmvd_scale_mode() = [20_000, 21_000, 22_000, 23_000, 11 + (12 << 7), 0];
    *tile.rows.block.jmvd_adaptive_scale_mode() = [20_000, 21_000, 11 + (12 << 7), 0];
    tile.rows.block.use_optflow()[0] = [25_000, 31 + (12 << 7), 0];
    tile.rows.block.coeff.txb_skip()[0][0][0] = [25_000, 13 + (20 << 7), 0];
    tile.rows.block.uv_mode_cfl_not_allowed()[0] = [
        20_000,
        21_000,
        22_000,
        23_000,
        24_000,
        25_000,
        26_000,
        11 + (12 << 7),
        0,
    ];
    *tile.rows.block.cfl_index() = [25_500, 13 + (20 << 7), 0];
    *tile.rows.block.cfl_sign() = [
        20_000,
        21_000,
        22_000,
        23_000,
        24_000,
        25_000,
        26_000,
        11 + (12 << 7),
        0,
    ];
    tile.rows.block.cfl_alpha()[4] = [
        20_100,
        21_100,
        22_100,
        23_100,
        24_100,
        25_100,
        26_100,
        11 + (12 << 7),
        0,
    ];
    *tile.rows.block.cfl_mhccp() = [26_000, 14 + (24 << 7), 0];
    tile.rows.block.cfl_mh_dir()[2] = [20_000, 21_000, 22 + (9 << 7), 0];
    tile.rows.block.coeff.v_txb_skip()[3] = [26_000, 14 + (24 << 7), 0];
    tile.rows.block.coeff.coeff_base()[2][3][1] = [20_000, 21_000, 22_000, 9 + (8 << 7), 0];
    tile.rows.block.coeff.coeff_base_idtx()[2][3] = [20_000, 21_000, 22_000, 9 + (8 << 7), 0];
    tile.rows.block.coeff.idtx_sign()[2][3] = [20_000, 9 + (8 << 7), 0];
    *tile.rows.intrabc_mode() = [25_500, 13 + (20 << 7), 0];
    *tile.rows.intrabc_precision() = [26_000, 14 + (24 << 7), 0];
    tile.rows.mrl_index()[1] = [20_000, 21_000, 22_000, 23 + (20 << 7), 0];
    tile.rows.mrl_sec_index()[2] = [20_000, 21 + (20 << 7), 0];
    *tile.rows.block.cctx_type() = [
        20_000,
        21_000,
        22_000,
        23_000,
        24_000,
        25_000,
        26 + (20 << 7),
        0,
    ];

    let mut saved = Some(SavedCdfSubset::from_frame(&frame));
    SavedCdfSubset::apply_completed_tile(
        &mut saved,
        &frame,
        0,
        &tile,
        TileCdfSavePolicy {
            num_log2: 0,
            copy_cdf: true,
            avg_cdf: false,
        },
    );
    assert_eq!(saved.as_ref().unwrap().rows, tile.rows);

    let mut saved = Some(SavedCdfSubset::from_frame(&frame));
    SavedCdfSubset::apply_completed_tile(
        &mut saved,
        &frame,
        0,
        &tile,
        TileCdfSavePolicy {
            num_log2: 2,
            copy_cdf: false,
            avg_cdf: true,
        },
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.do_split()[0][0],
        [29_576, 7 + (1 << 7), 0]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.do_ext_partition()[0][4],
        [30_076, 5 + (2 << 7), 0]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.do_square_split()[0][0],
        [29_826, 6, 0]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.rect_type()[1][63],
        [30_576, 3 + (4 << 7), 0]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.do_uneven_4way_partition()[0][8],
        [30_326, 4 + (3 << 7), 0]
    );
    assert_eq!(
        *saved.as_mut().unwrap().rows.block.y_mode_set(),
        [29_576, 29_826, 30_076, 9 + (2 << 7), 0]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.block.y_mode_index()[0],
        [
            29_576,
            29_826,
            30_076,
            30_326,
            30_576,
            30_826,
            31_076,
            11 + (3 << 7),
            0
        ]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.block.y_mode_offset()[0],
        [29_576, 29_826, 30_076, 30_326, 30_576, 11 + (3 << 7), 0]
    );
    assert_eq!(
        *saved.as_mut().unwrap().rows.block.jmvd_scale_mode(),
        [29_576, 29_826, 30_076, 30_326, 11 + (3 << 7), 0]
    );
    assert_eq!(
        *saved
            .as_mut()
            .unwrap()
            .rows
            .block
            .jmvd_adaptive_scale_mode(),
        [29_576, 29_826, 11 + (3 << 7), 0]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.block.use_optflow()[0],
        [30_826, 31 + (3 << 7), 0]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.block.coeff.txb_skip()[0][0][0],
        [30_826, 13 + (5 << 7), 0]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.block.uv_mode_cfl_not_allowed()[0],
        [
            29_576,
            29_826,
            30_076,
            30_326,
            30_576,
            30_826,
            31_076,
            11 + (3 << 7),
            0
        ]
    );
    assert_eq!(
        *saved.as_mut().unwrap().rows.block.cfl_index(),
        [30_951, 13 + (5 << 7), 0]
    );
    assert_eq!(
        *saved.as_mut().unwrap().rows.block.cfl_sign(),
        [
            29_576,
            29_826,
            30_076,
            30_326,
            30_576,
            30_826,
            31_076,
            11 + (3 << 7),
            0
        ]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.block.cfl_alpha()[4],
        [
            29_601,
            29_851,
            30_101,
            30_351,
            30_601,
            30_851,
            31_101,
            11 + (3 << 7),
            0
        ]
    );
    assert_eq!(
        *saved.as_mut().unwrap().rows.block.cfl_mhccp(),
        [31_076, 14 + (6 << 7), 0]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.block.cfl_mh_dir()[2],
        [29_576, 29_826, 22 + (2 << 7), 0]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.block.coeff.v_txb_skip()[3],
        [31_076, 14 + (6 << 7), 0]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.block.coeff.coeff_base()[2][3][1],
        [29_576, 29_826, 30_076, 9 + (2 << 7), 0]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.block.coeff.coeff_base_idtx()[2][3],
        [29_576, 29_826, 30_076, 9 + (2 << 7), 0]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.block.coeff.idtx_sign()[2][3],
        [29_576, 9 + (2 << 7), 0]
    );
    assert_eq!(
        *saved.as_mut().unwrap().rows.intrabc_mode(),
        [30_951, 13 + (5 << 7), 0]
    );
    assert_eq!(
        *saved.as_mut().unwrap().rows.intrabc_precision(),
        [31_076, 14 + (6 << 7), 0]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.mrl_index()[1],
        [29_576, 29_826, 30_076, 23 + (5 << 7), 0]
    );
    assert_eq!(
        saved.as_mut().unwrap().rows.mrl_sec_index()[2],
        [29_576, 21 + (5 << 7), 0]
    );
    assert_eq!(
        *saved.as_mut().unwrap().rows.block.cctx_type(),
        [
            29_576,
            29_826,
            30_076,
            30_326,
            30_576,
            30_826,
            26 + (5 << 7),
            0
        ]
    );
}

#[test]
fn disabled_cdf_update_keeps_saved_subset_at_initial_rows() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    let mut symbol = SymbolDecoder::with_base_and_config(
        &[0x80, 0x00],
        ByteOffset::new(0),
        SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
    )
    .unwrap();

    tile.read_partition_entry_symbol(
        TileCdfSelector::DoSplit {
            plane_start: 0,
            ctx: 0,
        },
        &mut symbol,
    )
    .unwrap();

    let mut saved = Some(SavedCdfSubset::from_frame(&frame));
    SavedCdfSubset::apply_completed_tile(
        &mut saved,
        &frame,
        0,
        &tile,
        TileCdfSavePolicy {
            num_log2: 0,
            copy_cdf: true,
            avg_cdf: false,
        },
    );

    assert_eq!(tile.rows, frame.rows);
    assert_eq!(saved.unwrap().rows, frame.rows);
}

#[test]
fn frame_end_update_copies_saved_rows_and_scales_counts() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    tile.rows.do_split()[0][0] = [20_000, 7 + (20 << 7), 0];
    tile.rows.do_ext_partition()[0][4] = [22_000, 5 + (8 << 7), 0];
    tile.rows.do_square_split()[0][0] = [21_000, 6 + (2 << 7), 0];
    tile.rows.rect_type()[1][63] = [24_000, 3 + (16 << 7), 0];
    tile.rows.do_uneven_4way_partition()[0][8] = [23_000, 4 + (12 << 7), 0];
    *tile.rows.block.y_mode_set() = [20_000, 21_000, 22_000, 9 + (20 << 7), 0];
    tile.rows.block.y_mode_index()[0] = [
        20_000,
        21_000,
        22_000,
        23_000,
        24_000,
        25_000,
        26_000,
        11 + (12 << 7),
        0,
    ];
    tile.rows.block.y_mode_offset()[0] =
        [20_000, 21_000, 22_000, 23_000, 24_000, 11 + (12 << 7), 0];
    *tile.rows.block.jmvd_scale_mode() = [20_000, 21_000, 22_000, 23_000, 11 + (12 << 7), 0];
    *tile.rows.block.jmvd_adaptive_scale_mode() = [20_000, 21_000, 11 + (12 << 7), 0];
    tile.rows.block.use_optflow()[0] = [25_000, 31 + (12 << 7), 0];
    tile.rows.block.coeff.txb_skip()[0][0][0] = [25_000, 13 + (20 << 7), 0];
    tile.rows.block.uv_mode_cfl_not_allowed()[0] = [
        20_000,
        21_000,
        22_000,
        23_000,
        24_000,
        25_000,
        26_000,
        11 + (16 << 7),
        0,
    ];
    *tile.rows.block.cfl_index() = [25_500, 13 + (20 << 7), 0];
    *tile.rows.block.cfl_sign() = [
        20_000,
        21_000,
        22_000,
        23_000,
        24_000,
        25_000,
        26_000,
        11 + (16 << 7),
        0,
    ];
    tile.rows.block.cfl_alpha()[4] = [
        20_100,
        21_100,
        22_100,
        23_100,
        24_100,
        25_100,
        26_100,
        11 + (16 << 7),
        0,
    ];
    *tile.rows.block.cfl_mhccp() = [26_000, 14 + (24 << 7), 0];
    tile.rows.block.cfl_mh_dir()[2] = [20_000, 21_000, 22 + (20 << 7), 0];
    tile.rows.block.coeff.v_txb_skip()[3] = [26_000, 14 + (24 << 7), 0];
    tile.rows.block.coeff.coeff_base()[2][3][1] = [20_000, 21_000, 22_000, 9 + (20 << 7), 0];
    tile.rows.block.coeff.coeff_base_bob()[2][1] = [20_000, 21_000, 9 + (20 << 7), 0];
    tile.rows.block.coeff.coeff_br_idtx()[2][3] = [20_000, 21_000, 22_000, 9 + (20 << 7), 0];
    tile.rows.block.coeff.idtx_sign()[2][3] = [20_000, 9 + (20 << 7), 0];
    tile.rows.mrl_index()[1] = [20_000, 21_000, 22_000, 23 + (20 << 7), 0];
    tile.rows.mrl_sec_index()[2] = [20_000, 21 + (20 << 7), 0];
    tile.rows.seg_id_ext_flag()[0] = [20_000, 32 << CDF_COUNT_SHIFT, 0];
    tile.rows.segment_id()[2][7] = 32 << CDF_COUNT_SHIFT;
    tile.rows.segment_id_ext()[1][7] = 20 << CDF_COUNT_SHIFT;
    tile.rows.segment_id_predicted()[0] = [21_000, 20 << CDF_COUNT_SHIFT, 0];
    *tile.rows.block.cctx_type() = [
        20_000,
        21_000,
        22_000,
        23_000,
        24_000,
        25_000,
        26 + (20 << 7),
        0,
    ];

    let mut saved = Some(SavedCdfSubset::from_frame(&frame));
    SavedCdfSubset::apply_completed_tile(
        &mut saved,
        &frame,
        0,
        &tile,
        TileCdfSavePolicy {
            num_log2: 0,
            copy_cdf: true,
            avg_cdf: false,
        },
    );
    let mut frame = FrameCdfSubset::frame_end_updated(&frame, saved);

    assert_eq!(
        frame.rows.seg_id_ext_flag()[0],
        [20_000, 24 << CDF_COUNT_SHIFT, 0]
    );
    assert_eq!(frame.rows.segment_id()[2][7], 24 << CDF_COUNT_SHIFT);
    assert_eq!(frame.rows.segment_id_ext()[1][7], 15 << CDF_COUNT_SHIFT);
    assert_eq!(
        frame.rows.segment_id_predicted()[0],
        [21_000, 15 << CDF_COUNT_SHIFT, 0]
    );
    assert_eq!(frame.rows.do_split()[0][0], [20_000, 7 + (15 << 7), 0]);
    assert_eq!(
        frame.rows.do_ext_partition()[0][4],
        [22_000, 5 + (6 << 7), 0]
    );
    assert_eq!(
        frame.rows.do_square_split()[0][0],
        [21_000, 6 + (1 << 7), 0]
    );
    assert_eq!(frame.rows.rect_type()[1][63], [24_000, 3 + (12 << 7), 0]);
    assert_eq!(
        frame.rows.do_uneven_4way_partition()[0][8],
        [23_000, 4 + (9 << 7), 0]
    );
    assert_eq!(
        *frame.rows.block.y_mode_set(),
        [20_000, 21_000, 22_000, 9 + (15 << 7), 0]
    );
    assert_eq!(
        frame.rows.block.y_mode_index()[0],
        [
            20_000,
            21_000,
            22_000,
            23_000,
            24_000,
            25_000,
            26_000,
            11 + (9 << 7),
            0
        ]
    );
    assert_eq!(
        frame.rows.block.y_mode_offset()[0],
        [20_000, 21_000, 22_000, 23_000, 24_000, 11 + (9 << 7), 0]
    );
    assert_eq!(
        *frame.rows.block.jmvd_scale_mode(),
        [20_000, 21_000, 22_000, 23_000, 11 + (9 << 7), 0]
    );
    assert_eq!(
        *frame.rows.block.jmvd_adaptive_scale_mode(),
        [20_000, 21_000, 11 + (9 << 7), 0]
    );
    assert_eq!(
        frame.rows.block.use_optflow()[0],
        [25_000, 31 + (9 << 7), 0]
    );
    assert_eq!(
        frame.rows.block.coeff.txb_skip()[0][0][0],
        [25_000, 13 + (15 << 7), 0]
    );
    assert_eq!(
        frame.rows.block.uv_mode_cfl_not_allowed()[0],
        [
            20_000,
            21_000,
            22_000,
            23_000,
            24_000,
            25_000,
            26_000,
            11 + (12 << 7),
            0
        ]
    );
    assert_eq!(*frame.rows.block.cfl_index(), [25_500, 13 + (15 << 7), 0]);
    assert_eq!(
        *frame.rows.block.cfl_sign(),
        [
            20_000,
            21_000,
            22_000,
            23_000,
            24_000,
            25_000,
            26_000,
            11 + (12 << 7),
            0
        ]
    );
    assert_eq!(
        frame.rows.block.cfl_alpha()[4],
        [
            20_100,
            21_100,
            22_100,
            23_100,
            24_100,
            25_100,
            26_100,
            11 + (12 << 7),
            0
        ]
    );
    assert_eq!(*frame.rows.block.cfl_mhccp(), [26_000, 14 + (18 << 7), 0]);
    assert_eq!(
        frame.rows.block.cfl_mh_dir()[2],
        [20_000, 21_000, 22 + (15 << 7), 0]
    );
    assert_eq!(
        frame.rows.block.coeff.v_txb_skip()[3],
        [26_000, 14 + (18 << 7), 0]
    );
    assert_eq!(
        frame.rows.block.coeff.coeff_base()[2][3][1],
        [20_000, 21_000, 22_000, 9 + (15 << 7), 0]
    );
    assert_eq!(
        frame.rows.block.coeff.coeff_base_bob()[2][1],
        [20_000, 21_000, 9 + (15 << 7), 0]
    );
    assert_eq!(
        frame.rows.block.coeff.coeff_br_idtx()[2][3],
        [20_000, 21_000, 22_000, 9 + (15 << 7), 0]
    );
    assert_eq!(
        frame.rows.block.coeff.idtx_sign()[2][3],
        [20_000, 9 + (15 << 7), 0]
    );
    assert_eq!(
        frame.rows.mrl_index()[1],
        [20_000, 21_000, 22_000, 23 + (15 << 7), 0]
    );
    assert_eq!(frame.rows.mrl_sec_index()[2], [20_000, 21 + (15 << 7), 0]);
    assert_eq!(
        *frame.rows.block.cctx_type(),
        [
            20_000,
            21_000,
            22_000,
            23_000,
            24_000,
            25_000,
            26 + (15 << 7),
            0
        ]
    );
}

#[test]
fn output_reset_preserves_counts_and_reuses_the_destination_box() {
    let mut initial = FrameCdfSubset::from_defaults();
    initial.rows.do_split()[0][0] = [20_000, 7, 20];
    let expected = initial.clone();
    let mut output = FrameCdfSubset::from_defaults();
    let output_rows = std::ptr::from_ref(output.rows.as_ref());

    output.reset_output_from(&initial);

    assert_eq!(output, expected);
    assert_eq!(output.rows.do_split()[0][0], [20_000, 7, 20]);
    assert_eq!(std::ptr::from_ref(output.rows.as_ref()), output_rows);
}

#[test]
fn work_unit_boundary_applies_saved_and_frame_updates_transactionally() {
    let expected_frame = FrameCdfSubset::from_defaults();
    let mut boundary = TileCdfWorkUnitBoundary::new(
        CdfUpdateMode::Enabled,
        TileCdfSavePolicy {
            num_log2: 0,
            copy_cdf: true,
            avg_cdf: false,
        },
        Arc::new(FrameCdfSubset::from_defaults()),
    );
    boundary.tile_cdfs_mut().rows.do_split()[0][0] = [20_000, 7 + (20 << 7), 0];
    *boundary.tile_cdfs_mut().rows.block.y_mode_set() = [20_000, 21_000, 22_000, 9 + (20 << 7), 0];

    let frame_cdfs = boundary.frame_cdfs_shared();
    assert_eq!(frame_cdfs.rows, expected_frame.rows);

    let mut saved = None;
    SavedCdfSubset::apply_completed_tile(
        &mut saved,
        frame_cdfs.as_ref(),
        0,
        boundary.tile_cdfs(),
        boundary.save_policy(),
    );
    let saved_ref = saved.as_mut().unwrap();
    assert_eq!(saved_ref.rows.do_split()[0][0], [20_000, 7 + (20 << 7), 0]);
    assert_eq!(
        *saved_ref.rows.block.y_mode_set(),
        [20_000, 21_000, 22_000, 9 + (20 << 7), 0]
    );
    assert_eq!(frame_cdfs.rows, expected_frame.rows);

    let mut updated = FrameCdfSubset::frame_end_updated(frame_cdfs.as_ref(), saved);
    assert_eq!(updated.rows.do_split()[0][0], [20_000, 7 + (15 << 7), 0]);
    assert_eq!(
        *updated.rows.block.y_mode_set(),
        [20_000, 21_000, 22_000, 9 + (15 << 7), 0]
    );
    assert_eq!(frame_cdfs.rows, expected_frame.rows);

    let mut output = FrameCdfSubset::from_defaults();
    let output_rows = std::ptr::from_ref(output.rows.as_ref());
    let tile_rows = std::ptr::from_ref(boundary.tile_cdfs().rows.as_ref());
    assert!(output.transfer_saved_tile(&mut boundary));
    assert_eq!(output, updated);
    assert_eq!(std::ptr::from_ref(output.rows.as_ref()), tile_rows);
    assert_eq!(
        std::ptr::from_ref(boundary.tile_cdfs().rows.as_ref()),
        output_rows
    );
}

#[test]
fn eob_extra_selector_returns_the_row_of_the_bank_q_context() {
    for (q, expected) in DEFAULT_EOB_EXTRA_CDF.iter().enumerate() {
        let row = tile_for_q_context(q)
            .with_row_mut(TileCdfSelector::EobExtra, |row| row.to_vec())
            .unwrap();
        assert_eq!(row, expected.as_slice(), "eob_extra q-ctx {q}");
    }
}

#[test]
fn eob_extra_tile_copy_does_not_alias_the_frame() {
    let mut frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    *tile.rows.block.coeff.eob_extra() = [12_345, 0, 7];
    assert_eq!(*tile.rows.block.coeff.eob_extra(), [12_345, 0, 7]);
    assert_eq!(
        *frame.rows.block.coeff.eob_extra(),
        DEFAULT_EOB_EXTRA_CDF[0]
    );
}

fn assert_eob_pt_bank<const N: usize>(size: EobPtSize, expected: &[[[u16; N]; 3]; 4]) {
    for (q, expected_q) in expected.iter().enumerate() {
        let mut tile = tile_for_q_context(q);
        for (c, expected_qc) in expected_q.iter().enumerate() {
            let row = tile
                .with_row_mut(TileCdfSelector::EobPt { size, eob_ctx: c }, |row| {
                    row.to_vec()
                })
                .unwrap();
            assert_eq!(row, expected_qc.as_slice(), "eob_pt {size:?} q {q} ctx {c}");
        }
    }
}

#[test]
fn eob_pt_family_loads_defaults_and_selects_by_size_and_context() {
    assert_eob_pt_bank(EobPtSize::Pt16, &DEFAULT_EOB_PT_16_CDF);
    assert_eob_pt_bank(EobPtSize::Pt32, &DEFAULT_EOB_PT_32_CDF);
    assert_eob_pt_bank(EobPtSize::Pt64, &DEFAULT_EOB_PT_64_CDF);
    assert_eob_pt_bank(EobPtSize::Pt128, &DEFAULT_EOB_PT_128_CDF);
    assert_eob_pt_bank(EobPtSize::Pt256, &DEFAULT_EOB_PT_256_CDF);
    assert_eob_pt_bank(EobPtSize::Pt512, &DEFAULT_EOB_PT_512_CDF);
    assert_eob_pt_bank(EobPtSize::Pt1024, &DEFAULT_EOB_PT_1024_CDF);
}

#[test]
fn eob_pt_selector_rejects_out_of_range_contexts() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    assert_selector_out_of_range(
        &mut tile,
        TileCdfSelector::EobPt {
            size: EobPtSize::Pt1024,
            eob_ctx: 3,
        },
        TileCdfArray::EobPt,
        "eob_ctx",
        3,
        3,
    );
}

#[test]
fn eob_pt_tile_copy_does_not_alias_the_frame() {
    let mut frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    tile.rows.block.coeff.eob_pt_16()[2] = [10, 20, 30, 40, 50, 7];
    assert_eq!(
        tile.rows.block.coeff.eob_pt_16()[2],
        [10, 20, 30, 40, 50, 7]
    );
    assert_eq!(
        frame.rows.block.coeff.eob_pt_16()[2],
        DEFAULT_EOB_PT_16_CDF[0][2]
    );
}

#[test]
fn dc_sign_loads_defaults_and_selects_by_all_indices() {
    for (q, q_rows) in DEFAULT_DC_SIGN_CDF.iter().enumerate() {
        let mut tile = tile_for_q_context(q);
        for (p, p_rows) in q_rows.iter().enumerate() {
            for (g, g_rows) in p_rows.iter().enumerate() {
                for (c, expected) in g_rows.iter().enumerate() {
                    let row = tile
                        .with_row_mut(
                            TileCdfSelector::DcSign {
                                plane_type: p,
                                group: g,
                                ctx: c,
                            },
                            |row| row.to_vec(),
                        )
                        .unwrap();
                    assert_eq!(row, expected.as_slice(), "dc_sign q{q} p{p} g{g} c{c}");
                }
            }
        }
    }
}

#[test]
fn dc_sign_selector_rejects_out_of_range_indices() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    assert_selector_out_of_range(
        &mut tile,
        TileCdfSelector::DcSign {
            plane_type: 2,
            group: 0,
            ctx: 0,
        },
        TileCdfArray::DcSign,
        "plane_type",
        2,
        2,
    );
    assert_selector_out_of_range(
        &mut tile,
        TileCdfSelector::DcSign {
            plane_type: 0,
            group: 2,
            ctx: 0,
        },
        TileCdfArray::DcSign,
        "group",
        2,
        2,
    );
    assert_selector_out_of_range(
        &mut tile,
        TileCdfSelector::DcSign {
            plane_type: 0,
            group: 0,
            ctx: 3,
        },
        TileCdfArray::DcSign,
        "ctx",
        3,
        3,
    );
}

#[test]
fn dc_sign_tile_copy_does_not_alias_the_frame() {
    let mut frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    tile.rows.block.coeff.dc_sign()[1][0][1] = [111, 5, 9];
    assert_eq!(tile.rows.block.coeff.dc_sign()[1][0][1], [111, 5, 9]);
    assert_eq!(
        frame.rows.block.coeff.dc_sign()[1][0][1],
        DEFAULT_DC_SIGN_CDF[0][1][0][1]
    );
}

#[test]
fn txb_skip_plane_type_error_still_names_txb_skip() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    assert_selector_out_of_range(
        &mut tile,
        TileCdfSelector::TxbSkip {
            plane_type: 2,
            tx_size: 0,
            ctx: 0,
        },
        TileCdfArray::TxbSkip,
        "plane_type",
        2,
        2,
    );
}

#[test]
fn tx_partition_rows_load_defaults_and_report_selector_errors() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    assert_eq!(
        tile.with_row_mut(
            TileCdfSelector::TxDoPartition {
                fsc_mode: 0,
                is_inter: 0,
                txfm_split_group: 2,
            },
            |row| row.to_vec()
        )
        .unwrap(),
        DEFAULT_TX_DO_PARTITION_CDF[0][0][2].as_slice()
    );
    assert_eq!(
        tile.with_row_mut(
            TileCdfSelector::Tx2Or3PartitionType {
                fsc_mode: 1,
                is_inter: 0,
                ctx: 1,
            },
            |row| row.to_vec()
        )
        .unwrap(),
        DEFAULT_TX_2OR3_PARTITION_TYPE_CDF[1][0][1].as_slice()
    );
    assert_eq!(
        tile.with_row_mut(
            TileCdfSelector::TxPartitionType {
                fsc_mode: 0,
                is_inter: 1,
                ctx: 3,
                reduced: false,
            },
            |row| row.to_vec()
        )
        .unwrap(),
        DEFAULT_TX_PARTITION_TYPE_CDF[0][1][3].as_slice()
    );
    assert_eq!(
        tile.with_row_mut(
            TileCdfSelector::TxPartitionType {
                fsc_mode: 1,
                is_inter: 0,
                ctx: 4,
                reduced: true,
            },
            |row| row.to_vec()
        )
        .unwrap(),
        DEFAULT_TX_PARTITION_TYPE_REDUCED_CDF[1][0][4].as_slice()
    );
    assert_eq!(
        tile.with_row_mut(
            TileCdfSelector::FscMode {
                ctx: 2,
                bsize_group: 4,
            },
            |row| row.to_vec()
        )
        .unwrap(),
        DEFAULT_FSC_MODE_CDF[2][4].as_slice()
    );
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::MrlIndex { ctx: 2 }, |row| row.to_vec())
            .unwrap(),
        DEFAULT_MRL_INDEX_CDF[2].as_slice()
    );
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::MrlSecIndex { ctx: 1 }, |row| row.to_vec())
            .unwrap(),
        DEFAULT_MRL_SEC_INDEX_CDF[1].as_slice()
    );
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::MorphPred { ctx: 2 }, |row| row.to_vec())
            .unwrap(),
        DEFAULT_MORPH_PRED_CDF[2].as_slice()
    );
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::IntraTxTypeSet1 { tx_size_sqr: 2 }, |row| {
            row.to_vec()
        })
        .unwrap(),
        DEFAULT_INTRA_TX_TYPE_SET1_CDF[2].as_slice()
    );
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::IntraTxTypeSet2 { tx_size_sqr: 1 }, |row| {
            row.to_vec()
        })
        .unwrap(),
        DEFAULT_INTRA_TX_TYPE_SET2_CDF[1].as_slice()
    );
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::IntraTxTypeLong { tx_size_sqr: 3 }, |row| {
            row.to_vec()
        })
        .unwrap(),
        DEFAULT_INTRA_TX_TYPE_LONG_CDF[3].as_slice()
    );
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::IsLongSideDct { is_inter: 0 }, |row| row
            .to_vec())
            .unwrap(),
        DEFAULT_IS_LONG_SIDE_DCT_CDF[0].as_slice()
    );
    assert_eq!(
        tile.with_row_mut(
            TileCdfSelector::SecTxType {
                is_inter: 0,
                tx_size_sqr: 3,
            },
            |row| row.to_vec()
        )
        .unwrap(),
        DEFAULT_SEC_TX_TYPE_CDF[0][3].as_slice()
    );
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::MostProbableStxSet, |row| row.to_vec())
            .unwrap(),
        DEFAULT_MOST_PROBABLE_STX_SET_CDF.as_slice()
    );
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::MostProbableStxSetAdst, |row| row.to_vec())
            .unwrap(),
        DEFAULT_MOST_PROBABLE_STX_SET_ADST_CDF.as_slice()
    );
    assert_eq!(
        tile.with_row_mut(TileCdfSelector::CctxType, |row| row.to_vec())
            .unwrap(),
        DEFAULT_CCTX_TYPE_CDF.as_slice()
    );

    let error_cases = [
        (
            TileCdfSelector::TxDoPartition {
                fsc_mode: 2,
                is_inter: 0,
                txfm_split_group: 0,
            },
            TileCdfArray::TxDoPartition,
            "fsc_mode",
            2,
            2,
        ),
        (
            TileCdfSelector::TxPartitionType {
                fsc_mode: 0,
                is_inter: 0,
                ctx: 14,
                reduced: true,
            },
            TileCdfArray::TxPartitionTypeReduced,
            "ctx",
            14,
            14,
        ),
        (
            TileCdfSelector::FscMode {
                ctx: 4,
                bsize_group: 0,
            },
            TileCdfArray::FscMode,
            "ctx",
            4,
            4,
        ),
        (
            TileCdfSelector::MrlIndex { ctx: 3 },
            TileCdfArray::MrlIndex,
            "ctx",
            3,
            3,
        ),
        (
            TileCdfSelector::MrlSecIndex { ctx: 3 },
            TileCdfArray::MrlSecIndex,
            "ctx",
            3,
            3,
        ),
        (
            TileCdfSelector::MorphPred { ctx: 3 },
            TileCdfArray::MorphPred,
            "ctx",
            3,
            3,
        ),
        (
            TileCdfSelector::IntraTxTypeSet1 { tx_size_sqr: 3 },
            TileCdfArray::IntraTxTypeSet1,
            "tx_size_sqr",
            3,
            3,
        ),
        (
            TileCdfSelector::IntraTxTypeSet2 { tx_size_sqr: 3 },
            TileCdfArray::IntraTxTypeSet2,
            "tx_size_sqr",
            3,
            3,
        ),
        (
            TileCdfSelector::IntraTxTypeLong { tx_size_sqr: 4 },
            TileCdfArray::IntraTxTypeLong,
            "tx_size_sqr",
            4,
            4,
        ),
        (
            TileCdfSelector::IsLongSideDct { is_inter: 2 },
            TileCdfArray::IsLongSideDct,
            "is_inter",
            2,
            2,
        ),
        (
            TileCdfSelector::SecTxType {
                is_inter: 2,
                tx_size_sqr: 0,
            },
            TileCdfArray::SecTxType,
            "is_inter",
            2,
            2,
        ),
        (
            TileCdfSelector::SecTxType {
                is_inter: 0,
                tx_size_sqr: 5,
            },
            TileCdfArray::SecTxType,
            "tx_size_sqr",
            5,
            5,
        ),
        (
            TileCdfSelector::FscMode {
                ctx: 0,
                bsize_group: 6,
            },
            TileCdfArray::FscMode,
            "bsize_group",
            6,
            6,
        ),
    ];
    for (selector, array, index_name, actual, max_exclusive) in error_cases {
        assert_selector_out_of_range(
            &mut tile,
            selector,
            array,
            index_name,
            actual,
            max_exclusive,
        );
    }
}

#[test]
fn coeff_base_rows_load_defaults_and_select_by_family() {
    let cases: &[(usize, TileCdfSelector, &[u16])] = &[
        (
            1,
            coeff(CoeffCdfSelector::Base {
                tx_size: 2,
                ctx: 3,
                tcq_ctx: 1,
            }),
            DEFAULT_COEFF_BASE_CDF[1][2][3][1].as_slice(),
        ),
        (
            2,
            coeff(CoeffCdfSelector::BasePh { ctx: 4 }),
            DEFAULT_COEFF_BASE_PH_CDF[2][4].as_slice(),
        ),
        (
            2,
            coeff(CoeffCdfSelector::BaseUv { ctx: 11 }),
            DEFAULT_COEFF_BASE_UV_CDF[2][11].as_slice(),
        ),
        (
            3,
            coeff(CoeffCdfSelector::BaseLf {
                tx_size: 4,
                ctx: 32,
                tcq_ctx: 0,
            }),
            DEFAULT_COEFF_BASE_LF_CDF[3][4][32][0].as_slice(),
        ),
        (
            0,
            coeff(CoeffCdfSelector::BaseLfUv { ctx: 11 }),
            DEFAULT_COEFF_BASE_LF_UV_CDF[0][11].as_slice(),
        ),
        (
            1,
            coeff(CoeffCdfSelector::BaseEob { tx_size: 2, ctx: 3 }),
            DEFAULT_COEFF_BASE_EOB_CDF[1][2][3].as_slice(),
        ),
        (
            2,
            coeff(CoeffCdfSelector::BaseEobUv { ctx: 3 }),
            DEFAULT_COEFF_BASE_EOB_UV_CDF[2][3].as_slice(),
        ),
        (
            1,
            coeff(CoeffCdfSelector::BaseBob {
                tx_size_ctx: 2,
                ctx: 1,
            }),
            DEFAULT_COEFF_BASE_BOB_CDF[1][2][1].as_slice(),
        ),
        (
            3,
            coeff(CoeffCdfSelector::BaseIdtx {
                tx_size_ctx: 2,
                ctx: 6,
            }),
            DEFAULT_COEFF_BASE_IDTX_CDF[3][2][6].as_slice(),
        ),
        (
            3,
            coeff(CoeffCdfSelector::BaseLfEob { tx_size: 4, ctx: 3 }),
            DEFAULT_COEFF_BASE_LF_EOB_CDF[3][4][3].as_slice(),
        ),
        (
            1,
            coeff(CoeffCdfSelector::BaseLfEobUv { ctx: 3 }),
            DEFAULT_COEFF_BASE_LF_EOB_UV_CDF[1][3].as_slice(),
        ),
        (
            2,
            coeff(CoeffCdfSelector::Br { ctx: 6 }),
            DEFAULT_COEFF_BR_CDF[2][6].as_slice(),
        ),
        (
            3,
            coeff(CoeffCdfSelector::BrUv { ctx: 3 }),
            DEFAULT_COEFF_BR_UV_CDF[3][3].as_slice(),
        ),
        (
            1,
            coeff(CoeffCdfSelector::BrLf { ctx: 13 }),
            DEFAULT_COEFF_BR_LF_CDF[1][13].as_slice(),
        ),
        (
            2,
            coeff(CoeffCdfSelector::BrIdtx {
                tx_size_ctx: 1,
                ctx: 6,
            }),
            DEFAULT_COEFF_BR_IDTX_CDF[2][1][6].as_slice(),
        ),
        (
            0,
            coeff(CoeffCdfSelector::IdtxSign {
                tx_size_ctx: 2,
                ctx: 8,
            }),
            DEFAULT_IDTX_SIGN_CDF[0][2][8].as_slice(),
        ),
    ];

    for (q, selector, expected) in cases {
        assert_eq!(
            tile_for_q_context(*q)
                .with_row_mut(*selector, |row| row.to_vec())
                .unwrap(),
            *expected,
            "{selector:?}"
        );
    }
}

#[test]
fn coeff_base_selectors_reject_out_of_range_axes() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();

    let error_cases = [
        (
            coeff(CoeffCdfSelector::BaseLfEob { tx_size: 5, ctx: 0 }),
            TileCdfArray::CoeffBaseLfEob,
            "tx_size",
            5,
            5,
        ),
        (
            coeff(CoeffCdfSelector::BasePh { ctx: 5 }),
            TileCdfArray::CoeffBasePh,
            "ctx",
            5,
            5,
        ),
        (
            coeff(CoeffCdfSelector::BaseBob {
                tx_size_ctx: 3,
                ctx: 0,
            }),
            TileCdfArray::CoeffBaseBob,
            "tx_size_ctx",
            3,
            3,
        ),
        (
            coeff(CoeffCdfSelector::BaseBob {
                tx_size_ctx: 0,
                ctx: 3,
            }),
            TileCdfArray::CoeffBaseBob,
            "ctx",
            3,
            3,
        ),
        (
            coeff(CoeffCdfSelector::BaseIdtx {
                tx_size_ctx: 0,
                ctx: 7,
            }),
            TileCdfArray::CoeffBaseIdtx,
            "ctx",
            7,
            7,
        ),
        (
            coeff(CoeffCdfSelector::BaseUv { ctx: 12 }),
            TileCdfArray::CoeffBaseUv,
            "ctx",
            12,
            12,
        ),
        (
            coeff(CoeffCdfSelector::Base {
                tx_size: 0,
                ctx: 0,
                tcq_ctx: 2,
            }),
            TileCdfArray::CoeffBase,
            "tcq_ctx",
            2,
            2,
        ),
        (
            coeff(CoeffCdfSelector::BrLf { ctx: 14 }),
            TileCdfArray::CoeffBrLf,
            "ctx",
            14,
            14,
        ),
        (
            coeff(CoeffCdfSelector::BrIdtx {
                tx_size_ctx: 0,
                ctx: 7,
            }),
            TileCdfArray::CoeffBrIdtx,
            "ctx",
            7,
            7,
        ),
        (
            coeff(CoeffCdfSelector::IdtxSign {
                tx_size_ctx: 0,
                ctx: 9,
            }),
            TileCdfArray::IdtxSign,
            "ctx",
            9,
            9,
        ),
    ];
    for (selector, array, index_name, actual, max_exclusive) in error_cases {
        assert_selector_out_of_range(
            &mut tile,
            selector,
            array,
            index_name,
            actual,
            max_exclusive,
        );
    }
}

#[test]
fn coeff_base_tile_copy_does_not_alias_the_frame() {
    let mut frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();

    tile.rows.block.coeff.coeff_base()[2][3][1] = [12_000, 13_000, 14_000, 7, 9];
    tile.rows.block.coeff.coeff_base_ph()[4] = [12_000, 13_000, 14_000, 8, 10];
    tile.rows.block.coeff.coeff_base_lf_uv()[11] = [11_000, 12_000, 13_000, 14_000, 15_000, 5, 8];
    tile.rows.block.coeff.coeff_br_lf()[13] = [15_000, 16_000, 17_000, 6, 12];
    tile.rows.block.coeff.coeff_base_bob()[2][1] = [12_000, 13_000, 8, 10];
    tile.rows.block.coeff.coeff_base_idtx()[2][6] = [12_000, 13_000, 14_000, 8, 10];
    tile.rows.block.coeff.coeff_br_idtx()[1][6] = [12_000, 13_000, 14_000, 8, 10];
    tile.rows.block.coeff.idtx_sign()[2][8] = [12_000, 8, 10];

    assert_eq!(
        frame.rows.block.coeff.coeff_base()[2][3][1],
        DEFAULT_COEFF_BASE_CDF[0][2][3][1]
    );
    assert_eq!(
        frame.rows.block.coeff.coeff_base_ph()[4],
        DEFAULT_COEFF_BASE_PH_CDF[0][4]
    );
    assert_eq!(
        frame.rows.block.coeff.coeff_base_lf_uv()[11],
        DEFAULT_COEFF_BASE_LF_UV_CDF[0][11]
    );
    assert_eq!(
        frame.rows.block.coeff.coeff_br_lf()[13],
        DEFAULT_COEFF_BR_LF_CDF[0][13]
    );
    assert_eq!(
        frame.rows.block.coeff.coeff_base_bob()[2][1],
        DEFAULT_COEFF_BASE_BOB_CDF[0][2][1]
    );
    assert_eq!(
        frame.rows.block.coeff.coeff_base_idtx()[2][6],
        DEFAULT_COEFF_BASE_IDTX_CDF[0][2][6]
    );
    assert_eq!(
        frame.rows.block.coeff.coeff_br_idtx()[1][6],
        DEFAULT_COEFF_BR_IDTX_CDF[0][1][6]
    );
    assert_eq!(
        frame.rows.block.coeff.idtx_sign()[2][8],
        DEFAULT_IDTX_SIGN_CDF[0][2][8]
    );
}

#[test]
fn coeff_base_row_hands_off_to_symbol_decoder_update_mode() {
    let frame = FrameCdfSubset::from_defaults();
    let selectors = [
        coeff(CoeffCdfSelector::BasePh { ctx: 3 }),
        coeff(CoeffCdfSelector::BaseIdtx {
            tx_size_ctx: 2,
            ctx: 3,
        }),
        coeff(CoeffCdfSelector::IdtxSign {
            tx_size_ctx: 2,
            ctx: 3,
        }),
    ];
    let payload = [0x80, 0x00];

    for selector in selectors {
        let mut tile = frame.tile_copy();
        let before = tile.with_row_mut(selector, |row| row.to_vec()).unwrap();
        let mut symbol = SymbolDecoder::with_base_and_config(
            &payload,
            ByteOffset::new(0),
            SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled),
        )
        .unwrap();
        let consumed_before = symbol.consumed_bits();

        tile.read_block_symbol_trace(selector, &mut symbol).unwrap();

        assert_ne!(
            tile.with_row_mut(selector, |row| row.to_vec()).unwrap(),
            before.as_slice(),
            "{selector:?}"
        );
        assert_ne!(symbol.consumed_bits(), consumed_before, "{selector:?}");
    }
}

#[test]
fn frame_cdf_reset_preserves_rows_backing() {
    let source = FrameCdfSubset::default_for_base_q(255);
    let mut reused = FrameCdfSubset::from_defaults();
    let rows = std::ptr::from_ref(reused.rows.as_ref());

    reused.reset_from(&source);

    assert_eq!(std::ptr::from_ref(reused.rows.as_ref()), rows);
    assert_eq!(reused, source);

    reused.reset_to_defaults(0);

    assert_eq!(std::ptr::from_ref(reused.rows.as_ref()), rows);
    assert_eq!(reused, FrameCdfSubset::from_defaults());

    reused.reset_to_defaults(255);

    assert_eq!(reused, source);
}
