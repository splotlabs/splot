// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn local_hdr_cll_group_layer_values_obu(
    mlayer_map: u8,
    max_cll: u32,
    max_fall: u32,
) -> Vec<u8> {
    let mut u = Bits::default();
    tbits! { u; f(max_cll, 16), f(max_fall, 16) }
    let u = u.into_bytes();
    let mut p = vec![
        0x00,
        0x00,
        0x01,
        0x08,
        u.len() as u8,
        0x60,
        0x00,
        mlayer_map,
    ];
    p.extend_from_slice(&u);
    p.push(0x80);
    annex_b_obu_with_header(&layer_obu_header(9, 0, 0, 0), &p)
}

pub(in crate::validator::tests) fn clk_frame_at_mlayer(mlayer: u8) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; bit(1), uvlc(0), uvlc(0) }
    annex_b_obu_with_header(&layer_obu_header(4, 0, mlayer, 0), &b.into_bytes())
}

fn hdr_cll_unit_short(first: u8, mlayer: u8, max_cll: u32, max_fall: u32) -> Vec<u8> {
    let mut u = Bits::default();
    tbits! { u; f(max_cll, 16), f(max_fall, 16) }
    annex_b_obu_with_header(
        &layer_obu_header(8, 0, mlayer, 0),
        &metadata_short_payload(first, 1, &u.into_bytes()),
    )
}

pub(in crate::validator::tests) fn hdr_cll_unit_layer_current(
    mlayer: u8,
    max_cll: u32,
    max_fall: u32,
) -> Vec<u8> {
    hdr_cll_unit_short(0x20, mlayer, max_cll, max_fall)
}

pub(in crate::validator::tests) fn hdr_cll_unit_layer_current_suffix(
    mlayer: u8,
    max_cll: u32,
    max_fall: u32,
) -> Vec<u8> {
    hdr_cll_unit_short(0xA0, mlayer, max_cll, max_fall)
}

#[test]
fn frame_unit_metadata_cases_1() {
    let s0 = td_and_seq_header(0, 0, 0);
    let clk = frame_obu_direct_seq_ref(CLK_HEADER, 0);
    let cll = hdr_cll_unit_layer_current(0, 1000, 200);
    let suf = hdr_cll_unit_layer_current_suffix(0, 1000, 200);
    let rule = "metadata/hdr-cll-first-coded-picture";
    check_cases(&[
        (obus![&s0, &clk, &cll], rule, true),
        (
            obus![
                &s0,
                &clk,
                annex_b_obu_with_header(
                    &layer_obu_header(8, 0, 0, 0),
                    &metadata_short_payload(0x20, 2, &hdr_mdcv_unit(60))
                )
            ],
            "metadata/hdr-mdcv-first-coded-picture",
            true,
        ),
        (obus![&s0, &cll, &clk], rule, false),
        (obus![&s0, &clk, td(), &cll, &clk], rule, false),
        (obus![&s0, &clk, &suf], rule, false),
        (obus![&s0, &clk, &clk, &suf], rule, true),
        (
            obus![
                td_and_seq_header(0, 1, 0),
                &clk,
                frame_obu_direct_seq_ref_layer(4, 1, 0, 0, 0),
                &suf
            ],
            rule,
            true,
        ),
    ]);
}

#[test]
fn metadata_hdr_cll_layer_values_late_for_one_targeted_layer_is_flagged() {
    check_err(
        &obus![
            td_and_seq_header(0, 0, 1),
            frame_obu_direct_seq_ref(CLK_HEADER, 0),
            local_hdr_cll_group_layer_values_obu(0b11, 1000, 200)
        ],
        "metadata/hdr-cll-first-coded-picture",
    );
}

#[test]
fn metadata_hdr_cll_layer_values_new_layer_late_past_established_layer_is_flagged() {
    let r = validate(&obus![
        td_and_seq_header(0, 0, 1),
        local_hdr_cll_group_layer_values_obu(0b01, 1000, 200),
        clk_frame_at_mlayer(0),
        clk_frame_at_mlayer(1),
        local_hdr_cll_group_layer_values_obu(0b11, 1000, 200)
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
    let q0 = qm_default_level_obu(0);
    let fg1 = film_grain_obu_bytes(1, 0);
    assert_no_errs(
        &validate(&obus![
            td_and_seq_header(0, 0, 1),
            local_hdr_cll_group_layer_values_obu(0b01, 1000, 200),
            clk_frame_at_mlayer(0),
            local_hdr_cll_group_layer_values_obu(0b01, 1000, 200)
        ]),
        &[
            "metadata/hdr-cll-first-coded-picture",
            "metadata/hdr-cll-repeat-content-differs",
        ],
    );
    check_cases(&[
        (
            obus![
                td_and_seq_header(0, 0, 1),
                local_hdr_cll_group_layer_values_obu(0b11, 1000, 200),
                frame_obu_direct_seq_ref(CLK_HEADER, 0)
            ],
            "metadata/hdr-cll-first-coded-picture",
            false,
        ),
        (
            obus![&base, &q0, annex_b_obu(REGULAR_SEF_HEADER, &[0x80]), &q0],
            "qm/duplicate-level-between-frames",
            false,
        ),
        (
            obus![
                &base,
                &q0,
                annex_b_obu(REGULAR_TILE_GROUP_HEADER, &[0x00, 0x80]),
                &q0
            ],
            "qm/duplicate-level-between-frames",
            false,
        ),
        (
            obus![&base, &fg1, annex_b_obu(REGULAR_SEF_HEADER, &[0x80]), &fg1],
            "film-grain/duplicate-slot-in-coded-frame-unit",
            false,
        ),
    ]);
}
