// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Streaming, `Read`-based validation (`INFRA-VALIDATE-STREAMING-READER`).

use std::fmt;
use std::io::Read;

use crate::checks::{ParsedObuPayload, run_obu_checks};
use splot_core::annexb::{AnnexBObuCursor, ObuEnvelope};
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::span::ByteOffset;
use splot_core::stream_reader::{ReaderError, StreamUnit, TemporalUnitReader};

use crate::context::ValidatorContext;
use crate::diagnostic::{Severity, ValidationReport};
use crate::options::ValidationOptions;

use super::{
    ValidationCompletion as Comp, ValidationExecution, ValidationLimits, ivf_error_diagnostic,
    ivf_warning_diagnostic, parse_error_diagnostic,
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
            Self::Io(e) => write!(f, "input read error: {e}"),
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
    opt: &ValidationOptions,
) -> ValidationReport {
    run_stream(
        TemporalUnitReader::with_max_unit_bytes(std::io::Cursor::new(data), usize::MAX),
        opt,
        None,
        || false,
    )
    .report
}

pub(super) fn validate_reader_with_options<R: Read>(
    r: R,
    opt: &ValidationOptions,
) -> Result<ValidationReport, StreamValidateError> {
    legacy_report(run_stream(TemporalUnitReader::new(r), opt, None, || false))
}

fn legacy_report(ex: ValidationExecution) -> Result<ValidationReport, StreamValidateError> {
    match ex.completion {
        Comp::InputError(e) => Err(e),
        _ => Ok(ex.report),
    }
}

pub(super) fn validate_reader_with_evidence<R: Read>(
    r: R,
    opt: &ValidationOptions,
    limits: ValidationLimits,
    cancel: impl FnMut() -> bool,
) -> ValidationExecution {
    run_stream(
        TemporalUnitReader::with_max_unit_bytes(r, limits.max_unit_bytes),
        opt,
        Some(limits),
        cancel,
    )
}

fn retain_findings(ex: &mut ValidationExecution, rep: &mut ValidationReport, cap: usize) {
    for d in rep.diagnostics.drain(..) {
        let c = match d.severity {
            Severity::Error => &mut ex.counts.errors,
            Severity::Warning => &mut ex.counts.warnings,
            Severity::Info => &mut ex.counts.info,
        };
        *c = c.saturating_add(1);
        if ex.report.diagnostics.len() < cap {
            ex.report.push(d);
        }
    }
}

fn run_stream<R: Read>(
    reader: TemporalUnitReader<R>,
    opt: &ValidationOptions,
    limits: Option<ValidationLimits>,
    cancel: impl FnMut() -> bool,
) -> ValidationExecution {
    run_observed(reader, opt, limits, cancel, |_, _, _, _, _| {})
}

pub(crate) fn run_observed<R: Read>(
    mut reader: TemporalUnitReader<R>,
    opt: &ValidationOptions,
    limits: Option<ValidationLimits>,
    mut cancel: impl FnMut() -> bool,
    mut observe: impl FnMut(
        &ValidatorContext,
        &ObuEnvelope<'_>,
        ByteOffset,
        &ParsedObuPayload,
        Option<&FrameHeaderCore>,
    ),
) -> ValidationExecution {
    let (mut ex, mut rep, mut ctx, mut term) = (
        ValidationExecution::default(),
        ValidationReport::new(),
        ValidatorContext::with_options(opt),
        None,
    );
    ex.completion = 'stream: loop {
        if cancel() {
            break Comp::Cancelled;
        }
        let (offset, bytes, in_ivf) = match reader.next_unit() {
            Ok(None) => break Comp::EndOfInput,
            Ok(Some(StreamUnit::AnnexBObu { offset, bytes })) => (offset, bytes, false),
            Ok(Some(StreamUnit::IvfFrame {
                payload_offset,
                payload,
                ..
            })) => (payload_offset, payload, true),
            Ok(Some(StreamUnit::IvfWarning(w))) => {
                ex.coverage.malformed_units += 1;
                term = Some(ivf_warning_diagnostic(&w));
                break Comp::MalformedInput;
            }
            Err(ReaderError::Ivf(e)) => {
                ex.coverage.malformed_units += 1;
                term = Some(ivf_error_diagnostic(&e));
                break Comp::MalformedInput;
            }
            Err(ReaderError::Io(e)) => {
                break if cancel() {
                    Comp::Cancelled
                } else {
                    Comp::InputError(StreamValidateError::Io(e))
                };
            }
            Err(ReaderError::UnitTooLarge {
                offset,
                declared,
                cap,
            }) => {
                break Comp::InputError(StreamValidateError::UnitTooLarge {
                    offset,
                    declared,
                    cap,
                });
            }
        };
        let mut cursor = AnnexBObuCursor::new(bytes, offset);
        let mut start = offset;
        while cursor.has_remaining() {
            if cancel() {
                break 'stream Comp::Cancelled;
            }
            if let Some(lim) = limits
                && ex.coverage.checked_obus == lim.max_obus
            {
                break 'stream Comp::ObuLimit {
                    max_obus: lim.max_obus,
                };
            }
            match cursor.next_obu() {
                Ok(Some(obu)) => {
                    let mut parsed = ParsedObuPayload::parse(&obu);
                    let frame = ctx.observe_obu(&obu, &mut parsed, opt, &mut rep);
                    run_obu_checks(&obu, &parsed, &mut rep);
                    observe(&ctx, &obu, start, &parsed, frame.as_ref());
                    ex.coverage.checked_obus += 1;
                    start = obu.offset.saturating_add(u64::from(obu.size));
                    ex.coverage.last_checked_obu_end = Some(start);
                    if let Some(lim) = limits {
                        retain_findings(&mut ex, &mut rep, lim.max_diagnostics);
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    ex.coverage.malformed_units += 1;
                    let d = parse_error_diagnostic(&e);
                    if !in_ivf {
                        term = Some(d);
                        break 'stream Comp::MalformedInput;
                    }
                    rep.push(d);
                    if let Some(lim) = limits {
                        retain_findings(&mut ex, &mut rep, lim.max_diagnostics);
                    }
                    break;
                }
            }
        }
    };
    if matches!(ex.completion, Comp::EndOfInput) && cancel() {
        ex.completion = Comp::Cancelled;
    }
    if (limits.is_none() && matches!(ex.completion, Comp::MalformedInput))
        || matches!(ex.completion, Comp::EndOfInput)
    {
        ctx.finish(opt, &mut rep);
        ex.coverage.finalized = true;
    }
    if let Some(d) = term {
        rep.push(d);
    }
    if let Some(lim) = limits {
        retain_findings(&mut ex, &mut rep, lim.max_diagnostics);
    } else {
        ex.report = rep;
    }
    ex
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
        sig(&legacy_report(run_stream(
            TemporalUnitReader::with_max_unit_bytes(Cursor::new(data.to_vec()), usize::MAX),
            &ValidationOptions::default(),
            None,
            || false,
        ))
        .unwrap())
    }
    fn ivf(frames: &[&[u8]]) -> Vec<u8> {
        let mut b = Vec::new();
        write_ivf_header(
            &mut b,
            &IvfHeader::new(*b"AV02", 16, 16, 24, 1, frames.len() as u32),
        )
        .unwrap();
        for (i, p) in frames.iter().enumerate() {
            write_ivf_frame(&mut b, i as u64, p).unwrap();
        }
        b
    }
    fn ev(
        r: impl Read,
        max_obus: u64,
        max_diagnostics: usize,
        cancel: impl FnMut() -> bool,
    ) -> ValidationExecution {
        Validator::new(false).validate_reader_with_evidence(
            r,
            &ValidationOptions::default(),
            ValidationLimits {
                max_unit_bytes: 16,
                max_obus,
                max_diagnostics,
            },
            cancel,
        )
    }
    struct FailingRead;
    impl Read for FailingRead {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("read failed"))
        }
    }

    #[test]
    fn curated_equivalence_and_reader_errors() {
        let (mut th, mut tr, mut tp) = (ivf(&[]), ivf(&[&[0x01, 0x08]]), ivf(&[&[0x01, 0x08]]));
        th.extend_from_slice(&[0x05, 0x00]);
        tr.extend_from_slice(&[0x05, 0x00]);
        tp.extend_from_slice(
            &[&5u32.to_le_bytes()[..], &0u64.to_le_bytes(), &[0x01, 0x08]].concat(),
        );
        let v = Validator::new(false);
        macro_rules! eq_cases { ($($c:expr;)*) => { $({ let d = $c; assert_eq!(streamed_sig(&d), sig(&v.validate_bytes(&d))); })* }; }
        eq_cases! {
            vec![]; vec![0x01, 0x08]; vec![0x01, 0x08, 0x02, 0x04, 0xAB]; vec![0x02, 0x88, 0x05]; vec![0x80]; vec![0x05, 0x08];
            vec![0x00]; vec![0x02, 0x88, 0x05, 0x05, 0x08]; vec![0x44, 0x4B, 0x49]; b"DKIF".to_vec(); ivf(&[&[0x01, 0x08]]);
            ivf(&[&[0x01, 0x08], &[0x01, 0x08]]); ivf(&[&[0x01, 0x08, 0x02, 0x04, 0xAB]]); ivf(&[&[0x02, 0x88, 0x05]]); ivf(&[&[0x05, 0x08]]); th; tr; tp;
        }
        let d = ivf(&[&[0x01, 0x08]]);
        assert_eq!(
            sig(&v.validate_reader(Cursor::new(d.clone())).unwrap()),
            sig(&v.validate_bytes(&d))
        );
        let big = [&[0xE8u8, 0x07][..], &[0u8; 8]].concat();
        let err = legacy_report(run_stream(
            TemporalUnitReader::with_max_unit_bytes(Cursor::new(big), 16),
            &ValidationOptions::default(),
            None,
            || false,
        ))
        .unwrap_err();
        assert!(
            matches!(
                err,
                StreamValidateError::UnitTooLarge {
                    declared: 1000,
                    cap: 16,
                    ..
                }
            ) && err.to_string().contains("1000")
        );
        assert!(
            StreamValidateError::Io(std::io::Error::other("x"))
                .to_string()
                .contains('x')
        );
    }

    #[test]
    fn evidence_caps_framing_cancellation_and_limits() {
        let two = [0x02u8, 0x88, 0x05, 0x02, 0x88, 0x05];
        let leg = Validator::new(false)
            .validate_reader(two.as_slice())
            .unwrap();
        macro_rules! ev_chk {
            ($r:expr, $mo:expr, $md:expr, $can:expr => $pat:pat, $fin:expr, $chk:expr, $mal:expr) => {{
                let ex = ev($r, $mo, $md, $can);
                assert!(
                    matches!(ex.completion, $pat)
                        && (
                            ex.coverage.finalized,
                            ex.coverage.checked_obus,
                            ex.coverage.malformed_units
                        ) == ($fin, $chk, $mal)
                );
                ex
            }};
        }
        let ex = ev_chk!(two.as_slice(), 128, 1, || false => Comp::EndOfInput, true, 2, 0);
        assert_eq!(
            (
                ex.coverage.last_checked_obu_end,
                sig(&ex.report),
                ex.counts.errors,
                ex.counts.warnings
            ),
            (
                Some(ByteOffset::new(6)),
                sig(&leg)[..1].to_vec(),
                leg.errors().count(),
                leg.warnings().count()
            )
        );
        assert!(ex.counts.errors > 1);
        let ex = ev_chk!([0x02u8, 0x88, 0x05, 0x05, 0x08].as_slice(), 128, 16, || false => Comp::MalformedInput, false, 1, 1);
        assert_eq!(ex.coverage.last_checked_obu_end, Some(ByteOffset::new(3)));
        let ex = ev_chk!(ivf(&[&[0x05, 0x08], &[0x01, 0x08]]).as_slice(), 128, 16, || false => Comp::EndOfInput, true, 1, 1);
        assert_eq!(ex.coverage.last_checked_obu_end, Some(ByteOffset::new(60)));
        let mut tw = ivf(&[&[0x01, 0x08]]);
        tw.push(0x05);
        let ex = ev_chk!(tw.as_slice(), 128, 16, || false => Comp::MalformedInput, false, 1, 1);
        let w = ex.report.warnings().next().unwrap();
        assert_eq!(
            (w.rule_id.as_str(), w.byte_offset),
            (
                "ivf/trailing-partial-frame-header",
                Some(ByteOffset::new(47))
            )
        );
        let ex = ev_chk!([&two[..], &[0xE8, 0x07]].concat().as_slice(), 128, 16, || false => Comp::InputError(StreamValidateError::UnitTooLarge { declared: 1000, cap: 16, .. }), false, 2, 0);
        assert!(ex.counts.errors > 0);
        let ex = ev_chk!(two.as_slice().chain(FailingRead), 128, 16, || false => Comp::InputError(StreamValidateError::Io(_)), false, 2, 0);
        assert!(ex.counts.errors > 0);
        for buf in [two.to_vec(), ivf(&[&[0x02, 0x88, 0x05, 0x05, 0x08]])] {
            let mut p = 0;
            let ex = ev_chk!(buf.as_slice(), 128, 16, || { p += 1; p == 3 } => Comp::Cancelled, false, 1, 0);
            assert!(ex.counts.errors > 0);
        }
        let mut p = 0;
        ev_chk!(&[][..], 1, 0, || { p += 1; p == 2 } => Comp::Cancelled, false, 0, 0);
        let ex = ev_chk!(ivf(&[&[0x02, 0x88, 0x05, 0x01, 0x08]]).as_slice(), 1, 0, || false => Comp::ObuLimit { max_obus: 1 }, false, 1, 0);
        assert!(ex.report.diagnostics.is_empty() && ex.counts.errors > 0);
        ev_chk!(ivf(&[&[0x02, 0x88, 0x05]]).as_slice(), 1, 0, || false => Comp::EndOfInput, true, 1, 0);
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
