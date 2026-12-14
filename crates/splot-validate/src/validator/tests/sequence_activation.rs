// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn frame_obu_direct_seq_ref_layer(
    obu_type: u8,
    tlayer: u8,
    mlayer: u8,
    xlayer: u8,
    seq_header_id: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; bit(1), uvlc(0), uvlc(seq_header_id) }
    annex_b_obu_with_header(
        &layer_obu_header(obu_type, tlayer, mlayer, xlayer),
        &b.into_bytes(),
    )
}

pub(in crate::validator::tests) fn malformed_tail_mfh_obu(
    mfh_id_minus_1: u32,
    seq_header_id: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(seq_header_id), uvlc(mfh_id_minus_1), zeros(3), bit(1) }
    annex_b_obu(0x0C, &b.into_bytes())
}

#[test]
fn sequence_activation_cases_1() {
    let r = validate(&obus![
        td_and_seq_header(0, 1, 1),
        frame_obu_direct_seq_ref(CLK_HEADER, 16)
    ]);
    assert_err(&r, "frame-header/seq-header-id-out-of-range");
    assert_no_err(&r, "hls/unavailable-sequence-header");

    let r = validate(&obus![
        td_and_seq_header(0, 1, 1),
        frame_obu_mfh_ref(CLK_HEADER, 16)
    ]);
    assert_err(&r, "frame-header/cur-mfh-id-out-of-range");
    assert_no_err(&r, "hls/unavailable-multi-frame-header");

    let s0_11 = annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1));
    let s0_00 = annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0));
    let clk0 = frame_obu_direct_seq_ref(CLK_HEADER, 0);
    check_cases(&[
        (
            obus![
                td(),
                annex_b_obu(0x04, &sequence_header_payload_with_id(0, 2, 2)),
                annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 0)),
                frame_obu_direct_seq_ref(CLK_HEADER, 1),
                annex_b_obu_with_header(&layer_obu_header(6, 1, 0, 0), &[])
            ],
            "sequence-state/tlayer-exceeds-max",
            true,
        ),
        (
            obus![td(), &s0_11, &clk0, &s0_00],
            "hls/repeated-sequence-header-not-identical",
            true,
        ),
        (
            obus![td(), &s0_11, &clk0, td(), &s0_00, &clk0],
            "hls/repeated-sequence-header-not-identical",
            false,
        ),
    ]);
}

#[test]
fn first_picture_in_tu_is_tracked_per_extended_layer() {
    use splot_core::{annexb::parse_annex_b_obus, types::ExtendedLayerId};
    let data = obus![
        td(),
        annex_b_obu_with_header(&layer_obu_header(6, 0, 0, 0), &[]),
        annex_b_obu_with_header(&layer_obu_header(4, 0, 0, 1), &[]),
        td()
    ];
    let obus = parse_annex_b_obus(&data).unwrap_or_default();
    assert_eq!(obus.len(), 4);
    let (opts, mut r, mut ctx) = (
        ValidationOptions::default(),
        ValidationReport::new(),
        ValidatorContext::default(),
    );
    let (x0, x1) = (ExtendedLayerId::from_bits(0), ExtendedLayerId::from_bits(1));
    for (obu, (e0, e1)) in
        obus.iter()
            .zip([(true, true), (false, true), (false, false), (true, true)])
    {
        let mut parsed = crate::checks::ParsedObuPayload::parse(obu);
        ctx.observe_obu(obu, &mut parsed, &opts, &mut r);
        assert_eq!(
            (ctx.first_picture_in_tu(x0), ctx.first_picture_in_tu(x1)),
            (e0, e1)
        );
    }
}

#[test]
fn sequence_activation_cases_2() {
    let s0 = annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0));
    check_cases(&[
        (
            obus![
                td(),
                &s0,
                annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 1)),
                frame_obu_direct_seq_ref_layer(4, 0, 1, 0, 1)
            ],
            "sequence-state/mlayer-exceeds-max",
            false,
        ),
        (
            obus![
                td_and_seq_header(0, 1, 1),
                malformed_tail_mfh_obu(1, 0),
                frame_obu_mfh_ref(CLK_HEADER, 2)
            ],
            "hls/unavailable-multi-frame-header",
            true,
        ),
        (
            obus![
                td(),
                &s0,
                annex_b_obu(0x04, &sequence_header_payload_with_id(1, 1, 0)),
                frame_obu_direct_seq_ref_layer(7, 1, 0, 0, 1)
            ],
            "sequence-state/tlayer-exceeds-max",
            false,
        ),
    ]);
    assert_no_err(
        &validate_opts(
            &obus![td(), frame_obu_mfh_ref(CLK_HEADER, 2)],
            &ext_hls_seq(0),
        ),
        "hls/unavailable-multi-frame-header",
    );
}
