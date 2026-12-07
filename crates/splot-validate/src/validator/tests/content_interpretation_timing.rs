// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[derive(Clone, Copy)]
pub(in crate::validator::tests) struct CiTiming {
    pub(in crate::validator::tests) display_tick: u32,
    pub(in crate::validator::tests) time_scale: u32,
    pub(in crate::validator::tests) equal_picture_interval: bool,
    pub(in crate::validator::tests) num_ticks_minus_1: u32,
}

pub(in crate::validator::tests) fn content_interpretation_obu(
    mlayer: u8,
    reserved_2bit: u32,
    timing: Option<CiTiming>,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; zeros(5) }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(timing.is_some())) }
    crate::validator::tests::fixtures::tbits! { bits; f(reserved_2bit, 2) }
    if let Some(t) = timing {
        crate::validator::tests::fixtures::tbits! { bits; f(t.display_tick, 32) }
        crate::validator::tests::fixtures::tbits! { bits; f(t.time_scale, 32) }
        crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(t.equal_picture_interval)) }
        if t.equal_picture_interval {
            bits.uvlc(t.num_ticks_minus_1);
        }
    }
    bits.raw("01");
    annex_b_obu_with_header(&layer_obu_header(24, 0, mlayer, 0), &bits.into_bytes())
}

pub(in crate::validator::tests) fn stream_with_two_ci_layers(
    a: Option<CiTiming>,
    b: Option<CiTiming>,
) -> Vec<u8> {
    obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x04, &sequence_header_payload(0, 1)),
        content_interpretation_obu(0, 0, a),
        content_interpretation_obu(1, 0, b)
    ]
}

pub(in crate::validator::tests) const BASE_TIMING: CiTiming = CiTiming {
    display_tick: 1000,
    time_scale: 30000,
    equal_picture_interval: true,
    num_ticks_minus_1: 1,
};

#[test]
fn ci_matching_timing_across_embedded_layers_is_accepted() {
    let data = stream_with_two_ci_layers(Some(BASE_TIMING), Some(BASE_TIMING));
    let report = validate(&data);
    assert!(
        !report
            .errors()
            .any(|d| d.rule_id.starts_with("sequence-header/timing-")),
        "report was: {report}"
    );
    assert!(
        conformant_apart_from_header_only_celu(&report),
        "report was: {report}"
    );
}

#[test]
fn content_interpretation_timing_cases_1() {
    {
        let other = CiTiming {
            display_tick: 2000,
            ..BASE_TIMING
        };
        let data = stream_with_two_ci_layers(Some(BASE_TIMING), Some(other));
        assert_err(
            &validate(&data),
            "sequence-header/timing-display-tick-mismatch",
        );
    }
    {
        let other = CiTiming {
            time_scale: 60000,
            ..BASE_TIMING
        };
        let data = stream_with_two_ci_layers(Some(BASE_TIMING), Some(other));
        assert_err(
            &validate(&data),
            "sequence-header/timing-time-scale-mismatch",
        );
    }
    {
        let other = CiTiming {
            equal_picture_interval: false,
            ..BASE_TIMING
        };
        let data = stream_with_two_ci_layers(Some(BASE_TIMING), Some(other));
        assert_err(
            &validate(&data),
            "sequence-header/timing-equal-picture-interval-mismatch",
        );
    }
    {
        let other = CiTiming {
            num_ticks_minus_1: 4,
            ..BASE_TIMING
        };
        let data = stream_with_two_ci_layers(Some(BASE_TIMING), Some(other));
        assert_err(
            &validate(&data),
            "sequence-header/timing-num-ticks-mismatch",
        );
    }
}

pub(in crate::validator::tests) fn stream_with_timing_mismatch_across_temporal_units() -> Vec<u8> {
    let other = CiTiming {
        time_scale: 60000,
        ..BASE_TIMING
    };
    obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x04, &sequence_header_payload(0, 1)),
        content_interpretation_obu(0, 0, Some(BASE_TIMING)),
        temporal_delimiter_obu(),
        content_interpretation_obu(1, 0, Some(other))
    ]
}

#[test]
fn content_interpretation_timing_cases_2() {
    {
        let data = stream_with_timing_mismatch_across_temporal_units();
        assert_err(
            &validate(&data),
            "sequence-header/timing-time-scale-mismatch",
        );
    }
    {
        let data = obus![
            stream_with_timing_mismatch_across_temporal_units(),
            annex_b_obu(0x10, &[])
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("sequence-header/timing-")),
            "a CLK in the differing CI's temporal unit starts a new coded video \
         sequence that the CI joins; report was: {report}"
        );
    }
    {
        let other = CiTiming {
            time_scale: 24000,
            ..BASE_TIMING
        };
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING)),
            content_interpretation_obu(0, 0, Some(other))
        ];
        assert_err(
            &validate(&data),
            "content-interpretation/repeated-ci-not-identical",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING))
        ];
        assert_no_err(
            &validate(&data),
            "content-interpretation/repeated-ci-not-identical",
        );
    }
    {
        let other = CiTiming {
            time_scale: 24000,
            ..BASE_TIMING
        };
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING)),
            temporal_delimiter_obu(),
            content_interpretation_obu(0, 0, Some(other))
        ];
        assert_err(
            &validate(&data),
            "content-interpretation/repeated-ci-not-identical",
        );
    }
    {
        let other = CiTiming {
            time_scale: 24000,
            ..BASE_TIMING
        };
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING)),
            temporal_delimiter_obu(),
            content_interpretation_obu(0, 0, Some(other)),
            annex_b_obu(0x10, &[])
        ];
        assert_no_err(
            &validate(&data),
            "content-interpretation/repeated-ci-not-identical",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            clk_frame_for_xlayer(0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING)),
            frame_obu_direct_seq_ref(0x1C, 0)
        ];
        assert_err(
            &validate(&data),
            "celu/content-interpretation-not-in-first-celu",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING)),
            clk_frame_for_xlayer(0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING)),
            frame_obu_direct_seq_ref(0x1C, 0)
        ];
        assert_no_err(
            &validate(&data),
            "celu/content-interpretation-not-in-first-celu",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            frame_obu_direct_seq_ref(0x1C, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING)),
            frame_obu_direct_seq_ref(0x1C, 0)
        ];
        assert_no_err(
            &validate(&data),
            "celu/content-interpretation-not-in-first-celu",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING)),
            clk_frame_for_xlayer(0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING)),
            frame_obu_direct_seq_ref(0x1C, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            clk_frame_for_xlayer(0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING)),
            frame_obu_direct_seq_ref(0x1C, 0)
        ];
        assert_err(
            &validate(&data),
            "celu/content-interpretation-not-in-first-celu",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            clk_frame_for_xlayer(0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING)),
            frame_obu_direct_seq_ref(0x1C, 0)
        ];
        let options = ext_hls_empty();
        assert_no_err(
            &validate_opts(&data, &options),
            "celu/content-interpretation-not-in-first-celu",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0b10, None)
        ];
        let report = validate(&data);
        assert_warn(&report, "content-interpretation/reserved-bits-nonzero");
        assert!(
            conformant_apart_from_header_only_celu(&report),
            "report was: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            content_interpretation_obu(0, 0, Some(BASE_TIMING)),
            content_interpretation_obu(0, 0b11, Some(BASE_TIMING))
        ];
        assert_no_err(
            &validate(&data),
            "content-interpretation/repeated-ci-not-identical",
        );
    }
}

pub(in crate::validator::tests) fn content_interpretation_chroma_obu(
    top: u32,
    bottom: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(2, 2), raw("01"), zeros(4), uvlc(top) }
    crate::validator::tests::fixtures::tbits! { bits; uvlc(bottom), raw("01") }
    annex_b_obu_with_header(&layer_obu_header(24, 0, 0, 0), &bits.into_bytes())
}

pub(in crate::validator::tests) fn content_interpretation_aspect_obu(idc: u32) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; zeros(4), bit(1), zeros(3), f(idc, 8) }
    crate::validator::tests::fixtures::tbits! { bits; raw("01") }
    annex_b_obu_with_header(&layer_obu_header(24, 0, 0, 0), &bits.into_bytes())
}

#[test]
fn content_interpretation_timing_cases_3() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_chroma_obu(6, 0)
        ];
        assert_err(
            &validate(&data),
            "content-interpretation/chroma-sample-position-out-of-range",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_chroma_obu(5, 0)
        ];
        assert_no_err(
            &validate(&data),
            "content-interpretation/chroma-sample-position-out-of-range",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_aspect_obu(17)
        ];
        assert_err(
            &validate(&data),
            "content-interpretation/aspect-ratio-idc-out-of-range",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_extended_sar_obu(16, 9)
        ];
        assert_no_err(
            &validate(&data),
            "content-interpretation/aspect-ratio-idc-out-of-range",
        );
    }
}

pub(in crate::validator::tests) fn content_interpretation_color_obu(color_idc: u32) -> Vec<u8> {
    assert!(
        color_idc < 4,
        "content_interpretation_color_obu only encodes idc < 4; use content_interpretation_color_custom_obu"
    );
    content_interpretation_color_custom_obu(color_idc, None, false)
}

#[test]
fn ci_repeat_differing_only_in_color_encoding_is_not_flagged() {
    let data = obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x04, &sequence_header_payload(0, 0)),
        content_interpretation_color_obu(1),
        content_interpretation_color_obu(0)
    ];
    assert_no_err(
        &validate(&data),
        "content-interpretation/repeated-ci-not-identical",
    );
}
