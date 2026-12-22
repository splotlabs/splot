// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Incremental validation of one stream (`INFRA-VALIDATE-STREAMING-READER`).

use super::{
    DiagnosticCounts, ValidationCompletion, ValidationCoverage, ValidationExecution,
    parse_error_diagnostic,
};
use crate::checks::run_obu_checks;
use crate::context::ValidatorContext;
use crate::diagnostic::{Diagnostic, Severity, ValidationReport};
use crate::options::ValidationOptions;
use splot_core::Error;
use splot_core::annexb::ObuEnvelope;
use splot_core::span::ByteOffset;
use splot_parser::{ObuFacts, Obus, Parser, UnitFacts};

/// Why a [`ValidationSession`] did not accept a unit or an OBU.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SessionError {
    /// The stream is complete. Only [`ValidationSession::reset`] starts a new one.
    #[error("the validation session is finished: reset it before the next unit")]
    Finished,
    /// The unit has malformed framing. The session has the finding and accepts the next unit.
    #[error("malformed unit: {0}")]
    Malformed(#[source] Error),
}

/// Validates one Annex B stream in parts, as the application receives them.
///
/// A call checks its OBUs at once and keeps no reference to the input. The findings, their order
/// and the coverage are those of [`Validator::validate_reader_with_evidence`] for an IVF file with
/// the same units. The stream state is independent of the unit boundaries: a rule can use OBUs
/// from many calls.
///
/// The session keeps the findings until [`Self::take_findings`] removes them. It keeps only the
/// first ones up to its limit, and [`Self::counts`] also includes the omitted ones. Remove the
/// findings after each unit to validate a stream of any length in bounded memory. The limit for
/// the size of a unit is the responsibility of the application, which owns the bytes. Without
/// temporal delimiters, the complete stream is one temporal unit.
///
/// A rule that compares an OBU with earlier ones uses at most the last 1024 applicable events,
/// for example random access points. A later violation against an older event has no finding.
/// One OBU can violate a rule with many earlier events. Its finding for the layer and the rule has
/// the first violation and the number of the others.
///
/// [`Validator::validate_reader_with_evidence`]: crate::Validator::validate_reader_with_evidence
pub struct ValidationSession {
    options: ValidationOptions,
    max_findings: usize,
    context: ValidatorContext,
    findings: ValidationReport,
    counts: DiagnosticCounts,
    coverage: ValidationCoverage,
}

impl ValidationSession {
    /// Creates a session that keeps at most `max_findings` findings at a time.
    #[must_use]
    pub fn new(options: ValidationOptions, max_findings: usize) -> Self {
        Self {
            context: ValidatorContext::with_options(&options),
            options,
            max_findings,
            findings: ValidationReport::new(),
            counts: DiagnosticCounts::default(),
            coverage: ValidationCoverage::default(),
        }
    }

    /// Checks the complete OBUs of `bytes`, whose first byte is at the position `offset` of the
    /// stream. All offsets in the findings are relative to the same origin.
    ///
    /// An offset also identifies its OBU, and the checks use that to report a violation once.
    /// Thus `offset` must not decrease, and two units must not have the same one.
    ///
    /// The end of `bytes` must be the end of an OBU. It does not have to be the end of a temporal
    /// unit: only a temporal delimiter or [`Self::finish`] ends that.
    ///
    /// # Errors
    /// Returns [`SessionError::Malformed`] after the OBUs before the malformed one are checked,
    /// and [`SessionError::Finished`] without an effect after [`Self::finish`].
    pub fn check_unit(&mut self, bytes: &[u8], offset: ByteOffset) -> Result<(), SessionError> {
        self.require_open()?;
        for obu in Obus::new(bytes, offset) {
            match obu {
                Ok(obu) => drop(self.observe(&obu)),
                Err(error) => {
                    self.record_malformed(parse_error_diagnostic(&error));
                    return Err(SessionError::Malformed(error));
                }
            }
        }
        Ok(())
    }

    /// Checks the next OBU of the stream and returns the parsed facts that the checks used.
    /// The rules of [`Self::check_unit`] for offsets apply to the offset of the OBU.
    ///
    /// # Errors
    /// Returns [`SessionError::Finished`] without an effect after [`Self::finish`].
    pub fn check_obu<'a>(&mut self, obu: &ObuEnvelope<'a>) -> Result<ObuFacts<'a>, SessionError> {
        self.require_open()?;
        Ok(self.observe(obu))
    }

    /// Runs the checks for the end of the stream and returns the facts of the last temporal unit.
    /// A second call has no effect and returns no facts.
    pub fn finish(&mut self) -> UnitFacts {
        if self.require_open().is_err() {
            return UnitFacts::default();
        }
        let known = self.findings.diagnostics.len();
        let unit = self.context.finish(&self.options, &mut self.findings);
        self.coverage.finalized = true;
        self.settle(known);
        unit
    }

    /// Starts a new stream with the same options, for example after a seek.
    ///
    /// This discards the state, the counts, the coverage and the findings without a check of the
    /// incomplete data.
    pub fn reset(&mut self) {
        *self = Self::new(core::mem::take(&mut self.options), self.max_findings);
    }

    /// Removes and returns the findings since the last call, in the order of their detection.
    pub fn take_findings(&mut self) -> Vec<Diagnostic> {
        core::mem::take(&mut self.findings.diagnostics)
    }

    /// The number of findings in the stream so far, including the omitted ones.
    pub const fn counts(&self) -> DiagnosticCounts {
        self.counts
    }

    /// The checked part of the stream so far.
    pub const fn coverage(&self) -> ValidationCoverage {
        self.coverage
    }

    const fn require_open(&self) -> Result<(), SessionError> {
        if self.coverage.finalized {
            return Err(SessionError::Finished);
        }
        Ok(())
    }

    /// The parser whose facts the checks use. It has the configuration of the stream, so that an
    /// application does not parse the stream a second time.
    pub const fn parser(&self) -> &Parser {
        &self.context.parser
    }

    pub(super) fn observe<'a>(&mut self, obu: &ObuEnvelope<'a>) -> ObuFacts<'a> {
        let known = self.findings.diagnostics.len();
        let facts = self
            .context
            .observe_obu(obu, &self.options, &mut self.findings);
        run_obu_checks(obu, &facts.payload, &mut self.findings);
        self.coverage.checked_obus += 1;
        let end = obu.offset.saturating_add(u64::from(obu.size));
        self.coverage.last_checked_obu_end = Some(end);
        self.settle(known);
        facts
    }

    pub(super) fn record_malformed(&mut self, finding: Diagnostic) {
        self.coverage.malformed_units += 1;
        let known = self.findings.diagnostics.len();
        self.findings.push(finding);
        self.settle(known);
    }

    /// Counts the findings after the first `known` ones and applies the limit.
    fn settle(&mut self, known: usize) {
        for finding in &self.findings.diagnostics[known..] {
            let count = match finding.severity {
                Severity::Error => &mut self.counts.errors,
                Severity::Warning => &mut self.counts.warnings,
                Severity::Info => &mut self.counts.info,
            };
            *count = count.saturating_add(1);
        }
        self.findings.diagnostics.truncate(self.max_findings);
    }

    pub(super) fn into_execution(self, completion: ValidationCompletion) -> ValidationExecution {
        ValidationExecution {
            report: self.findings,
            counts: self.counts,
            completion,
            coverage: self.coverage,
        }
    }
}
