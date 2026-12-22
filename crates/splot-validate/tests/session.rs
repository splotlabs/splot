// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Incremental validation gives the results of the whole-stream entry points.
#![expect(clippy::unwrap_used, reason = "fails the test")]

use splot_validate::splot_parser::splot_core::span::ByteOffset;
use splot_validate::splot_parser::splot_core::stream_reader::{StreamUnit, TemporalUnitReader};
use splot_validate::splot_parser::{Framing, TuFramer};
use splot_validate::{
    Diagnostic, DiagnosticCounts, ExternalHlsMode, ExternalHlsObjects, SessionError,
    ValidationCoverage, ValidationLimits, ValidationOptions, ValidationSession, Validator,
};
use std::path::Path;

const TD: [u8; 2] = [0x01, 0x08];
const TRUNCATED: [u8; 2] = [0x05, 0x08];
const LIMITS: ValidationLimits = ValidationLimits {
    max_unit_bytes: usize::MAX,
    max_obus: u64::MAX,
    max_diagnostics: usize::MAX,
};

fn session() -> ValidationSession {
    ValidationSession::new(ValidationOptions::default(), usize::MAX)
}

fn options() -> [ValidationOptions; 2] {
    let vector =
        include_bytes!("../../../tests/conformance/vectors/valid/syn-output-ci-2frame-64x64.ivf");
    let external = ExternalHlsObjects::from_annex_b(&vector[46..70]).unwrap();
    [
        ExternalHlsMode::default(),
        ExternalHlsMode::Objects(external),
    ]
    .map(|external_hls| ValidationOptions { external_hls })
}

/// The bytes of every vector, and a copy where the second unit has an OBU without a size.
fn vectors() -> Vec<(String, Vec<u8>)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/conformance/vectors");
    let files = ["valid", "invalid"].map(|folder| std::fs::read_dir(root.join(folder)).unwrap());
    let paths = files.into_iter().flatten().map(|e| e.unwrap().path());
    let streams = paths.filter(|p| p.extension().is_some_and(|e| e == "ivf" || e == "obu"));
    let mut vectors = Vec::new();
    for path in streams {
        let (name, data) = (path.display().to_string(), std::fs::read(&path).unwrap());
        let second = units(&data).and_then(|units| units.get(1).map(|unit| unit.0.get()));
        if let Some(start) = second {
            let mut malformed = data.clone();
            malformed[usize::try_from(start).unwrap() + TD.len()] = 0;
            vectors.push((format!("malformed {name}"), malformed));
        }
        vectors.push((name, data));
    }
    vectors
}

/// The IVF records or the temporal units of `data`. The last raw unit can be malformed.
/// `None` when the container is malformed.
fn units(data: &[u8]) -> Option<Vec<(ByteOffset, &[u8])>> {
    let at = |offset: ByteOffset| usize::try_from(offset.get()).unwrap();
    let mut units = Vec::new();
    if data.starts_with(b"DKIF") {
        let mut reader = TemporalUnitReader::with_max_unit_bytes(data, usize::MAX);
        while let Some(unit) = reader.next_unit().ok()? {
            let StreamUnit::IvfFrame {
                payload_offset,
                payload,
                ..
            } = unit
            else {
                return None;
            };
            let start = at(payload_offset);
            units.push((payload_offset, &data[start..start + payload.len()]));
        }
        return Some(units);
    }
    let (mut framer, mut start) = (TuFramer::default(), 0);
    while start < data.len() {
        let len = match framer.frame(&data[start..], true) {
            Ok(Framing::Unit { len }) => len,
            _ => data.len() - start,
        };
        units.push((ByteOffset::new(start as u64), &data[start..start + len]));
        start += len;
    }
    Some(units)
}

#[test]
fn units_give_the_findings_of_the_whole_stream() {
    let (mut compared, mut malformed, mut dependent) = (0, 0, 0);
    for (name, data) in vectors() {
        let Some(units) = units(&data) else { continue };
        for options in options() {
            let whole = Validator::new(false).validate_reader_with_evidence(
                &data[..],
                &options,
                LIMITS,
                || false,
            );
            let mut session = ValidationSession::new(options.clone(), usize::MAX);
            let (mut findings, mut separate): (Vec<Diagnostic>, Vec<Diagnostic>) =
                Default::default();
            for &(offset, unit) in &units {
                let checked = session.check_unit(unit, offset);
                malformed += usize::from(checked.is_err());
                findings.extend(session.take_findings());
                let mut single = ValidationSession::new(options.clone(), usize::MAX);
                let _ = single.check_unit(unit, offset);
                separate.extend(single.take_findings());
            }
            if whole.coverage.finalized {
                session.finish();
                findings.extend(session.take_findings());
            }
            dependent += usize::from(separate != findings);
            assert_eq!(findings, whole.report.diagnostics, "{name}");
            assert_eq!(session.counts(), whole.counts, "{name}");
            assert_eq!(session.coverage(), whole.coverage, "{name}");
            for strict in [false, true] {
                let accepted = Validator::new(strict).is_acceptable(&whole.report);
                assert_eq!(session.counts().is_acceptable(strict), accepted, "{name}");
            }
            compared += 1;
        }
    }
    assert!(
        compared > 500 && malformed > 100 && dependent > 100,
        "{compared} {malformed} {dependent}"
    );
}

#[test]
fn only_strict_refuses_a_stream_with_a_warning() {
    let file = "../../tests/conformance/vectors/valid/syn-2frame-global-affine-64x64-q80.ivf";
    let mut data = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(file)).unwrap();
    let partial_record_header = [0; 2];
    data.extend(partial_record_header);
    let options = ValidationOptions::default();
    let whole =
        Validator::new(false).validate_reader_with_evidence(&data[..], &options, LIMITS, || false);
    assert_eq!((whole.counts.errors, whole.counts.warnings), (0, 1));
    for strict in [false, true] {
        assert_eq!(whole.counts.is_acceptable(strict), !strict);
        assert_eq!(Validator::new(strict).is_acceptable(&whole.report), !strict);
    }
}

#[test]
fn finish_runs_once_and_reset_discards_the_incomplete_data() {
    let start = ByteOffset::new(0);
    let mut empty = session();
    empty.finish();
    assert_eq!(empty.counts(), DiagnosticCounts::default());
    assert!(empty.coverage().finalized);

    let content_interpretation_without_frame = [&TD[..], &[0x02, 0x60, 0x80]].concat();
    let mut session = session();
    session
        .check_unit(&content_interpretation_without_frame, start)
        .unwrap();
    session.take_findings();
    let before = session.counts();
    session.finish();
    let terminal = session.take_findings();
    assert!(
        terminal
            .iter()
            .any(|d| d.rule_id == "frame-unit/missing-coded-frame")
    );
    let after = session.counts();
    assert_ne!(after, before);
    session.finish();
    assert_eq!(session.take_findings(), []);
    assert!(matches!(
        session.check_unit(&TD, start),
        Err(SessionError::Finished)
    ));
    assert_eq!(session.counts(), after);

    session.reset();
    session
        .check_unit(&content_interpretation_without_frame, start)
        .unwrap();
    session.reset();
    assert_eq!(session.take_findings(), []);
    assert_eq!(session.counts(), DiagnosticCounts::default());
    assert_eq!(session.coverage(), ValidationCoverage::default());
    session.check_unit(&TD, start).unwrap();
    session.finish();
    let rules: Vec<_> = session
        .take_findings()
        .into_iter()
        .map(|d| d.rule_id)
        .collect();
    assert_eq!(rules, ["obu-order/temporal-unit-without-coded-layer"]);
}

#[test]
fn a_long_stream_with_errors_needs_bounded_storage() {
    let mut session = ValidationSession::new(ValidationOptions::default(), 1);
    let unit = [&TD[..], &TRUNCATED].concat();
    let mut offset = ByteOffset::new(0);
    for n in 1..=10_000 {
        for _ in 0..2 {
            let malformed = session.check_unit(&unit, offset).unwrap_err();
            assert!(matches!(malformed, SessionError::Malformed(_)));
            offset = offset.saturating_add(unit.len() as u64);
        }
        assert!(session.counts().errors >= 2 * n);
        assert_eq!(session.coverage().malformed_units, 2 * n as u64);
        assert_eq!(session.take_findings().len(), 1);
    }
    assert_eq!(session.coverage().checked_obus, 20_000);
}
