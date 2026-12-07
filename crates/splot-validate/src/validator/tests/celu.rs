// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn celu_output_clk_at(xlayer: u8, order_hint: u8) -> Vec<u8> {
    celu_output_clk_ref(xlayer, 0, 1, u32::from(order_hint))
}

#[test]
fn celu_batch_1() {
    {
        let data = obus![
            seg_td_and_seq(),
            celu_output_clk_at(0, 0),
            celu_output_clk_at(0, 1)
        ];
        assert_err(&validate(&data), "celu/output-order-hint-mismatch");
    }
    {
        let data = obus![
            seg_td_and_seq(),
            celu_output_clk_at(0, 1),
            celu_output_clk_at(0, 1)
        ];
        assert_no_err(&validate(&data), "celu/output-order-hint-mismatch");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(0, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            annex_b_obu(0x04, &frame_core_seq_payload(FrameCoreSeq::base()),),
            celu_output_clk_at(0, 0),
            annex_b_obu_with_header(
                &layer_obu_header(1, 0, 0, 1),
                &frame_core_seq_payload(FrameCoreSeq::base()),
            ),
            celu_output_clk_at(1, 1)
        ];
        assert_err(&validate(&data), "celu/doh-order-hint-mismatch");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(0, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            annex_b_obu(0x04, &frame_core_seq_payload(FrameCoreSeq::base()),),
            celu_output_clk_at(0, 0),
            annex_b_obu_with_header(
                &layer_obu_header(1, 0, 0, 1),
                &frame_core_seq_payload(FrameCoreSeq::base()),
            ),
            celu_output_clk_at(1, 1)
        ];
        assert_no_err(&validate(&data), "celu/doh-order-hint-mismatch");
    }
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
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(seq_header_id) }
    crate::validator::tests::fixtures::tbits! { fb; bit(u8::from(immediate_output)), bit(0) }
    crate::validator::tests::fixtures::tbits! { fb; f(order_hint, order_hint_bits), zeros(3) }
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
    let payload = frame_core_seq_payload(seq);
    if xlayer == 0 {
        annex_b_obu(0x04, &payload)
    } else {
        annex_b_obu_with_header(&layer_obu_header(1, 0, 0, xlayer), &payload)
    }
}

#[test]
fn celu_cases_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(0, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            celu_seq_header_obu(0, 0, 1),
            celu_seq_header_obu(1, 1, 2),
            celu_output_clk_ref(0, 0, 1, 0),
            celu_output_clk_ref(1, 1, 2, 1)
        ];
        let report = validate(&data);
        assert_err(&report, "celu/doh-order-hint-bits-mismatch");
        assert_no_err(&report, "celu/doh-order-hint-mismatch");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(0, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            celu_seq_header_obu(0, 0, 1),
            celu_seq_header_obu(1, 1, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            celu_output_clk_ref(1, 1, 1, 1)
        ];
        let report = validate(&data);
        assert_err(&report, "celu/doh-order-hint-mismatch");
        assert_no_err(&report, "celu/doh-order-hint-bits-mismatch");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            celu_seq_header_obu(0, 0, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            temporal_delimiter_obu(),
            celu_clk_ref(0, 1, 1, 0, false),
            temporal_delimiter_obu()
        ];
        assert_no_err(&validate(&data), "celu/missing-output-frame-unit");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            celu_seq_header_obu(0, 0, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            temporal_delimiter_obu(),
            celu_clk_ref(0, 0, 1, 0, false),
            temporal_delimiter_obu()
        ];
        assert_err(&validate(&data), "celu/missing-output-frame-unit");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(0, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            celu_seq_header_obu(0, 0, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            temporal_delimiter_obu(),
            celu_seq_header_obu(1, 1, 2),
            celu_output_clk_ref(1, 1, 2, 0),
            temporal_delimiter_obu(),
            celu_seq_header_obu(0, 0, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            celu_seq_header_obu(1, 1, 2),
            celu_output_clk_ref(1, 5, 2, 0),
            temporal_delimiter_obu()
        ];
        assert_no_err(&validate(&data), "celu/doh-order-hint-bits-mismatch");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(0, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            celu_seq_header_obu(0, 0, 1),
            celu_seq_header_obu(1, 1, 2),
            celu_output_clk_ref(0, 0, 1, 0),
            celu_output_clk_ref(1, 1, 2, 0),
            temporal_delimiter_obu()
        ];
        assert_err(&validate(&data), "celu/doh-order-hint-bits-mismatch");
    }
}

pub(in crate::validator::tests) fn celu_clk_non_first_tile(xlayer: u8) -> Vec<u8> {
    let mut fb = Bits::default();
    fb.bit(0);
    annex_b_obu_with_header(&layer_obu_header(4, 0, 0, xlayer), &fb.into_bytes())
}

#[test]
fn celu_batch_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(0, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            celu_seq_header_obu(0, 0, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            temporal_delimiter_obu(),
            celu_seq_header_obu(1, 1, 2),
            celu_output_clk_ref(1, 1, 2, 0),
            temporal_delimiter_obu(),
            celu_seq_header_obu(0, 0, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            celu_clk_non_first_tile(0),
            celu_seq_header_obu(1, 1, 2),
            celu_output_clk_ref(1, 1, 2, 0),
            temporal_delimiter_obu()
        ];
        assert_err(&validate(&data), "celu/doh-order-hint-bits-mismatch");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(0, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            celu_seq_header_obu(0, 0, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            celu_clk_non_first_tile(0),
            temporal_delimiter_obu()
        ];
        assert_no_err(&validate(&data), "celu/doh-order-hint-bits-mismatch");
    }
}

pub(in crate::validator::tests) fn celu_global_frame_obu() -> Vec<u8> {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(7) }
    annex_b_obu_with_header(&layer_obu_header(4, 0, 0, 31), &fb.into_bytes())
}

#[test]
fn celu_cases_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            msdo_obu_configured(0, true, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            celu_seq_header_obu(0, 0, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            temporal_delimiter_obu(),
            celu_seq_header_obu(1, 1, 2),
            celu_output_clk_ref(1, 1, 2, 0),
            temporal_delimiter_obu(),
            celu_seq_header_obu(0, 0, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            celu_global_frame_obu(),
            celu_seq_header_obu(1, 1, 2),
            celu_output_clk_ref(1, 1, 2, 0),
            temporal_delimiter_obu()
        ];
        let report = validate(&data);
        assert_err(&report, "celu/doh-order-hint-bits-mismatch");
        assert_err(&report, "obu-header/global-xlayer-allowed-types");
    }
    {
        let global = global_lcr_obu_agreement(1, 0b11, None, None, true);
        let data = obus![
            temporal_delimiter_obu(),
            global,
            msdo_obu_configured(0, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            seq_header_obu_lcr_ref(1, 1, 0, true, 1),
            celu_output_clk_ref(1, 1, 1, 0),
            temporal_delimiter_obu(),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            seq_header_obu_lcr_ref(1, 1, 0, true, 1),
            celu_output_clk_ref(1, 1, 1, 1),
            temporal_delimiter_obu()
        ];
        assert_err(&validate(&data), "celu/doh-order-hint-mismatch");
    }
    {
        let global = global_lcr_obu_agreement(1, 0b11, None, None, false);
        let data = obus![
            temporal_delimiter_obu(),
            global,
            msdo_obu_configured(0, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            seq_header_obu_lcr_ref(1, 1, 0, true, 1),
            celu_output_clk_ref(1, 1, 1, 0),
            temporal_delimiter_obu(),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            seq_header_obu_lcr_ref(1, 1, 0, true, 1),
            celu_output_clk_ref(1, 1, 1, 1),
            temporal_delimiter_obu()
        ];
        assert_no_err(&validate(&data), "celu/doh-order-hint-mismatch");
    }
    {
        let global = global_lcr_obu_agreement(1, 0b11, None, None, true);
        let data = obus![
            temporal_delimiter_obu(),
            global,
            msdo_obu_configured(0, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            seq_header_obu_lcr_ref(1, 1, 0, true, 1),
            celu_output_clk_ref(1, 1, 1, 0),
            temporal_delimiter_obu(),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            seq_header_obu_lcr_ref(1, 1, 0, true, 1),
            celu_output_clk_ref(1, 1, 1, 1)
        ];
        assert_err(&validate(&data), "celu/doh-order-hint-mismatch");
    }
    {
        let global = global_lcr_obu_agreement(1, 0b11, None, None, false);
        let data = obus![
            temporal_delimiter_obu(),
            global,
            msdo_obu_configured(0, false, &[(0, 0, 0, 0), (1, 0, 0, 0)]),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            seq_header_obu_lcr_ref(1, 1, 0, true, 1),
            celu_output_clk_ref(1, 1, 1, 0),
            temporal_delimiter_obu(),
            seq_header_obu_lcr_ref(0, 0, 0, true, 1),
            celu_output_clk_ref(0, 0, 1, 0),
            seq_header_obu_lcr_ref(1, 1, 0, true, 1),
            celu_output_clk_ref(1, 1, 1, 1)
        ];
        assert_no_err(&validate(&data), "celu/doh-order-hint-mismatch");
    }
}

pub(in crate::validator::tests) fn celu_clk_mfh_ref(
    xlayer: u8,
    cur_mfh_id: u32,
    order_hint_bits: u32,
    order_hint: u32,
    immediate_output: bool,
) -> Vec<u8> {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(cur_mfh_id) }
    crate::validator::tests::fixtures::tbits! { fb; bit(u8::from(immediate_output)), bit(0) }
    crate::validator::tests::fixtures::tbits! { fb; f(order_hint, order_hint_bits), zeros(3) }
    intra_structure_tail(&mut fb, 0);
    fb.f(0, 8);
    annex_b_obu_with_header(&layer_obu_header(4, 0, 0, xlayer), &fb.into_bytes())
}

#[test]
fn celu_cases_3() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            multi_frame_header_obu(0),
            celu_clk_mfh_ref(0, 1, 1, 0, false),
            temporal_delimiter_obu()
        ];
        assert_err(&validate(&data), "celu/missing-output-frame-unit");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            frame_obu_direct_seq_ref(CLK_HEADER, 0),
            temporal_delimiter_obu(),
            multi_frame_header_obu(1),
            celu_clk_mfh_ref(0, 1, 1, 0, false),
            temporal_delimiter_obu()
        ];
        assert_no_err(&validate(&data), "celu/missing-output-frame-unit");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            frame_obu_direct_seq_ref(CLK_HEADER, 0),
            celu_clk_mfh_ref(0, 2, 1, 0, false),
            temporal_delimiter_obu()
        ];
        assert_no_err(&validate(&data), "celu/missing-output-frame-unit");
    }
}

pub(in crate::validator::tests) fn celu_clk_layer_prefix(
    mlayer: u8,
    seq_header_id: u32,
) -> Vec<u8> {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; bit(1), uvlc(0), uvlc(seq_header_id) }
    annex_b_obu_with_header(&layer_obu_header(4, 0, mlayer, 0), &fb.into_bytes())
}

pub(in crate::validator::tests) fn celu_clk_layer_non_first_tile(mlayer: u8) -> Vec<u8> {
    let mut fb = Bits::default();
    fb.bit(0);
    annex_b_obu_with_header(&layer_obu_header(4, 0, mlayer, 0), &fb.into_bytes())
}

#[test]
fn celu_batch_3() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            celu_clk_layer_prefix(0, 0),
            celu_clk_layer_prefix(1, 0),
            celu_clk_layer_non_first_tile(0),
            temporal_delimiter_obu()
        ];
        assert_err(&validate(&data), "celu/in-unit-order");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            celu_clk_layer_prefix(0, 0),
            celu_clk_layer_non_first_tile(0),
            temporal_delimiter_obu()
        ];
        assert_no_err(&validate(&data), "celu/in-unit-order");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            annex_b_obu_with_header(&layer_obu_header(14, 0, 0, 0), &[0x80],),
            celu_clk_layer_prefix(1, 0),
            annex_b_obu_with_header(&layer_obu_header(14, 0, 0, 0), &[0x80],),
            temporal_delimiter_obu()
        ];
        assert_err(&validate(&data), "celu/in-unit-order");
    }
}
