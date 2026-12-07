// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn multi_frame_header_obu(seq_header_id: u32) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; uvlc(seq_header_id), uvlc(0), zeros(4) }
    crate::validator::tests::fixtures::tbits! { bits; bit(1) }
    annex_b_obu(0x0C, &bits.into_bytes())
}

pub(in crate::validator::tests) fn stream_with_mfh_reference(
    seq_header_id: u32,
    mfh_seq_header_id: u32,
) -> Vec<u8> {
    obus![
        td_and_seq_header(seq_header_id, 1, 1),
        multi_frame_header_obu(mfh_seq_header_id)
    ]
}

#[test]
fn mfh_external_hls_cases_1() {
    {
        let data = stream_with_mfh_reference(0, 0);
        assert_no_err(&validate(&data), "mfh/sequence-header-unavailable");
    }
    {
        let data = stream_with_mfh_reference(0, 5);
        assert_err(&validate(&data), "mfh/sequence-header-unavailable");
    }
    {
        let data = stream_with_mfh_reference(0, 5);
        assert_warn(&validate(&data), "hls/external-hls-disabled");
    }
    {
        let data = stream_with_mfh_reference(0, 5);
        let options = ext_hls_seq(5);
        let report = validate_opts(&data, &options);
        assert_no_err(&report, "mfh/sequence-header-unavailable");
        assert_no_warn(&report, "hls/external-hls-disabled");
    }
    {
        let data = stream_with_mfh_reference(0, 5);
        let options = ext_hls_seq(99);
        let report = validate_opts(&data, &options);
        assert_err(&report, "mfh/sequence-header-unavailable");
        assert_no_warn(&report, "hls/external-hls-disabled");
    }
    {
        let data = obus![temporal_delimiter_obu(), multi_frame_header_obu(5)];
        assert_err(&validate(&data), "sequence-state/no-active-sequence-header");
        let options = ext_hls_seq(5);
        let report = validate_opts(&data, &options);
        assert_no_err(&report, "sequence-state/no-active-sequence-header");
        assert_no_err(&report, "mfh/sequence-header-unavailable");
    }
    {
        let data = obus![temporal_delimiter_obu(), multi_frame_header_obu(5)];
        let options = ext_hls_empty();
        assert_err(
            &validate_opts(&data, &options),
            "sequence-state/no-active-sequence-header",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0)),
            annex_b_obu_with_header(&layer_obu_header(6, 0, 1, 0), &[])
        ];
        assert_err(&validate(&data), "sequence-state/mlayer-exceeds-max");
        let options = ext_hls_seq(0);
        assert_no_err(
            &validate_opts(&data, &options),
            "sequence-state/mlayer-exceeds-max",
        );
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0)));
        let mut malformed = sequence_header_payload_with_id(7, 0, 0);
        malformed.push(0xFF);
        data.extend(annex_b_obu(0x04, &malformed));
        data.extend(multi_frame_header_obu(7));
        assert_err(&validate(&data), "mfh/sequence-header-unavailable");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x05, &sequence_header_payload_with_id(4, 1, 1)),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            multi_frame_header_obu(4)
        ];
        assert_err(&validate(&data), "mfh/sequence-header-unavailable");
    }
    {
        let data = obus![temporal_delimiter_obu(), multi_frame_header_obu(5)];
        let options = ext_hls_seq(16);
        assert_err(
            &validate_opts(&data, &options),
            "sequence-state/no-active-sequence-header",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_color_obu(1),
            content_interpretation_color_obu(2)
        ];
        assert_err(
            &validate(&data),
            "content-interpretation/repeated-ci-not-identical",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_aspect_obu(1),
            content_interpretation_aspect_obu(2)
        ];
        assert_err(
            &validate(&data),
            "content-interpretation/repeated-ci-not-identical",
        );
    }
}

pub(in crate::validator::tests) fn content_interpretation_extended_sar_obu(
    sar_width: u32,
    sar_height: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; zeros(4), bit(1), zeros(3), f(255, 8) }
    crate::validator::tests::fixtures::tbits! { bits; uvlc(sar_width), uvlc(sar_height) }
    crate::validator::tests::fixtures::tbits! { bits; raw("01") }
    annex_b_obu_with_header(&layer_obu_header(24, 0, 0, 0), &bits.into_bytes())
}

#[test]
fn mfh_external_hls_cases_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_aspect_obu(1),
            content_interpretation_extended_sar_obu(1, 1)
        ];
        assert_no_err(
            &validate(&data),
            "content-interpretation/repeated-ci-not-identical",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_aspect_obu(1),
            content_interpretation_extended_sar_obu(2, 2)
        ];
        assert_no_err(
            &validate(&data),
            "content-interpretation/repeated-ci-not-identical",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_obu(0, 0, None),
            content_interpretation_color_obu(1),
            content_interpretation_color_obu(2)
        ];
        assert_err(
            &validate(&data),
            "content-interpretation/repeated-ci-not-identical",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_obu(0, 0, None),
            content_interpretation_aspect_obu(1),
            content_interpretation_aspect_obu(2)
        ];
        assert_err(
            &validate(&data),
            "content-interpretation/repeated-ci-not-identical",
        );
    }
}

pub(in crate::validator::tests) fn content_interpretation_color_custom_obu(
    color_idc: u32,
    triple: Option<(u8, u8, u8)>,
    full_range: bool,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(0, 2), bit(1), zeros(5) }
    for _ in 0..(color_idc >> 2) {
        bits.bit(1);
    }
    crate::validator::tests::fixtures::tbits! { bits; bit(0), f(color_idc & 0b11, 2) }
    if color_idc == 0 {
        let (cp, tc, mc) = triple.unwrap_or((1, 1, 1));
        crate::validator::tests::fixtures::tbits! { bits; f(u32::from(cp), 8) }
        crate::validator::tests::fixtures::tbits! { bits; f(u32::from(tc), 8) }
        crate::validator::tests::fixtures::tbits! { bits; f(u32::from(mc), 8) }
    }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(full_range)), raw("01") }
    annex_b_obu_with_header(&layer_obu_header(24, 0, 0, 0), &bits.into_bytes())
}

#[test]
fn ci_repeat_reserved_color_vs_explicit_unspecified_is_not_flagged() {
    let data = obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x04, &sequence_header_payload(0, 0)),
        content_interpretation_color_custom_obu(6, None, false),
        content_interpretation_color_custom_obu(0, Some((2, 2, 2)), false,)
    ];
    assert_no_err(
        &validate(&data),
        "content-interpretation/repeated-ci-not-identical",
    );
}

#[test]
fn mfh_external_hls_cases_3() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_obu(0, 0, None),
            content_interpretation_color_obu(1)
        ];
        assert_err(
            &validate(&data),
            "content-interpretation/repeated-ci-not-identical",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_obu(0, 0, None),
            content_interpretation_aspect_obu(1)
        ];
        assert_err(
            &validate(&data),
            "content-interpretation/repeated-ci-not-identical",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_obu(0, 0, None),
            content_interpretation_obu(0, 0, None)
        ];
        assert_no_err(
            &validate(&data),
            "content-interpretation/repeated-ci-not-identical",
        );
    }
}

#[test]
fn ci_zero_display_tick_is_reported_under_timing_namespace() {
    let data = obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x04, &sequence_header_payload(0, 0)),
        content_interpretation_obu(
            0,
            0,
            Some(CiTiming {
                display_tick: 0,
                time_scale: 30000,
                equal_picture_interval: false,
                num_ticks_minus_1: 0,
            }),
        )
    ];
    assert_err_sec(
        &validate(&data),
        "sequence-header/timing-display-tick-zero",
        "6.4.12",
    );
}
