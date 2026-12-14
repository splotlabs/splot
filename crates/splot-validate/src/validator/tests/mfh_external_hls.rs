// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn multi_frame_header_obu(seq_header_id: u32) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(seq_header_id), uvlc(0), zeros(4), bit(1) }
    annex_b_obu(0x0C, &b.into_bytes())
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

pub(in crate::validator::tests) fn content_interpretation_extended_sar_obu(
    sar_width: u32,
    sar_height: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; zeros(4), bit(1), zeros(3), f(255, 8), uvlc(sar_width), uvlc(sar_height), raw("01") }
    annex_b_obu_with_header(&layer_obu_header(24, 0, 0, 0), &b.into_bytes())
}

pub(in crate::validator::tests) fn content_interpretation_color_custom_obu(
    color_idc: u32,
    triple: Option<(u8, u8, u8)>,
    full_range: bool,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 2), bit(1), zeros(5) }
    for _ in 0..(color_idc >> 2) {
        b.bit(1);
    }
    tbits! { b; bit(0), f(color_idc & 0b11, 2) }
    if color_idc == 0 {
        let (cp, tc, mc) = triple.unwrap_or((1, 1, 1));
        tbits! { b; f(u32::from(cp), 8), f(u32::from(tc), 8), f(u32::from(mc), 8) }
    }
    tbits! { b; bit(u8::from(full_range)), raw("01") }
    annex_b_obu_with_header(&layer_obu_header(24, 0, 0, 0), &b.into_bytes())
}

#[test]
fn mfh_external_hls_cases_1() {
    let mfh_miss = "mfh/sequence-header-unavailable";
    let no_seq = "sequence-state/no-active-sequence-header";
    let rep_ci = "content-interpretation/repeated-ci-not-identical";
    let s05 = stream_with_mfh_reference(0, 5);
    let r5 = validate(&s05);
    assert_err(&r5, mfh_miss);
    assert_warn(&r5, "hls/external-hls-disabled");
    let r = validate_opts(&s05, &ext_hls_seq(5));
    assert_no_err(&r, mfh_miss);
    assert_no_warn(&r, "hls/external-hls-disabled");
    let r = validate_opts(&s05, &ext_hls_seq(99));
    assert_err(&r, mfh_miss);
    assert_no_warn(&r, "hls/external-hls-disabled");

    let bare_mfh = obus![td(), multi_frame_header_obu(5)];
    check_err(&bare_mfh, no_seq);
    assert_no_errs(
        &validate_opts(&bare_mfh, &ext_hls_seq(5)),
        &[no_seq, mfh_miss],
    );
    assert_err(&validate_opts(&bare_mfh, &ext_hls_empty()), no_seq);
    assert_err(&validate_opts(&bare_mfh, &ext_hls_seq(16)), no_seq);

    let mlayer_bad = obus![
        td(),
        annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0)),
        annex_b_obu_with_header(&layer_obu_header(6, 0, 1, 0), &[])
    ];
    check_err(&mlayer_bad, "sequence-state/mlayer-exceeds-max");
    assert_no_err(
        &validate_opts(&mlayer_bad, &ext_hls_seq(0)),
        "sequence-state/mlayer-exceeds-max",
    );

    let mut bad_seq = sequence_header_payload_with_id(7, 0, 0);
    bad_seq.push(0xFF);
    let base00 = obus![td(), annex_b_obu(0x04, &sequence_header_payload(0, 0))];
    check_cases(&[
        (stream_with_mfh_reference(0, 0), mfh_miss, false),
        (
            obus![
                td(),
                annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0)),
                annex_b_obu(0x04, &bad_seq),
                multi_frame_header_obu(7)
            ],
            mfh_miss,
            true,
        ),
        (
            obus![
                td(),
                annex_b_obu(0x05, &sequence_header_payload_with_id(4, 1, 1)),
                annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
                multi_frame_header_obu(4)
            ],
            mfh_miss,
            true,
        ),
        (
            obus![
                &base00,
                content_interpretation_color_obu(1),
                content_interpretation_color_obu(2)
            ],
            rep_ci,
            true,
        ),
        (
            obus![
                &base00,
                content_interpretation_aspect_obu(1),
                content_interpretation_aspect_obu(2)
            ],
            rep_ci,
            true,
        ),
    ]);
}

#[test]
fn mfh_external_hls_cases_2() {
    let base = obus![td(), annex_b_obu(0x04, &sequence_header_payload(0, 0))];
    let ci = content_interpretation_obu(0, 0, None);
    let rep = "content-interpretation/repeated-ci-not-identical";
    check_cases(&[
        (
            obus![
                &base,
                content_interpretation_aspect_obu(1),
                content_interpretation_extended_sar_obu(1, 1)
            ],
            rep,
            false,
        ),
        (
            obus![
                &base,
                content_interpretation_aspect_obu(1),
                content_interpretation_extended_sar_obu(2, 2)
            ],
            rep,
            false,
        ),
        (
            obus![
                &base,
                &ci,
                content_interpretation_color_obu(1),
                content_interpretation_color_obu(2)
            ],
            rep,
            true,
        ),
        (
            obus![
                &base,
                &ci,
                content_interpretation_aspect_obu(1),
                content_interpretation_aspect_obu(2)
            ],
            rep,
            true,
        ),
    ]);
}

#[test]
fn ci_repeat_reserved_color_vs_explicit_unspecified_is_not_flagged() {
    check_ok(
        &obus![
            td(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_color_custom_obu(6, None, false),
            content_interpretation_color_custom_obu(0, Some((2, 2, 2)), false)
        ],
        "content-interpretation/repeated-ci-not-identical",
    );
}

#[test]
fn mfh_external_hls_cases_3() {
    let base = obus![
        td(),
        annex_b_obu(0x04, &sequence_header_payload(0, 0)),
        content_interpretation_obu(0, 0, None)
    ];
    let rep = "content-interpretation/repeated-ci-not-identical";
    check_cases(&[
        (obus![&base, content_interpretation_color_obu(1)], rep, true),
        (
            obus![&base, content_interpretation_aspect_obu(1)],
            rep,
            true,
        ),
        (
            obus![&base, content_interpretation_obu(0, 0, None)],
            rep,
            false,
        ),
    ]);
}

#[test]
fn ci_zero_display_tick_is_reported_under_timing_namespace() {
    let t = CiTiming {
        display_tick: 0,
        time_scale: 30000,
        equal_picture_interval: false,
        num_ticks_minus_1: 0,
    };
    check_sec(
        &obus![
            td(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            content_interpretation_obu(0, 0, Some(t))
        ],
        "sequence-header/timing-display-tick-zero",
        "6.4.12",
    );
}
