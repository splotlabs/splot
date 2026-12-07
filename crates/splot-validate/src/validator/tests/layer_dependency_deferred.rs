// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn layer_dependency_deferred_cases_1() {
    {
        let mut data = temporal_delimiter_obu();
        data.extend(annex_b_obu(
            0x04,
            &sequence_header_payload_mlayer_dep_cleared(0),
        ));
        data.extend(annex_b_obu(0x04, &sequence_header_payload_with_id(1, 1, 1)));
        data.extend(local_ops_mlayer_obu(0, 0, 0b10, &[0b1]));
        data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 1));
        assert_err_count(&validate(&data), "ops/mlayer-dependency-missing", 1);
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            local_ops_mlayer_obu(0, 0, 0b10, &[0b1]),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 1))
        ];
        assert_err_count(&validate(&data), "ops/mlayer-dependency-missing", 2);
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(local_lcr_obu_with_embedded(0, 5, 0b1, &[0b10]));
        data.extend(annex_b_obu(
            0x04,
            &sequence_header_payload_with_lcr(0, 5, 1, 1),
        ));
        data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 0));
        assert_err(&validate(&data), "lcr/tlayer-dependency-missing");
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(global_lcr_obu_with_embedded(5, 3, 0b10, &[0b1]));
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(1, 0, 0, 3),
            &sequence_header_payload_with_lcr(0, 5, 1, 1),
        ));
        data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 3, 0));
        assert_err(&validate(&data), "lcr/mlayer-dependency-missing");
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(local_lcr_obu_with_embedded(0, 5, 0b11, &[0b11, 0b11]));
        data.extend(global_lcr_obu_with_embedded(5, 0, 0b10, &[0b1]));
        data.extend(annex_b_obu(
            0x04,
            &sequence_header_payload_with_lcr(0, 5, 1, 1),
        ));
        assert_no_errs(
            &validate(&data),
            &[
                "lcr/mlayer-dependency-missing",
                "lcr/tlayer-dependency-missing",
            ],
        );
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(annex_b_obu(
            0x04,
            &sequence_header_payload_with_lcr(0, 5, 1, 1),
        ));
        let report = validate(&data);
        assert_err(&report, "hls/unavailable-layer-configuration-record");
        assert_no_errs(
            &report,
            &[
                "lcr/mlayer-dependency-missing",
                "lcr/tlayer-dependency-missing",
            ],
        );
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(annex_b_obu(
            0x04,
            &sequence_header_payload_with_lcr(0, 5, 1, 1),
        ));
        data.extend(local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]));
        assert_no_errs(
            &validate(&data),
            &[
                "lcr/mlayer-dependency-missing",
                "lcr/tlayer-dependency-missing",
            ],
        );
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]));
        data.extend(local_lcr_obu(0, 0, 5, None));
        data.extend(annex_b_obu(
            0x04,
            &sequence_header_payload_with_lcr(0, 5, 1, 1),
        ));
        assert_no_errs(
            &validate(&data),
            &[
                "lcr/mlayer-dependency-missing",
                "lcr/tlayer-dependency-missing",
            ],
        );
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]));
        data.extend(annex_b_obu(
            0x04,
            &sequence_header_payload_with_lcr(0, 5, 1, 1),
        ));
        data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 0));
        assert_err(&validate(&data), "lcr/mlayer-dependency-missing");
        let options = ext_hls_empty();
        assert_no_errs(
            &validate_opts(&data, &options),
            &[
                "lcr/mlayer-dependency-missing",
                "lcr/tlayer-dependency-missing",
            ],
        );
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]));
        data.extend(annex_b_obu(
            0x04,
            &sequence_header_payload_with_lcr(0, 5, 1, 1),
        ));
        let report = validate(&data);
        assert_no_errs(
            &report,
            &[
                "lcr/mlayer-dependency-missing",
                "lcr/tlayer-dependency-missing",
            ],
        );
        data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 0));
        assert_err(&validate(&data), "lcr/mlayer-dependency-missing");
    }
}

#[test]
fn lcr_ptl_uses_strict_frame_confirmation() {
    let mut data = temporal_delimiter_obu();
    data.extend(local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 1));
    data.extend(seq_header_ptl_payload(SeqPtl {
        seq_header_id: 0,
        seq_lcr_id: 5,
        profile: 0,
        level: 8,
        tier: 0,
        max_mlayer_id: 0,
    }));
    assert!(
        !has_error(&validate(&data), "lcr/ptl-level-exceeds-max"),
        "a sole staged header (no frame) must not fire the § 6.8.5 ceiling via the \
         sole-header fallback"
    );
    data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 0));
    assert!(
        has_error(&validate(&data), "lcr/ptl-level-exceeds-max"),
        "the frame-confirmed activation must fire the § 6.8.5 ceiling"
    );
}

#[test]
fn lcr_agreement_silent_when_external_header_could_be_the_activator() {
    let mut data = temporal_delimiter_obu();
    data.extend(local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]));
    data.extend(annex_b_obu(
        0x04,
        &sequence_header_payload_with_lcr(0, 5, 1, 1),
    ));
    let options = ext_hls_seq(9);
    let report = validate_opts(&data, &options);
    assert_no_errs(
        &report,
        &[
            "lcr/mlayer-dependency-missing",
            "lcr/tlayer-dependency-missing",
        ],
    );
    data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 0));
    assert_no_errs(
        &validate_opts(&data, &options),
        &[
            "lcr/mlayer-dependency-missing",
            "lcr/tlayer-dependency-missing",
        ],
    );
}

#[test]
fn layer_dependency_deferred_batch_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1),),
            local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]),
            annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1),),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err_count(&validate(&data), "lcr/mlayer-dependency-missing", 1);
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(1, 1)),
            local_lcr_obu_with_embedded(0, 5, 0b11, &[0b11, 0b11]),
            annex_b_obu(0x04, &sequence_header_payload_with_lcr(1, 5, 1, 1),),
            local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]),
            frame_obu_direct_seq_ref(CLK_HEADER, 1)
        ];
        assert_no_errs(
            &validate(&data),
            &[
                "lcr/mlayer-dependency-missing",
                "lcr/tlayer-dependency-missing",
            ],
        );
    }
}
