// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn frame_tile_qm_batch_1() {
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq {
            frame_width_bits_minus_1: 12,
            max_frame_width_minus_1: 4159,
            ..FrameCoreSeq::base()
        });
        let mut fb = Bits::default();
        clk_frame_until_tile_info(&mut fb, 4160, 16, (13, 8));
        fb.bit(0);
        for start in 0..65u32 {
            ns_zero(&mut fb, (65 - start).min(64));
        }
        ns_zero(&mut fb, 1);
        fb.zeros(9);
        quant_seg_tail(&mut fb);
        data.extend(annex_b_obu(CLK_HEADER, &fb.into_bytes()));
        let report = validate(&data);
        assert_err_sec(&report, "frame-header/tile-cols-out-of-range", "6.17.7.2");
        assert_no_err(&report, "frame-header/context-update-tile-id-out-of-range");
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq {
            frame_height_bits_minus_1: 12,
            max_frame_height_minus_1: 4159,
            ..FrameCoreSeq::base()
        });
        let mut fb = Bits::default();
        clk_frame_until_tile_info(&mut fb, 16, 4160, (8, 13));
        fb.bit(0);
        ns_zero(&mut fb, 1);
        for start in 0..65u32 {
            ns_zero(&mut fb, 65 - start);
        }
        fb.zeros(9);
        quant_seg_tail(&mut fb);
        data.extend(annex_b_obu(CLK_HEADER, &fb.into_bytes()));
        assert_err_sec(
            &validate(&data),
            "frame-header/tile-rows-out-of-range",
            "6.17.7.2",
        );
    }
}

pub(in crate::validator::tests) fn uniform_3x1_tile_info(
    fb: &mut Bits,
    context_update_tile_id: u32,
) {
    crate::validator::tests::fixtures::tbits! { fb; raw("111"), f(context_update_tile_id, 2) }
    crate::validator::tests::fixtures::tbits! { fb; f(0, 2) }
}

#[test]
fn frame_tile_qm_batch_2() {
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq {
            max_frame_width_minus_1: 159,
            ..FrameCoreSeq::base()
        });
        let frame_obu_offset = data.len() as u64 + 1;
        let mut fb = Bits::default();
        clk_frame_until_tile_info(&mut fb, 160, 16, (8, 8));
        uniform_3x1_tile_info(&mut fb, 3);
        quant_seg_tail(&mut fb);
        data.extend(annex_b_obu(CLK_HEADER, &fb.into_bytes()));
        let report = validate(&data);
        assert!(
            report.errors().any(|d| {
                d.rule_id == "frame-header/context-update-tile-id-out-of-range"
                    && d.spec_section.as_deref() == Some("6.17.7.2")
                    && d.byte_offset.map(splot_core::span::ByteOffset::get)
                        == Some(frame_obu_offset)
            }),
            "expected the § 6.17.7.2 diagnostic at the frame OBU offset \
         {frame_obu_offset}; report was: {report}"
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq {
            max_frame_width_minus_1: 159,
            ..FrameCoreSeq::base()
        });
        let mut fb = Bits::default();
        clk_frame_until_tile_info(&mut fb, 160, 16, (8, 8));
        uniform_3x1_tile_info(&mut fb, 2);
        quant_seg_tail(&mut fb);
        data.extend(annex_b_obu(CLK_HEADER, &fb.into_bytes()));
        let report = validate(&data);
        for rule in [
            "frame-header/tile-cols-out-of-range",
            "frame-header/tile-rows-out-of-range",
            "frame-header/context-update-tile-id-out-of-range",
        ] {
            assert_no_err(&report, rule);
        }
    }
}

pub(in crate::validator::tests) fn clk_frame_with_qm_reference(level: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    clk_frame_until_tile_info(&mut fb, 16, 16, (8, 8));
    crate::validator::tests::fixtures::tbits! { fb; bit(1), f(100, 9), raw("01"), f(level, 4) }
    crate::validator::tests::fixtures::tbits! { fb; raw("10") }
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) fn qm_default_level_obu_chroma(level: u32) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(1 << level, 15), raw("111"), align() }
    annex_b_obu(QM_HEADER, &bits.into_bytes())
}

pub(in crate::validator::tests) fn qm_default_level_obu_chroma_at_layer(
    level: u32,
    tlayer: u8,
    mlayer: u8,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(1 << level, 15), raw("111"), align() }
    annex_b_obu_with_header(&layer_obu_header(22, tlayer, mlayer, 0), &bits.into_bytes())
}

pub(in crate::validator::tests) fn qm_reset_obu_chroma() -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(0, 15), raw("11"), align() }
    annex_b_obu(QM_HEADER, &bits.into_bytes())
}

#[test]
fn validator_flags_frame_qm_plane_count_mismatch() {
    let data = obus![
        td_and_frame_core_seq(FrameCoreSeq::base()),
        qm_default_level_obu(0),
        clk_frame_with_qm_reference(0)
    ];
    let report = validate(&data);
    let matches: Vec<_> = report
        .errors()
        .filter(|d| d.rule_id == "frame-header/qm-plane-count-mismatch")
        .collect();
    assert!(
        matches
            .iter()
            .any(|d| d.spec_section.as_deref() == Some("6.17.6.2")),
        "report was: {report}"
    );
    assert_eq!(matches.len(), 1, "report was: {report}");
}

#[test]
fn frame_tile_qm_cases_1() {
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            clk_frame_with_qm_reference(0)
        ];
        assert_no_err(&validate(&data), "frame-header/qm-plane-count-mismatch");
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            qm_default_level_obu_chroma(0),
            clk_frame_with_qm_reference(0)
        ];
        assert_no_err(&validate(&data), "frame-header/qm-plane-count-mismatch");
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            qm_default_level_obu(0),
            clk_frame_with_qm_reference(15)
        ];
        assert_no_err(&validate(&data), "frame-header/qm-plane-count-mismatch");
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            clk_frame_with_qm_reference(0)
        ];
        let report = validate(&data);
        assert_err_sec(&report, "frame-header/qm-level-unavailable", "7.3.8.9");
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            qm_default_level_obu_chroma(0),
            clk_frame_with_qm_reference(0)
        ];
        assert_no_err(&validate(&data), "frame-header/qm-level-unavailable");
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            clk_frame_with_qm_reference(15)
        ];
        assert_no_err(&validate(&data), "frame-header/qm-level-unavailable");
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            clk_frame_with_qm_reference(0)
        ];
        let options = ext_hls_empty();
        assert_no_err(
            &validate_opts(&data, &options),
            "frame-header/qm-level-unavailable",
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            qm_default_level_obu_chroma(0),
            temporal_delimiter_obu(),
            clk_frame_with_qm_reference(0)
        ];
        assert_err_sec(
            &validate(&data),
            "frame-header/qm-level-unavailable",
            "7.3.8.9",
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            qm_default_level_obu_chroma(0),
            temporal_delimiter_obu(),
            qm_default_level_obu_chroma(0),
            clk_frame_with_qm_reference(0)
        ];
        assert_no_err(&validate(&data), "frame-header/qm-level-unavailable");
    }
}

pub(in crate::validator::tests) fn ras_frame_confirmed_reset() -> Vec<u8> {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(6) }
    annex_b_obu(RAS_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) fn ras_frame_truncated_before_reset() -> Vec<u8> {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(0), f(7, 3) }
    annex_b_obu(RAS_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) fn intra_only_frame_with_qm_reference(level: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("011") }
    crate::validator::tests::fixtures::tbits! { fb; f(0, 1), f(16 - 1, 8), f(16 - 1, 8) }
    crate::validator::tests::fixtures::tbits! { fb; f(1, 8), zeros(3), bit(1), f(100, 9) }
    crate::validator::tests::fixtures::tbits! { fb; raw("01"), f(level, 4), raw("10") }
    annex_b_obu(RTG_HEADER, &fb.into_bytes())
}

#[test]
fn frame_tile_qm_batch_3() {
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq {
                long_term_frame_id_bits: 4,
                ..FrameCoreSeq::base()
            }),
            qm_reset_obu_chroma(),
            temporal_delimiter_obu(),
            ras_frame_truncated_before_reset(),
            temporal_delimiter_obu(),
            intra_only_frame_with_qm_reference(0)
        ];
        assert_no_err(&validate(&data), "frame-header/qm-level-unavailable");
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq {
                long_term_frame_id_bits: 4,
                ..FrameCoreSeq::base()
            }),
            qm_reset_obu_chroma(),
            temporal_delimiter_obu(),
            ras_frame_confirmed_reset(),
            temporal_delimiter_obu(),
            intra_only_frame_with_qm_reference(0)
        ];
        assert_err_sec(
            &validate(&data),
            "frame-header/qm-level-unavailable",
            "7.3.8.9",
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq {
                long_term_frame_id_bits: 4,
                ..FrameCoreSeq::base()
            }),
            qm_default_level_obu_chroma(0),
            temporal_delimiter_obu(),
            ras_frame_confirmed_reset(),
            temporal_delimiter_obu(),
            intra_only_frame_with_qm_reference(0)
        ];
        assert_err_sec(
            &validate(&data),
            "frame-header/qm-level-unavailable",
            "7.3.8.9",
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq {
                long_term_frame_id_bits: 4,
                max_mlayer_id: 1,
                explicit_ref_frame_map: true,
                ..FrameCoreSeq::base()
            }),
            qm_default_level_obu_chroma(0),
            temporal_delimiter_obu(),
            ras_frame_explicit_map_at_layer(1, 0, 1, 8, 1),
            temporal_delimiter_obu(),
            intra_only_frame_with_qm_reference(0)
        ];
        assert_no_err(&validate(&data), "frame-header/qm-level-unavailable");
    }
    {
        let seq = FrameCoreSeq {
            max_mlayer_id: 1,
            ..FrameCoreSeq::base()
        };
        let data = obus![
            td_and_frame_core_seq(seq),
            qm_default_level_obu_chroma_at_layer(0, 0, 1),
            intra_only_frame_with_qm_reference(0)
        ];
        assert_err_sec(
            &validate(&data),
            "frame-header/qm-mlayer-dependency-missing",
            "6.17.6.2",
        );
    }
    {
        let seq = FrameCoreSeq {
            max_tlayer_id: 1,
            ..FrameCoreSeq::base()
        };
        let data = obus![
            td_and_frame_core_seq(seq),
            qm_default_level_obu_chroma_at_layer(0, 1, 0),
            intra_only_frame_with_qm_reference(0)
        ];
        let report = validate(&data);
        assert_err_sec(
            &report,
            "frame-header/qm-tlayer-dependency-missing",
            "6.17.6.2",
        );
        assert_no_err(&report, "frame-header/qm-mlayer-dependency-missing");
    }
    {
        let seq = FrameCoreSeq {
            max_mlayer_id: 1,
            max_tlayer_id: 1,
            ..FrameCoreSeq::base()
        };
        let data = obus![
            td_and_frame_core_seq(seq),
            qm_default_level_obu_chroma_at_layer(0, 0, 0),
            intra_only_frame_with_qm_reference(0)
        ];
        assert_no_errs(
            &validate(&data),
            &[
                "frame-header/qm-mlayer-dependency-missing",
                "frame-header/qm-tlayer-dependency-missing",
            ],
        );
    }
    {
        let seq = FrameCoreSeq {
            max_mlayer_id: 1,
            ..FrameCoreSeq::base()
        };
        let data = obus![
            td_and_frame_core_seq(seq),
            qm_default_level_obu_chroma_at_layer(0, 0, 1),
            intra_only_frame_with_qm_reference(0)
        ];
        let options = ext_hls_empty();
        assert_no_errs(
            &validate_opts(&data, &options),
            &[
                "frame-header/qm-mlayer-dependency-missing",
                "frame-header/qm-tlayer-dependency-missing",
            ],
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq {
                long_term_frame_id_bits: 4,
                ..FrameCoreSeq::base()
            }),
            qm_reset_obu_chroma(),
            temporal_delimiter_obu(),
            ras_frame_truncated_before_reset(),
            temporal_delimiter_obu(),
            qm_reset_obu_chroma(),
            intra_only_frame_with_qm_reference(0)
        ];
        assert_no_err(&validate(&data), "frame-header/qm-level-unavailable");
    }
    {
        const SWITCH_HEADER: u8 = 0x28;
        let data = obus![
            td_and_seq_header(0, 0, 0),
            qm_reset_obu_chroma(),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(SWITCH_HEADER, 5),
            temporal_delimiter_obu(),
            intra_only_frame_with_qm_reference(0)
        ];
        assert_no_err(&validate(&data), "frame-header/qm-level-unavailable");
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            qm_reset_obu_chroma(),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(CLK_HEADER, 5),
            temporal_delimiter_obu(),
            intra_only_frame_with_qm_reference(0)
        ];
        assert_err_sec(
            &validate(&data),
            "frame-header/qm-level-unavailable",
            "7.3.8.9",
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq {
                long_term_frame_id_bits: 4,
                ..FrameCoreSeq::base()
            }),
            qm_reset_obu_chroma(),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(RAS_HEADER, 5),
            temporal_delimiter_obu(),
            intra_only_frame_with_qm_reference(0)
        ];
        assert_no_err(&validate(&data), "frame-header/qm-level-unavailable");
    }
}

pub(in crate::validator::tests) fn ras_frame_truncated_inside_ref_frame_idx(
    num_ref_frames: u32,
) -> Vec<u8> {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), zeros(6) }
    crate::validator::tests::fixtures::tbits! { fb; f(0, num_ref_frames), bit(1), f(7, 3) }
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
    let data = obus![
        td_and_frame_core_seq(seq),
        qm_reset_obu_chroma(),
        temporal_delimiter_obu(),
        ras_frame_truncated_inside_ref_frame_idx(8),
        temporal_delimiter_obu(),
        intra_only_frame_with_qm_reference(0)
    ];
    assert_err_sec(
        &validate(&data),
        "frame-header/qm-level-unavailable",
        "7.3.8.9",
    );
}

pub(in crate::validator::tests) fn switch_frame_rps_truncated_inside_ref_frame_idx(
    num_ref_frames: u32,
) -> Vec<u8> {
    const SWITCH_HEADER: u8 = 0x28;
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(1) }
    crate::validator::tests::fixtures::tbits! { fb; zeros(2), f(0, num_ref_frames), f(7, 3) }
    annex_b_obu(SWITCH_HEADER, &fb.into_bytes())
}

#[test]
fn frame_tile_qm_batch_4() {
    {
        let seq = FrameCoreSeq {
            explicit_ref_frame_map: true,
            max_mlayer_id: 1,
            num_ref_frames_minus_1: 7,
            ..FrameCoreSeq::base()
        };
        let data = obus![
            td_and_frame_core_seq(seq),
            qm_reset_obu_chroma(),
            temporal_delimiter_obu(),
            switch_frame_rps_truncated_inside_ref_frame_idx(8),
            temporal_delimiter_obu(),
            intra_only_frame_with_qm_reference(0)
        ];
        assert_err_sec(
            &validate(&data),
            "frame-header/qm-level-unavailable",
            "7.3.8.9",
        );
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            frame_obu_direct_seq_ref(CLK_HEADER, 5)
        ];
        assert_err(&validate(&data), "hls/unavailable-sequence-header");
    }
}
