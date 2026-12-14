// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::block_rows::*;
use super::*;
use CoeffCdfSelector as C;
use TileCdfArray as A;
use TileCdfSelector as S;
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

const Q_CONTEXT_BASE_Q_IDX: [u32; 4] = [0, 91, 141, 191];
const COPY_POLICY: TileCdfSavePolicy = TileCdfSavePolicy {
    num_log2: 0,
    copy_cdf: true,
    avg_cdf: false,
};

fn tile_for_q_context(q: usize) -> TileCdfSubset {
    FrameCdfSubset::default_for_base_q(Q_CONTEXT_BASE_Q_IDX[q]).tile_copy()
}

fn read_row(tile: &mut TileCdfSubset, sel: S) -> Vec<u16> {
    tile.with_row_mut(sel, |row| row.to_vec()).unwrap()
}

fn assert_row(tile: &mut TileCdfSubset, sel: S, expected: &[u16]) {
    assert_eq!(read_row(tile, sel), expected, "{sel:?}");
}

fn assert_rows_1d<const N: usize>(
    tile: &mut TileCdfSubset,
    rows: &[[u16; N]],
    sel: impl Fn(usize) -> S,
) {
    for (i, expected) in rows.iter().enumerate() {
        assert_row(tile, sel(i), expected.as_slice());
    }
}

fn assert_oob(tile: &mut TileCdfSubset, cases: &[(S, A, &'static str, usize)]) {
    for &(sel, array, axis, bound) in cases {
        match tile.with_row_mut(sel, |row| row.to_vec()).unwrap_err() {
            TileCdfError::SelectorOutOfRange {
                array: got_a,
                index_name,
                actual,
                max_exclusive,
            } => assert_eq!(
                (
                    got_a,
                    index_name.as_str(),
                    actual as usize,
                    max_exclusive as usize
                ),
                (array, axis, bound, bound),
                "{sel:?}"
            ),
            other => panic!("expected SelectorOutOfRange for {sel:?}, got {other:?}"),
        }
    }
}

fn sym(payload: &[u8], mode: CdfUpdateMode) -> SymbolDecoder<'_> {
    SymbolDecoder::with_base_and_config(
        payload,
        ByteOffset::new(0),
        SymbolDecoderConfig::new().with_cdf_update_mode(mode),
    )
    .unwrap()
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

#[test]
fn tile_cdf_error_stays_compact() {
    assert!(core::mem::size_of::<TileCdfError>() <= 16);
}

#[test]
fn flex_restoration_type_selector_loads_defaults_and_checks_tool_and_plane() {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    for (tool, planes) in DEFAULT_FLEX_RESTORATION_TYPE_CDF.iter().enumerate() {
        assert_rows_1d(&mut tile, planes, |plane| S::FlexRestorationType {
            tool,
            plane,
        });
    }
    assert_oob(
        &mut tile,
        &[
            (
                S::FlexRestorationType { tool: 3, plane: 0 },
                A::FlexRestorationType,
                "tool",
                3,
            ),
            (
                S::FlexRestorationType { tool: 0, plane: 3 },
                A::FlexRestorationType,
                "plane",
                3,
            ),
        ],
    );
}

#[test]
fn frame_cdf_subset_blends_saved_rows() {
    let (mut frame, mut saved) = (
        FrameCdfSubset::from_defaults(),
        FrameCdfSubset::from_defaults(),
    );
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

    let (orig_dq, saved_dq) = (*frame.rows.delta_q(), *saved.rows.delta_q());
    let (orig_tip, saved_tip) = (
        frame.rows.block.tip_mode()[1],
        saved.rows.block.tip_mode()[1],
    );
    frame.blend_from_saved(&saved);

    for i in 0..DELTA_Q_CDF_ROW_LEN - 2 {
        assert_eq!(
            frame.rows.delta_q()[i],
            expected_blend_prob(orig_dq[i], saved_dq[i])
        );
    }
    assert_eq!(
        frame.rows.delta_q()[DELTA_Q_CDF_ROW_LEN - 2..],
        [30 + (expected_blend_count(12, 28) << CDF_COUNT_SHIFT), 0]
    );
    assert_eq!(
        frame.rows.block.tip_mode()[1],
        [
            expected_blend_prob(orig_tip[0], saved_tip[0]),
            28 + (expected_blend_count(9, 32) << CDF_COUNT_SHIFT),
            0
        ]
    );
}

#[test]
fn default_bank_holds_the_coefficient_rows_of_its_q_context() {
    for (q, base_q_idx) in Q_CONTEXT_BASE_Q_IDX.into_iter().enumerate() {
        let mut frame = FrameCdfSubset::default_for_base_q(base_q_idx);
        let b = &mut frame.rows.block;
        assert_eq!(*b.coeff.txb_skip(), DEFAULT_TXB_SKIP_CDF[q]);
        assert_eq!(*b.coeff.dc_sign(), DEFAULT_DC_SIGN_CDF[q]);
        assert_eq!(*b.coeff.eob_pt_1024(), DEFAULT_EOB_PT_1024_CDF[q]);
        assert_eq!(*b.coeff.coeff_base(), DEFAULT_COEFF_BASE_CDF[q]);
        assert_eq!(*b.coeff.idtx_sign(), DEFAULT_IDTX_SIGN_CDF[q]);
        assert_eq!(*b.y_mode_set(), DEFAULT_Y_MODE_SET_CDF);
    }
}

#[test]
fn frame_cdf_subset_copies_generated_defaults_without_aliasing() {
    let mut frame = FrameCdfSubset::from_defaults();
    let r = &mut frame.rows;
    assert_eq!(*r.do_split(), DEFAULT_DO_SPLIT_CDF);
    assert_eq!(*r.do_ext_partition(), DEFAULT_DO_EXT_PARTITION_CDF);
    assert_eq!(*r.do_square_split(), DEFAULT_DO_SQUARE_SPLIT_CDF);
    assert_eq!(*r.rect_type(), DEFAULT_RECT_TYPE_CDF);
    assert_eq!(
        *r.do_uneven_4way_partition(),
        DEFAULT_DO_UNEVEN_4WAY_PARTITION_CDF
    );
    assert_eq!(*r.tx_do_partition(), DEFAULT_TX_DO_PARTITION_CDF);
    assert_eq!(
        *r.tx_2or3_partition_type(),
        DEFAULT_TX_2OR3_PARTITION_TYPE_CDF
    );
    assert_eq!(*r.tx_partition_type(), DEFAULT_TX_PARTITION_TYPE_CDF);
    assert_eq!(
        *r.tx_partition_type_reduced(),
        DEFAULT_TX_PARTITION_TYPE_REDUCED_CDF
    );
    assert_eq!(
        *r.lossless_inter_tx_type(),
        DEFAULT_LOSSLESS_INTER_TX_TYPE_CDF
    );
    assert_eq!(*r.delta_q(), DEFAULT_DELTA_Q_CDF);
    assert_eq!(*r.morph_pred(), DEFAULT_MORPH_PRED_CDF);
    assert_eq!(*r.fsc_mode(), DEFAULT_FSC_MODE_CDF);
    assert_eq!(*r.mrl_index(), DEFAULT_MRL_INDEX_CDF);
    assert_eq!(*r.mrl_sec_index(), DEFAULT_MRL_SEC_INDEX_CDF);
    let b = &mut r.block;
    assert_eq!(*b.y_mode_set(), DEFAULT_Y_MODE_SET_CDF);
    assert_eq!(*b.y_mode_index(), DEFAULT_Y_MODE_INDEX_CDF);
    assert_eq!(*b.coeff.txb_skip(), DEFAULT_TXB_SKIP_CDF[0]);
    assert_eq!(*b.intra_tx_type_set1(), DEFAULT_INTRA_TX_TYPE_SET1_CDF);
    assert_eq!(*b.intra_tx_type_set2(), DEFAULT_INTRA_TX_TYPE_SET2_CDF);
    assert_eq!(*b.intra_tx_type_long(), DEFAULT_INTRA_TX_TYPE_LONG_CDF);
    assert_eq!(*b.is_long_side_dct(), DEFAULT_IS_LONG_SIDE_DCT_CDF);
    assert_eq!(*b.sec_tx_type(), DEFAULT_SEC_TX_TYPE_CDF);
    assert_eq!(
        *b.most_probable_stx_set(),
        DEFAULT_MOST_PROBABLE_STX_SET_CDF
    );
    assert_eq!(
        *b.most_probable_stx_set_adst(),
        DEFAULT_MOST_PROBABLE_STX_SET_ADST_CDF
    );
    assert_eq!(*b.cctx_type(), DEFAULT_CCTX_TYPE_CDF);
    assert_eq!(
        *b.uv_mode_cfl_not_allowed(),
        DEFAULT_UV_MODE_CFL_NOT_ALLOWED_CDF
    );
    assert_eq!(*b.is_cfl(), DEFAULT_IS_CFL_CDF);
    assert_eq!(*b.cfl_index(), DEFAULT_CFL_INDEX_CDF);
    assert_eq!(*b.cfl_sign(), DEFAULT_CFL_SIGN_CDF);
    assert_eq!(*b.cfl_alpha(), DEFAULT_CFL_ALPHA_CDF);
    assert_eq!(*b.cfl_mhccp(), DEFAULT_CFL_MHCCP_CDF);
    assert_eq!(*b.cfl_mh_dir(), DEFAULT_CFL_MH_DIR_CDF);
    assert_eq!(*b.use_dip(), DEFAULT_USE_DIP_CDF);
    assert_eq!(*b.dip_mode(), DEFAULT_DIP_MODE_CDF);
    assert_eq!(*b.palette_y_mode(), DEFAULT_PALETTE_Y_MODE_CDF);
    assert_eq!(*b.coeff.v_txb_skip(), DEFAULT_V_TXB_SKIP_CDF[0]);
    assert_eq!(*b.coeff.eob_extra(), DEFAULT_EOB_EXTRA_CDF[0]);
    assert_eq!(*b.comp_mode(), DEFAULT_COMP_MODE_CDF);
    assert_eq!(*b.is_joint(), DEFAULT_IS_JOINT_CDF);
    assert_eq!(
        *b.compound_mode_non_joint(),
        DEFAULT_COMPOUND_MODE_NON_JOINT_CDF
    );
    assert_eq!(*b.compound_type(), DEFAULT_COMPOUND_TYPE_CDF);
    assert_eq!(*b.comp_group_idx(), DEFAULT_COMP_GROUP_IDX_CDF);
    assert_eq!(*b.cwp_idx(), DEFAULT_CWP_IDX_CDF);
    assert_eq!(*b.comp_ref0(), DEFAULT_COMP_REF0_CDF);
    assert_eq!(*b.comp_ref1(), DEFAULT_COMP_REF1_CDF);
    assert_eq!(*b.tip_mode(), DEFAULT_TIP_MODE_CDF);
    assert_eq!(*b.tip_pred_mode(), DEFAULT_TIP_PRED_MODE_CDF);
    assert_eq!(*b.tip_drl_mode(), DEFAULT_TIP_DRL_MODE_CDF);
    assert_eq!(*b.use_wiener_ns(), DEFAULT_USE_WIENER_NS_CDF);
    assert_eq!(*b.use_pc_wiener(), DEFAULT_USE_PC_WIENER_CDF);
    assert_eq!(
        *b.flex_restoration_type(),
        DEFAULT_FLEX_RESTORATION_TYPE_CDF
    );
    assert_eq!(*b.wiener_ns_length(), DEFAULT_WIENER_NS_LENGTH_CDF);
    assert_eq!(*b.wiener_ns_uv_sym(), DEFAULT_WIENER_NS_UV_SYM_CDF);
    assert_eq!(*b.wiener_ns_base(), DEFAULT_WIENER_NS_BASE_CDF);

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
    for (sel, orig) in [
        (
            S::DoSplit {
                plane_start: 0,
                ctx: 0,
            },
            DEFAULT_DO_SPLIT_CDF[0][0].as_slice(),
        ),
        (
            S::DoExtPartition {
                plane_start: 0,
                ctx: 4,
            },
            DEFAULT_DO_EXT_PARTITION_CDF[0][4].as_slice(),
        ),
        (
            S::RectType {
                plane_start: 1,
                ctx: 63,
            },
            DEFAULT_RECT_TYPE_CDF[1][63].as_slice(),
        ),
        (
            S::DoUneven4WayPartition {
                plane_start: 0,
                ctx: 8,
            },
            DEFAULT_DO_UNEVEN_4WAY_PARTITION_CDF[0][8].as_slice(),
        ),
    ] {
        assert_ne!(read_row(&mut tile, sel), orig);
    }
}

#[test]
fn cfl_cdf_selectors_match_generated_defaults_and_check_bounds() {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    assert_row(&mut tile, S::CflIndex, &DEFAULT_CFL_INDEX_CDF);
    assert_row(&mut tile, S::CflSign, &DEFAULT_CFL_SIGN_CDF);
    assert_rows_1d(&mut tile, &DEFAULT_CFL_ALPHA_CDF, |ctx| S::CflAlpha { ctx });
    assert_row(&mut tile, S::CflMhccp, &DEFAULT_CFL_MHCCP_CDF);
    assert_rows_1d(&mut tile, &DEFAULT_CFL_MH_DIR_CDF, |size_group| {
        S::CflMhDir { size_group }
    });
    assert_row(&mut tile, S::PaletteYMode, &DEFAULT_PALETTE_Y_MODE_CDF);
    assert_oob(
        &mut tile,
        &[
            (S::CflAlpha { ctx: 6 }, A::CflAlpha, "ctx", 6),
            (S::CflMhDir { size_group: 4 }, A::CflMhDir, "size_group", 4),
        ],
    );
}

#[test]
fn dip_cdf_selectors_match_generated_defaults_and_check_bounds() {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    assert_rows_1d(&mut tile, &DEFAULT_USE_DIP_CDF, |ctx| S::UseDip { ctx });
    assert_row(&mut tile, S::DipMode, &DEFAULT_DIP_MODE_CDF);
    assert_oob(&mut tile, &[(S::UseDip { ctx: 3 }, A::UseDip, "ctx", 3)]);
}

#[test]
fn compound_inter_cdf_selectors_load_defaults_and_bound_contexts() {
    let mut frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();

    assert_rows_1d(&mut tile, &DEFAULT_COMP_MODE_CDF, |ctx| S::CompMode { ctx });
    assert_rows_1d(&mut tile, &DEFAULT_IS_JOINT_CDF, |ctx| S::IsJoint { ctx });
    assert_row(&mut tile, S::JmvdScaleMode, &DEFAULT_JMVD_SCALE_MODE_CDF);
    assert_row(
        &mut tile,
        S::JmvdAdaptiveScaleMode,
        &DEFAULT_JMVD_ADAPTIVE_SCALE_MODE_CDF,
    );
    assert_rows_1d(&mut tile, &DEFAULT_COMPOUND_MODE_NON_JOINT_CDF, |ctx| {
        S::CompoundModeNonJoint { ctx }
    });
    assert_row(&mut tile, S::CompoundType, &DEFAULT_COMPOUND_TYPE_CDF);
    assert_rows_1d(&mut tile, &DEFAULT_COMP_GROUP_IDX_CDF, |ctx| {
        S::CompGroupIdx { ctx }
    });
    assert_rows_1d(&mut tile, &DEFAULT_CWP_IDX_CDF, |idx| S::CwpIdx { idx });
    assert_rows_1d(&mut tile, &DEFAULT_USE_OPTFLOW_CDF, |ctx| S::UseOptflow {
        ctx,
    });
    for (ctx, rows) in DEFAULT_COMP_REF0_CDF.iter().enumerate() {
        assert_rows_1d(&mut tile, rows, |ref_idx| S::CompRef0 { ctx, ref_idx });
    }
    for (ctx, banks) in DEFAULT_COMP_REF1_CDF.iter().enumerate() {
        for (bit_type, rows) in banks.iter().enumerate() {
            assert_rows_1d(&mut tile, rows, |ref_idx| S::CompRef1 {
                ctx,
                bit_type,
                ref_idx,
            });
        }
    }
    assert_rows_1d(&mut tile, &DEFAULT_TIP_MODE_CDF, |ctx| S::TipMode { ctx });
    assert_rows_1d(&mut tile, &DEFAULT_SKIP_DRL_MODE_CDF, |idx| {
        S::SkipDrlMode { idx }
    });
    assert_row(&mut tile, S::TipPredMode, &DEFAULT_TIP_PRED_MODE_CDF);
    assert_rows_1d(&mut tile, &DEFAULT_TIP_DRL_MODE_CDF, |idx| S::TipDrlMode {
        idx,
    });
    assert_rows_1d(&mut tile, &DEFAULT_SKIP_MODE_CDF, |ctx| S::SkipMode { ctx });

    tile.with_row_mut(S::CompMode { ctx: 0 }, |row| row[0] = 12_345)
        .unwrap();
    assert_eq!(frame.rows.block.comp_mode()[0], DEFAULT_COMP_MODE_CDF[0]);

    assert_oob(
        &mut tile,
        &[
            (S::CompMode { ctx: 5 }, A::CompMode, "ctx", 5),
            (S::IsJoint { ctx: 2 }, A::IsJoint, "ctx", 2),
            (
                S::CompoundModeNonJoint { ctx: 5 },
                A::CompoundModeNonJoint,
                "ctx",
                5,
            ),
            (S::CompGroupIdx { ctx: 12 }, A::CompGroupIdx, "ctx", 12),
            (S::CwpIdx { idx: 4 }, A::CwpIdx, "idx", 4),
            (S::CompRef0 { ctx: 3, ref_idx: 0 }, A::CompRef0, "ctx", 3),
            (
                S::CompRef1 {
                    ctx: 3,
                    bit_type: 0,
                    ref_idx: 0,
                },
                A::CompRef1,
                "ctx",
                3,
            ),
            (S::SkipDrlMode { idx: 3 }, A::SkipDrlMode, "idx", 3),
            (S::TipDrlMode { idx: 3 }, A::TipDrlMode, "idx", 3),
            (S::TipMode { ctx: 3 }, A::TipMode, "ctx", 3),
            (S::SkipMode { ctx: 3 }, A::SkipMode, "ctx", 3),
        ],
    );
}

#[test]
fn selector_returns_rows_and_bounds_errors() {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let row = read_row(
        &mut tile,
        S::DoSplit {
            plane_start: 0,
            ctx: 0,
        },
    );
    assert_eq!(
        (row.as_slice(), row.len()),
        (DEFAULT_DO_SPLIT_CDF[0][0].as_slice(), CDF_ROW_LEN)
    );
    for (sel, exp) in [
        (
            S::DoExtPartition {
                plane_start: 1,
                ctx: 63,
            },
            DEFAULT_DO_EXT_PARTITION_CDF[1][63].as_slice(),
        ),
        (
            S::DoUneven4WayPartition {
                plane_start: 1,
                ctx: 63,
            },
            DEFAULT_DO_UNEVEN_4WAY_PARTITION_CDF[1][63].as_slice(),
        ),
        (
            S::RectType {
                plane_start: 1,
                ctx: 63,
            },
            DEFAULT_RECT_TYPE_CDF[1][63].as_slice(),
        ),
        (
            S::DoSquareSplit {
                plane_start: 0,
                ctx: 0,
            },
            DEFAULT_DO_SQUARE_SPLIT_CDF[0][0].as_slice(),
        ),
        (
            S::LosslessInterTxType,
            DEFAULT_LOSSLESS_INTER_TX_TYPE_CDF.as_slice(),
        ),
    ] {
        assert_row(&mut tile, sel, exp);
    }
    assert_oob(
        &mut tile,
        &[
            (
                S::DoSquareSplit {
                    plane_start: 1,
                    ctx: 0,
                },
                A::DoSquareSplit,
                "plane_start",
                1,
            ),
            (
                S::DoSplit {
                    plane_start: 0,
                    ctx: 64,
                },
                A::DoSplit,
                "ctx",
                64,
            ),
            (
                S::DoExtPartition {
                    plane_start: 2,
                    ctx: 0,
                },
                A::DoExtPartition,
                "plane_start",
                2,
            ),
            (
                S::RectType {
                    plane_start: 2,
                    ctx: 0,
                },
                A::RectType,
                "plane_start",
                2,
            ),
            (
                S::RectType {
                    plane_start: 0,
                    ctx: 64,
                },
                A::RectType,
                "ctx",
                64,
            ),
            (
                S::DoUneven4WayPartition {
                    plane_start: 0,
                    ctx: 64,
                },
                A::DoUneven4WayPartition,
                "ctx",
                64,
            ),
        ],
    );
}

#[test]
fn selected_row_hands_off_to_symbol_decoder_update_modes() {
    let frame = FrameCdfSubset::from_defaults();
    let payload = [0x80, 0x00];
    for sel in [
        S::DoSplit {
            plane_start: 0,
            ctx: 0,
        },
        S::DoExtPartition {
            plane_start: 0,
            ctx: 4,
        },
        S::DoSquareSplit {
            plane_start: 0,
            ctx: 0,
        },
        S::RectType {
            plane_start: 0,
            ctx: 4,
        },
        S::DoUneven4WayPartition {
            plane_start: 0,
            ctx: 8,
        },
    ] {
        for (mode, should_change) in [
            (CdfUpdateMode::Enabled, true),
            (CdfUpdateMode::Disabled, false),
        ] {
            let mut tile = frame.tile_copy();
            let before = read_row(&mut tile, sel);
            tile.read_partition_entry_symbol(sel, &mut sym(&payload, mode))
                .unwrap();
            assert_eq!(read_row(&mut tile, sel) != before, should_change);
        }
    }
}

#[test]
fn cdf_save_policy_matches_spec() {
    let p = |c, r, p, a, u, t| tile_cdf_save_policy(TileCdfPolicyInput::new(c, r, p, a, u), t);
    let single = p(1, 1, false, false, 0, 0).unwrap();
    assert_eq!(
        (single.num_log2, single.copy_cdf, single.avg_cdf),
        (0, true, false)
    );
    let avg = p(2, 2, true, true, 0, 2).unwrap();
    assert_eq!((avg.num_log2, avg.avg_cdf, avg.copy_cdf), (2, true, false));
    let not_avg = p(16, 1, true, true, 0, 8).unwrap();
    assert_eq!((not_avg.num_log2, not_avg.avg_cdf), (3, false));
    assert!(p(2, 2, false, false, 3, 3).unwrap().copy_cdf);
    assert!(matches!(
        p(u32::MAX, 2, false, false, 0, 0),
        Err(TileCdfError::TileCountOverflow { .. })
    ));
    assert!(matches!(
        p(2, 2, false, false, 4, 0),
        Err(TileCdfError::ContextUpdateTileOutOfRange { .. })
    ));
}

fn tile_with_updated_rows(frame: &FrameCdfSubset, chroma_count: u16) -> TileCdfSubset {
    let mut tile = frame.tile_copy();
    let chroma_row = [
        20_000,
        21_000,
        22_000,
        23_000,
        24_000,
        25_000,
        26_000,
        11 + (chroma_count << 7),
        0,
    ];
    let r = &mut tile.rows;
    r.do_ext_partition()[0][4] = [22_000, 5 + (8 << 7), 0];
    r.do_square_split()[0][0] = [21_000, 6 + (2 << 7), 0];
    r.rect_type()[1][63] = [24_000, 3 + (16 << 7), 0];
    r.do_uneven_4way_partition()[0][8] = [23_000, 4 + (12 << 7), 0];
    r.mrl_index()[1] = [20_000, 21_000, 22_000, 23 + (20 << 7), 0];
    r.mrl_sec_index()[2] = [20_000, 21 + (20 << 7), 0];
    let b = &mut r.block;
    b.y_mode_index()[0] = [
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
    b.y_mode_offset()[0] = [20_000, 21_000, 22_000, 23_000, 24_000, 11 + (12 << 7), 0];
    *b.jmvd_scale_mode() = [20_000, 21_000, 22_000, 23_000, 11 + (12 << 7), 0];
    *b.jmvd_adaptive_scale_mode() = [20_000, 21_000, 11 + (12 << 7), 0];
    b.use_optflow()[0] = [25_000, 31 + (12 << 7), 0];
    b.coeff.txb_skip()[0][0][0] = [25_000, 13 + (20 << 7), 0];
    b.uv_mode_cfl_not_allowed()[0] = chroma_row;
    *b.cfl_index() = [25_500, 13 + (20 << 7), 0];
    *b.cfl_sign() = chroma_row;
    b.cfl_alpha()[4] = [
        20_100,
        21_100,
        22_100,
        23_100,
        24_100,
        25_100,
        26_100,
        11 + (chroma_count << 7),
        0,
    ];
    *b.cfl_mhccp() = [26_000, 14 + (24 << 7), 0];
    b.coeff.v_txb_skip()[3] = [26_000, 14 + (24 << 7), 0];
    *b.cctx_type() = [
        20_000,
        21_000,
        22_000,
        23_000,
        24_000,
        25_000,
        26 + (20 << 7),
        0,
    ];
    tile
}

#[test]
fn saved_copy_and_average_are_exact_for_supported_subset() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = tile_with_updated_rows(&frame, 12);
    tile.rows.do_split()[0][0] = [20_000, 7 + (4 << 7), 0];
    *tile.rows.block.y_mode_set() = [20_000, 21_000, 22_000, 9 + (8 << 7), 0];
    tile.rows.block.cfl_mh_dir()[2] = [20_000, 21_000, 22 + (9 << 7), 0];
    tile.rows.block.coeff.coeff_base()[2][3][1] = [20_000, 21_000, 22_000, 9 + (8 << 7), 0];
    tile.rows.block.coeff.coeff_base_idtx()[2][3] = [20_000, 21_000, 22_000, 9 + (8 << 7), 0];
    tile.rows.block.coeff.idtx_sign()[2][3] = [20_000, 9 + (8 << 7), 0];
    *tile.rows.intrabc_mode() = [25_500, 13 + (20 << 7), 0];
    *tile.rows.intrabc_precision() = [26_000, 14 + (24 << 7), 0];

    let mut saved = Some(SavedCdfSubset::from_frame(&frame));
    SavedCdfSubset::apply_completed_tile(&mut saved, &frame, 0, &tile, COPY_POLICY);
    assert_eq!(saved.as_ref().unwrap().rows, tile.rows);

    let mut saved = Some(SavedCdfSubset::from_frame(&frame));
    let avg = TileCdfSavePolicy {
        num_log2: 2,
        copy_cdf: false,
        avg_cdf: true,
    };
    SavedCdfSubset::apply_completed_tile(&mut saved, &frame, 0, &tile, avg);
    let r = &mut saved.as_mut().unwrap().rows;
    let avg_modes = [
        29_576,
        29_826,
        30_076,
        30_326,
        30_576,
        30_826,
        31_076,
        11 + (3 << 7),
        0,
    ];
    assert_eq!(r.do_split()[0][0], [29_576, 7 + (1 << 7), 0]);
    assert_eq!(r.do_ext_partition()[0][4], [30_076, 5 + (2 << 7), 0]);
    assert_eq!(r.do_square_split()[0][0], [29_826, 6, 0]);
    assert_eq!(r.rect_type()[1][63], [30_576, 3 + (4 << 7), 0]);
    assert_eq!(
        r.do_uneven_4way_partition()[0][8],
        [30_326, 4 + (3 << 7), 0]
    );
    assert_eq!(*r.intrabc_mode(), [30_951, 13 + (5 << 7), 0]);
    assert_eq!(*r.intrabc_precision(), [31_076, 14 + (6 << 7), 0]);
    assert_eq!(r.mrl_index()[1], [29_576, 29_826, 30_076, 23 + (5 << 7), 0]);
    assert_eq!(r.mrl_sec_index()[2], [29_576, 21 + (5 << 7), 0]);
    let b = &mut r.block;
    assert_eq!(*b.y_mode_set(), [29_576, 29_826, 30_076, 9 + (2 << 7), 0]);
    assert_eq!(b.y_mode_index()[0], avg_modes);
    assert_eq!(
        b.y_mode_offset()[0],
        [29_576, 29_826, 30_076, 30_326, 30_576, 11 + (3 << 7), 0]
    );
    assert_eq!(
        *b.jmvd_scale_mode(),
        [29_576, 29_826, 30_076, 30_326, 11 + (3 << 7), 0]
    );
    assert_eq!(
        *b.jmvd_adaptive_scale_mode(),
        [29_576, 29_826, 11 + (3 << 7), 0]
    );
    assert_eq!(b.use_optflow()[0], [30_826, 31 + (3 << 7), 0]);
    assert_eq!(b.coeff.txb_skip()[0][0][0], [30_826, 13 + (5 << 7), 0]);
    assert_eq!(b.uv_mode_cfl_not_allowed()[0], avg_modes);
    assert_eq!(*b.cfl_index(), [30_951, 13 + (5 << 7), 0]);
    assert_eq!(*b.cfl_sign(), avg_modes);
    assert_eq!(
        b.cfl_alpha()[4],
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
    assert_eq!(*b.cfl_mhccp(), [31_076, 14 + (6 << 7), 0]);
    assert_eq!(b.cfl_mh_dir()[2], [29_576, 29_826, 22 + (2 << 7), 0]);
    assert_eq!(b.coeff.v_txb_skip()[3], [31_076, 14 + (6 << 7), 0]);
    assert_eq!(
        b.coeff.coeff_base()[2][3][1],
        [29_576, 29_826, 30_076, 9 + (2 << 7), 0]
    );
    assert_eq!(
        b.coeff.coeff_base_idtx()[2][3],
        [29_576, 29_826, 30_076, 9 + (2 << 7), 0]
    );
    assert_eq!(b.coeff.idtx_sign()[2][3], [29_576, 9 + (2 << 7), 0]);
    assert_eq!(
        *b.cctx_type(),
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
    let mut s = sym(&[0x80, 0x00], CdfUpdateMode::Disabled);
    tile.read_partition_entry_symbol(
        S::DoSplit {
            plane_start: 0,
            ctx: 0,
        },
        &mut s,
    )
    .unwrap();
    let mut saved = Some(SavedCdfSubset::from_frame(&frame));
    SavedCdfSubset::apply_completed_tile(&mut saved, &frame, 0, &tile, COPY_POLICY);
    assert_eq!(tile.rows, frame.rows);
    assert_eq!(saved.unwrap().rows, frame.rows);
}

#[test]
fn frame_end_update_copies_saved_rows_and_scales_counts() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = tile_with_updated_rows(&frame, 16);
    tile.rows.do_split()[0][0] = [20_000, 7 + (20 << 7), 0];
    *tile.rows.block.y_mode_set() = [20_000, 21_000, 22_000, 9 + (20 << 7), 0];
    tile.rows.block.cfl_mh_dir()[2] = [20_000, 21_000, 22 + (20 << 7), 0];
    tile.rows.block.coeff.coeff_base()[2][3][1] = [20_000, 21_000, 22_000, 9 + (20 << 7), 0];
    tile.rows.block.coeff.coeff_base_bob()[2][1] = [20_000, 21_000, 9 + (20 << 7), 0];
    tile.rows.block.coeff.coeff_br_idtx()[2][3] = [20_000, 21_000, 22_000, 9 + (20 << 7), 0];
    tile.rows.block.coeff.idtx_sign()[2][3] = [20_000, 9 + (20 << 7), 0];
    tile.rows.seg_id_ext_flag()[0] = [20_000, 32 << CDF_COUNT_SHIFT, 0];
    tile.rows.segment_id()[2][7] = 32 << CDF_COUNT_SHIFT;
    tile.rows.segment_id_ext()[1][7] = 20 << CDF_COUNT_SHIFT;
    tile.rows.segment_id_predicted()[0] = [21_000, 20 << CDF_COUNT_SHIFT, 0];

    let mut saved = Some(SavedCdfSubset::from_frame(&frame));
    SavedCdfSubset::apply_completed_tile(&mut saved, &frame, 0, &tile, COPY_POLICY);
    let mut frame = FrameCdfSubset::frame_end_updated(&frame, saved);
    let r = &mut frame.rows;
    assert_eq!(r.seg_id_ext_flag()[0], [20_000, 24 << CDF_COUNT_SHIFT, 0]);
    assert_eq!(r.segment_id()[2][7], 24 << CDF_COUNT_SHIFT);
    assert_eq!(r.segment_id_ext()[1][7], 15 << CDF_COUNT_SHIFT);
    assert_eq!(
        r.segment_id_predicted()[0],
        [21_000, 15 << CDF_COUNT_SHIFT, 0]
    );
    assert_eq!(r.do_split()[0][0], [20_000, 7 + (15 << 7), 0]);
    assert_eq!(r.do_ext_partition()[0][4], [22_000, 5 + (6 << 7), 0]);
    assert_eq!(r.do_square_split()[0][0], [21_000, 6 + (1 << 7), 0]);
    assert_eq!(r.rect_type()[1][63], [24_000, 3 + (12 << 7), 0]);
    assert_eq!(
        r.do_uneven_4way_partition()[0][8],
        [23_000, 4 + (9 << 7), 0]
    );
    assert_eq!(
        r.mrl_index()[1],
        [20_000, 21_000, 22_000, 23 + (15 << 7), 0]
    );
    assert_eq!(r.mrl_sec_index()[2], [20_000, 21 + (15 << 7), 0]);
    let b = &mut r.block;
    let updated_chroma = [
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
    assert_eq!(*b.y_mode_set(), [20_000, 21_000, 22_000, 9 + (15 << 7), 0]);
    assert_eq!(
        b.y_mode_index()[0],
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
        b.y_mode_offset()[0],
        [20_000, 21_000, 22_000, 23_000, 24_000, 11 + (9 << 7), 0]
    );
    assert_eq!(
        *b.jmvd_scale_mode(),
        [20_000, 21_000, 22_000, 23_000, 11 + (9 << 7), 0]
    );
    assert_eq!(
        *b.jmvd_adaptive_scale_mode(),
        [20_000, 21_000, 11 + (9 << 7), 0]
    );
    assert_eq!(b.use_optflow()[0], [25_000, 31 + (9 << 7), 0]);
    assert_eq!(b.coeff.txb_skip()[0][0][0], [25_000, 13 + (15 << 7), 0]);
    assert_eq!(b.uv_mode_cfl_not_allowed()[0], updated_chroma);
    assert_eq!(*b.cfl_index(), [25_500, 13 + (15 << 7), 0]);
    assert_eq!(*b.cfl_sign(), updated_chroma);
    assert_eq!(
        b.cfl_alpha()[4],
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
    assert_eq!(*b.cfl_mhccp(), [26_000, 14 + (18 << 7), 0]);
    assert_eq!(b.cfl_mh_dir()[2], [20_000, 21_000, 22 + (15 << 7), 0]);
    assert_eq!(b.coeff.v_txb_skip()[3], [26_000, 14 + (18 << 7), 0]);
    assert_eq!(
        b.coeff.coeff_base()[2][3][1],
        [20_000, 21_000, 22_000, 9 + (15 << 7), 0]
    );
    assert_eq!(
        b.coeff.coeff_base_bob()[2][1],
        [20_000, 21_000, 9 + (15 << 7), 0]
    );
    assert_eq!(
        b.coeff.coeff_br_idtx()[2][3],
        [20_000, 21_000, 22_000, 9 + (15 << 7), 0]
    );
    assert_eq!(b.coeff.idtx_sign()[2][3], [20_000, 9 + (15 << 7), 0]);
    assert_eq!(
        *b.cctx_type(),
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
        COPY_POLICY,
        Arc::new(FrameCdfSubset::from_defaults()),
    );
    boundary.tile_cdfs_mut().rows.do_split()[0][0] = [20_000, 7 + (20 << 7), 0];
    *boundary.tile_cdfs_mut().rows.block.y_mode_set() = [20_000, 21_000, 22_000, 9 + (20 << 7), 0];
    let frame_cdfs = boundary.frame_cdfs_shared();
    assert_eq!(frame_cdfs.rows, expected_frame.rows);

    let mut saved = None;
    SavedCdfSubset::apply_completed_tile(
        &mut saved,
        &frame_cdfs,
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

    let mut updated = FrameCdfSubset::frame_end_updated(&frame_cdfs, saved);
    assert_eq!(updated.rows.do_split()[0][0], [20_000, 7 + (15 << 7), 0]);
    assert_eq!(
        *updated.rows.block.y_mode_set(),
        [20_000, 21_000, 22_000, 9 + (15 << 7), 0]
    );
    assert_eq!(frame_cdfs.rows, expected_frame.rows);

    let mut output = FrameCdfSubset::from_defaults();
    let (out_ptr, tile_ptr) = (
        std::ptr::from_ref(output.rows.as_ref()),
        std::ptr::from_ref(boundary.tile_cdfs().rows.as_ref()),
    );
    assert!(output.transfer_saved_tile(&mut boundary));
    assert_eq!(output, updated);
    assert_eq!(
        (
            std::ptr::from_ref(output.rows.as_ref()),
            std::ptr::from_ref(boundary.tile_cdfs().rows.as_ref())
        ),
        (tile_ptr, out_ptr)
    );
}

#[test]
fn eob_extra_selector_returns_the_row_of_the_bank_q_context() {
    for (q, expected) in DEFAULT_EOB_EXTRA_CDF.iter().enumerate() {
        assert_row(&mut tile_for_q_context(q), S::EobExtra, expected);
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
        assert_rows_1d(&mut tile_for_q_context(q), expected_q, |eob_ctx| S::EobPt {
            size,
            eob_ctx,
        });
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
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    assert_oob(
        &mut tile,
        &[(
            S::EobPt {
                size: EobPtSize::Pt1024,
                eob_ctx: 3,
            },
            A::EobPt,
            "eob_ctx",
            3,
        )],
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
        for (plane_type, p_rows) in q_rows.iter().enumerate() {
            for (group, g_rows) in p_rows.iter().enumerate() {
                assert_rows_1d(&mut tile, g_rows, |ctx| S::DcSign {
                    plane_type,
                    group,
                    ctx,
                });
            }
        }
    }
}

#[test]
fn dc_sign_selector_rejects_out_of_range_indices() {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    assert_oob(
        &mut tile,
        &[
            (
                S::DcSign {
                    plane_type: 2,
                    group: 0,
                    ctx: 0,
                },
                A::DcSign,
                "plane_type",
                2,
            ),
            (
                S::DcSign {
                    plane_type: 0,
                    group: 2,
                    ctx: 0,
                },
                A::DcSign,
                "group",
                2,
            ),
            (
                S::DcSign {
                    plane_type: 0,
                    group: 0,
                    ctx: 3,
                },
                A::DcSign,
                "ctx",
                3,
            ),
        ],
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
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    assert_oob(
        &mut tile,
        &[(
            S::TxbSkip {
                plane_type: 2,
                tx_size: 0,
                ctx: 0,
            },
            A::TxbSkip,
            "plane_type",
            2,
        )],
    );
}

#[test]
fn tx_partition_rows_load_defaults_and_report_selector_errors() {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    for (sel, exp) in [
        (
            S::TxDoPartition {
                fsc_mode: 0,
                is_inter: 0,
                txfm_split_group: 2,
            },
            DEFAULT_TX_DO_PARTITION_CDF[0][0][2].as_slice(),
        ),
        (
            S::Tx2Or3PartitionType {
                fsc_mode: 1,
                is_inter: 0,
                ctx: 1,
            },
            DEFAULT_TX_2OR3_PARTITION_TYPE_CDF[1][0][1].as_slice(),
        ),
        (
            S::TxPartitionType {
                fsc_mode: 0,
                is_inter: 1,
                ctx: 3,
                reduced: false,
            },
            DEFAULT_TX_PARTITION_TYPE_CDF[0][1][3].as_slice(),
        ),
        (
            S::TxPartitionType {
                fsc_mode: 1,
                is_inter: 0,
                ctx: 4,
                reduced: true,
            },
            DEFAULT_TX_PARTITION_TYPE_REDUCED_CDF[1][0][4].as_slice(),
        ),
        (
            S::FscMode {
                ctx: 2,
                bsize_group: 4,
            },
            DEFAULT_FSC_MODE_CDF[2][4].as_slice(),
        ),
        (S::MrlIndex { ctx: 2 }, DEFAULT_MRL_INDEX_CDF[2].as_slice()),
        (
            S::MrlSecIndex { ctx: 1 },
            DEFAULT_MRL_SEC_INDEX_CDF[1].as_slice(),
        ),
        (
            S::MorphPred { ctx: 2 },
            DEFAULT_MORPH_PRED_CDF[2].as_slice(),
        ),
        (
            S::IntraTxTypeSet1 { tx_size_sqr: 2 },
            DEFAULT_INTRA_TX_TYPE_SET1_CDF[2].as_slice(),
        ),
        (
            S::IntraTxTypeSet2 { tx_size_sqr: 1 },
            DEFAULT_INTRA_TX_TYPE_SET2_CDF[1].as_slice(),
        ),
        (
            S::IntraTxTypeLong { tx_size_sqr: 3 },
            DEFAULT_INTRA_TX_TYPE_LONG_CDF[3].as_slice(),
        ),
        (
            S::IsLongSideDct { is_inter: 0 },
            DEFAULT_IS_LONG_SIDE_DCT_CDF[0].as_slice(),
        ),
        (
            S::SecTxType {
                is_inter: 0,
                tx_size_sqr: 3,
            },
            DEFAULT_SEC_TX_TYPE_CDF[0][3].as_slice(),
        ),
        (
            S::MostProbableStxSet,
            DEFAULT_MOST_PROBABLE_STX_SET_CDF.as_slice(),
        ),
        (
            S::MostProbableStxSetAdst,
            DEFAULT_MOST_PROBABLE_STX_SET_ADST_CDF.as_slice(),
        ),
        (S::CctxType, DEFAULT_CCTX_TYPE_CDF.as_slice()),
    ] {
        assert_row(&mut tile, sel, exp);
    }
    assert_oob(
        &mut tile,
        &[
            (
                S::TxDoPartition {
                    fsc_mode: 2,
                    is_inter: 0,
                    txfm_split_group: 0,
                },
                A::TxDoPartition,
                "fsc_mode",
                2,
            ),
            (
                S::TxPartitionType {
                    fsc_mode: 0,
                    is_inter: 0,
                    ctx: 14,
                    reduced: true,
                },
                A::TxPartitionTypeReduced,
                "ctx",
                14,
            ),
            (
                S::FscMode {
                    ctx: 4,
                    bsize_group: 0,
                },
                A::FscMode,
                "ctx",
                4,
            ),
            (S::MrlIndex { ctx: 3 }, A::MrlIndex, "ctx", 3),
            (S::MrlSecIndex { ctx: 3 }, A::MrlSecIndex, "ctx", 3),
            (S::MorphPred { ctx: 3 }, A::MorphPred, "ctx", 3),
            (
                S::IntraTxTypeSet1 { tx_size_sqr: 3 },
                A::IntraTxTypeSet1,
                "tx_size_sqr",
                3,
            ),
            (
                S::IntraTxTypeSet2 { tx_size_sqr: 3 },
                A::IntraTxTypeSet2,
                "tx_size_sqr",
                3,
            ),
            (
                S::IntraTxTypeLong { tx_size_sqr: 4 },
                A::IntraTxTypeLong,
                "tx_size_sqr",
                4,
            ),
            (
                S::IsLongSideDct { is_inter: 2 },
                A::IsLongSideDct,
                "is_inter",
                2,
            ),
            (
                S::SecTxType {
                    is_inter: 2,
                    tx_size_sqr: 0,
                },
                A::SecTxType,
                "is_inter",
                2,
            ),
            (
                S::SecTxType {
                    is_inter: 0,
                    tx_size_sqr: 5,
                },
                A::SecTxType,
                "tx_size_sqr",
                5,
            ),
            (
                S::FscMode {
                    ctx: 0,
                    bsize_group: 6,
                },
                A::FscMode,
                "bsize_group",
                6,
            ),
        ],
    );
}

#[test]
fn coeff_base_rows_load_defaults_and_select_by_family() {
    let cases: &[(usize, C, &[u16])] = &[
        (
            1,
            C::Base {
                tx_size: 2,
                ctx: 3,
                tcq_ctx: 1,
            },
            &DEFAULT_COEFF_BASE_CDF[1][2][3][1],
        ),
        (2, C::BasePh { ctx: 4 }, &DEFAULT_COEFF_BASE_PH_CDF[2][4]),
        (2, C::BaseUv { ctx: 11 }, &DEFAULT_COEFF_BASE_UV_CDF[2][11]),
        (
            3,
            C::BaseLf {
                tx_size: 4,
                ctx: 32,
                tcq_ctx: 0,
            },
            &DEFAULT_COEFF_BASE_LF_CDF[3][4][32][0],
        ),
        (
            0,
            C::BaseLfUv { ctx: 11 },
            &DEFAULT_COEFF_BASE_LF_UV_CDF[0][11],
        ),
        (
            1,
            C::BaseEob { tx_size: 2, ctx: 3 },
            &DEFAULT_COEFF_BASE_EOB_CDF[1][2][3],
        ),
        (
            2,
            C::BaseEobUv { ctx: 3 },
            &DEFAULT_COEFF_BASE_EOB_UV_CDF[2][3],
        ),
        (
            1,
            C::BaseBob {
                tx_size_ctx: 2,
                ctx: 1,
            },
            &DEFAULT_COEFF_BASE_BOB_CDF[1][2][1],
        ),
        (
            3,
            C::BaseIdtx {
                tx_size_ctx: 2,
                ctx: 6,
            },
            &DEFAULT_COEFF_BASE_IDTX_CDF[3][2][6],
        ),
        (
            3,
            C::BaseLfEob { tx_size: 4, ctx: 3 },
            &DEFAULT_COEFF_BASE_LF_EOB_CDF[3][4][3],
        ),
        (
            1,
            C::BaseLfEobUv { ctx: 3 },
            &DEFAULT_COEFF_BASE_LF_EOB_UV_CDF[1][3],
        ),
        (2, C::Br { ctx: 6 }, &DEFAULT_COEFF_BR_CDF[2][6]),
        (3, C::BrUv { ctx: 3 }, &DEFAULT_COEFF_BR_UV_CDF[3][3]),
        (1, C::BrLf { ctx: 13 }, &DEFAULT_COEFF_BR_LF_CDF[1][13]),
        (
            2,
            C::BrIdtx {
                tx_size_ctx: 1,
                ctx: 6,
            },
            &DEFAULT_COEFF_BR_IDTX_CDF[2][1][6],
        ),
        (
            0,
            C::IdtxSign {
                tx_size_ctx: 2,
                ctx: 8,
            },
            &DEFAULT_IDTX_SIGN_CDF[0][2][8],
        ),
    ];
    for &(q, sel, expected) in cases {
        assert_row(&mut tile_for_q_context(q), S::Coeff(sel), expected);
    }
}

#[test]
fn coeff_base_selectors_reject_out_of_range_axes() {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    assert_oob(
        &mut tile,
        &[
            (
                S::Coeff(C::BaseLfEob { tx_size: 5, ctx: 0 }),
                A::CoeffBaseLfEob,
                "tx_size",
                5,
            ),
            (S::Coeff(C::BasePh { ctx: 5 }), A::CoeffBasePh, "ctx", 5),
            (
                S::Coeff(C::BaseBob {
                    tx_size_ctx: 3,
                    ctx: 0,
                }),
                A::CoeffBaseBob,
                "tx_size_ctx",
                3,
            ),
            (
                S::Coeff(C::BaseBob {
                    tx_size_ctx: 0,
                    ctx: 3,
                }),
                A::CoeffBaseBob,
                "ctx",
                3,
            ),
            (
                S::Coeff(C::BaseIdtx {
                    tx_size_ctx: 0,
                    ctx: 7,
                }),
                A::CoeffBaseIdtx,
                "ctx",
                7,
            ),
            (S::Coeff(C::BaseUv { ctx: 12 }), A::CoeffBaseUv, "ctx", 12),
            (
                S::Coeff(C::Base {
                    tx_size: 0,
                    ctx: 0,
                    tcq_ctx: 2,
                }),
                A::CoeffBase,
                "tcq_ctx",
                2,
            ),
            (S::Coeff(C::BrLf { ctx: 14 }), A::CoeffBrLf, "ctx", 14),
            (
                S::Coeff(C::BrIdtx {
                    tx_size_ctx: 0,
                    ctx: 7,
                }),
                A::CoeffBrIdtx,
                "ctx",
                7,
            ),
            (
                S::Coeff(C::IdtxSign {
                    tx_size_ctx: 0,
                    ctx: 9,
                }),
                A::IdtxSign,
                "ctx",
                9,
            ),
        ],
    );
}

#[test]
fn coeff_base_tile_copy_does_not_alias_the_frame() {
    let mut frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    let tc = &mut tile.rows.block.coeff;
    tc.coeff_base()[2][3][1] = [12_000, 13_000, 14_000, 7, 9];
    tc.coeff_base_ph()[4] = [12_000, 13_000, 14_000, 8, 10];
    tc.coeff_base_lf_uv()[11] = [11_000, 12_000, 13_000, 14_000, 15_000, 5, 8];
    tc.coeff_br_lf()[13] = [15_000, 16_000, 17_000, 6, 12];
    tc.coeff_base_bob()[2][1] = [12_000, 13_000, 8, 10];
    tc.coeff_base_idtx()[2][6] = [12_000, 13_000, 14_000, 8, 10];
    tc.coeff_br_idtx()[1][6] = [12_000, 13_000, 14_000, 8, 10];
    tc.idtx_sign()[2][8] = [12_000, 8, 10];
    let fc = &mut frame.rows.block.coeff;
    assert_eq!(fc.coeff_base()[2][3][1], DEFAULT_COEFF_BASE_CDF[0][2][3][1]);
    assert_eq!(fc.coeff_base_ph()[4], DEFAULT_COEFF_BASE_PH_CDF[0][4]);
    assert_eq!(
        fc.coeff_base_lf_uv()[11],
        DEFAULT_COEFF_BASE_LF_UV_CDF[0][11]
    );
    assert_eq!(fc.coeff_br_lf()[13], DEFAULT_COEFF_BR_LF_CDF[0][13]);
    assert_eq!(
        fc.coeff_base_bob()[2][1],
        DEFAULT_COEFF_BASE_BOB_CDF[0][2][1]
    );
    assert_eq!(
        fc.coeff_base_idtx()[2][6],
        DEFAULT_COEFF_BASE_IDTX_CDF[0][2][6]
    );
    assert_eq!(fc.coeff_br_idtx()[1][6], DEFAULT_COEFF_BR_IDTX_CDF[0][1][6]);
    assert_eq!(fc.idtx_sign()[2][8], DEFAULT_IDTX_SIGN_CDF[0][2][8]);
}

#[test]
fn coeff_base_row_hands_off_to_symbol_decoder_update_mode() {
    let frame = FrameCdfSubset::from_defaults();
    let payload = [0x80, 0x00];
    for sel in [
        S::Coeff(C::BasePh { ctx: 3 }),
        S::Coeff(C::BaseIdtx {
            tx_size_ctx: 2,
            ctx: 3,
        }),
        S::Coeff(C::IdtxSign {
            tx_size_ctx: 2,
            ctx: 3,
        }),
    ] {
        let mut tile = frame.tile_copy();
        let before = read_row(&mut tile, sel);
        let mut s = sym(&payload, CdfUpdateMode::Enabled);
        let consumed_before = s.consumed_bits();
        tile.read_block_symbol_trace(sel, &mut s).unwrap();
        assert_ne!(read_row(&mut tile, sel), before, "{sel:?}");
        assert_ne!(s.consumed_bits(), consumed_before, "{sel:?}");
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
