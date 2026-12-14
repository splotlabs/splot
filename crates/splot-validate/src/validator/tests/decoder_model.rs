// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

const DM_ERR: &str = "decoder-model/buffer-delay-sum-changed";
const DM_WARN: &str = "decoder-model/buffer-delay-sum-changed-across-cvs";

fn seq_id(id: u32) -> Vec<u8> {
    annex_b_obu(0x04, &sequence_header_payload_with_id(id, 1, 1))
}
fn seq_dm(id: u32, dec: u32, enc: u32) -> Vec<u8> {
    annex_b_obu(
        0x04,
        &sequence_header_payload_with_decoder_model_sum(id, dec, enc),
    )
}
fn ops_d(x: u8, rst: bool, id: u32, dec: u32, enc: u32) -> Vec<u8> {
    local_ops_obu_with_delays(x, rst, id, dec, enc)
}
fn ops_p(x: u8, rst: bool, id: u32, cnt: u32) -> Vec<u8> {
    local_ops_obu(x, rst, id, cnt, 0, false, 0)
}
fn check_dm_rep(r: &ValidationReport, errs: usize, warns: usize) {
    assert_err_count(r, DM_ERR, errs);
    assert_eq!(
        decoder_model_warning_count(r, DM_WARN),
        warns,
        "report: {r}"
    );
}
macro_rules! dm_cases {
    ($([$($p:expr),+ $(,)?] => ($e:expr, $w:expr);)*) => {
        $(check_dm_rep(&validate(&obus![$($p),+]), $e, $w);)*
    };
}

#[test]
fn decoder_model_cases_1() {
    let clk0 = clk_frame_for_xlayer(0, 0);
    dm_cases! {
        [td(), seq_id(0), &clk0, ops_d(0, false, 0, 10, 20), ops_d(0, false, 0, 25, 15)] => (1, 0);
        [td(), ops_d(2, false, 0, 10, 20), ops_d(2, false, 0, 25, 15)] => (0, 0);
        [td(), seq_id(0), &clk0, ops_d(0, false, 0, 10, 20), td(), ops_d(0, false, 0, 25, 15), &clk0] => (0, 1);
        [td(), ops_d(2, false, 0, 10, 20), ops_d(2, false, 0, 20, 10)] => (0, 0);
        [td(), seq_id(0), &clk0, ops_d(0, false, 0, 10, 20), td(), &clk0, ops_d(0, false, 0, 25, 15)] => (0, 1);
        [td(), ops_d(2, false, 0, 10, 20), ops_d(2, true, 0, 25, 15)] => (0, 1);
        [td(), ops_d(2, false, 0, 10, 20), ops_p(2, false, 0, 1)] => (0, 0);
        [td(), ops_p(2, false, 0, 1), ops_d(2, false, 0, 70_000, 20_000), ops_p(2, false, 0, 1)] => (0, 0);
    }
}

#[test]
fn decoder_model_batch_1() {
    let (c0, c1) = (clk_frame_for_xlayer(0, 0), clk_frame_for_xlayer(0, 1));
    dm_cases! {
        [td(), seq_dm(0, 0, 0), &c0, td(), seq_dm(1, 5, 7), &c1] => (0, 1);
        [td(), seq_dm(0, 0, 0), &c0, td(), seq_dm(0, 5, 7), &c0] => (0, 1);
        [td(), seq_id(0), &c0, td(), seq_id(1), &c1] => (0, 0);
        [td(), seq_dm(0, 0, 0), seq_dm(1, 5, 7)] => (0, 0);
    }
    let d1 = obus![
        td(),
        seq_dm(0, 0, 0),
        ops_d(0, false, 0, 10, 20),
        ops_d(0, false, 0, 25, 15),
        &c0,
        td(),
        seq_dm(1, 5, 7),
        &c1
    ];
    check_dm_rep(&validate_opts(&d1, &ext_hls_seqs(&[0, 1])), 0, 0);
    let opts = ValidationOptions {
        external_hls: crate::options::ExternalHlsMode::Provided(
            crate::options::ExternalHlsSet::new().with_operating_point_set(31, 0),
        ),
    };
    check_dm_rep(
        &validate_opts(
            &obus![td(), seq_dm(0, 0, 0), &c0, td(), seq_dm(1, 5, 7), &c1],
            &opts,
        ),
        0,
        0,
    );
}

#[test]
fn decoder_model_cases_2() {
    let clk0 = clk_frame_for_xlayer(0, 0);
    for (mid, e, w) in [
        (ops_p(0, false, 0, 0), 0, 1),
        (ops_p(0, false, 1, 0), 1, 0),
        (ops_p(0, false, 0, 1), 0, 0),
        (ops_p(0, false, 1, 1), 1, 0),
        (ops_p(1, true, 0, 0), 1, 0),
        (ops_p(31, true, 0, 0), 0, 1),
    ] {
        check_dm_rep(
            &validate(&obus![
                td(),
                seq_id(0),
                &clk0,
                ops_d(0, false, 0, 10, 20),
                mid,
                ops_d(0, false, 0, 25, 15)
            ]),
            e,
            w,
        );
    }
    dm_cases! {
        [td(), seq_dm(0, 0, 0), &clk0, td(), seq_id(1), clk_frame_for_xlayer(0, 1), td(), seq_dm(2, 5, 7), clk_frame_for_xlayer(0, 2)] => (0, 0);
        [td(), seq_id(0), ops_d(0, false, 0, 10, 20), &clk0, ops_d(0, false, 0, 25, 15)] => (1, 0);
        [td(), seq_id(0), ops_d(0, false, 0, 10, 20), ops_d(0, false, 0, 25, 15), &clk0] => (1, 0);
        [td(), seq_id(0), ops_d(0, false, 0, 10, 20), ops_d(0, false, 0, 25, 15), td()] => (0, 0);
        [td(), seq_id(0), ops_d(0, false, 0, 10, 20), ops_d(0, false, 0, 25, 15), ops_d(0, false, 0, 30, 20), &clk0] => (2, 0);
    }
}
