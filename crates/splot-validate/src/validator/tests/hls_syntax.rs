// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn msdo_syntax_bits(num_streams_minus_2: u32) -> Bits {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(num_streams_minus_2, 3), zeros(11) }
    crate::validator::tests::fixtures::tbits! { bits; bit(1) }
    for _ in 0..(num_streams_minus_2 + 2) {
        bits.zeros(16);
    }
    bits.bit(0);
    bits
}

pub(in crate::validator::tests) fn msdo_payload(num_streams_minus_2: u32) -> Vec<u8> {
    let mut bits = msdo_syntax_bits(num_streams_minus_2);
    bits.bit(1);
    bits.into_bytes()
}

#[test]
fn hls_syntax_cases_1() {
    {
        let data = obus![temporal_delimiter_obu(), temporal_delimiter_obu()];
        assert_err(&validate(&data), "obu-order/duplicate-temporal-delimiter");
    }
    {
        let mut data = temporal_delimiter_obu();
        let payload = sequence_header_payload_with_id(0, 0, 0);
        data.extend(annex_b_obu(0x04, &payload));
        data.extend(annex_b_obu(0x04, &payload));
        assert_no_err(
            &validate(&data),
            "hls/repeated-sequence-header-not-identical",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0))
        ];
        assert_err(
            &validate(&data),
            "hls/repeated-sequence-header-not-identical",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu_with_header(&layer_obu_header(20, 0, 0, 5), &msdo_payload(0),)
        ];
        assert_err(&validate(&data), "msdo/non-global-layer-id");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x50, &msdo_payload(3))
        ];
        let report = validate(&data);
        assert_err(&report, "msdo/too-many-streams");
        assert_no_err(&report, "msdo/non-global-layer-id");
    }
    {
        let mut bits = msdo_syntax_bits(0);
        bits.raw("11");
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x50, &bits.into_bytes())
        ];
        assert_err(&validate(&data), "trailing-bits/zero-bit-not-zero");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x50, &msdo_payload(0))
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("trailing-bits/")),
            "report was: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            annex_b_obu(0x10, &[]),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0))
        ];
        assert_err(
            &validate(&data),
            "hls/repeated-sequence-header-not-identical",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0)),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0))
        ];
        assert_err_count(
            &validate(&data),
            "hls/repeated-sequence-header-not-identical",
            1,
        );
    }
}

#[test]
fn hls_syntax_batch_1() {
    {
        pub(in crate::validator::tests) fn stream(clk_xlayer: u8) -> Vec<u8> {
            obus![
                temporal_delimiter_obu(),
                sequence_header_obu_for_xlayer(0, 1, 1),
                sequence_header_obu_for_xlayer(1, 1, 1),
                temporal_delimiter_obu(),
                sequence_header_obu_for_xlayer(0, 0, 0),
                annex_b_obu_with_header(&layer_obu_header(4, 0, 0, clk_xlayer), &[],)
            ]
        }
        assert_err(
            &validate(&stream(1)),
            "hls/repeated-sequence-header-not-identical",
        );
        assert_no_err(
            &validate(&stream(0)),
            "hls/repeated-sequence-header-not-identical",
        );
    }
    {
        let mut bits = Bits::default();
        crate::validator::tests::fixtures::tbits! { bits; uvlc(0), f(0, 5), bit(1), f(0, 5) }
        crate::validator::tests::fixtures::tbits! { bits; uvlc(0), uvlc(0), f(3, 4), f(3, 4) }
        crate::validator::tests::fixtures::tbits! { bits; f(15, 4), f(7, 4), bit(0) }
        let data = annex_b_obu(0x04, &bits.into_bytes());
        assert_err(&validate(&data), "bitstream/parse-error");
    }
}

pub(in crate::validator::tests) fn single_picture_seq_header_payload(
    seg_present: bool,
    tile_present: bool,
    uniform: bool,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; uvlc(0), f(0, 5), bit(1), f(0, 5) }
    crate::validator::tests::fixtures::tbits! { bits; uvlc(0), uvlc(0), f(3, 4), f(3, 4) }
    crate::validator::tests::fixtures::tbits! { bits; f(15, 4), f(7, 4), zeros(7) }
    crate::validator::tests::fixtures::tbits! { bits; bit(u8::from(seg_present)) }
    if seg_present {
        bits.bit(0);
        for _ in 0..(8 * 3) {
            bits.bit(0);
        }
    }
    crate::validator::tests::fixtures::tbits! { bits; zeros(9), bit(1), zeros(13), bit(1) }
    crate::validator::tests::fixtures::tbits! { bits; zeros(13), bit(u8::from(tile_present)) }
    if tile_present {
        crate::validator::tests::fixtures::tbits! { bits; bit(0), bit(u8::from(uniform)) }
    }
    crate::validator::tests::fixtures::tbits! { bits; zeros(2), bit(1) }
    bits.into_bytes()
}

#[test]
fn hls_syntax_batch_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &single_picture_seq_header_payload(false, true, true),)
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("tile-params/")),
            "report was: {report}"
        );
        assert!(
            conformant_apart_from_header_only_celu(&report),
            "report was: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &single_picture_seq_header_payload(false, true, false),)
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("tile-params/")),
            "report was: {report}"
        );
        assert!(
            conformant_apart_from_header_only_celu(&report),
            "report was: {report}"
        );
    }
}

#[test]
fn hls_syntax_cases_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &single_picture_seq_header_payload(true, false, false),)
        ];
        let report = validate(&data);
        assert!(
            conformant_apart_from_header_only_celu(&report),
            "report was: {report}"
        );
    }
    {
        let mut payload = single_picture_seq_header_payload(true, false, false);
        payload.push(0xFF);
        let data = obus![temporal_delimiter_obu(), annex_b_obu(0x04, &payload)];
        let report = validate(&data);
        assert!(
            report
                .errors()
                .any(|d| d.rule_id.starts_with("trailing-bits/")),
            "report was: {report}"
        );
    }
    {
        let data = obus![temporal_delimiter_obu(), malformed_tail_mfh_obu(0, 0)];
        assert_err(&validate(&data), "obu-header/extension-flag-not-zero");
    }
    {
        let mut bits = Bits::default();
        crate::validator::tests::fixtures::tbits! { bits; uvlc(16), uvlc(16), zeros(3) }
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x0C, &bits.into_bytes())
        ];
        let report = validate(&data);
        assert_err(&report, "mfh/seq-header-id-out-of-range");
        assert_err(&report, "mfh/id-out-of-range");
    }
}
