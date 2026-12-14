// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn celu_output_clk_at(xlayer: u8, order_hint: u8) -> Vec<u8> {
    celu_output_clk_ref(xlayer, 0, 1, u32::from(order_hint))
}

pub(in crate::validator::tests) fn celu_output_clk_ref(
    xlayer: u8,
    seq_header_id: u32,
    order_hint_bits: u32,
    order_hint: u32,
) -> Vec<u8> {
    celu_clk_ref(xlayer, seq_header_id, order_hint_bits, order_hint, true)
}

pub(in crate::validator::tests) fn celu_clk_ref(
    xlayer: u8,
    seq_header_id: u32,
    order_hint_bits: u32,
    order_hint: u32,
    immediate_output: bool,
) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(seq_header_id), bit(u8::from(immediate_output)), bit(0), f(order_hint, order_hint_bits), zeros(3) }
    intra_structure_tail(&mut fb, 0);
    annex_b_obu_with_header(&layer_obu_header(4, 0, 0, xlayer), &fb.into_bytes())
}

pub(in crate::validator::tests) fn celu_seq_header_obu(
    xlayer: u8,
    seq_id: u32,
    order_hint_bits: u32,
) -> Vec<u8> {
    let seq = FrameCoreSeq {
        seq_id,
        order_hint_bits_minus_1: order_hint_bits - 1,
        ..FrameCoreSeq::base()
    };
    sequence_obu(xlayer, &frame_core_seq_payload(seq))
}

pub(in crate::validator::tests) fn celu_clk_non_first_tile(xlayer: u8) -> Vec<u8> {
    let mut fb = Bits::default();
    fb.bit(0);
    annex_b_obu_with_header(&layer_obu_header(4, 0, 0, xlayer), &fb.into_bytes())
}

pub(in crate::validator::tests) fn celu_global_frame_obu() -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(7) }
    annex_b_obu_with_header(&layer_obu_header(4, 0, 0, 31), &fb.into_bytes())
}

pub(in crate::validator::tests) fn celu_clk_mfh_ref(
    xlayer: u8,
    cur_mfh_id: u32,
    order_hint_bits: u32,
    order_hint: u32,
    immediate_output: bool,
) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(cur_mfh_id), bit(u8::from(immediate_output)), bit(0), f(order_hint, order_hint_bits), zeros(3) }
    intra_structure_tail(&mut fb, 0);
    fb.f(0, 8);
    annex_b_obu_with_header(&layer_obu_header(4, 0, 0, xlayer), &fb.into_bytes())
}

pub(in crate::validator::tests) fn celu_clk_layer_prefix(
    mlayer: u8,
    seq_header_id: u32,
) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(seq_header_id) }
    annex_b_obu_with_header(&layer_obu_header(4, 0, mlayer, 0), &fb.into_bytes())
}

pub(in crate::validator::tests) fn celu_clk_layer_non_first_tile(mlayer: u8) -> Vec<u8> {
    let mut fb = Bits::default();
    fb.bit(0);
    annex_b_obu_with_header(&layer_obu_header(4, 0, mlayer, 0), &fb.into_bytes())
}

fn msdo2(doh: bool) -> Vec<u8> {
    msdo_obu_configured(0, doh, &[(0, 0, 0, 0), (1, 0, 0, 0)])
}

#[test]
fn celu_batch_1() {
    let seq_p = frame_core_seq_payload(FrameCoreSeq::base());
    let s0 = annex_b_obu(0x04, &seq_p);
    let s1 = annex_b_obu_with_header(&layer_obu_header(1, 0, 0, 1), &seq_p);
    check_cases(&[
        (
            obus![
                seg_td_and_seq(),
                celu_output_clk_at(0, 0),
                celu_output_clk_at(0, 1)
            ],
            "celu/output-order-hint-mismatch",
            true,
        ),
        (
            obus![
                seg_td_and_seq(),
                celu_output_clk_at(0, 1),
                celu_output_clk_at(0, 1)
            ],
            "celu/output-order-hint-mismatch",
            false,
        ),
        (
            obus![
                td(),
                msdo2(true),
                &s0,
                celu_output_clk_at(0, 0),
                &s1,
                celu_output_clk_at(1, 1)
            ],
            "celu/doh-order-hint-mismatch",
            true,
        ),
        (
            obus![
                td(),
                msdo2(false),
                &s0,
                celu_output_clk_at(0, 0),
                &s1,
                celu_output_clk_at(1, 1)
            ],
            "celu/doh-order-hint-mismatch",
            false,
        ),
    ]);
}

#[test]
fn celu_cases_1() {
    let m = msdo2(true);
    let s0 = celu_seq_header_obu(0, 0, 1);
    let s1_2 = celu_seq_header_obu(1, 1, 2);
    let c0 = celu_output_clk_ref(0, 0, 1, 0);
    let c1_2_0 = celu_output_clk_ref(1, 1, 2, 0);

    let r = validate(&obus![
        td(),
        &m,
        &s0,
        &s1_2,
        &c0,
        celu_output_clk_ref(1, 1, 2, 1)
    ]);
    assert_err(&r, "celu/doh-order-hint-bits-mismatch");
    assert_no_err(&r, "celu/doh-order-hint-mismatch");

    let r = validate(&obus![
        td(),
        &m,
        &s0,
        celu_seq_header_obu(1, 1, 1),
        &c0,
        celu_output_clk_ref(1, 1, 1, 1)
    ]);
    assert_err(&r, "celu/doh-order-hint-mismatch");
    assert_no_err(&r, "celu/doh-order-hint-bits-mismatch");

    check_cases(&[
        (
            obus![td(), &s0, &c0, td(), celu_clk_ref(0, 1, 1, 0, false), td()],
            "celu/missing-output-frame-unit",
            false,
        ),
        (
            obus![td(), &s0, &c0, td(), celu_clk_ref(0, 0, 1, 0, false), td()],
            "celu/missing-output-frame-unit",
            true,
        ),
        (
            obus![
                td(),
                &m,
                &s0,
                &c0,
                td(),
                &s1_2,
                &c1_2_0,
                td(),
                &s0,
                &c0,
                &s1_2,
                celu_output_clk_ref(1, 5, 2, 0),
                td()
            ],
            "celu/doh-order-hint-bits-mismatch",
            false,
        ),
        (
            obus![td(), &m, &s0, &s1_2, &c0, &c1_2_0, td()],
            "celu/doh-order-hint-bits-mismatch",
            true,
        ),
    ]);
}

#[test]
fn celu_batch_2() {
    let m = msdo2(true);
    let s0 = celu_seq_header_obu(0, 0, 1);
    let s1 = celu_seq_header_obu(1, 1, 2);
    let c0 = celu_output_clk_ref(0, 0, 1, 0);
    let c1 = celu_output_clk_ref(1, 1, 2, 0);
    check_cases(&[
        (
            obus![
                td(),
                &m,
                &s0,
                &c0,
                td(),
                &s1,
                &c1,
                td(),
                &s0,
                &c0,
                celu_clk_non_first_tile(0),
                &s1,
                &c1,
                td()
            ],
            "celu/doh-order-hint-bits-mismatch",
            true,
        ),
        (
            obus![td(), &m, &s0, &c0, celu_clk_non_first_tile(0), td()],
            "celu/doh-order-hint-bits-mismatch",
            false,
        ),
    ]);
}

#[test]
fn celu_cases_2() {
    let m_t = msdo2(true);
    let s0 = celu_seq_header_obu(0, 0, 1);
    let s1 = celu_seq_header_obu(1, 1, 2);
    let c0 = celu_output_clk_ref(0, 0, 1, 0);
    let c1 = celu_output_clk_ref(1, 1, 2, 0);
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
        celu_global_frame_obu(),
        &s1,
        &c1,
        td()
    ]);
    assert_err(&r, "celu/doh-order-hint-bits-mismatch");
    assert_err(&r, "obu-header/global-xlayer-allowed-types");

    let l0 = seq_header_obu_lcr_ref(0, 0, 0, true, 1);
    let l1 = seq_header_obu_lcr_ref(1, 1, 0, true, 1);
    let o1_0 = celu_output_clk_ref(1, 1, 1, 0);
    let o1_1 = celu_output_clk_ref(1, 1, 1, 1);
    let m_f = msdo2(false);
    for (doh, trailing_td) in [(true, true), (false, true), (true, false), (false, false)] {
        let mut data = obus![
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
        if trailing_td {
            data.extend(td());
        }
        if doh {
            check_err(&data, "celu/doh-order-hint-mismatch");
        } else {
            check_ok(&data, "celu/doh-order-hint-mismatch");
        }
    }
}

#[test]
fn celu_cases_3() {
    let s = annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1));
    let clk = frame_obu_direct_seq_ref(CLK_HEADER, 0);
    let rule = "celu/missing-output-frame-unit";
    check_cases(&[
        (
            obus![
                td(),
                &s,
                multi_frame_header_obu(0),
                celu_clk_mfh_ref(0, 1, 1, 0, false),
                td()
            ],
            rule,
            true,
        ),
        (
            obus![
                td(),
                &s,
                &clk,
                td(),
                multi_frame_header_obu(1),
                celu_clk_mfh_ref(0, 1, 1, 0, false),
                td()
            ],
            rule,
            false,
        ),
        (
            obus![td(), &s, &clk, celu_clk_mfh_ref(0, 2, 1, 0, false), td()],
            rule,
            false,
        ),
    ]);
}

#[test]
fn celu_batch_3() {
    let s = annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1));
    let tip = annex_b_obu_with_header(&layer_obu_header(14, 0, 0, 0), &[0x80]);
    let rule = "celu/in-unit-order";
    check_cases(&[
        (
            obus![
                td(),
                &s,
                celu_clk_layer_prefix(0, 0),
                celu_clk_layer_prefix(1, 0),
                celu_clk_layer_non_first_tile(0),
                td()
            ],
            rule,
            true,
        ),
        (
            obus![
                td(),
                &s,
                celu_clk_layer_prefix(0, 0),
                celu_clk_layer_non_first_tile(0),
                td()
            ],
            rule,
            false,
        ),
        (
            obus![td(), &s, &tip, celu_clk_layer_prefix(1, 0), &tip, td()],
            rule,
            true,
        ),
    ]);
}
