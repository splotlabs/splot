// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

const MAX_RULE: &str = "sequence-state/distinct-mlayer-count-exceeds-seq-max";
const MULTI_RULE: &str = "hls/multiple-active-sequence-headers";

#[test]
fn distinct_mlayer_batch_1() {
    let (s1, s2, s01) = (
        annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one()),
        annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_two()),
        annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 1)),
    );
    let (s_id0, s_id1) = (
        annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0)),
        annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 0)),
    );
    let f7 = |m, x| annex_b_obu_with_header(&layer_obu_header(7, 0, m, x), &[]);
    let fr = |ty, m, x, id| frame_obu_direct_seq_ref_layer(ty, 0, m, x, id);
    let (x1_s3, x1_s1) = (
        sequence_obu(1, &sequence_header_payload_with_id(3, 0, 1)),
        sequence_obu(1, &seq_header_payload_seqmaxcnt_one()),
    );
    let (pre_x0, pre_x1) = (
        obus![td(), f7(0, 0), f7(1, 0), &s1],
        obus![td(), &x1_s3, &x1_s1, f7(0, 1), f7(1, 1), fr(7, 0, 1, 0)],
    );
    macro_rules! max_once { ($([$($p:expr),+]);+ $(;)?) => { $({ let r = validate(&obus![$($p),+]); assert_err_sec(&r, MAX_RULE, "6.4.1"); assert_err_count(&r, MAX_RULE, 1); })+ }; }
    max_once! {
        [td(), &s1, fr(7, 1, 0, 0)]; [td(), &s1, fr(4, 1, 0, 0)];
        [td(), &s01, annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one_id(1)), fr(7, 0, 0, 0), td(), &s01, f7(1, 0), fr(4, 0, 0, 1)];
        [td(), &s1, fr(7, 0, 0, 0), td(), &s1, f7(1, 0), fr(4, 1, 0, 0)];
        [&pre_x0]; [&pre_x1];
    }
    chk!(cnt MAX_RULE, 1; td(), &s1, fr(7, 1, 0, 0), f7(1, 0), f7(1, 0));
    chk!(cnt MAX_RULE, 1; td(), &s1, f7(1, 0), fr(4, 1, 0, 0), f7(1, 0));
    chk_cases! {
        MAX_RULE =>
            [td(), annex_b_obu(0x04, &sequence_header_payload(0, 1)), fr(7, 1, 0, 0)] => false,
            [td(), &s1, fr(7, 0, 0, 0), td(), fr(4, 1, 0, 0)] => false,
            [td(), &s1, f7(1, 0)] => true,
            [td(), &s1, fr(7, 0, 0, 0), td(), f7(1, 0), fr(4, 1, 0, 0)] => false,
            [td(), &s2, fr(7, 2, 0, 0), td(), &s2, fr(4, 1, 0, 0)] => false,
            [td(), &s1, annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 1)), fr(7, 0, 0, 0), td(), &s1, f7(1, 0), fr(4, 0, 0, 1)] => false,
            [td(), f7(0, 0), f7(1, 0), annex_b_obu(0x04, &sequence_header_payload(0, 1))] => false,
            [td(), &x1_s3, sequence_obu(1, &sequence_header_payload(0, 1)), f7(0, 1), f7(1, 1), fr(7, 0, 1, 0)] => false;
        MULTI_RULE =>
            [td(), &s_id0, &s_id1, fr(7, 0, 0, 0), td(), fr(4, 0, 0, 1)] => false,
            [td(), &s_id0, &s_id1, fr(7, 0, 0, 1)] => false,
            [td(), &s_id0, fr(7, 0, 0, 0), &s_id1] => false;
    }
    check_sec(&two_activation_stream(), MULTI_RULE, "7.3.6");
}

pub(crate) fn two_activation_stream() -> Vec<u8> {
    obus![
        td(),
        annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0)),
        annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 0)),
        frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 1)
    ]
}
pub(crate) fn seq_header_payload_monotonic(id: u32, mono: bool) -> Vec<u8> {
    seq_header_payload_ptl(id, 0, 0, false, mono)
}
pub(crate) fn seq_header_obu_monotonic(x: u8, id: u32, mono: bool) -> Vec<u8> {
    seq_header_obu_ptl(x, id, 0, 0, false, mono)
}
