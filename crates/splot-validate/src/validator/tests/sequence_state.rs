// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn sequence_state_batch_1() {
    let f6 = |t, m, x| annex_b_obu_with_header(&layer_obu_header(6, t, m, x), &[]);
    for data in [
        obus![stream_with_sequence_header(1, 1), f6(1, 1, 0)],
        obus![
            td(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 0)),
            f6(1, 1, 0)
        ],
    ] {
        assert!(
            !validate(&data)
                .errors()
                .any(|d| d.rule_id.starts_with("sequence-state/"))
        );
    }
    let r = validate(&obus![
        td(),
        annex_b_obu(0x04, &sequence_header_payload_with_decoder_model_info()),
        f6(1, 1, 0)
    ]);
    assert_no_err(&r, "bitstream/parse-error");
    assert!(
        !r.errors().any(|d| d.rule_id.starts_with("sequence-state/")),
        "{r}"
    );

    check_err(&f6(0, 0, 0), "sequence-state/no-active-sequence-header");
    check_err(
        &obus![
            annex_b_obu(0x05, &sequence_header_payload(1, 0)),
            f6(0, 0, 0)
        ],
        "sequence-state/no-active-sequence-header",
    );
    for ty in [16, 17, 18] {
        check_ok(
            &obus![
                td(),
                annex_b_obu_with_header(&layer_obu_header(ty, 0, 0, 0), &[]),
                sequence_header_obu_for_xlayer(0, 1, 1),
                f6(0, 0, 0)
            ],
            "sequence-state/no-active-sequence-header",
        );
    }
    let r = validate(&obus![
        td(),
        sequence_header_obu_for_xlayer(0, 1, 1),
        f6(1, 1, 0),
        sequence_header_obu_for_xlayer(1, 1, 1),
        f6(1, 1, 1)
    ]);
    assert!(r.is_conformant(), "{r}");
    let r = validate(&obus![
        td(),
        annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &[]),
        sequence_header_obu_for_xlayer(0, 1, 1),
        f6(0, 0, 0)
    ]);
    assert!(
        !r.errors().any(|d| d.rule_id.starts_with("obu-order/")),
        "{r}"
    );
}

#[test]
fn sequence_state_cases_1() {
    let f6 = |t, m, x| annex_b_obu_with_header(&layer_obu_header(6, t, m, x), &[]);
    check_cases(&[
        (
            f6(0, 0, 0),
            "obu-order/temporal-unit-missing-delimiter",
            true,
        ),
        (
            obus![
                td(),
                sequence_header_obu_for_xlayer(0, 1, 1),
                f6(0, 0, 0),
                annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &[])
            ],
            "obu-order/global-hls-after-coded-layer",
            true,
        ),
        (
            obus![
                td(),
                sequence_header_obu_for_xlayer(1, 1, 1),
                f6(0, 0, 1),
                sequence_header_obu_for_xlayer(0, 1, 1)
            ],
            "obu-order/xlayer-order-not-ascending",
            true,
        ),
        (
            obus![
                td(),
                annex_b_obu_with_header(&layer_obu_header(25, 0, 0, 0), &[])
            ],
            "obu-order/padding-non-global-outside-coded-layer",
            true,
        ),
        (
            obus![stream_with_sequence_header(1, 1), f6(2, 0, 0)],
            "sequence-state/tlayer-exceeds-max",
            true,
        ),
        (
            obus![stream_with_sequence_header(1, 1), f6(0, 2, 0)],
            "sequence-state/mlayer-exceeds-max",
            true,
        ),
        (
            obus![
                td(),
                annex_b_obu(0x04, &sequence_header_payload_with_id(0, 3, 0)),
                frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
                td(),
                annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 0)),
                f6(2, 0, 0),
                frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
            ],
            "sequence-state/tlayer-exceeds-max",
            false,
        ),
    ]);
}

#[test]
fn sequence_state_batch_2() {
    let f6 = |t| annex_b_obu_with_header(&layer_obu_header(6, t, 0, 0), &[]);
    let s1 = annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 0));
    let s3 = annex_b_obu(0x04, &sequence_header_payload_with_id(0, 3, 0));
    let clk = frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0);
    let rtg = frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0);
    check_sec(
        &obus![
            td(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 2, 0)),
            &rtg,
            td(),
            &s1,
            f6(3),
            &clk
        ],
        "sequence-state/tlayer-exceeds-max",
        "6.2.2",
    );
    check_sec(
        &obus![td(), &s3, &rtg, td(), &s1, &clk, td(), f6(2)],
        "sequence-state/tlayer-exceeds-max",
        "6.2.2",
    );
    assert!(
        validate(&obus![
            td(),
            &s3,
            &clk,
            td(),
            &s1,
            annex_b_obu_with_header(&layer_obu_header(25, 2, 0, 0), &[]),
            &clk
        ])
        .is_conformant()
    );
    let r = validate(&obus![
        stream_with_sequence_header(0, 0),
        f6(1),
        &[0x05, 0x08]
    ]);
    assert_err(&r, "sequence-state/tlayer-exceeds-max");
    assert_err(&r, "bitstream/parse-error");
}
