// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn monotonic_output_order_disagreement_inside_cmvs_is_flagged() {
    let data = cmvs_two_layer_stream(true, false);
    assert_err_sec(
        &validate(&data),
        "sequence-state/monotonic-output-order-mismatch",
        "6.4.1",
    );
}

pub(in crate::validator::tests) fn cmvs_two_layer_single_tu_stream(
    monotonic_x0: bool,
    monotonic_x1: bool,
) -> Vec<u8> {
    obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x50, &msdo_payload(0)),
        seq_header_obu_monotonic(0, 0, monotonic_x0),
        seq_header_obu_monotonic(1, 1, monotonic_x1),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
    ]
}

#[test]
fn monotonic_output_order_cases_1() {
    {
        let data = cmvs_two_layer_single_tu_stream(true, false);
        assert_err_sec(
            &validate(&data),
            "sequence-state/monotonic-output-order-mismatch",
            "6.4.1",
        );
    }
    {
        let data = cmvs_two_layer_single_tu_stream(true, true);
        assert_no_err(
            &validate(&data),
            "sequence-state/monotonic-output-order-mismatch",
        );
    }
    {
        let data = cmvs_two_layer_stream(true, true);
        assert_no_err(
            &validate(&data),
            "sequence-state/monotonic-output-order-mismatch",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            seq_header_obu_monotonic(0, 0, true),
            seq_header_obu_monotonic(1, 1, false),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 1)
        ];
        assert_no_err(
            &validate(&data),
            "sequence-state/monotonic-output-order-mismatch",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_lcr_obu(0, 0b11, None),
            seq_header_obu_monotonic(0, 0, true),
            seq_header_obu_monotonic(1, 1, false),
            annex_b_obu(0x10, &[]),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0)
        ];
        assert_no_err(
            &validate(&data),
            "sequence-state/monotonic-output-order-mismatch",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x50, &msdo_payload(0)),
            seq_header_obu_monotonic(0, 0, true),
            annex_b_obu(0x04, &seq_header_payload_monotonic(1, false)),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
        ];
        assert_no_err(
            &validate(&data),
            "sequence-state/monotonic-output-order-mismatch",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x50, &msdo_payload(0)),
            seq_header_obu_monotonic(0, 0, true),
            seq_header_obu_monotonic(1, 2, false),
            seq_header_obu_monotonic(1, 1, true),
            annex_b_obu(0x10, &[]),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 1)
        ];
        assert_no_err(
            &validate(&data),
            "sequence-state/monotonic-output-order-mismatch",
        );
    }
    {
        let data = cmvs_two_layer_stream(true, false);
        let options = ext_hls_seq(0);
        assert_no_err(
            &validate_opts(&data, &options),
            "sequence-state/monotonic-output-order-mismatch",
        );
    }
}

#[test]
fn monotonic_output_order_disagreement_under_empty_external_hls_is_flagged() {
    let data = cmvs_two_layer_stream(true, false);
    let options = ext_hls_empty();
    assert_err_sec(
        &validate_opts(&data, &options),
        "sequence-state/monotonic-output-order-mismatch",
        "6.4.1",
    );
}

pub(in crate::validator::tests) fn cmvs_provisional_inside_prefix() -> Vec<u8> {
    obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x50, &msdo_payload(0)),
        seq_header_obu_monotonic(0, 0, true),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
        seq_header_obu_monotonic(1, 1, true),
        temporal_delimiter_obu(),
        frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 1)
    ]
}

#[test]
fn monotonic_output_order_cases_2() {
    {
        let data = obus![
            cmvs_provisional_inside_prefix(),
            temporal_delimiter_obu(),
            seq_header_obu_monotonic(0, 0, false),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ];
        assert_no_err(
            &validate(&data),
            "sequence-state/monotonic-output-order-mismatch",
        );
    }
    {
        let data = obus![
            cmvs_provisional_inside_prefix(),
            temporal_delimiter_obu(),
            seq_header_obu_monotonic(0, 0, false),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0)
        ];
        let report = validate(&data);
        assert_err_sec(
            &report,
            "sequence-state/monotonic-output-order-mismatch",
            "6.4.1",
        );
    }
    {
        let data = obus![
            cmvs_provisional_inside_prefix(),
            temporal_delimiter_obu(),
            seq_header_obu_monotonic(0, 0, false)
        ];
        assert_err_sec(
            &validate(&data),
            "sequence-state/monotonic-output-order-mismatch",
            "6.4.1",
        );
    }
    {
        let data = obus![
            cmvs_provisional_inside_prefix(),
            temporal_delimiter_obu(),
            global_lcr_obu(0, 0b11, None),
            seq_header_obu_monotonic(0, 0, false),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ];
        assert_no_err(
            &validate(&data),
            "sequence-state/monotonic-output-order-mismatch",
        );
    }
}
