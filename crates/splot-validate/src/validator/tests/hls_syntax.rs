// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(crate) fn msdo_syntax_bits(n_m2: u32) -> Bits {
    let mut b = Bits::default();
    tbits! { b; f(n_m2, 3), zeros(11), bit(1), zeros(16 * (n_m2 as usize + 2) + 1) }
    b
}
pub(crate) fn msdo_payload(n_m2: u32) -> Vec<u8> {
    let mut b = msdo_syntax_bits(n_m2);
    b.bit(1);
    b.into_bytes()
}
pub(crate) fn single_picture_seq_header_payload(seg: bool, tile: bool, uniform: bool) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(0), uvlc(0), f(3, 4), f(3, 4), f(15, 4), f(7, 4), zeros(7), bit(u8::from(seg)) }
    if seg {
        b.zeros(25);
    }
    tbits! { b; zeros(9), bit(1), zeros(13), bit(1), zeros(13), bit(u8::from(tile)) }
    if tile {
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
    chk_cases! {
        "obu-order/duplicate-temporal-delimiter" => [td(), td()] => true;
        rep =>
            [td(), &s0, &s0] => false,
            [td(), &s1, &s0] => true,
            [td(), &s1, annex_b_obu(0x10, &[]), td(), &s0] => true,
            [stream(1)] => true,
            [stream(0)] => false;
        "msdo/non-global-layer-id" => [td(), annex_b_obu_with_header(&layer_obu_header(20, 0, 0, 5), &msdo_payload(0))] => true;
        "trailing-bits/zero-bit-not-zero" => [td(), annex_b_obu(0x50, &bad_trail.into_bytes())] => true;
        "bitstream/parse-error" => [bits_obu!(0x04; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(0), uvlc(0), f(3, 4), f(3, 4), f(15, 4), f(7, 4), bit(0))] => true;
    }
    let r = validate(&obus![td(), annex_b_obu(0x50, &msdo_payload(3))]);
    assert_err(&r, "msdo/too-many-streams");
    assert_no_err(&r, "msdo/non-global-layer-id");
    assert!(
        !validate(&obus![td(), annex_b_obu(0x50, &msdo_payload(0))])
            .errors()
            .any(|d| d.rule_id.starts_with("trailing-bits/"))
    );
    chk!(cnt rep, 1; td(), &s1, td(), &s0, td(), &s0);
}

#[test]
fn hls_syntax_cases_2() {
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
    chk!(err "obu-header/extension-flag-not-zero"; td(), malformed_tail_mfh_obu(0, 0));
    let r = validate(&obus![td(), bits_obu!(0x0C; uvlc(16), uvlc(16), zeros(3))]);
    assert_err(&r, "mfh/seq-header-id-out-of-range");
    assert_err(&r, "mfh/id-out-of-range");
}
