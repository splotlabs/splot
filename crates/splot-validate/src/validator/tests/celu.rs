// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

fn clk_at(x: u8, oh: u8) -> Vec<u8> {
    clk_ref(x, 0, 1, u32::from(oh), true)
}
fn clk_ref(x: u8, seq: u32, oh_bits: u32, oh: u32, imm: bool) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(seq), bit(u8::from(imm)), bit(0), f(oh, oh_bits), zeros(3) }
    intra_structure_tail(&mut fb, 0);
    annex_b_obu_with_header(&layer_obu_header(4, 0, 0, x), &fb.into_bytes())
}
fn seq_x(x: u8, seq_id: u32, oh_bits: u32) -> Vec<u8> {
    sequence_obu(
        x,
        &frame_core_seq_payload(FrameCoreSeq {
            seq_id,
            order_hint_bits_minus_1: oh_bits - 1,
            ..FrameCoreSeq::base()
        }),
    )
}
fn clk_non_first(x: u8) -> Vec<u8> {
    bits_obu!(layer 4, 0, 0, x; bit(0))
}
fn clk_mfh(x: u8, mfh: u32, oh_bits: u32, oh: u32, imm: bool) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(mfh), bit(u8::from(imm)), bit(0), f(oh, oh_bits), zeros(3) }
    intra_structure_tail(&mut fb, 0);
    fb.f(0, 8);
    annex_b_obu_with_header(&layer_obu_header(4, 0, 0, x), &fb.into_bytes())
}
fn msdo2(doh: bool) -> Vec<u8> {
    msdo_obu_configured(0, doh, &[(0, 0, 0, 0), (1, 0, 0, 0)])
}

#[test]
fn celu_batch_1() {
    let sp = frame_core_seq_payload(FrameCoreSeq::base());
    let (s0, s1) = (
        annex_b_obu(0x04, &sp),
        annex_b_obu_with_header(&layer_obu_header(1, 0, 0, 1), &sp),
    );
    chk_cases! {
        "celu/output-order-hint-mismatch" => [seg_td_and_seq(), clk_at(0, 0), clk_at(0, 1)] => true, [seg_td_and_seq(), clk_at(0, 1), clk_at(0, 1)] => false;
        "celu/doh-order-hint-mismatch" => [td(), msdo2(true), &s0, clk_at(0, 0), &s1, clk_at(1, 1)] => true, [td(), msdo2(false), &s0, clk_at(0, 0), &s1, clk_at(1, 1)] => false;
    }
}

#[test]
fn celu_cases_1() {
    let (m, s0, s1_2) = (msdo2(true), seq_x(0, 0, 1), seq_x(1, 1, 2));
    let (c0, c1) = (clk_ref(0, 0, 1, 0, true), clk_ref(1, 1, 2, 0, true));
    chk!(both "celu/doh-order-hint-bits-mismatch", "celu/doh-order-hint-mismatch"; td(), &m, &s0, &s1_2, &c0, clk_ref(1, 1, 2, 1, true));
    chk!(both "celu/doh-order-hint-mismatch", "celu/doh-order-hint-bits-mismatch"; td(), &m, &s0, seq_x(1, 1, 1), &c0, clk_ref(1, 1, 1, 1, true));
    chk_cases! {
        "celu/missing-output-frame-unit" => [td(), &s0, &c0, td(), clk_ref(0, 1, 1, 0, false), td()] => false, [td(), &s0, &c0, td(), clk_ref(0, 0, 1, 0, false), td()] => true;
        "celu/doh-order-hint-bits-mismatch" =>
            [td(), &m, &s0, &c0, td(), &s1_2, &c1, td(), &s0, &c0, &s1_2, clk_ref(1, 5, 2, 0, true), td()] => false,
            [td(), &m, &s0, &s1_2, &c0, &c1, td()] => true,
            [td(), &m, &s0, &c0, td(), &s1_2, &c1, td(), &s0, &c0, clk_non_first(0), &s1_2, &c1, td()] => true,
            [td(), &m, &s0, &c0, clk_non_first(0), td()] => false;
    }
}

#[test]
fn celu_cases_2() {
    let (m_t, s0, s1) = (msdo2(true), seq_x(0, 0, 1), seq_x(1, 1, 2));
    let (c0, c1) = (clk_ref(0, 0, 1, 0, true), clk_ref(1, 1, 2, 0, true));
    let global_f = bits_obu!(layer 4, 0, 0, 31; bit(1), uvlc(0), uvlc(7));
    let r = validate(&obus![
        td(),
        &m_t,
        &s0,
        &c0,
        td(),
        &s1,
        &c1,
        td(),
        &s0,
        &c0,
        global_f,
        &s1,
        &c1,
        td()
    ]);
    assert_err(&r, "celu/doh-order-hint-bits-mismatch");
    assert_err(&r, "obu-header/global-xlayer-allowed-types");
    let (l0, l1, m_f) = (
        seq_header_obu_lcr_ref(0, 0, 0, true, 1),
        seq_header_obu_lcr_ref(1, 1, 0, true, 1),
        msdo2(false),
    );
    let (o1_0, o1_1) = (clk_ref(1, 1, 1, 0, true), clk_ref(1, 1, 1, 1, true));
    for (doh, trail) in [(true, true), (false, true), (true, false), (false, false)] {
        let mut d = obus![
            td(),
            global_lcr_obu_agreement(1, 0b11, None, None, doh),
            &m_f,
            &l0,
            &c0,
            &l1,
            &o1_0,
            td(),
            &l0,
            &c0,
            &l1,
            &o1_1
        ];
        if trail {
            d.extend(td());
        }
        if doh {
            check_err(&d, "celu/doh-order-hint-mismatch");
        } else {
            check_ok(&d, "celu/doh-order-hint-mismatch");
        }
    }
}

#[test]
fn celu_cases_3() {
    let (s, clk) = (
        annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
        frame_obu_direct_seq_ref(CLK_HEADER, 0),
    );
    chk_cases! {
        "celu/missing-output-frame-unit" =>
            [td(), &s, multi_frame_header_obu(0), clk_mfh(0, 1, 1, 0, false), td()] => true,
            [td(), &s, &clk, td(), multi_frame_header_obu(1), clk_mfh(0, 1, 1, 0, false), td()] => false,
            [td(), &s, &clk, clk_mfh(0, 2, 1, 0, false), td()] => false;
    }
}

#[test]
fn celu_batch_3() {
    let (s, tip) = (
        annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
        annex_b_obu_with_header(&layer_obu_header(14, 0, 0, 0), &[0x80]),
    );
    let (pref, nf) = (
        |m| bits_obu!(layer 4, 0, m, 0; bit(1), uvlc(0), uvlc(0)),
        |m| bits_obu!(layer 4, 0, m, 0; bit(0)),
    );
    chk_cases! { "celu/in-unit-order" => [td(), &s, pref(0), pref(1), nf(0), td()] => true, [td(), &s, pref(0), nf(0), td()] => false, [td(), &s, &tip, pref(1), &tip, td()] => true; }
}
