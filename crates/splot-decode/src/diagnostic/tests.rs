// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::test_support::frame_candidates;
use crate::{
    DecodeDiagnosticDetails as Det, DecodeDiagnosticReport, DecodeError as E,
    DecodeLimitName as Lim, DecodeLimitThreshold as LimT, DecodeLimits, DecodeOptions as Opt,
    DecodeOutputError as OutE, DecodeOutputOperation as OutOp, DecodeSeverity,
    DecodeSourceIssueKind, DecodeUnsupportedReason, MALFORMED_SOURCE_RULE_ID, OUTPUT_ERROR_RULE_ID,
    RESOURCE_LIMIT_RULE_ID, UNSUPPORTED_FEATURE_RULE_ID,
};

fn diag(err: &E, rule: &str, sec: Option<&str>) -> Det {
    let r = DecodeDiagnosticReport::from_decode_error(err).unwrap();
    assert_eq!(r.diagnostic.rule_id, rule);
    assert_eq!(r.diagnostic.severity, DecodeSeverity::Error);
    assert_eq!(r.diagnostic.spec_section, sec);
    r.details
}

#[test]
fn resource_limit_report_has_measured_values() {
    let opts = Opt::new(DecodeLimits::unlimited().with_max_obus(LimT::Max(0)));
    let err = frame_candidates(&[1, 8], &opts).unwrap_err();
    let Det::ResourceLimit(d) = diag(&err, RESOURCE_LIMIT_RULE_ID, Some("5.2.1")) else {
        unreachable!()
    };
    assert_eq!(d.limit_name, Lim::MaxObus.as_str());
    assert_eq!((d.limit, d.actual, d.unit), (Some(0), Some(1), "count"));
    assert_eq!((d.byte_offset, d.bit_offset), (None, None));
}

#[test]
fn unsupported_structure_report_uses_stream_metadata() {
    let err = frame_candidates(&[2, 0xD0, 3], &Opt::DEFAULT).unwrap_err();
    let Det::UnsupportedStructure(d) = diag(&err, UNSUPPORTED_FEATURE_RULE_ID, Some("6.2.2"))
    else {
        unreachable!()
    };
    assert_eq!(
        d.unsupported_reason,
        DecodeUnsupportedReason::InvalidLayerScope.as_str()
    );
    assert_eq!((d.obu_type, d.byte_offset), ("OBU_MSDO", 1));
}

#[test]
fn malformed_lr_limit_and_output_error_reports_are_stable() {
    let err = frame_candidates(&[5, 0x10], &Opt::DEFAULT).unwrap_err();
    let Det::MalformedSource(d) = diag(&err, MALFORMED_SOURCE_RULE_ID, None) else {
        unreachable!()
    };
    assert_eq!(
        d.source_issue_kind,
        DecodeSourceIssueKind::AnnexBParseError.as_str()
    );
    assert!(d.byte_offset.is_some() && !d.parser_message.is_empty());

    let src = DecodeLimits::zero()
        .ensure(Lim::MaxLoopRestorationSourceReads, 1)
        .unwrap_err();
    let Det::ResourceLimit(d) = diag(
        &E::Limit { source: src },
        RESOURCE_LIMIT_RULE_ID,
        Some("7.20.2"),
    ) else {
        unreachable!()
    };
    assert_eq!(d.limit_name, Lim::MaxLoopRestorationSourceReads.as_str());

    let io_e = || std::io::Error::new(std::io::ErrorKind::BrokenPipe, "closed writer");
    let fs_msg = "runtime Y4M output requires at least one decoded frame";
    for (source, op, kind, msg) in [
        (
            OutE::io(OutOp::WriteY4mStream, io_e()),
            "write_y4m_stream",
            "io",
            "closed writer",
        ),
        (
            OutE::io(OutOp::WriteRawStream, io_e()),
            "write_raw_stream",
            "io",
            "closed writer",
        ),
        (
            OutE::invalid_frame_set(OutOp::SerializeY4m, fs_msg),
            "serialize_y4m",
            "frame_set",
            fs_msg,
        ),
    ] {
        let Det::OutputError(d) = diag(&E::Output { source }, OUTPUT_ERROR_RULE_ID, None) else {
            unreachable!()
        };
        assert_eq!(
            (d.operation, d.source_kind, d.source_message.as_str()),
            (op, kind, msg)
        );
    }
}
