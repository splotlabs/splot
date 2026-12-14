// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

const MONO_RULE: &str = "sequence-state/monotonic-output-order-mismatch";

pub(in crate::validator::tests) fn cmvs_two_layer_single_tu_stream(
    monotonic_x0: bool,
    monotonic_x1: bool,
) -> Vec<u8> {
    obus![
        td(),
        annex_b_obu(0x50, &msdo_payload(0)),
        seq_header_obu_monotonic(0, 0, monotonic_x0),
        seq_header_obu_monotonic(1, 1, monotonic_x1),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
    ]
}

pub(in crate::validator::tests) fn cmvs_provisional_inside_prefix() -> Vec<u8> {
    obus![
        td(),
        annex_b_obu(0x50, &msdo_payload(0)),
        seq_header_obu_monotonic(0, 0, true),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
        seq_header_obu_monotonic(1, 1, true),
        td(),
        frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 1)
    ]
}

#[test]
fn monotonic_output_order_disagreement_inside_cmvs_is_flagged() {
    check_sec(&cmvs_two_layer_stream(true, false), MONO_RULE, "6.4.1");
}

#[test]
fn monotonic_output_order_cases_1() {
    check_sec(
        &cmvs_two_layer_single_tu_stream(true, false),
        MONO_RULE,
        "6.4.1",
    );
    for data in [
        cmvs_two_layer_single_tu_stream(true, true),
        cmvs_two_layer_stream(true, true),
        obus![
            td(),
            seq_header_obu_monotonic(0, 0, true),
            seq_header_obu_monotonic(1, 1, false),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 1)
        ],
        obus![
            td(),
            global_lcr_obu(0, 0b11, None),
            seq_header_obu_monotonic(0, 0, true),
            seq_header_obu_monotonic(1, 1, false),
            annex_b_obu(0x10, &[]),
            td(),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0)
        ],
        obus![
            td(),
            annex_b_obu(0x50, &msdo_payload(0)),
            seq_header_obu_monotonic(0, 0, true),
            annex_b_obu(0x04, &seq_header_payload_monotonic(1, false)),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            td(),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 1)
        ],
        obus![
            td(),
            annex_b_obu(0x50, &msdo_payload(0)),
            seq_header_obu_monotonic(0, 0, true),
            seq_header_obu_monotonic(1, 2, false),
            seq_header_obu_monotonic(1, 1, true),
            annex_b_obu(0x10, &[]),
            td(),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 1)
        ],
    ] {
        check_ok(&data, MONO_RULE);
    }
    assert_no_err(
        &validate_opts(&cmvs_two_layer_stream(true, false), &ext_hls_seq(0)),
        MONO_RULE,
    );
}

#[test]
fn monotonic_output_order_disagreement_under_empty_external_hls_is_flagged() {
    assert_err_sec(
        &validate_opts(&cmvs_two_layer_stream(true, false), &ext_hls_empty()),
        MONO_RULE,
        "6.4.1",
    );
}

#[test]
fn monotonic_output_order_cases_2() {
    let pre = cmvs_provisional_inside_prefix();
    let s0_f = seq_header_obu_monotonic(0, 0, false);
    check_ok(
        &obus![
            &pre,
            td(),
            &s0_f,
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ],
        MONO_RULE,
    );
    check_sec(
        &obus![
            &pre,
            td(),
            &s0_f,
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0)
        ],
        MONO_RULE,
        "6.4.1",
    );
    check_sec(&obus![&pre, td(), &s0_f], MONO_RULE, "6.4.1");
    check_ok(
        &obus![
            &pre,
            td(),
            global_lcr_obu(0, 0b11, None),
            &s0_f,
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ],
        MONO_RULE,
    );
}
