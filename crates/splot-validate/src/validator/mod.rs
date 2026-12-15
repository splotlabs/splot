// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The AV2 bitstream validator: parse, then run the check registry.

use std::io::Read;

use splot_core::Error;
use splot_core::annexb::ObuEnvelope;
use splot_core::ivf::{IvfError, IvfWarning};
use splot_core::span::ByteOffset;

use crate::checks::{
    ParsedObuPayload, payload_parse_error_diagnostic, run_obu_checks, syntax_error_diagnostic,
};
use crate::context::ValidatorContext;
use crate::diagnostic::{Diagnostic, Severity, ValidationReport};
use crate::options::ValidationOptions;

mod streaming;
pub use streaming::StreamValidateError;
#[cfg(test)]
mod tests;

/// Limits for a streaming validation run with execution evidence.
#[derive(Debug, Clone, Copy)]
pub struct ValidationLimits {
    /// Maximum declared Annex B OBU or IVF frame size, in bytes.
    pub max_unit_bytes: usize,
    /// Maximum number of OBU envelopes to check, including across IVF records.
    pub max_obus: u64,
    /// Maximum number of findings retained in the returned report.
    pub max_diagnostics: usize,
}

/// Counts of all findings emitted during the run, including omitted findings.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DiagnosticCounts {
    /// Number of errors.
    pub errors: usize,
    /// Number of warnings.
    pub warnings: usize,
    /// Number of informational findings.
    pub info: usize,
}

/// Why streaming validation stopped.
#[derive(Debug, Default)]
#[non_exhaustive]
pub enum ValidationCompletion {
    /// The reader reached its end. Individual IVF records may have parse failures.
    #[default]
    EndOfInput,
    /// Invalid Annex B or IVF framing prevented further reads.
    MalformedInput,
    /// The cancellation callback requested a stop.
    Cancelled,
    /// The configured OBU count was reached and input remained.
    ObuLimit {
        /// Maximum number of OBU envelopes to check.
        max_obus: u64,
    },
    /// An I/O failure or declared size over the configured limit prevented further reads.
    InputError(StreamValidateError),
}

/// Observed execution of the existing OBU checks and stream finalization.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ValidationCoverage {
    /// Number of parsed envelopes passed through the validator's OBU checks.
    pub checked_obus: u64,
    /// End of the last checked OBU in absolute file bytes.
    pub last_checked_obu_end: Option<ByteOffset>,
    /// Number of framing failures, including malformed Annex B in IVF records.
    pub malformed_units: u64,
    /// Whether the validator performed stream-finalization checks.
    pub finalized: bool,
}

/// Streaming findings and execution evidence.
#[derive(Debug, Default)]
pub struct ValidationExecution {
    /// The first findings in emission order, within the requested cap.
    pub report: ValidationReport,
    /// Counts of every finding emitted before the run stopped.
    pub counts: DiagnosticCounts,
    /// Why the run stopped.
    pub completion: ValidationCompletion,
    /// OBU processing and stream-finalization evidence.
    pub coverage: ValidationCoverage,
}

/// Validates AV2 length-delimited bitstreams and produces a [`ValidationReport`].
#[derive(Debug, Clone, Copy)]
pub struct Validator {
    /// When `true`, [`Validator::is_acceptable`] treats warnings as conformance failures.
    pub strict: bool,
}

impl Validator {
    /// Creates a validator.
    #[must_use]
    pub fn new(strict: bool) -> Self {
        Self { strict }
    }
    /// Returns `true` if `report` passes under this validator's strictness.
    #[must_use]
    pub fn is_acceptable(&self, report: &ValidationReport) -> bool {
        report.is_conformant() && !(self.strict && report.warnings().next().is_some())
    }
    /// Validates `data` as raw or IVF-wrapped Annex B with default [`ValidationOptions`].
    #[must_use]
    pub fn validate_bytes(&self, data: &[u8]) -> ValidationReport {
        self.validate_bytes_with_options(data, &ValidationOptions::default())
    }
    /// Validates `data` as raw or IVF-wrapped Annex B using `options`.
    #[must_use]
    pub fn validate_bytes_with_options(
        &self,
        data: &[u8],
        options: &ValidationOptions,
    ) -> ValidationReport {
        streaming::validate_slice_with_options(data, options)
    }
    /// Validates a forward-only `Read` stream with default [`ValidationOptions`].
    ///
    /// # Errors
    /// Returns [`StreamValidateError`] for a reader I/O failure or an over-cap temporal unit.
    pub fn validate_reader<R: Read>(
        &self,
        reader: R,
    ) -> Result<ValidationReport, StreamValidateError> {
        self.validate_reader_with_options(reader, &ValidationOptions::default())
    }
    /// Validates a forward-only `Read` stream using `options`.
    ///
    /// # Errors
    /// Returns [`StreamValidateError`] for a reader I/O failure or an over-cap temporal unit.
    pub fn validate_reader_with_options<R: Read>(
        &self,
        reader: R,
        options: &ValidationOptions,
    ) -> Result<ValidationReport, StreamValidateError> {
        streaming::validate_reader_with_options(reader, options)
    }
    /// Runs streaming OBU checks and reports execution evidence under `limits`.
    pub fn validate_reader_with_evidence<R: Read>(
        &self,
        reader: R,
        options: &ValidationOptions,
        limits: ValidationLimits,
        should_cancel: impl FnMut() -> bool,
    ) -> ValidationExecution {
        streaming::validate_reader_with_evidence(reader, options, limits, should_cancel)
    }
}

const IVF_ERR_IDS: [&str; 5] = [
    "ivf/truncated-header",
    "ivf/invalid-signature",
    "ivf/invalid-header-length",
    "ivf/truncated-frame-header",
    "ivf/truncated-frame-payload",
];
const IVF_WARN_IDS: [&str; 1] = ["ivf/trailing-partial-frame-header"];

pub(super) fn parse_error_diagnostic(error: &Error) -> Diagnostic {
    syntax_error_diagnostic(error)
        .unwrap_or_else(|| payload_parse_error_diagnostic(error, "Annex B"))
}

fn ivf_diag(
    sev: Severity,
    allowed: &[&str],
    id: &'static str,
    msg: String,
    off: ByteOffset,
) -> Diagnostic {
    debug_assert!(allowed.contains(&id));
    Diagnostic::new(sev, id, msg)
        .with_spec_section("IVF")
        .with_byte_offset(off)
}
pub(super) fn ivf_error_diagnostic(e: &IvfError) -> Diagnostic {
    ivf_diag(
        Severity::Error,
        &IVF_ERR_IDS,
        e.rule_id(),
        e.to_string(),
        e.offset(),
    )
}
pub(super) fn ivf_warning_diagnostic(w: &IvfWarning) -> Diagnostic {
    ivf_diag(
        Severity::Warning,
        &IVF_WARN_IDS,
        w.rule_id(),
        w.to_string(),
        w.offset(),
    )
}

pub(super) fn process_obu(
    ctx: &mut ValidatorContext,
    obu: &ObuEnvelope<'_>,
    opt: &ValidationOptions,
    rep: &mut ValidationReport,
) {
    let mut parsed = ParsedObuPayload::parse(obu);
    ctx.observe_obu(obu, &mut parsed, opt, rep);
    run_obu_checks(obu, &parsed, rep);
}
