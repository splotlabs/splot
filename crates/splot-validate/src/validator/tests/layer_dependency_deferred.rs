// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

const LCR_DEPS: &[&str] = &[
    "lcr/mlayer-dependency-missing",
    "lcr/tlayer-dependency-missing",
];

#[test]
fn layer_dependency_deferred_cases_1() {
    let s_lcr = annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1));
    let clk0 = frame_obu_direct_seq_ref(CLK_HEADER, 0);
    let bad_lcr = local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]);

    check_cnt(
        &obus![
            td(),
            annex_b_obu(0x04, &sequence_header_payload_mlayer_dep_cleared(0)),
            annex_b_obu(0x04, &sequence_header_payload_with_id(1, 1, 1)),
            local_ops_mlayer_obu(0, 0, 0b10, &[0b1]),
            frame_obu_direct_seq_ref(CLK_HEADER, 1)
        ],
        "ops/mlayer-dependency-missing",
        1,
    );
    check_cnt(
        &obus![
            td_and_seq_header(0, 1, 1),
            local_ops_mlayer_obu(0, 0, 0b10, &[0b1]),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 1))
        ],
        "ops/mlayer-dependency-missing",
        2,
    );
    check_err(
        &obus![
            td(),
            local_lcr_obu_with_embedded(0, 5, 0b1, &[0b10]),
            &s_lcr,
            &clk0
        ],
        "lcr/tlayer-dependency-missing",
    );
    check_err(
        &obus![
            td(),
            global_lcr_obu_with_embedded(5, 3, 0b10, &[0b1]),
            annex_b_obu_with_header(
                &layer_obu_header(1, 0, 0, 3),
                &sequence_header_payload_with_lcr(0, 5, 1, 1)
            ),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 3, 0)
        ],
        "lcr/mlayer-dependency-missing",
    );

    for data in [
        obus![
            td(),
            local_lcr_obu_with_embedded(0, 5, 0b11, &[0b11, 0b11]),
            global_lcr_obu_with_embedded(5, 0, 0b10, &[0b1]),
            &s_lcr
        ],
        obus![td(), &s_lcr, &bad_lcr],
        obus![td(), &bad_lcr, local_lcr_obu(0, 0, 5, None), &s_lcr],
    ] {
        assert_no_errs(&validate(&data), LCR_DEPS);
    }
    let r = validate(&obus![td(), &s_lcr]);
    assert_err(&r, "hls/unavailable-layer-configuration-record");
    assert_no_errs(&r, LCR_DEPS);

    let staged = obus![td(), &bad_lcr, &s_lcr];
    assert_no_errs(&validate(&staged), LCR_DEPS);
    let confirmed = obus![staged, &clk0];
    check_err(&confirmed, "lcr/mlayer-dependency-missing");
    assert_no_errs(&validate_opts(&confirmed, &ext_hls_empty()), LCR_DEPS);
}

#[test]
fn lcr_ptl_uses_strict_frame_confirmation() {
    let mut data = obus![
        td(),
        local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 1),
        seq_header_ptl_payload(SeqPtl {
            seq_header_id: 0,
            seq_lcr_id: 5,
            profile: 0,
            level: 8,
            tier: 0,
            max_mlayer_id: 0
        })
    ];
    check_ok(&data, "lcr/ptl-level-exceeds-max");
    data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 0));
    check_err(&data, "lcr/ptl-level-exceeds-max");
}

#[test]
fn lcr_agreement_silent_when_external_header_could_be_the_activator() {
    let opts = ext_hls_seq(9);
    let mut data = obus![
        td(),
        local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]),
        annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1))
    ];
    assert_no_errs(&validate_opts(&data, &opts), LCR_DEPS);
    data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 0));
    assert_no_errs(&validate_opts(&data, &opts), LCR_DEPS);
}

#[test]
fn layer_dependency_deferred_batch_1() {
    let s0 = annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1));
    let bad = local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]);
    check_cnt(
        &obus![
            td(),
            &s0,
            &bad,
            &s0,
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ],
        "lcr/mlayer-dependency-missing",
        1,
    );
    assert_no_errs(
        &validate(&obus![
            td(),
            annex_b_obu(0x04, &sequence_header_payload(1, 1)),
            local_lcr_obu_with_embedded(0, 5, 0b11, &[0b11, 0b11]),
            annex_b_obu(0x04, &sequence_header_payload_with_lcr(1, 5, 1, 1)),
            &bad,
            frame_obu_direct_seq_ref(CLK_HEADER, 1)
        ]),
        LCR_DEPS,
    );
}
