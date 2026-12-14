// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn msdo_syntax_bits(num_streams_minus_2: u32) -> Bits {
    let mut b = Bits::default();
    tbits! { b; f(num_streams_minus_2, 3), zeros(11), bit(1) }
    b.zeros(16 * (num_streams_minus_2 as usize + 2) + 1);
    b
}

pub(in crate::validator::tests) fn msdo_payload(num_streams_minus_2: u32) -> Vec<u8> {
    let mut b = msdo_syntax_bits(num_streams_minus_2);
    b.bit(1);
    b.into_bytes()
}

pub(in crate::validator::tests) fn single_picture_seq_header_payload(
    seg_present: bool,
    tile_present: bool,
    uniform: bool,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(0), uvlc(0), f(3, 4), f(3, 4), f(15, 4), f(7, 4), zeros(7), bit(u8::from(seg_present)) }
    if seg_present {
        b.zeros(25);
    }
    tbits! { b; zeros(9), bit(1), zeros(13), bit(1), zeros(13), bit(u8::from(tile_present)) }
    if tile_present {
        tbits! { b; bit(0), bit(u8::from(uniform)) }
    }
    tbits! { b; zeros(2), bit(1) }
    b.into_bytes()
}

#[test]
fn hls_syntax_cases_1() {
    let s0 = annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0));
    let s1 = annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1));
    let rep = "hls/repeated-sequence-header-not-identical";
    let mut bad_trail = msdo_syntax_bits(0);
    bad_trail.raw("11");
    check_cases(&[
        (
            obus![td(), td()],
            "obu-order/duplicate-temporal-delimiter",
            true,
        ),
        (obus![td(), &s0, &s0], rep, false),
        (obus![td(), &s1, &s0], rep, true),
        (
            obus![td(), &s1, annex_b_obu(0x10, &[]), td(), &s0],
            rep,
            true,
        ),
        (
            obus![
                td(),
                annex_b_obu_with_header(&layer_obu_header(20, 0, 0, 5), &msdo_payload(0))
            ],
            "msdo/non-global-layer-id",
            true,
        ),
        (
            obus![td(), annex_b_obu(0x50, &bad_trail.into_bytes())],
            "trailing-bits/zero-bit-not-zero",
            true,
        ),
    ]);
    let r = validate(&obus![td(), annex_b_obu(0x50, &msdo_payload(3))]);
    assert_err(&r, "msdo/too-many-streams");
    assert_no_err(&r, "msdo/non-global-layer-id");
    assert!(
        !validate(&obus![td(), annex_b_obu(0x50, &msdo_payload(0))])
            .errors()
            .any(|d| d.rule_id.starts_with("trailing-bits/"))
    );
    check_cnt(&obus![td(), &s1, td(), &s0, td(), &s0], rep, 1);
}

#[test]
fn hls_syntax_batch_1() {
    let stream = |clk_x| {
        obus![
            td(),
            sequence_header_obu_for_xlayer(0, 1, 1),
            sequence_header_obu_for_xlayer(1, 1, 1),
            td(),
            sequence_header_obu_for_xlayer(0, 0, 0),
            annex_b_obu_with_header(&layer_obu_header(4, 0, 0, clk_x), &[])
        ]
    };
    check_err(&stream(1), "hls/repeated-sequence-header-not-identical");
    check_ok(&stream(0), "hls/repeated-sequence-header-not-identical");
    let mut b = Bits::default();
    tbits! { b; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(0), uvlc(0), f(3, 4), f(3, 4), f(15, 4), f(7, 4), bit(0) }
    check_err(&annex_b_obu(0x04, &b.into_bytes()), "bitstream/parse-error");
}

#[test]
fn hls_syntax_batch_2() {
    for uniform in [true, false] {
        let r = validate(&obus![
            td(),
            annex_b_obu(
                0x04,
                &single_picture_seq_header_payload(false, true, uniform)
            )
        ]);
        assert!(
            !r.errors().any(|d| d.rule_id.starts_with("tile-params/")),
            "{r}"
        );
        assert!(conformant_apart_from_header_only_celu(&r), "{r}");
    }
}

#[test]
fn hls_syntax_cases_2() {
    let mut p = single_picture_seq_header_payload(true, false, false);
    assert!(conformant_apart_from_header_only_celu(&validate(&obus![
        td(),
        annex_b_obu(0x04, &p)
    ])));
    p.push(0xFF);
    assert!(
        validate(&obus![td(), annex_b_obu(0x04, &p)])
            .errors()
            .any(|d| d.rule_id.starts_with("trailing-bits/"))
    );
    check_err(
        &obus![td(), malformed_tail_mfh_obu(0, 0)],
        "obu-header/extension-flag-not-zero",
    );
    let mut b = Bits::default();
    tbits! { b; uvlc(16), uvlc(16), zeros(3) }
    let r = validate(&obus![td(), annex_b_obu(0x0C, &b.into_bytes())]);
    assert_err(&r, "mfh/seq-header-id-out-of-range");
    assert_err(&r, "mfh/id-out-of-range");
}
