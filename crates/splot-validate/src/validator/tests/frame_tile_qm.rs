// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn frame_tile_qm_batch_1() {
    let mut fb = Bits::default();
    clk_frame_until_tile_info(&mut fb, 4160, 16, (13, 8));
    fb.bit(0);
    for s in 0..65u32 {
        ns_zero(&mut fb, (65 - s).min(64));
    }
    ns_zero(&mut fb, 1);
    fb.zeros(9);
    quant_seg_tail(&mut fb);
    let seq_w = FrameCoreSeq {
        frame_width_bits_minus_1: 12,
        max_frame_width_minus_1: 4159,
        ..FrameCoreSeq::base()
    };
    let r = validate(&obus![
        td_and_frame_core_seq(seq_w),
        annex_b_obu(CLK_HEADER, &fb.into_bytes())
    ]);
    assert_err_sec(&r, "frame-header/tile-cols-out-of-range", "6.17.7.2");
    assert_no_err(&r, "frame-header/context-update-tile-id-out-of-range");

    let mut fb = Bits::default();
    clk_frame_until_tile_info(&mut fb, 16, 4160, (8, 13));
    fb.bit(0);
    ns_zero(&mut fb, 1);
    for s in 0..65u32 {
        ns_zero(&mut fb, 65 - s);
    }
    fb.zeros(9);
    quant_seg_tail(&mut fb);
    let seq_h = FrameCoreSeq {
        frame_height_bits_minus_1: 12,
        max_frame_height_minus_1: 4159,
        ..FrameCoreSeq::base()
    };
    check_sec(
        &obus![
            td_and_frame_core_seq(seq_h),
            annex_b_obu(CLK_HEADER, &fb.into_bytes())
        ],
        "frame-header/tile-rows-out-of-range",
        "6.17.7.2",
    );
}

pub(in crate::validator::tests) fn uniform_3x1_tile_info(
    fb: &mut Bits,
    context_update_tile_id: u32,
) {
    tbits! { fb; raw("111"), f(context_update_tile_id, 2), f(0, 2) }
}

#[test]
fn frame_tile_qm_batch_2() {
    let seq = FrameCoreSeq {
        max_frame_width_minus_1: 159,
        ..FrameCoreSeq::base()
    };
    let build = |ctx_id| {
        let mut fb = Bits::default();
        clk_frame_until_tile_info(&mut fb, 160, 16, (8, 8));
        uniform_3x1_tile_info(&mut fb, ctx_id);
        quant_seg_tail(&mut fb);
        annex_b_obu(CLK_HEADER, &fb.into_bytes())
    };
    let prefix = td_and_frame_core_seq(seq);
    let off = prefix.len() as u64 + 1;
    let r = validate(&obus![&prefix, build(3)]);
    assert!(r.errors().any(|d| {
        d.rule_id == "frame-header/context-update-tile-id-out-of-range"
            && d.spec_section.as_deref() == Some("6.17.7.2")
            && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(off)
    }));
    assert_no_errs(
        &validate(&obus![&prefix, build(2)]),
        &[
            "frame-header/tile-cols-out-of-range",
            "frame-header/tile-rows-out-of-range",
            "frame-header/context-update-tile-id-out-of-range",
        ],
    );
}

pub(in crate::validator::tests) fn clk_frame_with_qm_reference(level: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    clk_frame_until_tile_info(&mut fb, 16, 16, (8, 8));
    tbits! { fb; bit(1), f(100, 9), raw("01"), f(level, 4), raw("10") }
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) fn qm_default_level_obu_chroma(level: u32) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(1 << level, 15), raw("111"), align() }
    annex_b_obu(QM_HEADER, &b.into_bytes())
}

pub(in crate::validator::tests) fn qm_default_level_obu_chroma_at_layer(
    level: u32,
    tlayer: u8,
    mlayer: u8,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(1 << level, 15), raw("111"), align() }
    annex_b_obu_with_header(&layer_obu_header(22, tlayer, mlayer, 0), &b.into_bytes())
}

pub(in crate::validator::tests) fn qm_reset_obu_chroma() -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 15), raw("11"), align() }
    annex_b_obu(QM_HEADER, &b.into_bytes())
}

#[test]
fn validator_flags_frame_qm_plane_count_mismatch() {
    let r = validate(&obus![
        td_and_frame_core_seq(FrameCoreSeq::base()),
        qm_default_level_obu(0),
        clk_frame_with_qm_reference(0)
    ]);
    assert_err_sec(&r, "frame-header/qm-plane-count-mismatch", "6.17.6.2");
    assert_err_count(&r, "frame-header/qm-plane-count-mismatch", 1);
}

#[test]
fn frame_tile_qm_cases_1() {
    let base = td_and_frame_core_seq(FrameCoreSeq::base());
    let qm0 = qm_default_level_obu_chroma(0);
    let clk0 = clk_frame_with_qm_reference(0);
    let clk15 = clk_frame_with_qm_reference(15);
    for data in [
        obus![&base, &clk0],
        obus![&base, &qm0, &clk0],
        obus![&base, qm_default_level_obu(0), &clk15],
    ] {
        check_ok(&data, "frame-header/qm-plane-count-mismatch");
    }
    check_sec(
        &obus![&base, &clk0],
        "frame-header/qm-level-unavailable",
        "7.3.8.9",
    );
    check_sec(
        &obus![&base, &qm0, td(), &clk0],
        "frame-header/qm-level-unavailable",
        "7.3.8.9",
    );
    for data in [
        obus![&base, &qm0, &clk0],
        obus![&base, &clk15],
        obus![&base, &qm0, td(), &qm0, &clk0],
    ] {
        check_ok(&data, "frame-header/qm-level-unavailable");
    }
    assert_no_err(
        &validate_opts(&obus![&base, &clk0], &ext_hls_empty()),
        "frame-header/qm-level-unavailable",
    );
}

pub(in crate::validator::tests) fn ras_frame_confirmed_reset() -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(6) }
    annex_b_obu(RAS_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) fn ras_frame_truncated_before_reset() -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(0), f(7, 3) }
    annex_b_obu(RAS_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) fn intra_only_frame_with_qm_reference(level: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("011"), f(0, 1), f(15, 8), f(15, 8), f(1, 8), zeros(3),
    bit(1), f(100, 9), raw("01"), f(level, 4), raw("10") }
    annex_b_obu(RTG_HEADER, &fb.into_bytes())
}

#[test]
fn frame_tile_qm_batch_3() {
    let lt_seq = td_and_frame_core_seq(FrameCoreSeq {
        long_term_frame_id_bits: 4,
        ..FrameCoreSeq::base()
    });
    let lt_m1 = td_and_frame_core_seq(FrameCoreSeq {
        long_term_frame_id_bits: 4,
        max_mlayer_id: 1,
        explicit_ref_frame_map: true,
        ..FrameCoreSeq::base()
    });
    let qm_rst = qm_reset_obu_chroma();
    let qm0 = qm_default_level_obu_chroma(0);
    let intra = intra_only_frame_with_qm_reference(0);
    for (data, want) in [
        (
            obus![
                &lt_seq,
                &qm_rst,
                td(),
                ras_frame_truncated_before_reset(),
                td(),
                &intra
            ],
            false,
        ),
        (
            obus![
                &lt_seq,
                &qm_rst,
                td(),
                ras_frame_confirmed_reset(),
                td(),
                &intra
            ],
            true,
        ),
        (
            obus![
                &lt_seq,
                &qm0,
                td(),
                ras_frame_confirmed_reset(),
                td(),
                &intra
            ],
            true,
        ),
        (
            obus![
                &lt_m1,
                &qm0,
                td(),
                ras_frame_explicit_map_at_layer(1, 0, 1, 8, 1),
                td(),
                &intra
            ],
            false,
        ),
        (
            obus![
                &lt_seq,
                &qm_rst,
                td(),
                ras_frame_truncated_before_reset(),
                td(),
                &qm_rst,
                &intra
            ],
            false,
        ),
        (
            obus![
                td_and_seq_header(0, 0, 0),
                &qm_rst,
                td(),
                frame_obu_direct_seq_ref(0x28, 5),
                td(),
                &intra
            ],
            false,
        ),
        (
            obus![
                td_and_frame_core_seq(FrameCoreSeq::base()),
                &qm_rst,
                td(),
                frame_obu_direct_seq_ref(CLK_HEADER, 5),
                td(),
                &intra
            ],
            true,
        ),
        (
            obus![
                &lt_seq,
                &qm_rst,
                td(),
                frame_obu_direct_seq_ref(RAS_HEADER, 5),
                td(),
                &intra
            ],
            false,
        ),
    ] {
        if want {
            check_sec(&data, "frame-header/qm-level-unavailable", "7.3.8.9");
        } else {
            check_ok(&data, "frame-header/qm-level-unavailable");
        }
    }
    let m1 = obus![
        td_and_frame_core_seq(FrameCoreSeq {
            max_mlayer_id: 1,
            ..FrameCoreSeq::base()
        }),
        qm_default_level_obu_chroma_at_layer(0, 0, 1),
        &intra
    ];
    check_sec(&m1, "frame-header/qm-mlayer-dependency-missing", "6.17.6.2");
    assert_no_errs(
        &validate_opts(&m1, &ext_hls_empty()),
        &[
            "frame-header/qm-mlayer-dependency-missing",
            "frame-header/qm-tlayer-dependency-missing",
        ],
    );
    let r = validate(&obus![
        td_and_frame_core_seq(FrameCoreSeq {
            max_tlayer_id: 1,
            ..FrameCoreSeq::base()
        }),
        qm_default_level_obu_chroma_at_layer(0, 1, 0),
        &intra
    ]);
    assert_err_sec(&r, "frame-header/qm-tlayer-dependency-missing", "6.17.6.2");
    assert_no_err(&r, "frame-header/qm-mlayer-dependency-missing");
    assert_no_errs(
        &validate(&obus![
            td_and_frame_core_seq(FrameCoreSeq {
                max_mlayer_id: 1,
                max_tlayer_id: 1,
                ..FrameCoreSeq::base()
            }),
            qm_default_level_obu_chroma_at_layer(0, 0, 0),
            &intra
        ]),
        &[
            "frame-header/qm-mlayer-dependency-missing",
            "frame-header/qm-tlayer-dependency-missing",
        ],
    );
}

pub(in crate::validator::tests) fn ras_frame_truncated_inside_ref_frame_idx(
    num_ref_frames: u32,
) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(6), f(0, num_ref_frames), bit(1), f(7, 3) }
    annex_b_obu(RAS_HEADER, &fb.into_bytes())
}

#[test]
fn validator_qm_ras_truncated_after_reset_point_confirms_reset() {
    let seq = FrameCoreSeq {
        long_term_frame_id_bits: 4,
        explicit_ref_frame_map: true,
        max_mlayer_id: 1,
        num_ref_frames_minus_1: 7,
        ..FrameCoreSeq::base()
    };
    check_sec(
        &obus![
            td_and_frame_core_seq(seq),
            qm_reset_obu_chroma(),
            td(),
            ras_frame_truncated_inside_ref_frame_idx(8),
            td(),
            intra_only_frame_with_qm_reference(0)
        ],
        "frame-header/qm-level-unavailable",
        "7.3.8.9",
    );
}

pub(in crate::validator::tests) fn switch_frame_rps_truncated_inside_ref_frame_idx(
    num_ref_frames: u32,
) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(1), zeros(2), f(0, num_ref_frames), f(7, 3) }
    annex_b_obu(0x28, &fb.into_bytes())
}

#[test]
fn frame_tile_qm_batch_4() {
    let seq = FrameCoreSeq {
        explicit_ref_frame_map: true,
        max_mlayer_id: 1,
        num_ref_frames_minus_1: 7,
        ..FrameCoreSeq::base()
    };
    check_sec(
        &obus![
            td_and_frame_core_seq(seq),
            qm_reset_obu_chroma(),
            td(),
            switch_frame_rps_truncated_inside_ref_frame_idx(8),
            td(),
            intra_only_frame_with_qm_reference(0)
        ],
        "frame-header/qm-level-unavailable",
        "7.3.8.9",
    );
    check_err(
        &obus![
            td_and_seq_header(0, 1, 1),
            frame_obu_direct_seq_ref(CLK_HEADER, 5)
        ],
        "hls/unavailable-sequence-header",
    );
}
