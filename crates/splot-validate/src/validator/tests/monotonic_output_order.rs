// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

const MONO_RULE: &str = "sequence-state/monotonic-output-order-mismatch";

fn cmvs_stream(m0: bool, m1: bool, split_tu: bool) -> Vec<u8> {
    let (mid, ty) = if split_tu {
        (obus![annex_b_obu(0x10, &[]), td()], 7)
    } else {
        (Vec::new(), 4)
    };
    obus![
        td(),
        annex_b_obu(0x50, &msdo_payload(0)),
        seq_header_obu_monotonic(0, 0, m0),
        seq_header_obu_monotonic(1, 1, m1),
        mid,
        frame_obu_direct_seq_ref_layer(ty, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(ty, 0, 0, 1, 1)
    ]
}

#[test]
fn monotonic_output_order_disagreement_inside_cmvs_is_flagged() {
    check_sec(&cmvs_stream(true, false, true), MONO_RULE, "6.4.1");
}

#[test]
fn monotonic_output_order_cases_1() {
    let f = |ty, x, id| frame_obu_direct_seq_ref_layer(ty, 0, 0, x, id);
    check_sec(&cmvs_stream(true, false, false), MONO_RULE, "6.4.1");
    chk_cases! {
        MONO_RULE =>
            [cmvs_stream(true, true, false)] => false,
            [cmvs_stream(true, true, true)] => false,
            [td(), seq_header_obu_monotonic(0, 0, true), seq_header_obu_monotonic(1, 1, false), f(7, 0, 0), f(7, 1, 1)] => false,
            [td(), global_lcr_obu(0, 0b11, None), seq_header_obu_monotonic(0, 0, true), seq_header_obu_monotonic(1, 1, false), annex_b_obu(0x10, &[]), td(), f(7, 0, 0)] => false,
            [td(), annex_b_obu(0x50, &msdo_payload(0)), seq_header_obu_monotonic(0, 0, true), annex_b_obu(0x04, &seq_header_payload_monotonic(1, false)), f(4, 0, 0), td(), f(4, 1, 1)] => false,
            [td(), annex_b_obu(0x50, &msdo_payload(0)), seq_header_obu_monotonic(0, 0, true), seq_header_obu_monotonic(1, 2, false), seq_header_obu_monotonic(1, 1, true), annex_b_obu(0x10, &[]), td(), f(7, 0, 0), f(7, 1, 1)] => false;
    }
    assert_no_err(
        &validate_opts(&cmvs_stream(true, false, true), &ext_hls_seq(0)),
        MONO_RULE,
    );
    assert_err_sec(
        &validate_opts(&cmvs_stream(true, false, true), &ext_hls_empty()),
        MONO_RULE,
        "6.4.1",
    );
}

#[test]
fn monotonic_output_order_cases_2() {
    let f = |ty, x, id| frame_obu_direct_seq_ref_layer(ty, 0, 0, x, id);
    let pre = obus![
        td(),
        annex_b_obu(0x50, &msdo_payload(0)),
        seq_header_obu_monotonic(0, 0, true),
        f(4, 0, 0),
        seq_header_obu_monotonic(1, 1, true),
        td(),
        f(7, 1, 1)
    ];
    let s0_f = seq_header_obu_monotonic(0, 0, false);
    chk!(ok MONO_RULE; &pre, td(), &s0_f, f(4, 0, 0));
    chk!(sec MONO_RULE, "6.4.1"; &pre, td(), &s0_f, f(7, 0, 0));
    chk!(sec MONO_RULE, "6.4.1"; &pre, td(), &s0_f);
    chk!(ok MONO_RULE; &pre, td(), global_lcr_obu(0, 0b11, None), &s0_f, f(4, 0, 0));
}
