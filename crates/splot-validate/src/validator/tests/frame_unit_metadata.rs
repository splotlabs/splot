// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

fn cll_group(mmap: u8, cll: u32, fall: u32) -> Vec<u8> {
    let mut u = Bits::default();
    tbits! { u; f(cll, 16), f(fall, 16) }
    let u = u.into_bytes();
    let mut p = vec![0x00, 0x00, 0x01, 0x08, u.len() as u8, 0x60, 0x00, mmap];
    p.extend_from_slice(&u);
    p.push(0x80);
    annex_b_obu_with_header(&layer_obu_header(9, 0, 0, 0), &p)
}
fn clk_m(m: u8) -> Vec<u8> {
    bits_obu!(layer 4, 0, m, 0; bit(1), uvlc(0), uvlc(0))
}
fn cll_short(first: u8, m: u8, cll: u32, fall: u32) -> Vec<u8> {
    let mut u = Bits::default();
    tbits! { u; f(cll, 16), f(fall, 16) }
    annex_b_obu_with_header(
        &layer_obu_header(8, 0, m, 0),
        &metadata_short_payload(first, 1, &u.into_bytes()),
    )
}

#[test]
fn frame_unit_metadata_cases_1() {
    let (s0, clk) = (
        td_and_seq_header(0, 0, 0),
        frame_obu_direct_seq_ref(CLK_HEADER, 0),
    );
    let (cll, suf) = (cll_short(0x20, 0, 1000, 200), cll_short(0xA0, 0, 1000, 200));
    let rule = "metadata/hdr-cll-first-coded-picture";
    chk_cases! {
        rule =>
            [&s0, &clk, &cll] => true,
            [&s0, &cll, &clk] => false,
            [&s0, &clk, td(), &cll, &clk] => false,
            [&s0, &clk, &suf] => false,
            [&s0, &clk, &clk, &suf] => true,
            [td_and_seq_header(0, 1, 0), &clk, frame_obu_direct_seq_ref_layer(4, 1, 0, 0, 0), &suf] => true,
            [td_and_seq_header(0, 0, 1), &clk, cll_group(0b11, 1000, 200)] => true;
        "metadata/hdr-mdcv-first-coded-picture" =>
            [&s0, &clk, metadata_short_obu_at(0, 0x20, 2, &hdr_mdcv_unit(60))] => true;
    }
}

#[test]
fn metadata_hdr_cll_layer_values_new_layer_late_past_established_layer_is_flagged() {
    let r = validate(&obus![
        td_and_seq_header(0, 0, 1),
        cll_group(0b01, 1000, 200),
        clk_m(0),
        clk_m(1),
        cll_group(0b11, 1000, 200)
    ]);
    let late: Vec<_> = r
        .errors()
        .filter(|d| d.rule_id == "metadata/hdr-cll-first-coded-picture")
        .collect();
    assert!(
        !late.is_empty()
            && late
                .iter()
                .all(|d| d.message.contains("obu_mlayer_id 1")
                    && !d.message.contains("obu_mlayer_id 0")),
        "{r}"
    );
}

#[test]
fn frame_unit_metadata_cases_2() {
    let base = obus![td(), active_sequence_header_obu()];
    let (q0, fg1) = (qm_default_level_obu(0), film_grain_obu_bytes(1, 0));
    chk!(noerrs &["metadata/hdr-cll-first-coded-picture", "metadata/hdr-cll-repeat-content-differs"]; td_and_seq_header(0, 0, 1), cll_group(0b01, 1000, 200), clk_m(0), cll_group(0b01, 1000, 200));
    chk_cases! {
        "metadata/hdr-cll-first-coded-picture" => [td_and_seq_header(0, 0, 1), cll_group(0b11, 1000, 200), frame_obu_direct_seq_ref(CLK_HEADER, 0)] => false;
        "qm/duplicate-level-between-frames" =>
            [&base, &q0, annex_b_obu(REGULAR_SEF_HEADER, &[0x80]), &q0] => false,
            [&base, &q0, annex_b_obu(REGULAR_TILE_GROUP_HEADER, &[0x00, 0x80]), &q0] => false;
        "film-grain/duplicate-slot-in-coded-frame-unit" => [&base, &fg1, annex_b_obu(REGULAR_SEF_HEADER, &[0x80]), &fg1] => false;
    }
}
