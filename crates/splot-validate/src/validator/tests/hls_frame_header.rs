// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn frame_obu_direct_seq_ref(
    header: u8,
    seq_header_id: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; bit(1), uvlc(0), uvlc(seq_header_id) }
    annex_b_obu(header, &bits.into_bytes())
}

pub(in crate::validator::tests) fn frame_obu_mfh_ref(header: u8, cur_mfh_id: u32) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; bit(1), uvlc(cur_mfh_id) }
    annex_b_obu(header, &bits.into_bytes())
}

pub(in crate::validator::tests) fn td_and_seq_header(
    seq_id: u32,
    max_tlayer_id: u32,
    max_mlayer_id: u32,
) -> Vec<u8> {
    obus![
        temporal_delimiter_obu(),
        annex_b_obu(
            0x04,
            &sequence_header_payload_with_id(seq_id, max_tlayer_id, max_mlayer_id),
        )
    ]
}

pub(in crate::validator::tests) const CLK_HEADER: u8 = 0x10;

#[test]
fn hls_frame_header_cases_1() {
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            frame_obu_direct_seq_ref(CLK_HEADER, 5)
        ];
        assert_err(&validate(&data), "hls/unavailable-sequence-header");
    }
    {
        let data = obus![
            td_and_seq_header(3, 1, 1),
            frame_obu_direct_seq_ref(CLK_HEADER, 3)
        ];
        assert_no_err(&validate(&data), "hls/unavailable-sequence-header");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref(CLK_HEADER, 5)
        ];
        let options = ext_hls_seq(5);
        assert_no_err(
            &validate_opts(&data, &options),
            "hls/unavailable-sequence-header",
        );
    }
    {
        let data = obus![td_and_seq_header(0, 1, 1), frame_obu_mfh_ref(CLK_HEADER, 2)];
        assert_err(&validate(&data), "hls/unavailable-multi-frame-header");
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            multi_frame_header_obu(0),
            frame_obu_mfh_ref(CLK_HEADER, 1)
        ];
        let report = validate(&data);
        assert_no_err(&report, "hls/unavailable-multi-frame-header");
        assert_no_err(&report, "hls/unavailable-sequence-header");
    }
}

pub(in crate::validator::tests) const LEADING_TILE_GROUP_HEADER: u8 = 0x18;
pub(in crate::validator::tests) const REGULAR_TILE_GROUP_HEADER: u8 = 0x1C;

pub(in crate::validator::tests) fn td_and_seq(seq_header_id: u32) -> Vec<u8> {
    td_and_seq_header(seq_header_id, 1, 1)
}

pub(in crate::validator::tests) fn seq_obu(seq_header_id: u32) -> Vec<u8> {
    annex_b_obu(0x04, &sequence_header_payload_with_id(seq_header_id, 1, 1))
}

pub(in crate::validator::tests) fn seq_obu_layer(seq_header_id: u32, xlayer: u8) -> Vec<u8> {
    annex_b_obu_with_header(
        &layer_obu_header(1, 0, 0, xlayer),
        &sequence_header_payload_with_id(seq_header_id, 1, 1),
    )
}

pub(in crate::validator::tests) const RAP_RULE: &str = "hls/unavailable-at-random-access-point";

#[test]
fn frame_references_only_resolve_in_its_extended_layer() {
    let data = obus![
        td_and_seq_header(3, 0, 0),
        multi_frame_header_obu(3),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 3),
        super::celu::celu_clk_mfh_ref(1, 1, 4, 0, true)
    ];
    let report = validate(&data);
    for rule in [
        "hls/unavailable-sequence-header",
        "hls/unavailable-multi-frame-header",
    ] {
        assert_err(&report, rule);
    }
}
