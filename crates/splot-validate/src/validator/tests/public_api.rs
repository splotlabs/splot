// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

fn coded_layer_errors(report: &ValidationReport) -> Vec<Option<u64>> {
    report
        .errors()
        .filter(|d| d.rule_id == "obu-order/temporal-unit-without-coded-layer")
        .map(|d| d.byte_offset.map(splot_core::span::ByteOffset::get))
        .collect()
}

#[test]
fn public_api_batch_1() {
    {
        let report = validate(&[0x01, 0x08]);
        assert_eq!(
            coded_layer_errors(&report),
            [Some(1)],
            "report was: {report}"
        );
        assert_eq!(report.errors().count(), 1, "report was: {report}");
        let report = validate(&ivf_stream(&[&[0x01, 0x08]]));
        assert_eq!(
            coded_layer_errors(&report),
            [Some(45)],
            "report was: {report}"
        );
    }
    {
        let header_only = |data: &mut Vec<u8>| {
            data.extend(temporal_delimiter_obu());
            data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 1)));
        };
        let mut data = Vec::new();
        header_only(&mut data);
        let report = validate(&data);
        assert_eq!(coded_layer_errors(&report), [], "report was: {report}");
        let middle = data.len() as u64;
        data.extend(global_padding_stream(&[0x80]));
        header_only(&mut data);
        let trailing = data.len() as u64;
        data.extend(temporal_delimiter_obu());
        let report = validate(&data);
        assert_eq!(
            coded_layer_errors(&report),
            [Some(middle + 1), Some(trailing + 1)],
            "offsets are past the Annex B size byte; report was: {report}"
        );
    }
    {
        let data = obus![
            ivf_stream(&[&[0x01, 0x08]]),
            &5u32.to_le_bytes(),
            &1u64.to_le_bytes(),
            &[0x01, 0x08]
        ];
        let report = validate(&data);
        assert!(!report.is_conformant());
        let diagnostic_offset = report
            .errors()
            .find(|d| d.rule_id == "ivf/truncated-frame-payload")
            .map(|d| d.byte_offset);
        assert_eq!(
            diagnostic_offset,
            Some(Some(splot_core::span::ByteOffset::new(data.len() as u64)))
        );
    }
    {
        let data = obus![
            ivf_stream(&[&[0x01, 0x08]]),
            &1148u32.to_le_bytes(),
            &6480u64.to_le_bytes()[..6]
        ];
        let report = validate(&data);
        assert!(only_lacks_coded_layer(&report), "report was: {report}");
        let warning_offset = report
            .warnings()
            .find(|d| d.rule_id == "ivf/trailing-partial-frame-header")
            .map(|d| d.byte_offset);
        assert_eq!(
            warning_offset,
            Some(Some(splot_core::span::ByteOffset::new(data.len() as u64)))
        );
    }
}

#[test]
fn public_api_cases_1() {
    {
        let report = validate(&ivf_stream(&[&[0x05, 0x08]]));
        assert!(!report.is_conformant());
        let diagnostic_offset = report
            .errors()
            .find(|d| d.rule_id == "bitstream/parse-error")
            .map(|d| d.byte_offset);
        assert_eq!(
            diagnostic_offset,
            Some(Some(splot_core::span::ByteOffset::new(45)))
        );
    }
    {
        let report = validate(&[0x02, 0x88, 0x05]);
        assert!(!report.is_conformant());
        assert_err(&report, "obu-header/global-xlayer-required");
    }
    {
        let report = validate(&[0x00]);
        assert!(!report.is_conformant());
        assert_eq!(report.errors().count(), 1);
        assert!(report.diagnostics[0].byte_offset.is_some());
    }
    {
        let report = validate(&[0x02, 0x88, 0x05]);
        assert!(report.to_string().contains("ERROR"));
    }
    {
        let report = validate(&[0x02, 0x88, 0x05, 0x05, 0x08]);
        assert!(!report.is_conformant());
        assert_err(&report, "obu-header/global-xlayer-required");
        assert_err(&report, "bitstream/parse-error");
    }
}
