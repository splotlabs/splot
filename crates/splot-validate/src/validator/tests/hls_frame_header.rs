// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(crate) const CLK_HEADER: u8 = 0x10;
pub(crate) const LEADING_TILE_GROUP_HEADER: u8 = 0x18;
pub(crate) const REGULAR_TILE_GROUP_HEADER: u8 = 0x1C;
pub(crate) const RAP_RULE: &str = "hls/unavailable-at-random-access-point";

pub(crate) fn frame_obu_direct_seq_ref(hdr: u8, seq: u32) -> Vec<u8> {
    bits_obu!(hdr; bit(1), uvlc(0), uvlc(seq))
}
pub(crate) fn frame_obu_mfh_ref(hdr: u8, mfh: u32) -> Vec<u8> {
    bits_obu!(hdr; bit(1), uvlc(mfh))
}
pub(crate) fn td_and_seq_header(id: u32, max_t: u32, max_m: u32) -> Vec<u8> {
    obus![
        td(),
        annex_b_obu(0x04, &sequence_header_payload_with_id(id, max_t, max_m))
    ]
}
pub(crate) fn td_and_seq(id: u32) -> Vec<u8> {
    td_and_seq_header(id, 1, 1)
}
pub(crate) fn seq_obu(id: u32) -> Vec<u8> {
    annex_b_obu(0x04, &sequence_header_payload_with_id(id, 1, 1))
}
pub(crate) fn seq_obu_layer(id: u32, x: u8) -> Vec<u8> {
    sequence_obu(x, &sequence_header_payload_with_id(id, 1, 1))
}

#[test]
fn hls_frame_header_cases_1() {
    chk_cases! {
        "hls/unavailable-sequence-header" =>
            [td_and_seq(0), frame_obu_direct_seq_ref(CLK_HEADER, 5)] => true,
            [td_and_seq(3), frame_obu_direct_seq_ref(CLK_HEADER, 3)] => false;
        "hls/unavailable-multi-frame-header" =>
            [td_and_seq(0), frame_obu_mfh_ref(CLK_HEADER, 2)] => true;
    }
    assert_no_err(
        &validate_opts(
            &obus![td(), frame_obu_direct_seq_ref(CLK_HEADER, 5)],
            &ext_hls_seq(5),
        ),
        "hls/unavailable-sequence-header",
    );
    chk!(noerrs &["hls/unavailable-multi-frame-header", "hls/unavailable-sequence-header"]; td_and_seq(0), multi_frame_header_obu(0), frame_obu_mfh_ref(CLK_HEADER, 1));
}

#[test]
fn frame_references_only_resolve_in_its_extended_layer() {
    let clk_mfh_x1 = bits_obu!(layer 4, 0, 0, 1; bit(1), uvlc(1), bit(1), bit(0), f(0, 4), zeros(3), bit(1), f(100, 9), zeros(5), f(0, 8));
    let r = validate(&obus![
        td_and_seq_header(3, 0, 0),
        multi_frame_header_obu(3),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 3),
        clk_mfh_x1
    ]);
    assert_err(&r, "hls/unavailable-sequence-header");
    assert_err(&r, "hls/unavailable-multi-frame-header");
}
