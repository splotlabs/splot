// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[test]
fn sequence_state_batch_1() {
    {
        let data = obus![
            stream_with_sequence_header(1, 1),
            annex_b_obu_with_header(&layer_obu_header(6, 1, 1, 0), &[])
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("sequence-state/")),
            "report was: {report}"
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_decoder_model_info(),),
            annex_b_obu_with_header(&layer_obu_header(6, 1, 1, 0), &[])
        ];
        let report = validate(&data);
        assert_no_err(&report, "bitstream/parse-error");
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("sequence-state/")),
            "report was: {report}"
        );
    }
    {
        let data = annex_b_obu_with_header(&layer_obu_header(6, 0, 0, 0), &[]);
        assert_err(&validate(&data), "sequence-state/no-active-sequence-header");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 1)),
            annex_b_obu(0x04, &sequence_header_payload_with_id(1, 0, 0)),
            annex_b_obu_with_header(&layer_obu_header(6, 1, 1, 0), &[])
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("sequence-state/")),
            "report was: {report}"
        );
    }
    {
        for obu_type in [16, 17, 18] {
            let data = obus![
                temporal_delimiter_obu(),
                annex_b_obu_with_header(&layer_obu_header(obu_type, 0, 0, 0), &[],),
                sequence_header_obu_for_xlayer(0, 1, 1),
                annex_b_obu_with_header(&layer_obu_header(6, 0, 0, 0), &[])
            ];
            assert_no_err(&validate(&data), "sequence-state/no-active-sequence-header");
        }
    }
    {
        let data = obus![
            annex_b_obu(0x05, &sequence_header_payload(1, 0)),
            annex_b_obu_with_header(&layer_obu_header(6, 0, 0, 0), &[])
        ];
        assert_err(&validate(&data), "sequence-state/no-active-sequence-header");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            sequence_header_obu_for_xlayer(0, 1, 1),
            annex_b_obu_with_header(&layer_obu_header(6, 1, 1, 0), &[]),
            sequence_header_obu_for_xlayer(1, 1, 1),
            annex_b_obu_with_header(&layer_obu_header(6, 1, 1, 1), &[])
        ];
        let report = validate(&data);
        assert!(
            !report.errors().any(|d| d.rule_id.starts_with("obu-order/")),
            "report was: {report}"
        );
        assert!(report.is_conformant(), "report was: {report}");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &[],),
            sequence_header_obu_for_xlayer(0, 1, 1),
            annex_b_obu_with_header(&layer_obu_header(6, 0, 0, 0), &[])
        ];
        let report = validate(&data);
        assert!(
            !report.errors().any(|d| d.rule_id.starts_with("obu-order/")),
            "report was: {report}"
        );
    }
}

#[test]
fn sequence_state_cases_1() {
    {
        let data = annex_b_obu_with_header(&layer_obu_header(6, 0, 0, 0), &[]);
        assert_err(
            &validate(&data),
            "obu-order/temporal-unit-missing-delimiter",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            sequence_header_obu_for_xlayer(0, 1, 1),
            annex_b_obu_with_header(&layer_obu_header(6, 0, 0, 0), &[]),
            annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &[],)
        ];
        assert_err(&validate(&data), "obu-order/global-hls-after-coded-layer");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            sequence_header_obu_for_xlayer(1, 1, 1),
            annex_b_obu_with_header(&layer_obu_header(6, 0, 0, 1), &[]),
            sequence_header_obu_for_xlayer(0, 1, 1)
        ];
        assert_err(&validate(&data), "obu-order/xlayer-order-not-ascending");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu_with_header(&layer_obu_header(25, 0, 0, 0), &[])
        ];
        assert_err(
            &validate(&data),
            "obu-order/padding-non-global-outside-coded-layer",
        );
    }
    {
        let data = obus![
            stream_with_sequence_header(1, 1),
            annex_b_obu_with_header(&layer_obu_header(6, 2, 0, 0), &[])
        ];
        assert_err(&validate(&data), "sequence-state/tlayer-exceeds-max");
    }
    {
        let data = obus![
            stream_with_sequence_header(1, 1),
            annex_b_obu_with_header(&layer_obu_header(6, 0, 2, 0), &[])
        ];
        assert_err(&validate(&data), "sequence-state/mlayer-exceeds-max");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 3, 0)),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 0)),
            annex_b_obu_with_header(&layer_obu_header(6, 2, 0, 0), &[]),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ];
        assert_no_err(&validate(&data), "sequence-state/tlayer-exceeds-max");
    }
}

#[test]
fn sequence_state_batch_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 2, 0)),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 0)),
            annex_b_obu_with_header(&layer_obu_header(6, 3, 0, 0), &[]),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ];
        assert_err_sec(
            &validate(&data),
            "sequence-state/tlayer-exceeds-max",
            "6.2.2",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 3, 0)),
            frame_obu_direct_seq_ref_layer(7, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 0)),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            annex_b_obu_with_header(&layer_obu_header(6, 2, 0, 0), &[])
        ];
        assert_err_sec(
            &validate(&data),
            "sequence-state/tlayer-exceeds-max",
            "6.2.2",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 3, 0)),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload_with_id(0, 1, 0)),
            annex_b_obu_with_header(&layer_obu_header(25, 2, 0, 0), &[]),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0)
        ];
        let report = validate(&data);
        assert!(
            report.is_conformant(),
            "the pre-reactivation padding (obu_tlayer_id 2) is bounded by the prior activated \
         max_tlayer_id 3 (§ 6.2.2 NOTE), so the whole stream must be conformant; report was: \
         {report}"
        );
    }
    {
        let data = obus![
            stream_with_sequence_header(0, 0),
            annex_b_obu_with_header(&layer_obu_header(6, 1, 0, 0), &[]),
            &[0x05, 0x08]
        ];
        let report = validate(&data);
        assert_err(&report, "sequence-state/tlayer-exceeds-max");
        assert_err(&report, "bitstream/parse-error");
    }
}
