// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

const MAX_RULE: &str = "sequence-state/distinct-mlayer-count-exceeds-seq-max";
const MULTI_RULE: &str = "hls/multiple-active-sequence-headers";

#[track_caller]
fn check_max_once(data: &[u8]) {
    let r = validate(data);
    assert_err_sec(&r, MAX_RULE, "6.4.1");
    assert_err_count(&r, MAX_RULE, 1);
}

#[test]
fn distinct_mlayer_cases_1() {
    let s1 = annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one());
    let f7_m1 = annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 0), &[]);
    check_sec(
        &obus![td(), &s1, frame_obu_direct_seq_ref_layer(7, 0, 1, 0, 0)],
        MAX_RULE,
        "6.4.1",
    );
    check_cnt(
        &obus![
            td(),
            &s1,
            frame_obu_direct_seq_ref_layer(7, 0, 1, 0, 0),
            &f7_m1,
            &f7_m1
        ],
        MAX_RULE,
        1,
    );
    check_cases(&[
        (
            obus![
                td(),
                annex_b_obu(0x04, &sequence_header_payload(0, 1)),
                frame_obu_direct_seq_ref_layer(7, 0, 1, 0, 0)
            ],
            MAX_RULE,
            false,
        ),
        (
            obus![
                td(),
                &s1,
                frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
                td(),
                frame_obu_direct_seq_ref_layer(4, 0, 1, 0, 0)
            ],
            MAX_RULE,
            false,
        ),
        (obus![td(), &s1, &f7_m1], MAX_RULE, true),
        (
            obus![
                td(),
                &s1,
                frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
                td(),
                &f7_m1,
                frame_obu_direct_seq_ref_layer(4, 0, 1, 0, 0)
            ],
            MAX_RULE,
            false,
        ),
    ]);
}

#[test]
fn distinct_mlayer_batch_1() {
    let s1 = annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one());
    let s2 = annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_two());
    let f7_0 = annex_b_obu_with_header(&layer_obu_header(7, 0, 0, 0), &[]);
    let f7_1 = annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 0), &[]);
    let s01 = annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 1));
    let x1_s3 = annex_b_obu_with_header(
        &layer_obu_header(1, 0, 0, 1),
        &sequence_header_payload_with_id(3, 0, 1),
    );
    let x1_s1 = annex_b_obu_with_header(
        &layer_obu_header(1, 0, 0, 1),
        &seq_header_payload_seqmaxcnt_one(),
    );
    let x1_f0 = annex_b_obu_with_header(&layer_obu_header(7, 0, 0, 1), &[]);
    let x1_f1 = annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 1), &[]);

    let pre_hdr_x0 = obus![td(), &f7_0, &f7_1, &s1];
    let pre_hdr_x1 = obus![
        td(),
        &x1_s3,
        &x1_s1,
        &x1_f0,
        &x1_f1,
        frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 0)
    ];
    for data in [
        obus![td(), &s1, frame_obu_direct_seq_ref_layer(4, 0, 1, 0, 0)],
        obus![
            td(),
            &s01,
            annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one_id(1)),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
            td(),
            &s01,
            &f7_1,
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 1)
        ],
        obus![
            td(),
            &s1,
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
            td(),
            &s1,
            &f7_1,
            frame_obu_direct_seq_ref_layer(4, 0, 1, 0, 0)
        ],
        pre_hdr_x0.clone(),
        pre_hdr_x1.clone(),
    ] {
        check_max_once(&data);
    }
    check_cnt(
        &obus![
            td(),
            &s1,
            &f7_1,
            frame_obu_direct_seq_ref_layer(4, 0, 1, 0, 0),
            &f7_1
        ],
        MAX_RULE,
        1,
    );

    let s_id0 = annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0));
    let s_id1 = annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 0));
    check_cases(&[
        (
            obus![
                td(),
                &s2,
                frame_obu_direct_seq_ref_layer(7, 0, 2, 0, 0),
                td(),
                &s2,
                frame_obu_direct_seq_ref_layer(4, 0, 1, 0, 0)
            ],
            MAX_RULE,
            false,
        ),
        (
            obus![
                td(),
                &s1,
                annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 1)),
                frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
                td(),
                &s1,
                &f7_1,
                frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 1)
            ],
            MAX_RULE,
            false,
        ),
        (
            obus![
                td(),
                &f7_0,
                &f7_1,
                annex_b_obu(0x04, &sequence_header_payload(0, 1))
            ],
            MAX_RULE,
            false,
        ),
        (
            obus![
                td(),
                &x1_s3,
                annex_b_obu_with_header(
                    &layer_obu_header(1, 0, 0, 1),
                    &sequence_header_payload(0, 1)
                ),
                &x1_f0,
                &x1_f1,
                frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 0)
            ],
            MAX_RULE,
            false,
        ),
        (
            obus![
                td(),
                &s_id0,
                &s_id1,
                frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
                td(),
                frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 1)
            ],
            MULTI_RULE,
            false,
        ),
        (
            obus![
                td(),
                &s_id0,
                &s_id1,
                frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 1)
            ],
            MULTI_RULE,
            false,
        ),
        (
            obus![
                td(),
                &s_id0,
                frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
                &s_id1
            ],
            MULTI_RULE,
            false,
        ),
    ]);
    let ext0 = ext_hls_seq(0);
    for data in [
        obus![td(), &s1, frame_obu_direct_seq_ref_layer(7, 0, 1, 0, 0)],
        pre_hdr_x0,
        pre_hdr_x1,
    ] {
        assert_no_err(&validate_opts(&data, &ext0), MAX_RULE);
    }
    check_sec(&two_activation_stream(), MULTI_RULE, "7.3.6");
    assert_no_err(&validate_opts(&two_activation_stream(), &ext0), MULTI_RULE);
}

pub(in crate::validator::tests) fn two_activation_stream() -> Vec<u8> {
    obus![
        td(),
        annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0)),
        annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 0)),
        frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 1)
    ]
}

#[test]
fn distinct_mlayer_batch_2() {
    use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
    let stream = two_activation_stream();
    for opts in [
        ext_hls_empty(),
        ValidationOptions {
            external_hls: ExternalHlsMode::Provided(
                ExternalHlsSet::new().with_operating_point_set(0, 0),
            ),
        },
        ext_hls_seq(16),
    ] {
        assert_err_sec(&validate_opts(&stream, &opts), MULTI_RULE, "7.3.6");
    }
}

pub(in crate::validator::tests) fn seq_header_payload_monotonic(
    seq_header_id: u32,
    monotonic: bool,
) -> Vec<u8> {
    seq_header_payload_ptl(seq_header_id, 0, 0, false, monotonic)
}

pub(in crate::validator::tests) fn seq_header_obu_monotonic(
    xlayer: u8,
    seq_header_id: u32,
    monotonic: bool,
) -> Vec<u8> {
    seq_header_obu_ptl(xlayer, seq_header_id, 0, 0, false, monotonic)
}

pub(in crate::validator::tests) fn cmvs_two_layer_stream(
    monotonic_x0: bool,
    monotonic_x1: bool,
) -> Vec<u8> {
    obus![
        td(),
        annex_b_obu(0x50, &msdo_payload(0)),
        seq_header_obu_monotonic(0, 0, monotonic_x0),
        seq_header_obu_monotonic(1, 1, monotonic_x1),
        annex_b_obu(0x10, &[]),
        td(),
        frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 1)
    ]
}
