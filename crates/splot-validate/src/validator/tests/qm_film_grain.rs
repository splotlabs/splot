// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) const QM_HEADER: u8 = 0x58;
pub(in crate::validator::tests) const FG_HEADER: u8 = 0x5C;

pub(in crate::validator::tests) fn active_sequence_header_obu() -> Vec<u8> {
    annex_b_obu(0x04, &sequence_header_payload(0, 0))
}

pub(in crate::validator::tests) fn qm_reset_obu() -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; zeros(16), bit(1), align() }
    annex_b_obu(QM_HEADER, &bits.into_bytes())
}

pub(in crate::validator::tests) fn qm_default_level_obu(level: u32) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(1 << level, 15), raw("011"), align() }
    annex_b_obu(QM_HEADER, &bits.into_bytes())
}

pub(in crate::validator::tests) fn append_minimal_film_grain_model(bits: &mut Bits) {
    append_film_grain_model_with_points(bits, 0, 0, 0);
}

pub(in crate::validator::tests) fn film_grain_obu_bytes(
    update_flags: u32,
    chroma_idc: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(update_flags, 8), uvlc(chroma_idc) }
    for _ in 0..update_flags.count_ones() {
        append_minimal_film_grain_model(&mut bits);
    }
    crate::validator::tests::fixtures::tbits! { bits; bit(1), align() }
    annex_b_obu(FG_HEADER, &bits.into_bytes())
}

pub(in crate::validator::tests) fn has_error(report: &ValidationReport, rule: &str) -> bool {
    report.errors().any(|d| d.rule_id == rule)
}

#[test]
fn qm_film_grain_cases_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            active_sequence_header_obu(),
            qm_reset_obu(),
            qm_reset_obu()
        ];
        assert_err(&validate(&data), "qm/duplicate-reset-between-frames");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            active_sequence_header_obu(),
            qm_reset_obu()
        ];
        assert_no_err(&validate(&data), "qm/duplicate-reset-between-frames");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            active_sequence_header_obu(),
            qm_default_level_obu(0),
            qm_default_level_obu(0)
        ];
        assert_err(&validate(&data), "qm/duplicate-level-between-frames");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            active_sequence_header_obu(),
            qm_default_level_obu(0),
            qm_default_level_obu(1)
        ];
        assert_no_err(&validate(&data), "qm/duplicate-level-between-frames");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            active_sequence_header_obu(),
            qm_default_level_obu(0),
            annex_b_obu(0x10, &[0xe0]),
            qm_default_level_obu(0)
        ];
        assert_no_err(&validate(&data), "qm/duplicate-level-between-frames");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            active_sequence_header_obu(),
            film_grain_obu_bytes(0, 0)
        ];
        assert_err(&validate(&data), "film-grain/update-flags-zero");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            active_sequence_header_obu(),
            film_grain_obu_bytes(0b0000_0001, 4)
        ];
        assert_err(&validate(&data), "film-grain/chroma-idc-out-of-range");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            active_sequence_header_obu(),
            film_grain_obu_bytes(0b0000_0001, 0),
            film_grain_obu_bytes(0b0000_0001, 0)
        ];
        assert_err(
            &validate(&data),
            "film-grain/duplicate-slot-in-coded-frame-unit",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            active_sequence_header_obu(),
            film_grain_obu_bytes(0b0000_0001, 0),
            film_grain_obu_bytes(0b0000_0010, 0)
        ];
        let report = validate(&data);
        assert_no_err(&report, "film-grain/duplicate-slot-in-coded-frame-unit");
        assert_no_err(&report, "film-grain/update-flags-zero");
        assert_no_err(&report, "film-grain/chroma-idc-out-of-range");
    }
    {
        let data = obus![temporal_delimiter_obu(), annex_b_obu(QM_HEADER, &[0xFF])];
        assert_err(&validate(&data), "bitstream/parse-error");
    }
    {
        let mut bits = Bits::default();
        crate::validator::tests::fixtures::tbits! { bits; f(0b0000_0001, 8), uvlc(2), bit(0) }
        crate::validator::tests::fixtures::tbits! { bits; f(5, 4) }
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(FG_HEADER, &bits.into_bytes())
        ];
        assert_err(&validate(&data), "bitstream/parse-error");
    }
    {
        let mut bits = Bits::default();
        crate::validator::tests::fixtures::tbits! { bits; f(1, 15), zeros(3), uvlc(255) }
        let data = obus![
            temporal_delimiter_obu(),
            active_sequence_header_obu(),
            annex_b_obu(QM_HEADER, &bits.into_bytes())
        ];
        assert_err(&validate(&data), "qm/quant-delta-out-of-range");
    }
}

pub(in crate::validator::tests) fn append_scaling_points(bits: &mut Bits, num: u32) {
    bits.f(num, 4);
    if num > 0 {
        bits.zeros(5);
        for _ in 0..num {
            crate::validator::tests::fixtures::tbits! { bits; f(1, 1), f(0, 5) }
        }
    }
}

pub(in crate::validator::tests) fn append_film_grain_model_with_points(
    bits: &mut Bits,
    num_y: u32,
    num_cb: u32,
    num_cr: u32,
) {
    bits.bit(0);
    append_scaling_points(bits, num_y);
    append_scaling_points(bits, num_cb);
    append_scaling_points(bits, num_cr);
    bits.zeros(4);
    let num_pos_chroma = u32::from(num_y > 0);
    if num_y > 0 {
        bits.f(0, 2);
    }
    if num_cb > 0 {
        bits.f(0, 2);
        for _ in 0..num_pos_chroma {
            bits.f(16, 5);
        }
    }
    if num_cr > 0 {
        bits.f(0, 2);
        for _ in 0..num_pos_chroma {
            bits.f(16, 5);
        }
    }
    bits.zeros(4);
    if num_cb > 0 {
        bits.zeros(25);
    }
    if num_cr > 0 {
        bits.zeros(25);
    }
    bits.zeros(3);
}

pub(in crate::validator::tests) fn film_grain_model_obu(
    chroma_idc: u32,
    num_y: u32,
    num_cb: u32,
    num_cr: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(0b0000_0001, 8), uvlc(chroma_idc) }
    append_film_grain_model_with_points(&mut bits, num_y, num_cb, num_cr);
    crate::validator::tests::fixtures::tbits! { bits; bit(1), align() }
    annex_b_obu(FG_HEADER, &bits.into_bytes())
}

#[test]
fn qm_film_grain_batch_1() {
    {
        {
            let data = obus![
                temporal_delimiter_obu(),
                active_sequence_header_obu(),
                film_grain_model_obu(2, 15, 0, 0)
            ];
            assert_err(&validate(&data), "film-grain/scaling-points-out-of-range");
        }
        {
            let data = obus![
                temporal_delimiter_obu(),
                active_sequence_header_obu(),
                film_grain_model_obu(0, 1, 0, 1)
            ];
            assert_err(&validate(&data), "film-grain/chroma-points-not-paired");
        }
        {
            let data = obus![
                temporal_delimiter_obu(),
                active_sequence_header_obu(),
                film_grain_model_obu(0, 1, 1, 1)
            ];
            let report = validate(&data);
            assert_no_err(&report, "film-grain/chroma-points-not-paired");
            assert_no_err(&report, "film-grain/scaling-points-out-of-range");
            assert_no_err(&report, "film-grain/scaling-point-not-increasing");
        }
    }
    {
        let mut bits = Bits::default();
        crate::validator::tests::fixtures::tbits! { bits; f(0b0000_0001, 8), uvlc(2), bit(0) }
        crate::validator::tests::fixtures::tbits! { bits; f(2, 4), zeros(5), f(1, 1) }
        crate::validator::tests::fixtures::tbits! { bits; zeros(32), bit(1), align() }
        let data = obus![
            temporal_delimiter_obu(),
            active_sequence_header_obu(),
            annex_b_obu(FG_HEADER, &bits.into_bytes())
        ];
        assert_err(&validate(&data), "film-grain/scaling-point-not-increasing");
    }
    {
        {
            let data = obus![
                temporal_delimiter_obu(),
                active_sequence_header_obu(),
                qm_reset_obu(),
                qm_default_level_obu(0)
            ];
            let report = validate(&data);
            assert_no_err(&report, "qm/duplicate-reset-between-frames");
            assert_no_err(&report, "qm/duplicate-level-between-frames");
        }
        {
            let data = obus![
                temporal_delimiter_obu(),
                active_sequence_header_obu(),
                qm_default_level_obu(0),
                temporal_delimiter_obu(),
                qm_default_level_obu(0)
            ];
            assert_err(&validate(&data), "qm/duplicate-level-between-frames");
        }
        {
            let data = obus![
                temporal_delimiter_obu(),
                active_sequence_header_obu(),
                film_grain_obu_bytes(0b0000_0001, 0),
                temporal_delimiter_obu(),
                film_grain_obu_bytes(0b0000_0001, 0)
            ];
            assert_err(
                &validate(&data),
                "film-grain/duplicate-slot-in-coded-frame-unit",
            );
        }
    }
}

pub(in crate::validator::tests) fn has_warning(report: &ValidationReport, rule: &str) -> bool {
    report.warnings().any(|d| d.rule_id == rule)
}

pub(in crate::validator::tests) fn global_padding_stream(payload: &[u8]) -> Vec<u8> {
    obus![
        temporal_delimiter_obu(),
        annex_b_obu_with_header(&layer_obu_header(25, 0, 0, 31), payload,)
    ]
}

#[test]
fn qm_film_grain_cases_4() {
    assert_err(
        &validate(&global_padding_stream(&[0x00, 0x00])),
        "padding/all-zero-payload",
    );
    assert_err(
        &validate(&global_padding_stream(&[0x40])),
        "padding/invalid-trailing-bits",
    );
    {
        let report = validate(&global_padding_stream(&[0xFF, 0x80]));
        assert!(
            !report.errors().any(|d| d.rule_id.starts_with("padding/")),
            "report was: {report}"
        );
    }
    {
        let report = validate(&global_padding_stream(&[]));
        assert!(
            !report.errors().any(|d| d.rule_id.starts_with("padding/")),
            "report was: {report}"
        );
    }
}

#[test]
fn film_grain_and_qm_references_require_a_definition_in_their_layer()
-> Result<(), Box<dyn std::error::Error>> {
    let grain_sequence = FrameCoreSeq {
        film_grain_params_present: true,
        ..FrameCoreSeq::base()
    };
    for (sequence, model, frame, missing) in [
        (
            grain_sequence,
            film_grain_obu_bytes(1, 0),
            sef_with_applied_grain(0),
            "frame-header/film-grain-model-unavailable",
        ),
        (
            FrameCoreSeq::base(),
            qm_default_level_obu_chroma(0),
            clk_frame_with_qm_reference(0),
            "frame-header/qm-level-unavailable",
        ),
    ] {
        let obus = splot_core::annexb::parse_annex_b_obus(&model)?;
        let obu = &obus[0];
        for xlayer in [0, 30] {
            let data = obus![
                td_and_frame_core_seq(sequence),
                annex_b_obu_with_header(
                    &layer_obu_header(obu.header.obu_type.raw(), 0, 0, xlayer),
                    obu.payload,
                ),
                &frame
            ];
            let report = validate(&data);
            assert_eq!(
                has_error(&report, missing),
                xlayer != 0,
                "{missing} {xlayer} {report}"
            );
        }
    }
    Ok(())
}
