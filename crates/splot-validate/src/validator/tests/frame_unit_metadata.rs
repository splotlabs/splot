// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn frame_unit_metadata_cases_1() {
    {
        let data = obus![
            td_and_seq_header(0, 0, 0),
            frame_obu_direct_seq_ref(CLK_HEADER, 0),
            hdr_cll_unit_layer_current(0, 1000, 200)
        ];
        assert_err(&validate(&data), "metadata/hdr-cll-first-coded-picture");
    }
    {
        let mut data = td_and_seq_header(0, 0, 0);
        data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 0));
        let payload = metadata_short_payload(0x20, 2, &hdr_mdcv_unit(60));
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 0),
            &payload,
        ));
        assert_err(&validate(&data), "metadata/hdr-mdcv-first-coded-picture");
    }
    {
        let data = obus![
            td_and_seq_header(0, 0, 0),
            hdr_cll_unit_layer_current(0, 1000, 200),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_no_err(&validate(&data), "metadata/hdr-cll-first-coded-picture");
    }
    {
        let data = obus![
            td_and_seq_header(0, 0, 0),
            frame_obu_direct_seq_ref(CLK_HEADER, 0),
            temporal_delimiter_obu(),
            hdr_cll_unit_layer_current(0, 1000, 200),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_no_err(&validate(&data), "metadata/hdr-cll-first-coded-picture");
    }
    {
        let data = obus![
            td_and_seq_header(0, 0, 0),
            frame_obu_direct_seq_ref(CLK_HEADER, 0),
            hdr_cll_unit_layer_current_suffix(0, 1000, 200)
        ];
        assert_no_err(&validate(&data), "metadata/hdr-cll-first-coded-picture");
    }
    {
        let data = obus![
            td_and_seq_header(0, 0, 0),
            frame_obu_direct_seq_ref(CLK_HEADER, 0),
            frame_obu_direct_seq_ref(CLK_HEADER, 0),
            hdr_cll_unit_layer_current_suffix(0, 1000, 200)
        ];
        assert_err(&validate(&data), "metadata/hdr-cll-first-coded-picture");
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 0),
            frame_obu_direct_seq_ref(CLK_HEADER, 0),
            frame_obu_direct_seq_ref_layer(4, 1, 0, 0, 0),
            hdr_cll_unit_layer_current_suffix(0, 1000, 200)
        ];
        assert_err(&validate(&data), "metadata/hdr-cll-first-coded-picture");
    }
}

pub(in crate::validator::tests) fn local_hdr_cll_group_layer_values_obu(
    mlayer_map: u8,
    max_cll: u32,
    max_fall: u32,
) -> Vec<u8> {
    let mut unit = Bits::default();
    crate::validator::tests::fixtures::tbits! { unit; f(max_cll, 16), f(max_fall, 16) }
    let unit = unit.into_bytes();
    let payload_size = unit.len() as u8;
    let mut payload = vec![0x00, 0x00, 0x01, 0x08, payload_size, 0x60, 0x00, mlayer_map];
    payload.extend_from_slice(&unit);
    payload.push(0x80);
    annex_b_obu_with_header(&layer_obu_header(9, 0, 0, 0), &payload)
}

#[test]
fn metadata_hdr_cll_layer_values_late_for_one_targeted_layer_is_flagged() {
    let data = obus![
        td_and_seq_header(0, 0, 1),
        frame_obu_direct_seq_ref(CLK_HEADER, 0),
        local_hdr_cll_group_layer_values_obu(0b0000_0011, 1000, 200)
    ];
    assert_err(&validate(&data), "metadata/hdr-cll-first-coded-picture");
}

pub(in crate::validator::tests) fn clk_frame_at_mlayer(mlayer: u8) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; bit(1), uvlc(0), uvlc(0) }
    annex_b_obu_with_header(&layer_obu_header(4, 0, mlayer, 0), &bits.into_bytes())
}

#[test]
fn metadata_hdr_cll_layer_values_new_layer_late_past_established_layer_is_flagged() {
    let data = obus![
        td_and_seq_header(0, 0, 1),
        local_hdr_cll_group_layer_values_obu(0b0000_0001, 1000, 200),
        clk_frame_at_mlayer(0),
        clk_frame_at_mlayer(1),
        local_hdr_cll_group_layer_values_obu(0b0000_0011, 1000, 200)
    ];
    let report = validate(&data);
    let late: Vec<&Diagnostic> = report
        .errors()
        .filter(|d| d.rule_id == "metadata/hdr-cll-first-coded-picture")
        .collect();
    assert!(
        !late.is_empty(),
        "a unit targeting an established layer plus a new late layer must fire for the \
         new layer; report was: {report}"
    );
    assert!(
        late.iter().all(|d| d.message.contains("obu_mlayer_id 1"))
            && late.iter().all(|d| !d.message.contains("obu_mlayer_id 0")),
        "the finding must name only the new late layer (obu_mlayer_id 1), not the \
         established layer 0; report was: {report}"
    );
}

#[test]
fn frame_unit_metadata_cases_2() {
    {
        let data = obus![
            td_and_seq_header(0, 0, 1),
            local_hdr_cll_group_layer_values_obu(0b0000_0001, 1000, 200),
            clk_frame_at_mlayer(0),
            local_hdr_cll_group_layer_values_obu(0b0000_0001, 1000, 200)
        ];
        let report = validate(&data);
        assert_no_err(&report, "metadata/hdr-cll-first-coded-picture");
        assert_no_err(&report, "metadata/hdr-cll-repeat-content-differs");
    }
    {
        let data = obus![
            td_and_seq_header(0, 0, 1),
            local_hdr_cll_group_layer_values_obu(0b0000_0011, 1000, 200),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_no_err(&validate(&data), "metadata/hdr-cll-first-coded-picture");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            active_sequence_header_obu(),
            qm_default_level_obu(0),
            annex_b_obu(REGULAR_SEF_HEADER, &[0x80]),
            qm_default_level_obu(0)
        ];
        assert_no_err(&validate(&data), "qm/duplicate-level-between-frames");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            active_sequence_header_obu(),
            qm_default_level_obu(0),
            annex_b_obu(REGULAR_TILE_GROUP_HEADER, &[0x00, 0x80]),
            qm_default_level_obu(0)
        ];
        assert_no_err(&validate(&data), "qm/duplicate-level-between-frames");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            active_sequence_header_obu(),
            film_grain_obu_bytes(0b0000_0001, 0),
            annex_b_obu(REGULAR_SEF_HEADER, &[0x80]),
            film_grain_obu_bytes(0b0000_0001, 0)
        ];
        assert_no_err(
            &validate(&data),
            "film-grain/duplicate-slot-in-coded-frame-unit",
        );
    }
}

pub(in crate::validator::tests) fn hdr_cll_unit_layer_current(
    mlayer: u8,
    max_cll: u32,
    max_fall: u32,
) -> Vec<u8> {
    let mut unit = Bits::default();
    crate::validator::tests::fixtures::tbits! { unit; f(max_cll, 16), f(max_fall, 16) }
    let payload = metadata_short_payload(0x20, 1, &unit.into_bytes());
    annex_b_obu_with_header(&layer_obu_header(8, 0, mlayer, 0), &payload)
}

pub(in crate::validator::tests) fn hdr_cll_unit_layer_current_suffix(
    mlayer: u8,
    max_cll: u32,
    max_fall: u32,
) -> Vec<u8> {
    let mut unit = Bits::default();
    crate::validator::tests::fixtures::tbits! { unit; f(max_cll, 16), f(max_fall, 16) }
    let payload = metadata_short_payload(0xA0, 1, &unit.into_bytes());
    annex_b_obu_with_header(&layer_obu_header(8, 0, mlayer, 0), &payload)
}
