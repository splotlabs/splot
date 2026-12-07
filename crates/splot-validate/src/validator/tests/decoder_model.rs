// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn decoder_model_cases_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            clk_frame_for_xlayer(0, 0),
            local_ops_obu_with_delays(0, false, 0, 10, 20),
            local_ops_obu_with_delays(0, false, 0, 25, 15)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 1);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "the intra-CVS error must not also raise the cross-CVS advisory: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_ops_obu_with_delays(2, false, 0, 10, 20),
            local_ops_obu_with_delays(2, false, 0, 25, 15)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "a pre-first-CLK OPS sum change spans no boundary and must not warn: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            clk_frame_for_xlayer(0, 0),
            local_ops_obu_with_delays(0, false, 0, 10, 20),
            temporal_delimiter_obu(),
            local_ops_obu_with_delays(0, false, 0, 25, 15),
            clk_frame_for_xlayer(0, 0)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            1,
            "the dropped deferred error must be replaced by the cross-CVS advisory, not \
         silently lost: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_ops_obu_with_delays(2, false, 0, 10, 20),
            local_ops_obu_with_delays(2, false, 0, 20, 10)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "an unchanged sum must not raise the advisory either: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            clk_frame_for_xlayer(0, 0),
            local_ops_obu_with_delays(0, false, 0, 10, 20),
            temporal_delimiter_obu(),
            clk_frame_for_xlayer(0, 0),
            local_ops_obu_with_delays(0, false, 0, 25, 15)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            1,
            "a cross-CVS OPS sum change must raise the advisory: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_ops_obu_with_delays(2, false, 0, 10, 20),
            local_ops_obu_with_delays(2, true, 0, 25, 15)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            1,
            "a reset-spanning OPS sum change must raise the advisory: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_ops_obu_with_delays(2, false, 0, 10, 20),
            local_ops_obu(2, false, 0, 1, 0, false, 0)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "an absent-info redefinition must not raise the advisory: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_ops_obu(2, false, 0, 1, 0, false, 0),
            local_ops_obu_with_delays(2, false, 0, 70_000, 20_000),
            local_ops_obu(2, false, 0, 1, 0, false, 0)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "absent-info OPS must not raise the advisory against an explicit value: {report}"
        );
    }
}

#[test]
fn decoder_model_batch_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(
                0x04,
                &sequence_header_payload_with_decoder_model_sum(0, 0, 0),
            ),
            clk_frame_for_xlayer(0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(
                0x04,
                &sequence_header_payload_with_decoder_model_sum(1, 5, 7),
            ),
            clk_frame_for_xlayer(0, 1)
        ];
        let report = validate(&data);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            1,
            "an activated seq-header sum change across a CLK must raise the advisory: {report}"
        );
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(
                0x04,
                &sequence_header_payload_with_decoder_model_sum(0, 0, 0),
            ),
            clk_frame_for_xlayer(0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(
                0x04,
                &sequence_header_payload_with_decoder_model_sum(0, 5, 7),
            ),
            clk_frame_for_xlayer(0, 0)
        ];
        let report = validate(&data);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            1,
            "a same-id reconfiguration changing the sum across a CVS boundary must raise \
         the advisory: {report}"
        );
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            clk_frame_for_xlayer(0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(1, 1, 1)),
            clk_frame_for_xlayer(0, 1)
        ];
        let report = validate(&data);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "headers without decoder-model info must not raise the advisory: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(
                0x04,
                &sequence_header_payload_with_decoder_model_sum(0, 0, 0),
            ),
            annex_b_obu(
                0x04,
                &sequence_header_payload_with_decoder_model_sum(1, 5, 7),
            )
        ];
        let report = validate(&data);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "an unconfirmed fallback-guess activation must not participate: {report}"
        );
    }
    {
        use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(
                0x04,
                &sequence_header_payload_with_decoder_model_sum(0, 0, 0),
            ),
            local_ops_obu_with_delays(0, false, 0, 10, 20),
            local_ops_obu_with_delays(0, false, 0, 25, 15),
            clk_frame_for_xlayer(0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(
                0x04,
                &sequence_header_payload_with_decoder_model_sum(1, 5, 7),
            ),
            clk_frame_for_xlayer(0, 1)
        ];
        let options = ValidationOptions {
            external_hls: ExternalHlsMode::Provided(
                ExternalHlsSet::new()
                    .with_sequence_header_id(0)
                    .with_sequence_header_id(1),
            ),
        };
        let report = validate_opts(&data, &options);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "external HLS must suppress both decoder-model advisories: {report}"
        );
    }
    {
        use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(
                0x04,
                &sequence_header_payload_with_decoder_model_sum(0, 0, 0),
            ),
            clk_frame_for_xlayer(0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(
                0x04,
                &sequence_header_payload_with_decoder_model_sum(1, 5, 7),
            ),
            clk_frame_for_xlayer(0, 1)
        ];
        let options = ValidationOptions {
            external_hls: ExternalHlsMode::Provided(
                ExternalHlsSet::new().with_operating_point_set(31, 0),
            ),
        };
        let report = validate_opts(&data, &options);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "Provided external HLS without declared sequence headers must still suppress \
         the seq-header advisory: {report}"
        );
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
    }
}

#[test]
fn decoder_model_cases_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            clk_frame_for_xlayer(0, 0),
            local_ops_obu_with_delays(0, false, 0, 10, 20),
            local_ops_obu(0, false, 0, 0, 0, false, 0),
            local_ops_obu_with_delays(0, false, 0, 25, 15)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            1,
            "a targeted-reset-spanning OPS sum change must raise the advisory: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            clk_frame_for_xlayer(0, 0),
            local_ops_obu_with_delays(0, false, 0, 10, 20),
            local_ops_obu(0, false, 1, 0, 0, false, 0),
            local_ops_obu_with_delays(0, false, 0, 25, 15)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 1);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "the intra-CVS error must not also raise the cross-CVS advisory: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            clk_frame_for_xlayer(0, 0),
            local_ops_obu_with_delays(0, false, 0, 10, 20),
            local_ops_obu(0, false, 0, 1, 0, false, 0),
            local_ops_obu_with_delays(0, false, 0, 25, 15)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "a cleared baseline must not be compared, so no advisory either: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            clk_frame_for_xlayer(0, 0),
            local_ops_obu_with_delays(0, false, 0, 10, 20),
            local_ops_obu(0, false, 1, 1, 0, false, 0),
            local_ops_obu_with_delays(0, false, 0, 25, 15)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 1);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "the intra-CVS error must not also raise the cross-CVS advisory: {report}"
        );
    }
}

#[test]
fn decoder_model_seq_header_dm_less_activation_clears_baseline_no_warning() {
    let data = obus![
        temporal_delimiter_obu(),
        annex_b_obu(
            0x04,
            &sequence_header_payload_with_decoder_model_sum(0, 0, 0),
        ),
        clk_frame_for_xlayer(0, 0),
        temporal_delimiter_obu(),
        annex_b_obu(0x04, &sequence_header_payload_with_id(1, 1, 1)),
        clk_frame_for_xlayer(0, 1),
        temporal_delimiter_obu(),
        annex_b_obu(
            0x04,
            &sequence_header_payload_with_decoder_model_sum(2, 5, 7),
        ),
        clk_frame_for_xlayer(0, 2)
    ];
    let report = validate(&data);
    assert_eq!(
        decoder_model_warning_count(&report, "decoder-model/buffer-delay-sum-changed-across-cvs"),
        0,
        "a dm-less activation between the two explicit headers clears the baseline; \
         the later explicit sum must not raise the advisory: {report}"
    );
    assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
}

#[test]
fn decoder_model_cases_3() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            clk_frame_for_xlayer(0, 0),
            local_ops_obu_with_delays(0, false, 0, 10, 20),
            local_ops_obu(1, true, 0, 0, 0, false, 0),
            local_ops_obu_with_delays(0, false, 0, 25, 15)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 1);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "the intra-CVS error must not also raise the cross-CVS advisory: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            clk_frame_for_xlayer(0, 0),
            local_ops_obu_with_delays(0, false, 0, 10, 20),
            local_ops_obu(31, true, 0, 0, 0, false, 0),
            local_ops_obu_with_delays(0, false, 0, 25, 15)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            1,
            "a global-reset-spanning sum change must raise the advisory: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            local_ops_obu_with_delays(0, false, 0, 10, 20),
            clk_frame_for_xlayer(0, 0),
            local_ops_obu_with_delays(0, false, 0, 25, 15)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 1);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "the migrated intra-CVS error must not also raise the cross-CVS advisory: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            local_ops_obu_with_delays(0, false, 0, 10, 20),
            local_ops_obu_with_delays(0, false, 0, 25, 15),
            clk_frame_for_xlayer(0, 0)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 1);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "the deferred intra-CVS error must not also raise the cross-CVS advisory: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            local_ops_obu_with_delays(0, false, 0, 10, 20),
            local_ops_obu_with_delays(0, false, 0, 25, 15),
            temporal_delimiter_obu()
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 0);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "the dropped pre-CVS comparison spans no boundary and must not warn: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            local_ops_obu_with_delays(0, false, 0, 10, 20),
            local_ops_obu_with_delays(0, false, 0, 25, 15),
            local_ops_obu_with_delays(0, false, 0, 30, 20),
            clk_frame_for_xlayer(0, 0)
        ];
        let report = validate(&data);
        assert_err_count(&report, "decoder-model/buffer-delay-sum-changed", 2);
        assert_eq!(
            decoder_model_warning_count(
                &report,
                "decoder-model/buffer-delay-sum-changed-across-cvs"
            ),
            0,
            "intra-CVS changes must not raise the cross-CVS advisory: {report}"
        );
    }
}
