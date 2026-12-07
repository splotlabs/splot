// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn distinct_mlayer_cases_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one()),
            frame_obu_direct_seq_ref_layer(7, 0, 1, 0, 0)
        ];
        assert_err_sec(
            &validate(&data),
            "sequence-state/distinct-mlayer-count-exceeds-seq-max",
            "6.4.1",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 1)),
            frame_obu_direct_seq_ref_layer(7, 0, 1, 0, 0)
        ];
        assert_no_err(
            &validate(&data),
            "sequence-state/distinct-mlayer-count-exceeds-seq-max",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one()),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            frame_obu_direct_seq_ref_layer(4, 0, 1, 0, 0)
        ];
        assert_no_err(
            &validate(&data),
            "sequence-state/distinct-mlayer-count-exceeds-seq-max",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one()),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 0), &[])
        ];
        assert_err(
            &validate(&data),
            "sequence-state/distinct-mlayer-count-exceeds-seq-max",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one()),
            frame_obu_direct_seq_ref_layer(7, 0, 1, 0, 0),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 0), &[]),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 0), &[])
        ];
        assert_err_count(
            &validate(&data),
            "sequence-state/distinct-mlayer-count-exceeds-seq-max",
            1,
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one()),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 0), &[]),
            frame_obu_direct_seq_ref_layer(4, 0, 1, 0, 0)
        ];
        assert_no_err(
            &validate(&data),
            "sequence-state/distinct-mlayer-count-exceeds-seq-max",
        );
    }
}

#[test]
fn distinct_mlayer_batch_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one()),
            frame_obu_direct_seq_ref_layer(4, 0, 1, 0, 0)
        ];
        let report = validate(&data);
        assert_eq!(
            report
                .errors()
                .filter(|d| {
                    d.rule_id == "sequence-state/distinct-mlayer-count-exceeds-seq-max"
                        && d.spec_section.as_deref() == Some("6.4.1")
                })
                .count(),
            1,
            "the pre-CLK header is re-attributed to the new CVS; {{0, 1}} = 2 > 1 must fire \
         exactly once; report was: {report}"
        );
    }
    {
        {
            let data = obus![
                temporal_delimiter_obu(),
                annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_two()),
                frame_obu_direct_seq_ref_layer(7, 0, 2, 0, 0),
                temporal_delimiter_obu(),
                annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_two()),
                frame_obu_direct_seq_ref_layer(4, 0, 1, 0, 0)
            ];
            assert_no_err(
                &validate(&data),
                "sequence-state/distinct-mlayer-count-exceeds-seq-max",
            );
        }
        {
            let data = obus![
                temporal_delimiter_obu(),
                annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one()),
                annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 0), &[]),
                frame_obu_direct_seq_ref_layer(4, 0, 1, 0, 0),
                annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 0), &[])
            ];
            assert_err_count(
                &validate(&data),
                "sequence-state/distinct-mlayer-count-exceeds-seq-max",
                1,
            );
        }
        {
            let data = obus![
                temporal_delimiter_obu(),
                annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one()),
                annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 1)),
                frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
                temporal_delimiter_obu(),
                annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one()),
                annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 0), &[]),
                frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 1)
            ];
            assert_no_err(
                &validate(&data),
                "sequence-state/distinct-mlayer-count-exceeds-seq-max",
            );
        }
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 1)),
            annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one_id(1)),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 1)),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 0), &[]),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 1)
        ];
        let report = validate(&data);
        assert_eq!(
            report
                .errors()
                .filter(|d| {
                    d.rule_id == "sequence-state/distinct-mlayer-count-exceeds-seq-max"
                        && d.spec_section.as_deref() == Some("6.4.1")
                })
                .count(),
            1,
            "the re-seeded {{0, 1}} = 2 set exceeds the CLK-activated header's max 1 and must \
         fire exactly once; report was: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one()),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one()),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 0), &[]),
            frame_obu_direct_seq_ref_layer(4, 0, 1, 0, 0)
        ];
        let report = validate(&data);
        assert_eq!(
            report
                .errors()
                .filter(|d| {
                    d.rule_id == "sequence-state/distinct-mlayer-count-exceeds-seq-max"
                        && d.spec_section.as_deref() == Some("6.4.1")
                })
                .count(),
            1,
            "the re-seeded {{0, 1}} = 2 set exceeds the re-referenced header's max 1 and must \
         fire exactly once even though the CLK's own mlayer is already in the set; report \
         was: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one()),
            frame_obu_direct_seq_ref_layer(7, 0, 1, 0, 0)
        ];
        let options = ext_hls_seq(0);
        assert_no_err(
            &validate_opts(&data, &options),
            "sequence-state/distinct-mlayer-count-exceeds-seq-max",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 0, 0), &[]),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 0), &[]),
            annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one())
        ];
        let report = validate(&data);
        assert_eq!(
            report
                .errors()
                .filter(|d| {
                    d.rule_id == "sequence-state/distinct-mlayer-count-exceeds-seq-max"
                        && d.spec_section.as_deref() == Some("6.4.1")
                })
                .count(),
            1,
            "a pre-header distinct-mlayer count must fire once on activation; report was: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 0, 0), &[]),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 0), &[]),
            annex_b_obu(0x04, &sequence_header_payload(0, 1))
        ];
        assert_no_err(
            &validate(&data),
            "sequence-state/distinct-mlayer-count-exceeds-seq-max",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 0, 0), &[]),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 0), &[]),
            annex_b_obu(0x04, &seq_header_payload_seqmaxcnt_one())
        ];
        let options = ext_hls_seq(0);
        assert_no_err(
            &validate_opts(&data, &options),
            "sequence-state/distinct-mlayer-count-exceeds-seq-max",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu_with_header(
                &layer_obu_header(1, 0, 0, 1),
                &sequence_header_payload_with_id(3, 0, 1),
            ),
            annex_b_obu_with_header(
                &layer_obu_header(1, 0, 0, 1),
                &seq_header_payload_seqmaxcnt_one(),
            ),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 0, 1), &[]),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 1), &[]),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 0)
        ];
        let report = validate(&data);
        assert_eq!(
            report
                .errors()
                .filter(|d| {
                    d.rule_id == "sequence-state/distinct-mlayer-count-exceeds-seq-max"
                        && d.spec_section.as_deref() == Some("6.4.1")
                })
                .count(),
            1,
            "a pre-header count must fire once on frame-header activation; report was: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu_with_header(
                &layer_obu_header(1, 0, 0, 1),
                &sequence_header_payload_with_id(3, 0, 1),
            ),
            annex_b_obu_with_header(
                &layer_obu_header(1, 0, 0, 1),
                &sequence_header_payload(0, 1),
            ),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 0, 1), &[]),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 1), &[]),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 0)
        ];
        assert_no_err(
            &validate(&data),
            "sequence-state/distinct-mlayer-count-exceeds-seq-max",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu_with_header(
                &layer_obu_header(1, 0, 0, 1),
                &sequence_header_payload_with_id(3, 0, 1),
            ),
            annex_b_obu_with_header(
                &layer_obu_header(1, 0, 0, 1),
                &seq_header_payload_seqmaxcnt_one(),
            ),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 0, 1), &[]),
            annex_b_obu_with_header(&layer_obu_header(7, 0, 1, 1), &[]),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 0)
        ];
        let options = ext_hls_seq(0);
        assert_no_err(
            &validate_opts(&data, &options),
            "sequence-state/distinct-mlayer-count-exceeds-seq-max",
        );
    }
    {
        {
            let data = two_activation_stream();
            assert_err_sec(
                &validate(&data),
                "hls/multiple-active-sequence-headers",
                "7.3.6",
            );
        }
        {
            let data = obus![
                temporal_delimiter_obu(),
                annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0)),
                annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 0)),
                frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
                temporal_delimiter_obu(),
                frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 1)
            ];
            assert_no_err(&validate(&data), "hls/multiple-active-sequence-headers");
        }
        {
            let data = obus![
                temporal_delimiter_obu(),
                annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0)),
                annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 0)),
                frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 1)
            ];
            assert_no_err(&validate(&data), "hls/multiple-active-sequence-headers");
        }
        {
            let data = obus![
                temporal_delimiter_obu(),
                annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0)),
                frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
                annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 0))
            ];
            assert_no_err(&validate(&data), "hls/multiple-active-sequence-headers");
        }
        {
            let data = two_activation_stream();
            let options = ext_hls_seq(0);
            assert_no_err(
                &validate_opts(&data, &options),
                "hls/multiple-active-sequence-headers",
            );
        }
    }
}

pub(in crate::validator::tests) fn two_activation_stream() -> Vec<u8> {
    obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x04, &sequence_header_payload_with_id(0, 0, 0)),
        annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 0)),
        frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 1)
    ]
}

#[test]
fn distinct_mlayer_batch_2() {
    {
        let options = ext_hls_empty();
        let report = validate_opts(&two_activation_stream(), &options);
        assert_err_sec(&report, "hls/multiple-active-sequence-headers", "7.3.6");
    }
    {
        use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
        let options = ValidationOptions {
            external_hls: ExternalHlsMode::Provided(
                ExternalHlsSet::new().with_operating_point_set(0, 0),
            ),
        };
        let report = validate_opts(&two_activation_stream(), &options);
        assert_err_sec(&report, "hls/multiple-active-sequence-headers", "7.3.6");
    }
    {
        let options = ext_hls_seq(16);
        let report = validate_opts(&two_activation_stream(), &options);
        assert_err_sec(&report, "hls/multiple-active-sequence-headers", "7.3.6");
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
    let payload = seq_header_payload_monotonic(seq_header_id, monotonic);
    if xlayer == 0 {
        annex_b_obu(0x04, &payload)
    } else {
        annex_b_obu_with_header(&layer_obu_header(1, 0, 0, xlayer), &payload)
    }
}

pub(in crate::validator::tests) fn cmvs_two_layer_stream(
    monotonic_x0: bool,
    monotonic_x1: bool,
) -> Vec<u8> {
    obus![
        temporal_delimiter_obu(),
        annex_b_obu(0x50, &msdo_payload(0)),
        seq_header_obu_monotonic(0, 0, monotonic_x0),
        seq_header_obu_monotonic(1, 1, monotonic_x1),
        annex_b_obu(0x10, &[]),
        temporal_delimiter_obu(),
        frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
        frame_obu_direct_seq_ref_layer(7, 0, 0, 1, 1)
    ]
}
