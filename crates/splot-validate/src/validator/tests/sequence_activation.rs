// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn sequence_activation_cases_1() {
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            frame_obu_direct_seq_ref(CLK_HEADER, 16)
        ];
        let report = validate(&data);
        assert_err(&report, "frame-header/seq-header-id-out-of-range");
        assert_no_err(&report, "hls/unavailable-sequence-header");
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            frame_obu_mfh_ref(CLK_HEADER, 16)
        ];
        let report = validate(&data);
        assert_err(&report, "frame-header/cur-mfh-id-out-of-range");
        assert_no_err(&report, "hls/unavailable-multi-frame-header");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 2, 2)),
            annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 0)),
            frame_obu_direct_seq_ref(CLK_HEADER, 1),
            annex_b_obu_with_header(&layer_obu_header(6, 1, 0, 0), &[])
        ];
        assert_err(&validate(&data), "sequence-state/tlayer-exceeds-max");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            frame_obu_direct_seq_ref(CLK_HEADER, 0),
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
            frame_obu_direct_seq_ref(CLK_HEADER, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0)),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_no_err(
            &validate(&data),
            "hls/repeated-sequence-header-not-identical",
        );
    }
}

#[test]
fn first_picture_in_tu_is_tracked_per_extended_layer() {
    use splot_core::annexb::parse_annex_b_obus;
    use splot_core::types::ExtendedLayerId;
    let data = obus![
        temporal_delimiter_obu(),
        annex_b_obu_with_header(&layer_obu_header(6, 0, 0, 0), &[]),
        annex_b_obu_with_header(&layer_obu_header(4, 0, 0, 1), &[]),
        temporal_delimiter_obu()
    ];
    let obus = parse_annex_b_obus(&data).unwrap_or_default();
    assert_eq!(obus.len(), 4, "the test stream must parse into 4 OBUs");
    let options = ValidationOptions::default();
    let mut report = ValidationReport::new();
    let mut context = ValidatorContext::default();
    let x0 = ExtendedLayerId::from_bits(0);
    let x1 = ExtendedLayerId::from_bits(1);
    let mut parsed = crate::checks::ParsedObuPayload::parse(&obus[0]);
    context.observe_obu(&obus[0], &mut parsed, &options, &mut report);
    assert!(context.first_picture_in_tu(x0));
    assert!(context.first_picture_in_tu(x1));
    let mut parsed = crate::checks::ParsedObuPayload::parse(&obus[1]);
    context.observe_obu(&obus[1], &mut parsed, &options, &mut report);
    assert!(!context.first_picture_in_tu(x0));
    assert!(
        context.first_picture_in_tu(x1),
        "a frame in xlayer 0 must not clear xlayer 1's FirstPictureInTU"
    );
    let mut parsed = crate::checks::ParsedObuPayload::parse(&obus[2]);
    context.observe_obu(&obus[2], &mut parsed, &options, &mut report);
    assert!(!context.first_picture_in_tu(x1));
    let mut parsed = crate::checks::ParsedObuPayload::parse(&obus[3]);
    context.observe_obu(&obus[3], &mut parsed, &options, &mut report);
    assert!(context.first_picture_in_tu(x0));
    assert!(context.first_picture_in_tu(x1));
}

pub(in crate::validator::tests) fn frame_obu_direct_seq_ref_layer(
    obu_type: u8,
    tlayer: u8,
    mlayer: u8,
    xlayer: u8,
    seq_header_id: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; bit(1), uvlc(0), uvlc(seq_header_id) }
    annex_b_obu_with_header(
        &layer_obu_header(obu_type, tlayer, mlayer, xlayer),
        &bits.into_bytes(),
    )
}

pub(in crate::validator::tests) fn malformed_tail_mfh_obu(
    mfh_id_minus_1: u32,
    seq_header_id: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; uvlc(seq_header_id) }
    crate::validator::tests::fixtures::tbits! { bits; uvlc(mfh_id_minus_1), zeros(3), bit(1) }
    annex_b_obu(0x0C, &bits.into_bytes())
}

#[test]
fn sequence_activation_cases_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0)),
            annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 1)),
            frame_obu_direct_seq_ref_layer(4, 0, 1, 0, 1)
        ];
        assert_no_err(&validate(&data), "sequence-state/mlayer-exceeds-max");
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            malformed_tail_mfh_obu(1, 0),
            frame_obu_mfh_ref(CLK_HEADER, 2)
        ];
        assert_err(&validate(&data), "hls/unavailable-multi-frame-header");
    }
    {
        let data = obus![temporal_delimiter_obu(), frame_obu_mfh_ref(CLK_HEADER, 2)];
        let options = ext_hls_seq(0);
        assert_no_err(
            &validate_opts(&data, &options),
            "hls/unavailable-multi-frame-header",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0)),
            annex_b_obu(0x04, &sequence_header_payload_with_id(1, 1, 0)),
            frame_obu_direct_seq_ref_layer(7, 1, 0, 0, 1)
        ];
        assert_no_err(&validate(&data), "sequence-state/tlayer-exceeds-max");
    }
}
