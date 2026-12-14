// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::block_rows::*;
use super::*;
use CoeffCdfSelector as C;
use TileCdfArray as A;
use TileCdfSelector as S;
use splot_core::span::ByteOffset;
use splot_core::symbol::{CDF_COUNT_SHIFT, SymbolDecoder, SymbolDecoderConfig};
use splot_core::tables::cdf as d;

const Q_CONTEXT_BASE_Q_IDX: [u32; 4] = [0, 91, 141, 191];
const COPY_POLICY: TileCdfSavePolicy = TileCdfSavePolicy {
    num_log2: 0,
    copy_cdf: true,
    avg_cdf: false,
};

macro_rules! eqs {
    ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* };
}

macro_rules! oob {
    ($t:expr; $($sel:expr, $arr:ident, $ax:literal, $n:expr);* $(;)?) => {
        assert_oob(&mut $t, &[$(($sel, A::$arr, $ax, $n)),*]);
    };
}

fn tile_for_q(q: usize) -> TileCdfSubset {
    FrameCdfSubset::default_for_base_q(Q_CONTEXT_BASE_Q_IDX[q]).tile_copy()
}

fn def_tile() -> TileCdfSubset {
    FrameCdfSubset::from_defaults().tile_copy()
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
    let cfg = SymbolDecoderConfig::new().with_cdf_update_mode(mode);
    SymbolDecoder::with_base_and_config(payload, ByteOffset::new(0), cfg).unwrap()
}

fn ramp<const N: usize>(base: u16, step: u16, tail: u16, cnt: u16) -> [u16; N] {
    core::array::from_fn(|i| match i {
        k if k + 2 < N => base + k as u16 * step,
        k if k + 2 == N => tail + (cnt << 7),
        _ => 0,
    })
}

fn r20<const N: usize>(tail: u16, cnt: u16) -> [u16; N] {
    ramp(20_000, 1000, tail, cnt)
}

fn ravg<const N: usize>(tail: u16, cnt: u16) -> [u16; N] {
    ramp(29_576, 250, tail, cnt)
}

fn r3(base: u16, tail: u16, cnt: u16) -> [u16; 3] {
    ramp(base, 0, tail, cnt)
}

fn ds(plane_start: usize, ctx: usize) -> S {
    S::DoSplit { plane_start, ctx }
}
fn dep(plane_start: usize, ctx: usize) -> S {
    S::DoExtPartition { plane_start, ctx }
}
fn dsq(plane_start: usize, ctx: usize) -> S {
    S::DoSquareSplit { plane_start, ctx }
}
fn rt(plane_start: usize, ctx: usize) -> S {
    S::RectType { plane_start, ctx }
}
fn du4(plane_start: usize, ctx: usize) -> S {
    S::DoUneven4WayPartition { plane_start, ctx }
}

fn tile_with_updated_rows(frame: &FrameCdfSubset, chroma_count: u16) -> TileCdfSubset {
    let mut tile = frame.tile_copy();
    let chroma_row = r20::<9>(11, chroma_count);
    let r = &mut tile.rows;
    r.do_ext_partition()[0][4] = r3(22_000, 5, 8);
    r.do_square_split()[0][0] = r3(21_000, 6, 2);
    r.rect_type()[1][63] = r3(24_000, 3, 16);
    r.do_uneven_4way_partition()[0][8] = r3(23_000, 4, 12);
    r.mrl_index()[1] = r20(23, 20);
    r.mrl_sec_index()[2] = r3(20_000, 21, 20);
    let b = &mut r.block;
    b.y_mode_index()[0] = r20(11, 12);
    b.y_mode_offset()[0] = r20(11, 12);
    *b.jmvd_scale_mode() = r20(11, 12);
    *b.jmvd_adaptive_scale_mode() = r20(11, 12);
    b.use_optflow()[0] = r3(25_000, 31, 12);
    b.coeff.txb_skip()[0][0][0] = r3(25_000, 13, 20);
    b.uv_mode_cfl_not_allowed()[0] = chroma_row;
    *b.cfl_index() = r3(25_500, 13, 20);
    *b.cfl_sign() = chroma_row;
    b.cfl_alpha()[4] = ramp(20_100, 1000, 11, chroma_count);
    *b.cfl_mhccp() = r3(26_000, 14, 24);
    b.coeff.v_txb_skip()[3] = r3(26_000, 14, 24);
    *b.cctx_type() = r20(26, 20);
    tile
}

#[test]
fn coeff_cdf_q_context_boundaries_select_expected_contexts() {
    let cases = [
        (0, 0),
        (90, 0),
        (91, 1),
        (140, 1),
        (141, 2),
        (190, 2),
        (191, 3),
        (u32::MAX, 3),
    ];
    for (q_idx, q) in cases {
        assert_eq!(CoeffCdfQContext::from_base_q_idx(q_idx).index(), q);
    }
}

#[test]
fn flex_restoration_type_selector_loads_defaults_and_checks_tool_and_plane() {
    let mut tile = def_tile();
    for (tool, planes) in d::DEFAULT_FLEX_RESTORATION_TYPE_CDF.iter().enumerate() {
        assert_rows_1d(&mut tile, planes, |plane| S::FlexRestorationType {
            tool,
            plane,
        });
    }
    oob! { tile;
        S::FlexRestorationType { tool: 3, plane: 0 }, FlexRestorationType, "tool", 3;
        S::FlexRestorationType { tool: 0, plane: 3 }, FlexRestorationType, "plane", 3;
    }
}

#[test]
fn frame_cdf_subset_copies_generated_defaults_without_aliasing() {
    let mut frame = FrameCdfSubset::from_defaults();
    let r = &mut frame.rows;
    eqs! {
        *r.do_split() => DEFAULT_DO_SPLIT_CDF; *r.delta_q() => d::DEFAULT_DELTA_Q_CDF;
        *r.do_ext_partition() => DEFAULT_DO_EXT_PARTITION_CDF;
        *r.do_square_split() => DEFAULT_DO_SQUARE_SPLIT_CDF;
        *r.rect_type() => DEFAULT_RECT_TYPE_CDF;
        *r.do_uneven_4way_partition() => DEFAULT_DO_UNEVEN_4WAY_PARTITION_CDF;
        *r.tx_do_partition() => d::DEFAULT_TX_DO_PARTITION_CDF;
        *r.tx_2or3_partition_type() => d::DEFAULT_TX_2OR3_PARTITION_TYPE_CDF;
        *r.tx_partition_type() => d::DEFAULT_TX_PARTITION_TYPE_CDF;
        *r.tx_partition_type_reduced() => d::DEFAULT_TX_PARTITION_TYPE_REDUCED_CDF;
        *r.lossless_inter_tx_type() => d::DEFAULT_LOSSLESS_INTER_TX_TYPE_CDF;
        *r.morph_pred() => d::DEFAULT_MORPH_PRED_CDF; *r.fsc_mode() => d::DEFAULT_FSC_MODE_CDF;
        *r.mrl_index() => d::DEFAULT_MRL_INDEX_CDF; *r.mrl_sec_index() => d::DEFAULT_MRL_SEC_INDEX_CDF;
    }
    let b = &mut r.block;
    eqs! {
        *b.y_mode_set() => d::DEFAULT_Y_MODE_SET_CDF; *b.y_mode_index() => d::DEFAULT_Y_MODE_INDEX_CDF;
        *b.coeff.txb_skip() => d::DEFAULT_TXB_SKIP_CDF[0]; *b.cctx_type() => d::DEFAULT_CCTX_TYPE_CDF;
        *b.intra_tx_type_set1() => d::DEFAULT_INTRA_TX_TYPE_SET1_CDF;
        *b.intra_tx_type_set2() => d::DEFAULT_INTRA_TX_TYPE_SET2_CDF;
        *b.intra_tx_type_long() => d::DEFAULT_INTRA_TX_TYPE_LONG_CDF;
        *b.is_long_side_dct() => d::DEFAULT_IS_LONG_SIDE_DCT_CDF;
        *b.sec_tx_type() => d::DEFAULT_SEC_TX_TYPE_CDF;
        *b.most_probable_stx_set() => d::DEFAULT_MOST_PROBABLE_STX_SET_CDF;
        *b.most_probable_stx_set_adst() => d::DEFAULT_MOST_PROBABLE_STX_SET_ADST_CDF;
        *b.uv_mode_cfl_not_allowed() => d::DEFAULT_UV_MODE_CFL_NOT_ALLOWED_CDF;
        *b.is_cfl() => d::DEFAULT_IS_CFL_CDF; *b.cfl_index() => d::DEFAULT_CFL_INDEX_CDF;
        *b.cfl_sign() => d::DEFAULT_CFL_SIGN_CDF; *b.cfl_alpha() => d::DEFAULT_CFL_ALPHA_CDF;
        *b.cfl_mhccp() => d::DEFAULT_CFL_MHCCP_CDF; *b.cfl_mh_dir() => d::DEFAULT_CFL_MH_DIR_CDF;
        *b.use_dip() => d::DEFAULT_USE_DIP_CDF; *b.dip_mode() => d::DEFAULT_DIP_MODE_CDF;
        *b.palette_y_mode() => d::DEFAULT_PALETTE_Y_MODE_CDF;
        *b.coeff.v_txb_skip() => d::DEFAULT_V_TXB_SKIP_CDF[0];
        *b.coeff.eob_extra() => d::DEFAULT_EOB_EXTRA_CDF[0];
        *b.comp_mode() => d::DEFAULT_COMP_MODE_CDF; *b.is_joint() => d::DEFAULT_IS_JOINT_CDF;
        *b.compound_mode_non_joint() => d::DEFAULT_COMPOUND_MODE_NON_JOINT_CDF;
        *b.compound_type() => d::DEFAULT_COMPOUND_TYPE_CDF;
        *b.comp_group_idx() => d::DEFAULT_COMP_GROUP_IDX_CDF;
        *b.cwp_idx() => d::DEFAULT_CWP_IDX_CDF;
        *b.comp_ref0() => d::DEFAULT_COMP_REF0_CDF; *b.comp_ref1() => d::DEFAULT_COMP_REF1_CDF;
        *b.tip_mode() => d::DEFAULT_TIP_MODE_CDF; *b.tip_pred_mode() => d::DEFAULT_TIP_PRED_MODE_CDF;
        *b.tip_drl_mode() => d::DEFAULT_TIP_DRL_MODE_CDF;
        *b.use_wiener_ns() => d::DEFAULT_USE_WIENER_NS_CDF;
        *b.use_pc_wiener() => d::DEFAULT_USE_PC_WIENER_CDF;
        *b.flex_restoration_type() => d::DEFAULT_FLEX_RESTORATION_TYPE_CDF;
        *b.wiener_ns_length() => d::DEFAULT_WIENER_NS_LENGTH_CDF;
        *b.wiener_ns_uv_sym() => d::DEFAULT_WIENER_NS_UV_SYM_CDF;
        *b.wiener_ns_base() => d::DEFAULT_WIENER_NS_BASE_CDF;
    }

    let mut tile = frame.tile_copy();
    tile.rows.do_split()[0][0][0] = 1234;
    tile.rows.do_ext_partition()[0][4][0] = 5678;
    tile.rows.rect_type()[1][63][0] = 3456;
    tile.rows.do_uneven_4way_partition()[0][8][0] = 9012;
    eqs! {
        frame.rows.do_split()[0][0] => DEFAULT_DO_SPLIT_CDF[0][0];
        frame.rows.do_ext_partition()[0][4] => DEFAULT_DO_EXT_PARTITION_CDF[0][4];
        frame.rows.do_uneven_4way_partition()[0][8] => DEFAULT_DO_UNEVEN_4WAY_PARTITION_CDF[0][8];
        frame.rows.rect_type()[1][63] => DEFAULT_RECT_TYPE_CDF[1][63];
    }
    for (sel, orig) in [
        (ds(0, 0), DEFAULT_DO_SPLIT_CDF[0][0].as_slice()),
        (dep(0, 4), DEFAULT_DO_EXT_PARTITION_CDF[0][4].as_slice()),
        (rt(1, 63), DEFAULT_RECT_TYPE_CDF[1][63].as_slice()),
        (
            du4(0, 8),
            DEFAULT_DO_UNEVEN_4WAY_PARTITION_CDF[0][8].as_slice(),
        ),
    ] {
        assert_ne!(read_row(&mut tile, sel), orig);
    }
}

#[test]
fn cfl_cdf_selectors_match_generated_defaults_and_check_bounds() {
    let mut tile = def_tile();
    assert_row(&mut tile, S::CflIndex, &d::DEFAULT_CFL_INDEX_CDF);
    assert_row(&mut tile, S::CflSign, &d::DEFAULT_CFL_SIGN_CDF);
    assert_rows_1d(&mut tile, &d::DEFAULT_CFL_ALPHA_CDF, |ctx| S::CflAlpha {
        ctx,
    });
    assert_row(&mut tile, S::CflMhccp, &d::DEFAULT_CFL_MHCCP_CDF);
    assert_rows_1d(&mut tile, &d::DEFAULT_CFL_MH_DIR_CDF, |size_group| {
        S::CflMhDir { size_group }
    });
    assert_row(&mut tile, S::PaletteYMode, &d::DEFAULT_PALETTE_Y_MODE_CDF);
    oob! { tile;
        S::CflAlpha { ctx: 6 }, CflAlpha, "ctx", 6;
        S::CflMhDir { size_group: 4 }, CflMhDir, "size_group", 4;
    }
}

#[test]
fn dip_cdf_selectors_match_generated_defaults_and_check_bounds() {
    let mut tile = def_tile();
    assert_rows_1d(&mut tile, &d::DEFAULT_USE_DIP_CDF, |ctx| S::UseDip { ctx });
    assert_row(&mut tile, S::DipMode, &d::DEFAULT_DIP_MODE_CDF);
    oob! { tile; S::UseDip { ctx: 3 }, UseDip, "ctx", 3; }
}

#[test]
fn selected_row_hands_off_to_symbol_decoder_update_modes() {
    let frame = FrameCdfSubset::from_defaults();
    let payload = [0x80, 0x00];
    for sel in [ds(0, 0), dep(0, 4), dsq(0, 0), rt(0, 4), du4(0, 8)] {
        for (mode, changed) in [
            (CdfUpdateMode::Enabled, true),
            (CdfUpdateMode::Disabled, false),
        ] {
            let mut tile = frame.tile_copy();
            let before = read_row(&mut tile, sel);
            tile.read_partition_entry_symbol(sel, &mut sym(&payload, mode))
                .unwrap();
            assert_eq!(read_row(&mut tile, sel) != before, changed);
        }
    }
}

#[test]
fn saved_copy_and_average_are_exact_for_supported_subset() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = tile_with_updated_rows(&frame, 12);
    tile.rows.do_split()[0][0] = r3(20_000, 7, 4);
    *tile.rows.block.y_mode_set() = r20(9, 8);
    tile.rows.block.cfl_mh_dir()[2] = r20(22, 9);
    tile.rows.block.coeff.coeff_base()[2][3][1] = r20(9, 8);
    tile.rows.block.coeff.coeff_base_idtx()[2][3] = r20(9, 8);
    tile.rows.block.coeff.idtx_sign()[2][3] = r3(20_000, 9, 8);
    *tile.rows.intrabc_mode() = r3(25_500, 13, 20);
    *tile.rows.intrabc_precision() = r3(26_000, 14, 24);

    let mut saved = Some(SavedCdfSubset::from_frame(&frame));
    SavedCdfSubset::apply_completed_tile(&mut saved, &frame, 0, &tile, COPY_POLICY);
    assert_eq!(saved.as_ref().unwrap().rows, tile.rows);

    let mut saved = Some(SavedCdfSubset::from_frame(&frame));
    let avg_policy = TileCdfSavePolicy {
        num_log2: 2,
        copy_cdf: false,
        avg_cdf: true,
    };
    SavedCdfSubset::apply_completed_tile(&mut saved, &frame, 0, &tile, avg_policy);
    let r = &mut saved.as_mut().unwrap().rows;
    let avg_modes = ravg::<9>(11, 3);
    eqs! {
        r.do_split()[0][0] => r3(29_576, 7, 1); r.do_ext_partition()[0][4] => r3(30_076, 5, 2);
        r.do_square_split()[0][0] => r3(29_826, 6, 0); r.rect_type()[1][63] => r3(30_576, 3, 4);
        r.do_uneven_4way_partition()[0][8] => r3(30_326, 4, 3);
        *r.intrabc_mode() => r3(30_951, 13, 5); *r.intrabc_precision() => r3(31_076, 14, 6);
        r.mrl_index()[1] => ravg(23, 5); r.mrl_sec_index()[2] => r3(29_576, 21, 5);
    }
    let b = &mut r.block;
    eqs! {
        *b.y_mode_set() => ravg(9, 2); b.y_mode_index()[0] => avg_modes;
        b.y_mode_offset()[0] => ravg(11, 3); *b.jmvd_scale_mode() => ravg(11, 3);
        *b.jmvd_adaptive_scale_mode() => ravg(11, 3); b.use_optflow()[0] => r3(30_826, 31, 3);
        b.coeff.txb_skip()[0][0][0] => r3(30_826, 13, 5); b.uv_mode_cfl_not_allowed()[0] => avg_modes;
        *b.cfl_index() => r3(30_951, 13, 5); *b.cfl_sign() => avg_modes;
        b.cfl_alpha()[4] => ramp(29_601, 250, 11, 3); *b.cfl_mhccp() => r3(31_076, 14, 6);
        b.cfl_mh_dir()[2] => ravg(22, 2); b.coeff.v_txb_skip()[3] => r3(31_076, 14, 6);
        b.coeff.coeff_base()[2][3][1] => ravg(9, 2); b.coeff.coeff_base_idtx()[2][3] => ravg(9, 2);
        b.coeff.idtx_sign()[2][3] => r3(29_576, 9, 2); *b.cctx_type() => ravg(26, 5);
    }
}

#[test]
fn disabled_cdf_update_keeps_saved_subset_at_initial_rows() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    tile.read_partition_entry_symbol(ds(0, 0), &mut sym(&[0x80, 0x00], CdfUpdateMode::Disabled))
        .unwrap();
    let mut saved = Some(SavedCdfSubset::from_frame(&frame));
    SavedCdfSubset::apply_completed_tile(&mut saved, &frame, 0, &tile, COPY_POLICY);
    assert_eq!(
        (&tile.rows, &saved.unwrap().rows),
        (&frame.rows, &frame.rows)
    );
}

#[test]
fn frame_end_update_copies_saved_rows_and_scales_counts() {
    let frame = FrameCdfSubset::from_defaults();
    let mut tile = tile_with_updated_rows(&frame, 16);
    tile.rows.do_split()[0][0] = r3(20_000, 7, 20);
    *tile.rows.block.y_mode_set() = r20(9, 20);
    tile.rows.block.cfl_mh_dir()[2] = r20(22, 20);
    tile.rows.block.coeff.coeff_base()[2][3][1] = r20(9, 20);
    tile.rows.block.coeff.coeff_base_bob()[2][1] = r20(9, 20);
    tile.rows.block.coeff.coeff_br_idtx()[2][3] = r20(9, 20);
    tile.rows.block.coeff.idtx_sign()[2][3] = r3(20_000, 9, 20);
    tile.rows.seg_id_ext_flag()[0] = [20_000, 32 << CDF_COUNT_SHIFT, 0];
    tile.rows.segment_id()[2][7] = 32 << CDF_COUNT_SHIFT;
    tile.rows.segment_id_ext()[1][7] = 20 << CDF_COUNT_SHIFT;
    tile.rows.segment_id_predicted()[0] = [21_000, 20 << CDF_COUNT_SHIFT, 0];

    let mut saved = Some(SavedCdfSubset::from_frame(&frame));
    SavedCdfSubset::apply_completed_tile(&mut saved, &frame, 0, &tile, COPY_POLICY);
    let mut frame = FrameCdfSubset::frame_end_updated(&frame, saved);
    let r = &mut frame.rows;
    eqs! {
        r.seg_id_ext_flag()[0] => [20_000, 24 << CDF_COUNT_SHIFT, 0];
        r.segment_id()[2][7] => 24 << CDF_COUNT_SHIFT;
        r.segment_id_ext()[1][7] => 15 << CDF_COUNT_SHIFT;
        r.segment_id_predicted()[0] => [21_000, 15 << CDF_COUNT_SHIFT, 0];
        r.do_split()[0][0] => r3(20_000, 7, 15); r.do_ext_partition()[0][4] => r3(22_000, 5, 6);
        r.do_square_split()[0][0] => r3(21_000, 6, 1); r.rect_type()[1][63] => r3(24_000, 3, 12);
        r.do_uneven_4way_partition()[0][8] => r3(23_000, 4, 9);
        r.mrl_index()[1] => r20(23, 15); r.mrl_sec_index()[2] => r3(20_000, 21, 15);
    }
    let b = &mut r.block;
    let upd_c = r20::<9>(11, 12);
    eqs! {
        *b.y_mode_set() => r20(9, 15); b.y_mode_index()[0] => r20(11, 9);
        b.y_mode_offset()[0] => r20(11, 9); *b.jmvd_scale_mode() => r20(11, 9);
        *b.jmvd_adaptive_scale_mode() => r20(11, 9); b.use_optflow()[0] => r3(25_000, 31, 9);
        b.coeff.txb_skip()[0][0][0] => r3(25_000, 13, 15); b.uv_mode_cfl_not_allowed()[0] => upd_c;
        *b.cfl_index() => r3(25_500, 13, 15); *b.cfl_sign() => upd_c;
        b.cfl_alpha()[4] => ramp(20_100, 1000, 11, 12); *b.cfl_mhccp() => r3(26_000, 14, 18);
        b.cfl_mh_dir()[2] => r20(22, 15); b.coeff.v_txb_skip()[3] => r3(26_000, 14, 18);
        b.coeff.coeff_base()[2][3][1] => r20(9, 15); b.coeff.coeff_base_bob()[2][1] => r20(9, 15);
        b.coeff.coeff_br_idtx()[2][3] => r20(9, 15); b.coeff.idtx_sign()[2][3] => r3(20_000, 9, 15);
        *b.cctx_type() => r20(26, 15);
    }
}

#[test]
fn work_unit_boundary_applies_saved_and_frame_updates_transactionally() {
    let expected_frame = FrameCdfSubset::from_defaults();
    let mut boundary = TileCdfWorkUnitBoundary::new(
        CdfUpdateMode::Enabled,
        COPY_POLICY,
        Arc::new(FrameCdfSubset::from_defaults()),
    );
    boundary.tile_cdfs_mut().rows.do_split()[0][0] = r3(20_000, 7, 20);
    *boundary.tile_cdfs_mut().rows.block.y_mode_set() = r20(9, 20);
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
    let sref = saved.as_mut().unwrap();
    eqs! {
        sref.rows.do_split()[0][0] => r3(20_000, 7, 20);
        *sref.rows.block.y_mode_set() => r20(9, 20);
        frame_cdfs.rows => expected_frame.rows;
    }

    let mut updated = FrameCdfSubset::frame_end_updated(&frame_cdfs, saved);
    eqs! {
        updated.rows.do_split()[0][0] => r3(20_000, 7, 15);
        *updated.rows.block.y_mode_set() => r20(9, 15);
        frame_cdfs.rows => expected_frame.rows;
    }

    let mut output = FrameCdfSubset::from_defaults();
    let out_ptr = std::ptr::from_ref(output.rows.as_ref());
    let tile_ptr = std::ptr::from_ref(boundary.tile_cdfs().rows.as_ref());
    assert!(output.transfer_saved_tile(&mut boundary));
    eqs! {
        output => updated;
        std::ptr::from_ref(output.rows.as_ref()) => tile_ptr;
        std::ptr::from_ref(boundary.tile_cdfs().rows.as_ref()) => out_ptr;
    }
}

#[test]
fn eob_extra_selector_returns_the_row_of_the_bank_q_context() {
    for (q, exp) in d::DEFAULT_EOB_EXTRA_CDF.iter().enumerate() {
        assert_row(&mut tile_for_q(q), S::EobExtra, exp);
    }
}

#[test]
fn eob_extra_tile_copy_does_not_alias_the_frame() {
    let mut frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    *tile.rows.block.coeff.eob_extra() = [12_345, 0, 7];
    assert_eq!(
        (
            *tile.rows.block.coeff.eob_extra(),
            *frame.rows.block.coeff.eob_extra()
        ),
        ([12_345, 0, 7], d::DEFAULT_EOB_EXTRA_CDF[0])
    );
}

#[test]
fn eob_pt_family_loads_defaults_and_selects_by_size_and_context() {
    fn check<const N: usize>(size: EobPtSize, expected: &[[[u16; N]; 3]; 4]) {
        for (q, exp_q) in expected.iter().enumerate() {
            assert_rows_1d(&mut tile_for_q(q), exp_q, |eob_ctx| S::EobPt {
                size,
                eob_ctx,
            });
        }
    }
    check(EobPtSize::Pt16, &d::DEFAULT_EOB_PT_16_CDF);
    check(EobPtSize::Pt32, &d::DEFAULT_EOB_PT_32_CDF);
    check(EobPtSize::Pt64, &d::DEFAULT_EOB_PT_64_CDF);
    check(EobPtSize::Pt128, &d::DEFAULT_EOB_PT_128_CDF);
    check(EobPtSize::Pt256, &d::DEFAULT_EOB_PT_256_CDF);
    check(EobPtSize::Pt512, &d::DEFAULT_EOB_PT_512_CDF);
    check(EobPtSize::Pt1024, &d::DEFAULT_EOB_PT_1024_CDF);
}

#[test]
fn eob_pt_selector_rejects_out_of_range_contexts() {
    let mut tile = def_tile();
    oob! { tile; S::EobPt { size: EobPtSize::Pt1024, eob_ctx: 3 }, EobPt, "eob_ctx", 3; }
}

#[test]
fn eob_pt_tile_copy_does_not_alias_the_frame() {
    let mut frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    tile.rows.block.coeff.eob_pt_16()[2] = [10, 20, 30, 40, 50, 7];
    assert_eq!(
        (
            tile.rows.block.coeff.eob_pt_16()[2],
            frame.rows.block.coeff.eob_pt_16()[2]
        ),
        ([10, 20, 30, 40, 50, 7], d::DEFAULT_EOB_PT_16_CDF[0][2])
    );
}

#[test]
fn dc_sign_loads_defaults_and_selects_by_all_indices() {
    for (q, q_rows) in d::DEFAULT_DC_SIGN_CDF.iter().enumerate() {
        let mut tile = tile_for_q(q);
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
    let mut tile = def_tile();
    let dc = |plane_type, group, ctx| S::DcSign {
        plane_type,
        group,
        ctx,
    };
    oob! { tile;
        dc(2, 0, 0), DcSign, "plane_type", 2;
        dc(0, 2, 0), DcSign, "group", 2;
        dc(0, 0, 3), DcSign, "ctx", 3;
    }
}

#[test]
fn dc_sign_tile_copy_does_not_alias_the_frame() {
    let mut frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    tile.rows.block.coeff.dc_sign()[1][0][1] = [111, 5, 9];
    assert_eq!(
        (
            tile.rows.block.coeff.dc_sign()[1][0][1],
            frame.rows.block.coeff.dc_sign()[1][0][1]
        ),
        ([111, 5, 9], d::DEFAULT_DC_SIGN_CDF[0][1][0][1])
    );
}

#[test]
fn txb_skip_plane_type_error_still_names_txb_skip() {
    let mut tile = def_tile();
    oob! { tile; S::TxbSkip { plane_type: 2, tx_size: 0, ctx: 0 }, TxbSkip, "plane_type", 2; }
}

#[test]
fn tx_partition_rows_load_defaults_and_report_selector_errors() {
    let mut tile = def_tile();
    let tdp = |fsc_mode, is_inter, g| S::TxDoPartition {
        fsc_mode,
        is_inter,
        txfm_split_group: g,
    };
    let t23 = |fsc_mode, is_inter, ctx| S::Tx2Or3PartitionType {
        fsc_mode,
        is_inter,
        ctx,
    };
    let tpt = |f, i, ctx, reduced| S::TxPartitionType {
        fsc_mode: f,
        is_inter: i,
        ctx,
        reduced,
    };
    let fsc = |ctx, bsize_group| S::FscMode { ctx, bsize_group };
    let sec = |is_inter, tx_size_sqr| S::SecTxType {
        is_inter,
        tx_size_sqr,
    };
    for (sel, exp) in [
        (
            tdp(0, 0, 2),
            d::DEFAULT_TX_DO_PARTITION_CDF[0][0][2].as_slice(),
        ),
        (
            t23(1, 0, 1),
            d::DEFAULT_TX_2OR3_PARTITION_TYPE_CDF[1][0][1].as_slice(),
        ),
        (
            tpt(0, 1, 3, false),
            d::DEFAULT_TX_PARTITION_TYPE_CDF[0][1][3].as_slice(),
        ),
        (
            tpt(1, 0, 4, true),
            d::DEFAULT_TX_PARTITION_TYPE_REDUCED_CDF[1][0][4].as_slice(),
        ),
        (fsc(2, 4), d::DEFAULT_FSC_MODE_CDF[2][4].as_slice()),
        (
            S::MrlIndex { ctx: 2 },
            d::DEFAULT_MRL_INDEX_CDF[2].as_slice(),
        ),
        (
            S::MrlSecIndex { ctx: 1 },
            d::DEFAULT_MRL_SEC_INDEX_CDF[1].as_slice(),
        ),
        (
            S::MorphPred { ctx: 2 },
            d::DEFAULT_MORPH_PRED_CDF[2].as_slice(),
        ),
        (
            S::IntraTxTypeSet1 { tx_size_sqr: 2 },
            d::DEFAULT_INTRA_TX_TYPE_SET1_CDF[2].as_slice(),
        ),
        (
            S::IntraTxTypeSet2 { tx_size_sqr: 1 },
            d::DEFAULT_INTRA_TX_TYPE_SET2_CDF[1].as_slice(),
        ),
        (
            S::IntraTxTypeLong { tx_size_sqr: 3 },
            d::DEFAULT_INTRA_TX_TYPE_LONG_CDF[3].as_slice(),
        ),
        (
            S::IsLongSideDct { is_inter: 0 },
            d::DEFAULT_IS_LONG_SIDE_DCT_CDF[0].as_slice(),
        ),
        (sec(0, 3), d::DEFAULT_SEC_TX_TYPE_CDF[0][3].as_slice()),
        (
            S::MostProbableStxSet,
            d::DEFAULT_MOST_PROBABLE_STX_SET_CDF.as_slice(),
        ),
        (
            S::MostProbableStxSetAdst,
            d::DEFAULT_MOST_PROBABLE_STX_SET_ADST_CDF.as_slice(),
        ),
        (S::CctxType, d::DEFAULT_CCTX_TYPE_CDF.as_slice()),
    ] {
        assert_row(&mut tile, sel, exp);
    }
    oob! { tile;
        tdp(2, 0, 0), TxDoPartition, "fsc_mode", 2;
        tpt(0, 0, 14, true), TxPartitionTypeReduced, "ctx", 14;
        fsc(4, 0), FscMode, "ctx", 4;
        S::MrlIndex { ctx: 3 }, MrlIndex, "ctx", 3;
        S::MrlSecIndex { ctx: 3 }, MrlSecIndex, "ctx", 3;
        S::MorphPred { ctx: 3 }, MorphPred, "ctx", 3;
        S::IntraTxTypeSet1 { tx_size_sqr: 3 }, IntraTxTypeSet1, "tx_size_sqr", 3;
        S::IntraTxTypeSet2 { tx_size_sqr: 3 }, IntraTxTypeSet2, "tx_size_sqr", 3;
        S::IntraTxTypeLong { tx_size_sqr: 4 }, IntraTxTypeLong, "tx_size_sqr", 4;
        S::IsLongSideDct { is_inter: 2 }, IsLongSideDct, "is_inter", 2;
        sec(2, 0), SecTxType, "is_inter", 2;
        sec(0, 5), SecTxType, "tx_size_sqr", 5;
        fsc(0, 6), FscMode, "bsize_group", 6;
    }
}

#[test]
fn coeff_base_rows_load_defaults_and_select_by_family() {
    let base_lf = C::BaseLf {
        tx_size: 4,
        ctx: 32,
        tcq_ctx: 0,
    };
    let cases: &[(usize, C, &[u16])] = &[
        (
            1,
            C::Base {
                tx_size: 2,
                ctx: 3,
                tcq_ctx: 1,
            },
            &d::DEFAULT_COEFF_BASE_CDF[1][2][3][1],
        ),
        (2, C::BasePh { ctx: 4 }, &d::DEFAULT_COEFF_BASE_PH_CDF[2][4]),
        (
            2,
            C::BaseUv { ctx: 11 },
            &d::DEFAULT_COEFF_BASE_UV_CDF[2][11],
        ),
        (3, base_lf, &d::DEFAULT_COEFF_BASE_LF_CDF[3][4][32][0]),
        (
            0,
            C::BaseLfUv { ctx: 11 },
            &d::DEFAULT_COEFF_BASE_LF_UV_CDF[0][11],
        ),
        (
            1,
            C::BaseEob { tx_size: 2, ctx: 3 },
            &d::DEFAULT_COEFF_BASE_EOB_CDF[1][2][3],
        ),
        (
            2,
            C::BaseEobUv { ctx: 3 },
            &d::DEFAULT_COEFF_BASE_EOB_UV_CDF[2][3],
        ),
        (
            1,
            C::BaseBob {
                tx_size_ctx: 2,
                ctx: 1,
            },
            &d::DEFAULT_COEFF_BASE_BOB_CDF[1][2][1],
        ),
        (
            3,
            C::BaseIdtx {
                tx_size_ctx: 2,
                ctx: 6,
            },
            &d::DEFAULT_COEFF_BASE_IDTX_CDF[3][2][6],
        ),
        (
            3,
            C::BaseLfEob { tx_size: 4, ctx: 3 },
            &d::DEFAULT_COEFF_BASE_LF_EOB_CDF[3][4][3],
        ),
        (
            1,
            C::BaseLfEobUv { ctx: 3 },
            &d::DEFAULT_COEFF_BASE_LF_EOB_UV_CDF[1][3],
        ),
        (2, C::Br { ctx: 6 }, &d::DEFAULT_COEFF_BR_CDF[2][6]),
        (3, C::BrUv { ctx: 3 }, &d::DEFAULT_COEFF_BR_UV_CDF[3][3]),
        (1, C::BrLf { ctx: 13 }, &d::DEFAULT_COEFF_BR_LF_CDF[1][13]),
        (
            2,
            C::BrIdtx {
                tx_size_ctx: 1,
                ctx: 6,
            },
            &d::DEFAULT_COEFF_BR_IDTX_CDF[2][1][6],
        ),
        (
            0,
            C::IdtxSign {
                tx_size_ctx: 2,
                ctx: 8,
            },
            &d::DEFAULT_IDTX_SIGN_CDF[0][2][8],
        ),
    ];
    for &(q, sel, expected) in cases {
        assert_row(&mut tile_for_q(q), S::Coeff(sel), expected);
    }
}

#[test]
fn coeff_base_selectors_reject_out_of_range_axes() {
    let mut tile = def_tile();
    let sc = S::Coeff;
    oob! { tile;
        sc(C::BaseLfEob { tx_size: 5, ctx: 0 }), CoeffBaseLfEob, "tx_size", 5;
        sc(C::BasePh { ctx: 5 }), CoeffBasePh, "ctx", 5;
        sc(C::BaseBob { tx_size_ctx: 3, ctx: 0 }), CoeffBaseBob, "tx_size_ctx", 3;
        sc(C::BaseBob { tx_size_ctx: 0, ctx: 3 }), CoeffBaseBob, "ctx", 3;
        sc(C::BaseIdtx { tx_size_ctx: 0, ctx: 7 }), CoeffBaseIdtx, "ctx", 7;
        sc(C::BaseUv { ctx: 12 }), CoeffBaseUv, "ctx", 12;
        sc(C::Base { tx_size: 0, ctx: 0, tcq_ctx: 2 }), CoeffBase, "tcq_ctx", 2;
        sc(C::BrLf { ctx: 14 }), CoeffBrLf, "ctx", 14;
        sc(C::BrIdtx { tx_size_ctx: 0, ctx: 7 }), CoeffBrIdtx, "ctx", 7;
        sc(C::IdtxSign { tx_size_ctx: 0, ctx: 9 }), IdtxSign, "ctx", 9;
    }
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
    eqs! {
        fc.coeff_base()[2][3][1] => d::DEFAULT_COEFF_BASE_CDF[0][2][3][1];
        fc.coeff_base_ph()[4] => d::DEFAULT_COEFF_BASE_PH_CDF[0][4];
        fc.coeff_base_lf_uv()[11] => d::DEFAULT_COEFF_BASE_LF_UV_CDF[0][11];
        fc.coeff_br_lf()[13] => d::DEFAULT_COEFF_BR_LF_CDF[0][13];
        fc.coeff_base_bob()[2][1] => d::DEFAULT_COEFF_BASE_BOB_CDF[0][2][1];
        fc.coeff_base_idtx()[2][6] => d::DEFAULT_COEFF_BASE_IDTX_CDF[0][2][6];
        fc.coeff_br_idtx()[1][6] => d::DEFAULT_COEFF_BR_IDTX_CDF[0][1][6];
        fc.idtx_sign()[2][8] => d::DEFAULT_IDTX_SIGN_CDF[0][2][8];
    }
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
        assert!(read_row(&mut tile, sel) != before && s.consumed_bits() != consumed_before);
    }
}

#[test]
fn banks_blending_selectors_save_policy_and_resets() {
    assert!(DEFAULT_TILE_CDF_ROWS.rows_valid());
    assert!(DEFAULT_COEFF_CDF_ROWS.iter().all(CoeffCdfRows::rows_valid));
    let mut bad = DEFAULT_TILE_CDF_ROWS;
    bad.use_gdf()[0] = CDF_PROB_SCALE as u16 + 1;
    assert!(!bad.rows_valid() && core::mem::size_of::<TileCdfError>() <= 16);

    let blend_prob = |cur: u16, sv: u16| {
        let cur = CDF_PROB_SCALE - u32::from(cur);
        let sv = CDF_PROB_SCALE - u32::from(sv);
        (CDF_PROB_SCALE - ((sv + 7 * cur + 4) >> 3)) as u16
    };
    let blend_cnt = |cur: u16, sv: u16| ((u32::from(sv) + 7 * u32::from(cur) + 4) >> 3) as u16;
    let (mut f, mut sv) = (
        FrameCdfSubset::from_defaults(),
        FrameCdfSubset::from_defaults(),
    );
    let cs = CDF_COUNT_SHIFT;
    *f.rows.delta_q() = [
        9000,
        12_000,
        15_000,
        18_000,
        21_000,
        24_000,
        27_000,
        30 + (12 << cs),
        0,
    ];
    *sv.rows.delta_q() = [
        11_000,
        13_000,
        17_000,
        19_000,
        22_000,
        26_000,
        28_000,
        31 + (28 << cs),
        0,
    ];
    f.rows.block.tip_mode()[1] = [10_000, 28 + (9 << cs), 0];
    sv.rows.block.tip_mode()[1] = [14_000, 30 + (32 << cs), 0];
    let (odq, sdq) = (*f.rows.delta_q(), *sv.rows.delta_q());
    let (otip, saved_tip) = (f.rows.block.tip_mode()[1], sv.rows.block.tip_mode()[1]);
    f.blend_from_saved(&sv);
    for i in 0..DELTA_Q_CDF_ROW_LEN - 2 {
        assert_eq!(f.rows.delta_q()[i], blend_prob(odq[i], sdq[i]));
    }
    eqs! {
        f.rows.delta_q()[DELTA_Q_CDF_ROW_LEN - 2..] => [30 + (blend_cnt(12, 28) << cs), 0];
        f.rows.block.tip_mode()[1] => [blend_prob(otip[0], saved_tip[0]), 28 + (blend_cnt(9, 32) << cs), 0];
    }

    for (q, q_idx) in Q_CONTEXT_BASE_Q_IDX.into_iter().enumerate() {
        let mut fr = FrameCdfSubset::default_for_base_q(q_idx);
        let b = &mut fr.rows.block;
        eqs! {
            *b.coeff.txb_skip() => d::DEFAULT_TXB_SKIP_CDF[q];
            *b.coeff.dc_sign() => d::DEFAULT_DC_SIGN_CDF[q];
            *b.coeff.eob_pt_1024() => d::DEFAULT_EOB_PT_1024_CDF[q];
            *b.coeff.coeff_base() => d::DEFAULT_COEFF_BASE_CDF[q];
            *b.coeff.idtx_sign() => d::DEFAULT_IDTX_SIGN_CDF[q];
            *b.y_mode_set() => d::DEFAULT_Y_MODE_SET_CDF;
        }
    }

    let mut frame = FrameCdfSubset::from_defaults();
    let mut tile = frame.tile_copy();
    assert_rows_1d(&mut tile, &d::DEFAULT_COMP_MODE_CDF, |ctx| S::CompMode {
        ctx,
    });
    assert_rows_1d(&mut tile, &d::DEFAULT_IS_JOINT_CDF, |ctx| S::IsJoint {
        ctx,
    });
    assert_row(&mut tile, S::JmvdScaleMode, &d::DEFAULT_JMVD_SCALE_MODE_CDF);
    assert_row(
        &mut tile,
        S::JmvdAdaptiveScaleMode,
        &d::DEFAULT_JMVD_ADAPTIVE_SCALE_MODE_CDF,
    );
    let cmnj = |ctx| S::CompoundModeNonJoint { ctx };
    assert_rows_1d(&mut tile, &d::DEFAULT_COMPOUND_MODE_NON_JOINT_CDF, cmnj);
    assert_row(&mut tile, S::CompoundType, &d::DEFAULT_COMPOUND_TYPE_CDF);
    assert_rows_1d(&mut tile, &d::DEFAULT_COMP_GROUP_IDX_CDF, |ctx| {
        S::CompGroupIdx { ctx }
    });
    assert_rows_1d(&mut tile, &d::DEFAULT_CWP_IDX_CDF, |idx| S::CwpIdx { idx });
    assert_rows_1d(&mut tile, &d::DEFAULT_USE_OPTFLOW_CDF, |ctx| {
        S::UseOptflow { ctx }
    });
    for (ctx, rows) in d::DEFAULT_COMP_REF0_CDF.iter().enumerate() {
        assert_rows_1d(&mut tile, rows, |ref_idx| S::CompRef0 { ctx, ref_idx });
    }
    for (ctx, banks) in d::DEFAULT_COMP_REF1_CDF.iter().enumerate() {
        for (bit_type, rows) in banks.iter().enumerate() {
            assert_rows_1d(&mut tile, rows, |ref_idx| S::CompRef1 {
                ctx,
                bit_type,
                ref_idx,
            });
        }
    }
    assert_rows_1d(&mut tile, &d::DEFAULT_TIP_MODE_CDF, |ctx| S::TipMode {
        ctx,
    });
    assert_rows_1d(&mut tile, &d::DEFAULT_SKIP_DRL_MODE_CDF, |idx| {
        S::SkipDrlMode { idx }
    });
    assert_row(&mut tile, S::TipPredMode, &d::DEFAULT_TIP_PRED_MODE_CDF);
    assert_rows_1d(&mut tile, &d::DEFAULT_TIP_DRL_MODE_CDF, |idx| {
        S::TipDrlMode { idx }
    });
    assert_rows_1d(&mut tile, &d::DEFAULT_SKIP_MODE_CDF, |ctx| S::SkipMode {
        ctx,
    });
    tile.with_row_mut(S::CompMode { ctx: 0 }, |row| row[0] = 12_345)
        .unwrap();
    assert_eq!(frame.rows.block.comp_mode()[0], d::DEFAULT_COMP_MODE_CDF[0]);

    let row = read_row(&mut tile, ds(0, 0));
    assert_eq!(
        (row.as_slice(), row.len()),
        (DEFAULT_DO_SPLIT_CDF[0][0].as_slice(), CDF_ROW_LEN)
    );
    for (sel, exp) in [
        (dep(1, 63), DEFAULT_DO_EXT_PARTITION_CDF[1][63].as_slice()),
        (
            du4(1, 63),
            DEFAULT_DO_UNEVEN_4WAY_PARTITION_CDF[1][63].as_slice(),
        ),
        (rt(1, 63), DEFAULT_RECT_TYPE_CDF[1][63].as_slice()),
        (dsq(0, 0), DEFAULT_DO_SQUARE_SPLIT_CDF[0][0].as_slice()),
        (
            S::LosslessInterTxType,
            d::DEFAULT_LOSSLESS_INTER_TX_TYPE_CDF.as_slice(),
        ),
    ] {
        assert_row(&mut tile, sel, exp);
    }
    oob! { tile;
        S::CompMode { ctx: 5 }, CompMode, "ctx", 5;
        S::IsJoint { ctx: 2 }, IsJoint, "ctx", 2;
        S::CompoundModeNonJoint { ctx: 5 }, CompoundModeNonJoint, "ctx", 5;
        S::CompGroupIdx { ctx: 12 }, CompGroupIdx, "ctx", 12;
        S::CwpIdx { idx: 4 }, CwpIdx, "idx", 4;
        S::CompRef0 { ctx: 3, ref_idx: 0 }, CompRef0, "ctx", 3;
        S::CompRef1 { ctx: 3, bit_type: 0, ref_idx: 0 }, CompRef1, "ctx", 3;
        S::SkipDrlMode { idx: 3 }, SkipDrlMode, "idx", 3;
        S::TipDrlMode { idx: 3 }, TipDrlMode, "idx", 3;
        S::TipMode { ctx: 3 }, TipMode, "ctx", 3;
        S::SkipMode { ctx: 3 }, SkipMode, "ctx", 3;
        dsq(1, 0), DoSquareSplit, "plane_start", 1;
        ds(0, 64), DoSplit, "ctx", 64;
        dep(2, 0), DoExtPartition, "plane_start", 2;
        rt(2, 0), RectType, "plane_start", 2;
        rt(0, 64), RectType, "ctx", 64;
        du4(0, 64), DoUneven4WayPartition, "ctx", 64;
    }

    let p = |c, r, p, a, u, t| tile_cdf_save_policy(TileCdfPolicyInput::new(c, r, p, a, u), t);
    let single = p(1, 1, false, false, 0, 0).unwrap();
    let avg = p(2, 2, true, true, 0, 2).unwrap();
    let not_avg = p(16, 1, true, true, 0, 8).unwrap();
    eqs! {
        (single.num_log2, single.copy_cdf, single.avg_cdf) => (0, true, false);
        (avg.num_log2, avg.avg_cdf, avg.copy_cdf) => (2, true, false);
        (not_avg.num_log2, not_avg.avg_cdf) => (3, false);
    }
    assert!(p(2, 2, false, false, 3, 3).unwrap().copy_cdf);
    let e_ovf = p(u32::MAX, 2, false, false, 0, 0);
    let e_oob = p(2, 2, false, false, 4, 0);
    assert!(matches!(e_ovf, Err(TileCdfError::TileCountOverflow { .. })));
    assert!(matches!(
        e_oob,
        Err(TileCdfError::ContextUpdateTileOutOfRange { .. })
    ));

    let mut initial = FrameCdfSubset::from_defaults();
    initial.rows.do_split()[0][0] = [20_000, 7, 20];
    let mut output = FrameCdfSubset::from_defaults();
    let out_ptr = std::ptr::from_ref(output.rows.as_ref());
    output.reset_output_from(&initial);
    assert_eq!(
        (&output, std::ptr::from_ref(output.rows.as_ref())),
        (&initial, out_ptr)
    );

    let src = FrameCdfSubset::default_for_base_q(255);
    let mut reused = FrameCdfSubset::from_defaults();
    let rows_ptr = std::ptr::from_ref(reused.rows.as_ref());
    reused.reset_from(&src);
    assert_eq!(
        (std::ptr::from_ref(reused.rows.as_ref()), &reused),
        (rows_ptr, &src)
    );
    reused.reset_to_defaults(0);
    let def = FrameCdfSubset::from_defaults();
    assert_eq!(
        (std::ptr::from_ref(reused.rows.as_ref()), &reused),
        (rows_ptr, &def)
    );
    reused.reset_to_defaults(255);
    assert_eq!(reused, src);
}
