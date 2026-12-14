// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Streaming, `Read`-based validation (`INFRA-VALIDATE-STREAMING-READER`).

use std::fmt;
use std::io::Read;

use splot_core::annexb::AnnexBObuCursor;
use splot_core::span::ByteOffset;
use splot_core::stream_reader::{ReaderError, StreamUnit, TemporalUnitReader};

use crate::context::ValidatorContext;
use crate::diagnostic::{Severity, ValidationReport};
use crate::options::ValidationOptions;

use super::{
    ValidationCompletion, ValidationExecution, ValidationLimits, ivf_error_diagnostic,
    ivf_warning_diagnostic, parse_error_diagnostic, process_obu,
};

/// A streaming-validation failure that is **not** a bitstream conformance finding.
#[derive(Debug)]
pub enum StreamValidateError {
    /// A non-EOF I/O error from the underlying reader.
    Io(std::io::Error),
    /// A declared temporal unit exceeded the reader's per-unit byte cap.
    UnitTooLarge {
        /// Absolute offset of the offending unit.
        offset: ByteOffset,
        /// Declared unit size in bytes.
        declared: u64,
        /// The configured cap.
        cap: usize,
    },
}

impl fmt::Display for StreamValidateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "input read error: {error}"),
            Self::UnitTooLarge {
                offset,
                declared,
                cap,
            } => write!(
                f,
                "temporal unit at byte {offset} declares {declared} byte(s), exceeding the {cap}-byte cap"
            ),
        }
    }
}

impl std::error::Error for StreamValidateError {}

pub(super) fn validate_slice_with_options(
    data: &[u8],
    options: &ValidationOptions,
) -> ValidationReport {
    run_stream(
        TemporalUnitReader::with_max_unit_bytes(std::io::Cursor::new(data), usize::MAX),
        options,
        None,
        || false,
    )
    .report
}

pub(super) fn validate_reader_with_options<R: Read>(
    reader: R,
    options: &ValidationOptions,
) -> Result<ValidationReport, StreamValidateError> {
    legacy_report(run_stream(
        TemporalUnitReader::new(reader),
        options,
        None,
        || false,
    ))
}

fn legacy_report(execution: ValidationExecution) -> Result<ValidationReport, StreamValidateError> {
    match execution.completion {
        ValidationCompletion::InputError(error) => Err(error),
        _ => Ok(execution.report),
    }
}

pub(super) fn validate_reader_with_evidence<R: Read>(
    reader: R,
    options: &ValidationOptions,
    limits: ValidationLimits,
    should_cancel: impl FnMut() -> bool,
) -> ValidationExecution {
    run_stream(
        TemporalUnitReader::with_max_unit_bytes(reader, limits.max_unit_bytes),
        options,
        Some(limits),
        should_cancel,
    )
}

fn retain_findings(
    execution: &mut ValidationExecution,
    report: &mut ValidationReport,
    max_diagnostics: usize,
) {
    for diagnostic in report.diagnostics.drain(..) {
        let count = match diagnostic.severity {
            Severity::Error => &mut execution.counts.errors,
            Severity::Warning => &mut execution.counts.warnings,
            Severity::Info => &mut execution.counts.info,
        };
        *count = count.saturating_add(1);
        if execution.report.diagnostics.len() < max_diagnostics {
            execution.report.push(diagnostic);
        }
    }
}

fn run_stream<R: Read>(
    mut reader: TemporalUnitReader<R>,
    options: &ValidationOptions,
    limits: Option<ValidationLimits>,
    mut should_cancel: impl FnMut() -> bool,
) -> ValidationExecution {
    let mut execution = ValidationExecution::default();
    let mut report = ValidationReport::new();
    let mut context = ValidatorContext::with_options(options);
    let mut terminal_diagnostic = None;
    execution.completion = 'stream: loop {
        if should_cancel() {
            break ValidationCompletion::Cancelled;
        }
        let (offset, bytes, in_ivf) = match reader.next_unit() {
            Ok(None) => break ValidationCompletion::EndOfInput,
            Ok(Some(StreamUnit::AnnexBObu { offset, bytes })) => (offset, bytes, false),
            Ok(Some(StreamUnit::IvfFrame {
                payload_offset,
                payload,
                ..
            })) => (payload_offset, payload, true),
            Ok(Some(StreamUnit::IvfWarning(warning))) => {
                execution.coverage.malformed_units += 1;
                terminal_diagnostic = Some(ivf_warning_diagnostic(&warning));
                break ValidationCompletion::MalformedInput;
            }
            Err(ReaderError::Ivf(error)) => {
                execution.coverage.malformed_units += 1;
                terminal_diagnostic = Some(ivf_error_diagnostic(&error));
                break ValidationCompletion::MalformedInput;
            }
            Err(ReaderError::Io(error)) => {
                if should_cancel() {
                    break ValidationCompletion::Cancelled;
                }
                break ValidationCompletion::InputError(StreamValidateError::Io(error));
            }
            Err(ReaderError::UnitTooLarge {
                offset,
                declared,
                cap,
            }) => {
                break ValidationCompletion::InputError(StreamValidateError::UnitTooLarge {
                    offset,
                    declared,
                    cap,
                });
            }
        };
        let mut cursor = AnnexBObuCursor::new(bytes, offset);
        while cursor.has_remaining() {
            if should_cancel() {
                break 'stream ValidationCompletion::Cancelled;
            }
            if let Some(limits) = limits
                && execution.coverage.checked_obus == limits.max_obus
            {
                break 'stream ValidationCompletion::ObuLimit {
                    max_obus: limits.max_obus,
                };
            }
            match cursor.next_obu() {
                Ok(Some(obu)) => {
                    process_obu(&mut context, &obu, options, &mut report);
                    execution.coverage.checked_obus += 1;
                    execution.coverage.last_checked_obu_end =
                        Some(obu.offset.saturating_add(u64::from(obu.size)));
                    if let Some(limits) = limits {
                        retain_findings(&mut execution, &mut report, limits.max_diagnostics);
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    execution.coverage.malformed_units += 1;
                    let diagnostic = parse_error_diagnostic(&error);
                    if !in_ivf {
                        terminal_diagnostic = Some(diagnostic);
                        break 'stream ValidationCompletion::MalformedInput;
                    }
                    report.push(diagnostic);
                    if let Some(limits) = limits {
                        retain_findings(&mut execution, &mut report, limits.max_diagnostics);
                    }
                    break;
                }
            }
        }
    };
    if matches!(execution.completion, ValidationCompletion::EndOfInput) && should_cancel() {
        execution.completion = ValidationCompletion::Cancelled;
    }
    let legacy_finalizes_malformed =
        limits.is_none() && matches!(execution.completion, ValidationCompletion::MalformedInput);
    if legacy_finalizes_malformed
        || matches!(execution.completion, ValidationCompletion::EndOfInput)
    {
        context.finish(options, &mut report);
        execution.coverage.finalized = true;
    }
    if let Some(diagnostic) = terminal_diagnostic {
        report.push(diagnostic);
    }
    if let Some(limits) = limits {
        retain_findings(&mut execution, &mut report, limits.max_diagnostics);
    } else {
        execution.report = report;
    }
    execution
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validator::Validator;
    use proptest::prelude::*;
    use splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};
    use std::io::Cursor;
    fn sig(r: &ValidationReport) -> Vec<String> {
        r.diagnostics.iter().map(ToString::to_string).collect()
    }
    fn streamed_sig(data: &[u8]) -> Vec<String> {
        let reader =
            TemporalUnitReader::with_max_unit_bytes(Cursor::new(data.to_vec()), usize::MAX);
        sig(&legacy_report(run_stream(
            reader,
            &ValidationOptions::default(),
            None,
            || false,
        ))
        .unwrap())
    }
    fn ivf(frames: &[&[u8]]) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_ivf_header(
            &mut bytes,
            &IvfHeader::new(*b"AV02", 16, 16, 24, 1, frames.len() as u32),
        )
        .unwrap();
        for (i, payload) in frames.iter().enumerate() {
            write_ivf_frame(&mut bytes, i as u64, payload).unwrap();
        }
        bytes
    }
    fn ev(
        reader: impl Read,
        max_obus: u64,
        max_diagnostics: usize,
        cancel: impl FnMut() -> bool,
    ) -> ValidationExecution {
        Validator::new(false).validate_reader_with_evidence(
            reader,
            &ValidationOptions::default(),
            ValidationLimits {
                max_unit_bytes: 16,
                max_obus,
                max_diagnostics,
            },
            cancel,
        )
    }
    #[test]
    fn equivalent_on_curated_cases() {
        let mut trunc_h = ivf(&[]);
        trunc_h.extend_from_slice(&[0x05, 0x00]);
        let mut trailing = ivf(&[&[0x01, 0x08]]);
        trailing.extend_from_slice(&[0x05, 0x00]);
        let mut trunc_p = ivf(&[&[0x01, 0x08]]);
        trunc_p.extend_from_slice(&5u32.to_le_bytes());
        trunc_p.extend_from_slice(&0u64.to_le_bytes());
        trunc_p.extend_from_slice(&[0x01, 0x08]);
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![0x01, 0x08],
            vec![0x01, 0x08, 0x02, 0x04, 0xAB],
            vec![0x02, 0x88, 0x05],
            vec![0x80],
            vec![0x05, 0x08],
            vec![0x00],
            vec![0x02, 0x88, 0x05, 0x05, 0x08],
            vec![0x44, 0x4B, 0x49],
            b"DKIF".to_vec(),
            ivf(&[&[0x01, 0x08]]),
            ivf(&[&[0x01, 0x08], &[0x01, 0x08]]),
            ivf(&[&[0x01, 0x08, 0x02, 0x04, 0xAB]]),
            ivf(&[&[0x02, 0x88, 0x05]]),
            ivf(&[&[0x05, 0x08]]),
            trunc_h,
            trailing,
            trunc_p,
        ];
        for case in &cases {
            assert_eq!(
                streamed_sig(case),
                sig(&Validator::new(false).validate_bytes(case))
            );
        }
    }
    #[test]
    fn validate_reader_matches_validate_bytes_via_default_cap() {
        let data = ivf(&[&[0x01, 0x08]]);
        let v = Validator::new(false);
        assert_eq!(
            sig(&v.validate_reader(Cursor::new(data.clone())).unwrap()),
            sig(&v.validate_bytes(&data))
        );
    }
    #[test]
    fn over_cap_unit_is_a_reader_error_not_a_diagnostic() {
        let mut data = vec![0xE8, 0x07];
        data.extend_from_slice(&[0u8; 8]);
        let reader = TemporalUnitReader::with_max_unit_bytes(Cursor::new(data), 16);
        let err = legacy_report(run_stream(
            reader,
            &ValidationOptions::default(),
            None,
            || false,
        ))
        .unwrap_err();
        assert!(matches!(
            err,
            StreamValidateError::UnitTooLarge {
                declared: 1000,
                cap: 16,
                ..
            }
        ));
    }
    #[test]
    fn evidence_records_bounded_findings_and_counts_all_severities() {
        let data = [0x02, 0x88, 0x05, 0x02, 0x88, 0x05];
        let legacy = Validator::new(false)
            .validate_reader(data.as_slice())
            .unwrap();
        let ex = ev(data.as_slice(), 128, 1, || false);
        assert!(matches!(ex.completion, ValidationCompletion::EndOfInput) && ex.coverage.finalized);
        assert_eq!(
            (ex.coverage.checked_obus, ex.coverage.last_checked_obu_end),
            (2, Some(ByteOffset::new(6)))
        );
        assert_eq!(sig(&ex.report), sig(&legacy)[..1]);
        assert_eq!(
            (ex.counts.errors, ex.counts.warnings),
            (legacy.errors().count(), legacy.warnings().count())
        );
        assert!(ex.counts.errors > 1);
    }
    #[test]
    fn evidence_distinguishes_terminal_and_recoverable_framing_errors() {
        let ex = ev([0x02u8, 0x88, 0x05, 0x05, 0x08].as_slice(), 128, 16, || {
            false
        });
        assert!(
            matches!(ex.completion, ValidationCompletion::MalformedInput) && !ex.coverage.finalized
        );
        assert_eq!(
            (
                ex.coverage.checked_obus,
                ex.coverage.last_checked_obu_end,
                ex.coverage.malformed_units
            ),
            (1, Some(ByteOffset::new(3)), 1)
        );
        let data = ivf(&[&[0x05, 0x08], &[0x01, 0x08]]);
        let ex = ev(data.as_slice(), 128, 16, || false);
        assert!(matches!(ex.completion, ValidationCompletion::EndOfInput) && ex.coverage.finalized);
        assert_eq!(
            (
                ex.coverage.checked_obus,
                ex.coverage.last_checked_obu_end,
                ex.coverage.malformed_units
            ),
            (1, Some(ByteOffset::new(60)), 1)
        );
    }
    #[test]
    fn evidence_keeps_the_trailing_ivf_warning_without_finalizing() {
        let mut data = ivf(&[&[0x01, 0x08]]);
        data.push(0x05);
        let ex = ev(data.as_slice(), 128, 16, || false);
        assert!(
            matches!(ex.completion, ValidationCompletion::MalformedInput) && !ex.coverage.finalized
        );
        assert_eq!(
            (ex.coverage.checked_obus, ex.coverage.malformed_units),
            (1, 1)
        );
        let w = ex.report.warnings().next().unwrap();
        assert_eq!(
            (w.rule_id.as_str(), w.byte_offset),
            (
                "ivf/trailing-partial-frame-header",
                Some(ByteOffset::new(47))
            )
        );
    }
    struct FailingRead;
    impl Read for FailingRead {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("read failed"))
        }
    }
    #[test]
    fn evidence_retains_the_prefix_after_limits_io_failure_and_cancellation() {
        let data = [0x02, 0x88, 0x05, 0x02, 0x88, 0x05];
        let mut oversized = data.to_vec();
        oversized.extend_from_slice(&[0xE8, 0x07]);
        let ex = ev(oversized.as_slice(), 128, 16, || false);
        assert!(matches!(
            ex.completion,
            ValidationCompletion::InputError(StreamValidateError::UnitTooLarge {
                declared: 1000,
                cap: 16,
                ..
            })
        ));
        assert_eq!(
            (ex.coverage.checked_obus, ex.coverage.finalized),
            (2, false)
        );
        assert!(ex.counts.errors > 0);
        let ex = ev(data.as_slice().chain(FailingRead), 128, 16, || false);
        assert!(matches!(
            ex.completion,
            ValidationCompletion::InputError(StreamValidateError::Io(_))
        ));
        assert_eq!(
            (ex.coverage.checked_obus, ex.coverage.finalized),
            (2, false)
        );
        assert!(ex.counts.errors > 0);
        let mut polls = 0;
        let ex = ev(data.as_slice(), 128, 16, || {
            polls += 1;
            polls == 3
        });
        assert!(matches!(ex.completion, ValidationCompletion::Cancelled));
        assert_eq!(
            (ex.coverage.checked_obus, ex.coverage.finalized),
            (1, false)
        );
        assert!(ex.counts.errors > 0);
    }
    #[test]
    fn cancellation_stops_before_parsing_the_next_obu_in_an_ivf_record() {
        let data = ivf(&[&[0x02, 0x88, 0x05, 0x05, 0x08]]);
        let mut polls = 0;
        let ex = ev(data.as_slice(), 128, 16, || {
            polls += 1;
            polls == 3
        });
        assert!(matches!(ex.completion, ValidationCompletion::Cancelled));
        assert_eq!(
            (ex.coverage.checked_obus, ex.coverage.malformed_units),
            (1, 0)
        );
        assert!(ex.counts.errors > 0);
    }
    #[test]
    fn cancellation_at_end_of_input_skips_finalization() {
        let mut polls = 0;
        let ex = ev(&[][..], 1, 0, || {
            polls += 1;
            polls == 2
        });
        assert!(matches!(ex.completion, ValidationCompletion::Cancelled) && !ex.coverage.finalized);
    }
    #[test]
    fn obu_limit_keeps_checked_prefix_and_skips_finalization() {
        let data = ivf(&[&[0x02, 0x88, 0x05, 0x01, 0x08]]);
        let ex = ev(data.as_slice(), 1, 0, || false);
        assert!(matches!(
            ex.completion,
            ValidationCompletion::ObuLimit { max_obus: 1 }
        ));
        assert_eq!(
            (
                ex.coverage.checked_obus,
                ex.coverage.finalized,
                ex.report.diagnostics.is_empty()
            ),
            (1, false, true)
        );
        assert!(ex.counts.errors > 0);
        let data = ivf(&[&[0x02, 0x88, 0x05]]);
        let ex = ev(data.as_slice(), 1, 0, || false);
        assert!(matches!(ex.completion, ValidationCompletion::EndOfInput) && ex.coverage.finalized);
        assert_eq!(ex.coverage.checked_obus, 1);
    }
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]
        #[test]
        fn streamed_matches_in_memory(data in proptest::collection::vec(any::<u8>(), 0..512)) {
            prop_assert_eq!(streamed_sig(&data), sig(&Validator::new(false).validate_bytes(&data)));
        }
        #[test]
        fn streamed_matches_in_memory_ivf(tail in proptest::collection::vec(any::<u8>(), 0..512)) {
            let mut data = b"DKIF".to_vec();
            data.extend_from_slice(&tail);
            prop_assert_eq!(streamed_sig(&data), sig(&Validator::new(false).validate_bytes(&data)));
        }
    }
}
