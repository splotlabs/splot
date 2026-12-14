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
fn ops_plain(x: u8, rst: bool, id: u32, cnt: u32) -> Vec<u8> {
    local_ops_obu(x, rst, id, cnt, 0, false, 0)
}
fn check_dm(data: &[u8], errs: usize, warns: usize) {
    let r = validate(data);
    assert_err_count(&r, DM_ERR, errs);
    assert_eq!(
        decoder_model_warning_count(&r, DM_WARN),
        warns,
        "report: {r}"
    );
}

#[test]
fn decoder_model_cases_1() {
    let cases = [
        (
            obus![
                td(),
                seq_id(0),
                clk_frame_for_xlayer(0, 0),
                ops_d(0, false, 0, 10, 20),
                ops_d(0, false, 0, 25, 15)
            ],
            1,
            0,
        ),
        (
            obus![td(), ops_d(2, false, 0, 10, 20), ops_d(2, false, 0, 25, 15)],
            0,
            0,
        ),
        (
            obus![
                td(),
                seq_id(0),
                clk_frame_for_xlayer(0, 0),
                ops_d(0, false, 0, 10, 20),
                td(),
                ops_d(0, false, 0, 25, 15),
                clk_frame_for_xlayer(0, 0)
            ],
            0,
            1,
        ),
        (
            obus![td(), ops_d(2, false, 0, 10, 20), ops_d(2, false, 0, 20, 10)],
            0,
            0,
        ),
        (
            obus![
                td(),
                seq_id(0),
                clk_frame_for_xlayer(0, 0),
                ops_d(0, false, 0, 10, 20),
                td(),
                clk_frame_for_xlayer(0, 0),
                ops_d(0, false, 0, 25, 15)
            ],
            0,
            1,
        ),
        (
            obus![td(), ops_d(2, false, 0, 10, 20), ops_d(2, true, 0, 25, 15)],
            0,
            1,
        ),
        (
            obus![td(), ops_d(2, false, 0, 10, 20), ops_plain(2, false, 0, 1)],
            0,
            0,
        ),
        (
            obus![
                td(),
                ops_plain(2, false, 0, 1),
                ops_d(2, false, 0, 70_000, 20_000),
                ops_plain(2, false, 0, 1)
            ],
            0,
            0,
        ),
    ];
    for (data, e, w) in &cases {
        check_dm(data, *e, *w);
    }
}

#[test]
fn decoder_model_batch_1() {
    for (data, e, w) in [
        (
            obus![
                td(),
                seq_dm(0, 0, 0),
                clk_frame_for_xlayer(0, 0),
                td(),
                seq_dm(1, 5, 7),
                clk_frame_for_xlayer(0, 1)
            ],
            0,
            1,
        ),
        (
            obus![
                td(),
                seq_dm(0, 0, 0),
                clk_frame_for_xlayer(0, 0),
                td(),
                seq_dm(0, 5, 7),
                clk_frame_for_xlayer(0, 0)
            ],
            0,
            1,
        ),
        (
            obus![
                td(),
                seq_id(0),
                clk_frame_for_xlayer(0, 0),
                td(),
                seq_id(1),
                clk_frame_for_xlayer(0, 1)
            ],
            0,
            0,
        ),
        (obus![td(), seq_dm(0, 0, 0), seq_dm(1, 5, 7)], 0, 0),
    ] {
        check_dm(&data, e, w);
    }
    let data = obus![
        td(),
        seq_dm(0, 0, 0),
        ops_d(0, false, 0, 10, 20),
        ops_d(0, false, 0, 25, 15),
        clk_frame_for_xlayer(0, 0),
        td(),
        seq_dm(1, 5, 7),
        clk_frame_for_xlayer(0, 1)
    ];
    let r = validate_opts(&data, &ext_hls_seqs(&[0, 1]));
    assert_err_count(&r, DM_ERR, 0);
    assert_eq!(decoder_model_warning_count(&r, DM_WARN), 0, "{r}");

    let data2 = obus![
        td(),
        seq_dm(0, 0, 0),
        clk_frame_for_xlayer(0, 0),
        td(),
        seq_dm(1, 5, 7),
        clk_frame_for_xlayer(0, 1)
    ];
    let opts = ValidationOptions {
        external_hls: crate::options::ExternalHlsMode::Provided(
            crate::options::ExternalHlsSet::new().with_operating_point_set(31, 0),
        ),
    };
    let r2 = validate_opts(&data2, &opts);
    assert_err_count(&r2, DM_ERR, 0);
    assert_eq!(decoder_model_warning_count(&r2, DM_WARN), 0, "{r2}");
}

#[test]
fn decoder_model_cases_2() {
    for (mid, e, w) in [
        (ops_plain(0, false, 0, 0), 0, 1),
        (ops_plain(0, false, 1, 0), 1, 0),
        (ops_plain(0, false, 0, 1), 0, 0),
        (ops_plain(0, false, 1, 1), 1, 0),
    ] {
        let data = obus![
            td(),
            seq_id(0),
            clk_frame_for_xlayer(0, 0),
            ops_d(0, false, 0, 10, 20),
            mid,
            ops_d(0, false, 0, 25, 15)
        ];
        check_dm(&data, e, w);
    }
}

#[test]
fn decoder_model_seq_header_dm_less_activation_clears_baseline_no_warning() {
    let data = obus![
        td(),
        seq_dm(0, 0, 0),
        clk_frame_for_xlayer(0, 0),
        td(),
        seq_id(1),
        clk_frame_for_xlayer(0, 1),
        td(),
        seq_dm(2, 5, 7),
        clk_frame_for_xlayer(0, 2)
    ];
    check_dm(&data, 0, 0);
}

#[test]
fn decoder_model_cases_3() {
    let cases = [
        (
            obus![
                td(),
                seq_id(0),
                clk_frame_for_xlayer(0, 0),
                ops_d(0, false, 0, 10, 20),
                ops_plain(1, true, 0, 0),
                ops_d(0, false, 0, 25, 15)
            ],
            1,
            0,
        ),
        (
            obus![
                td(),
                seq_id(0),
                clk_frame_for_xlayer(0, 0),
                ops_d(0, false, 0, 10, 20),
                ops_plain(31, true, 0, 0),
                ops_d(0, false, 0, 25, 15)
            ],
            0,
            1,
        ),
        (
            obus![
                td(),
                seq_id(0),
                ops_d(0, false, 0, 10, 20),
                clk_frame_for_xlayer(0, 0),
                ops_d(0, false, 0, 25, 15)
            ],
            1,
            0,
        ),
        (
            obus![
                td(),
                seq_id(0),
                ops_d(0, false, 0, 10, 20),
                ops_d(0, false, 0, 25, 15),
                clk_frame_for_xlayer(0, 0)
            ],
            1,
            0,
        ),
        (
            obus![
                td(),
                seq_id(0),
                ops_d(0, false, 0, 10, 20),
                ops_d(0, false, 0, 25, 15),
                td()
            ],
            0,
            0,
        ),
        (
            obus![
                td(),
                seq_id(0),
                ops_d(0, false, 0, 10, 20),
                ops_d(0, false, 0, 25, 15),
                ops_d(0, false, 0, 30, 20),
                clk_frame_for_xlayer(0, 0)
            ],
            2,
            0,
        ),
    ];
    for (data, e, w) in &cases {
        check_dm(data, *e, *w);
    }
}
