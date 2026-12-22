// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(crate) fn uniform_3x1_tile_info(fb: &mut Bits, ctx_id: u32) {
    tbits! { fb; raw("111"), f(ctx_id, 2), f(0, 2) }
}
pub(crate) fn clk_frame_with_qm_reference(level: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    clk_frame_until_tile_info(&mut fb, 16, 16, (8, 8));
    tbits! { fb; bit(1), f(100, 9), raw("01"), f(level, 4), raw("10") }
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}
pub(crate) fn qm_default_level_obu_chroma(level: u32) -> Vec<u8> {
    bits_obu!(QM_HEADER; f(1 << level, 15), raw("111"), align())
}
pub(crate) fn qm_default_level_obu_chroma_at_layer(level: u32, t: u8, m: u8) -> Vec<u8> {
    bits_obu!(layer 22, t, m, 0; f(1 << level, 15), raw("111"), align())
}
pub(crate) fn qm_reset_obu_chroma() -> Vec<u8> {
    bits_obu!(QM_HEADER; f(0, 15), raw("11"), align())
}
pub(crate) fn ras_frame_confirmed_reset() -> Vec<u8> {
    bits_obu!(RAS_HEADER; bit(1), uvlc(0), uvlc(0), zeros(6))
}
pub(crate) fn ras_frame_truncated_before_reset() -> Vec<u8> {
    bits_obu!(RAS_HEADER; bit(1), uvlc(0), uvlc(0), bit(0), f(7, 3))
}
pub(crate) fn intra_only_frame_with_qm_reference(level: u32) -> Vec<u8> {
    bits_obu!(RTG_HEADER; bit(1), uvlc(0), uvlc(0), raw("011"), f(0, 1), f(15, 8), f(15, 8), f(1, 8), zeros(3), bit(1), f(100, 9), raw("01"), f(level, 4), raw("10"))
}
pub(crate) fn ras_frame_truncated_inside_ref_frame_idx(nref: u32) -> Vec<u8> {
    bits_obu!(RAS_HEADER; bit(1), uvlc(0), uvlc(0), zeros(6), f(0, nref), bit(1), f(7, 3))
}
pub(crate) fn switch_frame_rps_truncated_inside_ref_frame_idx(nref: u32) -> Vec<u8> {
    bits_obu!(0x28; bit(1), uvlc(0), uvlc(0), bit(1), zeros(2), f(0, nref), f(7, 3))
}

#[test]
fn a_qm_index_past_the_coded_sets_is_an_error() {
    let frame = |qm_index| {
        let mut fb = Bits::default();
        clk_frame_until_tile_info(&mut fb, 16, 16, (8, 8));
        tbits! { fb; bit(1), f(100, 9), bit(1), zeros(8 * 3), bit(1), f(2, 2) }
        for _ in 0..3 {
            tbits! { fb; f(15, 4), bit(1) }
        }
        fb.bit(0);
        for _ in 0..8 {
            fb.f(qm_index, 2);
        }
        annex_b_obu(CLK_HEADER, &fb.into_bytes())
    };
    let base = td_and_frame_core_seq(FrameCoreSeq::base());
    let rule = "frame-header/qm-index-out-of-range";
    chk!(sec rule, "6.17.2"; &base, frame(3));
    chk!(noerrs &[rule]; &base, frame(2));
}

#[test]
fn frame_tile_qm_cases_1() {
    let mut fb = Bits::default();
    clk_frame_until_tile_info(&mut fb, 4160, 16, (13, 8));
    fb.bit(0);
    for s in 0..65u32 {
        ns_zero(&mut fb, (65 - s).min(64));
    }
    ns_zero(&mut fb, 1);
    fb.zeros(9);
    quant_seg_tail(&mut fb);
    let sw = FrameCoreSeq {
        frame_width_bits_minus_1: 12,
        max_frame_width_minus_1: 4159,
        ..FrameCoreSeq::base()
    };
    chk!(both_sec "frame-header/tile-cols-out-of-range", "6.17.7.2", "frame-header/context-update-tile-id-out-of-range"; td_and_frame_core_seq(sw), annex_b_obu(CLK_HEADER, &fb.into_bytes()));

    let mut fb = Bits::default();
    clk_frame_until_tile_info(&mut fb, 16, 4160, (8, 13));
    fb.bit(0);
    ns_zero(&mut fb, 1);
    for s in 0..65u32 {
        ns_zero(&mut fb, 65 - s);
    }
    fb.zeros(9);
    quant_seg_tail(&mut fb);
    let sh = FrameCoreSeq {
        frame_height_bits_minus_1: 12,
        max_frame_height_minus_1: 4159,
        ..FrameCoreSeq::base()
    };
    chk!(sec "frame-header/tile-rows-out-of-range", "6.17.7.2"; td_and_frame_core_seq(sh), annex_b_obu(CLK_HEADER, &fb.into_bytes()));

    let prefix = td_and_frame_core_seq(FrameCoreSeq {
        max_frame_width_minus_1: 159,
        ..FrameCoreSeq::base()
    });
    let build = |ctx_id| {
        let mut fb = Bits::default();
        clk_frame_until_tile_info(&mut fb, 160, 16, (8, 8));
        uniform_3x1_tile_info(&mut fb, ctx_id);
        quant_seg_tail(&mut fb);
        annex_b_obu(CLK_HEADER, &fb.into_bytes())
    };
    let off = prefix.len() as u64 + 1;
    let r = validate(&obus![&prefix, build(3)]);
    assert!(r.errors().any(
        |d| d.rule_id == "frame-header/context-update-tile-id-out-of-range"
            && d.spec_section.as_deref() == Some("6.17.7.2")
            && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(off)
    ));
    chk!(noerrs &["frame-header/tile-cols-out-of-range", "frame-header/tile-rows-out-of-range", "frame-header/context-update-tile-id-out-of-range"]; &prefix, build(2));

    let base = td_and_frame_core_seq(FrameCoreSeq::base());
    let (qm0, clk0, clk15) = (
        qm_default_level_obu_chroma(0),
        clk_frame_with_qm_reference(0),
        clk_frame_with_qm_reference(15),
    );
    let r = validate(&obus![&base, qm_default_level_obu(0), &clk0]);
    assert_err_sec(&r, "frame-header/qm-plane-count-mismatch", "6.17.6.2");
    assert_err_count(&r, "frame-header/qm-plane-count-mismatch", 1);
    chk_cases! {
        "frame-header/qm-plane-count-mismatch" => [&base, &clk0] => false, [&base, &qm0, &clk0] => false, [&base, qm_default_level_obu(0), &clk15] => false;
        "frame-header/qm-level-unavailable" => [&base, &qm0, &clk0] => false, [&base, &clk15] => false, [&base, &qm0, td(), &qm0, &clk0] => false;
    }
    chk!(sec "frame-header/qm-level-unavailable", "7.3.8.9"; &base, &clk0);
    chk!(sec "frame-header/qm-level-unavailable", "7.3.8.9"; &base, &qm0, td(), &clk0);
    chk!(opt ext_hls_empty(), ok "frame-header/qm-level-unavailable"; &base, &clk0);
}

#[test]
fn frame_tile_qm_batch_3() {
    let lt = td_and_frame_core_seq(FrameCoreSeq {
        long_term_frame_id_bits: 4,
        ..FrameCoreSeq::base()
    });
    let lt_m1 = td_and_frame_core_seq(FrameCoreSeq {
        long_term_frame_id_bits: 4,
        max_mlayer_id: 1,
        explicit_ref_frame_map: true,
        ..FrameCoreSeq::base()
    });
    let sw_m1 = td_and_frame_core_seq(FrameCoreSeq {
        explicit_ref_frame_map: true,
        max_mlayer_id: 1,
        ..FrameCoreSeq::base()
    });
    let (qm_rst, qm0, intra) = (
        qm_reset_obu_chroma(),
        qm_default_level_obu_chroma(0),
        intra_only_frame_with_qm_reference(0),
    );
    chk_cases! { sec "frame-header/qm-level-unavailable", "7.3.8.9" =>
        [&lt, &qm_rst, td(), ras_frame_truncated_before_reset(), td(), &intra] => false,
        [&lt, &qm_rst, td(), ras_frame_confirmed_reset(), td(), &intra] => true,
        [&lt, &qm0, td(), ras_frame_confirmed_reset(), td(), &intra] => true,
        [&lt_m1, &qm0, td(), ras_frame_explicit_map_at_layer(1, 0, 1, 8, 1), td(), &intra] => false,
        [&lt, &qm_rst, td(), ras_frame_truncated_before_reset(), td(), &qm_rst, &intra] => false,
        [td_and_seq_header(0, 0, 0), &qm_rst, td(), frame_obu_direct_seq_ref(0x28, 5), td(), &intra] => false,
        [td_and_frame_core_seq(FrameCoreSeq::base()), &qm_rst, td(), frame_obu_direct_seq_ref(CLK_HEADER, 5), td(), &intra] => true,
        [&lt, &qm_rst, td(), frame_obu_direct_seq_ref(RAS_HEADER, 5), td(), &intra] => false,
        [&lt_m1, &qm_rst, td(), ras_frame_truncated_inside_ref_frame_idx(8), td(), &intra] => true,
        [sw_m1, &qm_rst, td(), switch_frame_rps_truncated_inside_ref_frame_idx(8), td(), &intra] => true;
    }
    let deps = &[
        "frame-header/qm-mlayer-dependency-missing",
        "frame-header/qm-tlayer-dependency-missing",
    ];
    let m1 = obus![
        td_and_frame_core_seq(FrameCoreSeq {
            max_mlayer_id: 1,
            ..FrameCoreSeq::base()
        }),
        qm_default_level_obu_chroma_at_layer(0, 0, 1),
        &intra
    ];
    check_sec(&m1, deps[0], "6.17.6.2");
    assert_no_errs(&validate_opts(&m1, &ext_hls_empty()), deps);
    chk!(both_sec deps[1], "6.17.6.2", deps[0]; td_and_frame_core_seq(FrameCoreSeq { max_tlayer_id: 1, ..FrameCoreSeq::base() }), qm_default_level_obu_chroma_at_layer(0, 1, 0), &intra);
    chk!(noerrs deps; td_and_frame_core_seq(FrameCoreSeq { max_mlayer_id: 1, max_tlayer_id: 1, ..FrameCoreSeq::base() }), qm_default_level_obu_chroma_at_layer(0, 0, 0), &intra);
    chk!(err "hls/unavailable-sequence-header"; td_and_seq_header(0, 1, 1), frame_obu_direct_seq_ref(CLK_HEADER, 5));
}
