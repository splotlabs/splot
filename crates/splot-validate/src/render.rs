// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Render-time presentation options for a [`ValidationReport`].
//!
//! These options control only how a finished report is *displayed* — they never
//! affect which diagnostics are computed (that is the validator's job) or the
//! pass/fail decision (that is [`crate::Validator::is_acceptable`] over the full
//! report). The summary counts and the truncation arithmetic are always derived
//! from the full report, so a capped or summary-only view stays truthful.
//!
//! [`ValidationReport::render_text`] reproduces the default [`core::fmt::Display`] output
//! when given [`RenderOptions::default`] (pinned by a parity test); the CLI uses it
//! for text output and [`ValidationReport::rendered`] for JSON, so all
//! presentation logic lives in this crate rather than the thin CLI.

use core::fmt;

use serde::Serialize;

use crate::diagnostic::{Diagnostic, Severity, ValidationReport};

/// How to present a [`ValidationReport`]. The default is the full, uncapped output.
#[derive(Debug, Clone, Copy, Default)]
pub struct RenderOptions {
    /// Show at most this many diagnostics, with a truncation notice for the rest.
    /// `None` (the default) shows every diagnostic.
    pub max_diagnostics: Option<usize>,
    /// Show only the summary counts and the conformance line, no per-diagnostic
    /// lines. Takes precedence over [`RenderOptions::max_diagnostics`].
    pub summary_only: bool,
    /// The authoritative pass/fail decision (e.g. `Validator::is_acceptable`,
    /// which honors `--strict`) to report as "conformant". `None` (the default)
    /// falls back to `ValidationReport::is_conformant` (no errors), which keeps the
    /// default render byte-identical to the `Display` output. Set it so the printed
    /// conformance line and the JSON `conformant` field match the exit code under
    /// `--strict` (where a warning-only report is not acceptable).
    pub acceptable: Option<bool>,
}

/// The summary counts for a report, derived from the full diagnostic list.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ReportSummary {
    /// Number of [`crate::Severity::Error`] diagnostics.
    pub errors: usize,
    /// Number of [`crate::Severity::Warning`] diagnostics.
    pub warnings: usize,
    /// Number of [`crate::Severity::Info`] diagnostics.
    pub info: usize,
    /// The pass/fail decision: [`RenderOptions::acceptable`] when set (so it tracks
    /// the exit code under `--strict`), otherwise whether the report has no errors.
    pub conformant: bool,
}

/// Truncation metadata, present only when `--max-diagnostics` actually capped the
/// diagnostic list. Counts are computed from the full report.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Truncation {
    /// How many diagnostics are shown.
    pub shown: usize,
    /// How many diagnostics the report contains in total.
    pub total: usize,
    /// How many diagnostics were omitted (`total - shown`).
    pub omitted: usize,
}

/// A machine-readable, presentation-shaped view of a report for `--json`.
///
/// With [`RenderOptions::default`] this serializes to exactly `{"diagnostics": […]}`
/// — byte-compatible with the historical `serde_json` output of
/// [`ValidationReport`]. `summary` is present under [`RenderOptions::summary_only`]
/// and whenever `--max-diagnostics` truncated the list (so a consumer counting the
/// capped array still has the true counts); `truncation` only when capping omitted
/// some diagnostics. The `diagnostics` key is always present (empty under
/// summary-only) so naive consumers never break.
#[derive(Debug, Serialize)]
pub struct RenderedReport<'a> {
    /// Summary counts; present under summary-only or when capping truncated the list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<ReportSummary>,
    /// The (possibly capped) diagnostics; empty under summary-only.
    pub diagnostics: Vec<&'a Diagnostic>,
    /// Truncation metadata; present only when capping omitted diagnostics.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation: Option<Truncation>,
}

impl ValidationReport {
    /// Counts all diagnostics and reports conformance from the error count.
    #[must_use]
    pub fn summary(&self) -> ReportSummary {
        self.build_summary(None)
    }

    fn build_summary(&self, acceptable: Option<bool>) -> ReportSummary {
        let mut errors = 0;
        let mut warnings = 0;
        for diagnostic in &self.diagnostics {
            errors += usize::from(diagnostic.severity == Severity::Error);
            warnings += usize::from(diagnostic.severity == Severity::Warning);
        }
        ReportSummary {
            errors,
            warnings,
            info: self.diagnostics.len() - errors - warnings,
            conformant: acceptable.unwrap_or(errors == 0),
        }
    }

    /// Renders the report as text under `options`. With
    /// [`RenderOptions::default`] this equals the [`core::fmt::Display`] output. The
    /// summary line counts are always computed from the full report.
    #[must_use]
    pub fn render_text(&self, options: &RenderOptions) -> String {
        let mut out = String::with_capacity(64);
        let _ = self.fmt_text(&mut out, options);
        out
    }

    /// Streams the rendered text report directly to `out` under `options`.
    ///
    /// # Errors
    /// Returns any I/O error returned by `out`.
    pub fn write_text(
        &self,
        out: &mut impl std::io::Write,
        options: &RenderOptions,
    ) -> std::io::Result<()> {
        struct IoFmt<'a, W: std::io::Write> {
            inner: &'a mut W,
            err: Option<std::io::Error>,
        }
        impl<W: std::io::Write> fmt::Write for IoFmt<'_, W> {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                self.inner.write_all(s.as_bytes()).map_err(|error| {
                    self.err = Some(error);
                    fmt::Error
                })
            }
        }
        let mut adapter = IoFmt {
            inner: out,
            err: None,
        };
        if self.fmt_text(&mut adapter, options).is_err() {
            return Err(adapter
                .err
                .unwrap_or_else(|| std::io::Error::other("formatting validation report failed")));
        }
        Ok(())
    }

    fn fmt_text(&self, out: &mut impl fmt::Write, options: &RenderOptions) -> fmt::Result {
        if !options.summary_only {
            let cap = options.max_diagnostics.unwrap_or(self.diagnostics.len());
            for diagnostic in self.diagnostics.iter().take(cap) {
                writeln!(out, "{diagnostic}")?;
            }
            let omitted = self.diagnostics.len().saturating_sub(cap);
            if omitted > 0 {
                writeln!(
                    out,
                    "... {omitted} more diagnostic(s) not shown (--max-diagnostics {cap})"
                )?;
            }
        }
        self.write_summary(out, options.acceptable)
    }

    fn write_summary(&self, out: &mut impl fmt::Write, acceptable: Option<bool>) -> fmt::Result {
        let ReportSummary {
            errors,
            warnings,
            info,
            conformant,
        } = self.build_summary(acceptable);
        writeln!(out, "{errors} error(s), {warnings} warning(s), {info} info")?;
        if conformant {
            writeln!(out, "conformant: no errors found")
        } else {
            writeln!(out, "NOT conformant")
        }
    }

    /// Builds the machine-readable view of the report under `options`.
    #[must_use]
    pub fn rendered(&self, options: &RenderOptions) -> RenderedReport<'_> {
        if options.summary_only {
            return RenderedReport {
                summary: Some(self.build_summary(options.acceptable)),
                diagnostics: Vec::new(),
                truncation: None,
            };
        }
        let total = self.diagnostics.len();
        let cap = options.max_diagnostics.unwrap_or(total);
        let diagnostics: Vec<&Diagnostic> = self.diagnostics.iter().take(cap).collect();
        let shown = diagnostics.len();
        let truncation = (total > shown).then_some(Truncation {
            shown,
            total,
            omitted: total - shown,
        });
        let summary = truncation
            .is_some()
            .then(|| self.build_summary(options.acceptable));
        RenderedReport {
            summary,
            diagnostics,
            truncation,
        }
    }
}

impl fmt::Display for ValidationReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for diagnostic in &self.diagnostics {
            writeln!(f, "{diagnostic}")?;
        }
        self.write_summary(f, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostic::Diagnostic;
    use splot_core::span::ByteOffset;

    fn report() -> ValidationReport {
        let mut report = ValidationReport::new();
        report.push(Diagnostic::warning(
            "obu-header/test-warning",
            "first warning",
        ));
        report.push(
            Diagnostic::error("obu-header/test-error-1", "first error")
                .with_byte_offset(ByteOffset::new(3)),
        );
        report.push(Diagnostic::error("obu-header/test-error-2", "second error"));
        report
    }

    #[test]
    fn default_render_text_equals_display() {
        let report = report();
        assert_eq!(
            report.render_text(&RenderOptions::default()),
            format!("{report}")
        );
    }

    #[test]
    fn max_diagnostics_caps_and_notes_omitted() {
        let report = report();
        let opts = RenderOptions {
            max_diagnostics: Some(1),
            summary_only: false,
            acceptable: None,
        };
        let text = report.render_text(&opts);
        assert!(text.contains("obu-header/test-warning"), "{text}");
        assert!(!text.contains("obu-header/test-error-2"), "{text}");
        assert!(
            text.contains("... 2 more diagnostic(s) not shown (--max-diagnostics 1)"),
            "{text}"
        );
        assert!(text.contains("2 error(s), 1 warning(s), 0 info"), "{text}");
        assert!(text.contains("NOT conformant"), "{text}");
    }

    #[test]
    fn summary_only_omits_diagnostic_lines() {
        let report = report();
        let opts = RenderOptions {
            max_diagnostics: None,
            summary_only: true,
            acceptable: None,
        };
        let text = report.render_text(&opts);
        assert!(!text.contains("obu-header/test-error-1"), "{text}");
        assert!(!text.contains("not shown"), "{text}");
        assert!(text.contains("2 error(s), 1 warning(s), 0 info"), "{text}");
        assert!(text.contains("NOT conformant"), "{text}");
    }

    #[test]
    fn rendered_default_has_all_diagnostics_no_extras() {
        let report = report();
        let rendered = report.rendered(&RenderOptions::default());
        assert_eq!(rendered.diagnostics.len(), 3);
        assert!(rendered.summary.is_none());
        assert!(rendered.truncation.is_none());
    }

    #[test]
    fn rendered_cap_sets_truncation_from_full_report() {
        let report = report();
        let opts = RenderOptions {
            max_diagnostics: Some(2),
            summary_only: false,
            acceptable: None,
        };
        let rendered = report.rendered(&opts);
        assert_eq!(rendered.diagnostics.len(), 2);
        let truncation = rendered.truncation.expect("capped report has truncation");
        assert_eq!(truncation.shown, 2);
        assert_eq!(truncation.total, 3);
        assert_eq!(truncation.omitted, 1);
    }

    #[test]
    fn rendered_summary_only_omits_diagnostics_keeps_key() {
        let report = report();
        let opts = RenderOptions {
            max_diagnostics: Some(1),
            summary_only: true,
            acceptable: None,
        };
        let rendered = report.rendered(&opts);
        assert!(rendered.diagnostics.is_empty());
        assert!(rendered.truncation.is_none());
        let summary = rendered.summary.expect("summary-only sets summary");
        assert_eq!(summary.errors, 2);
        assert_eq!(summary.warnings, 1);
        assert!(!summary.conformant);
    }

    #[test]
    fn max_zero_omits_all_without_panicking() {
        let report = report();
        let opts = RenderOptions {
            max_diagnostics: Some(0),
            summary_only: false,
            acceptable: None,
        };
        let text = report.render_text(&opts);
        assert!(
            text.contains("... 3 more diagnostic(s) not shown (--max-diagnostics 0)"),
            "{text}"
        );
        let rendered = report.rendered(&opts);
        assert!(rendered.diagnostics.is_empty());
        assert_eq!(rendered.truncation.map(|t| t.omitted), Some(3));
    }

    #[test]
    fn acceptable_override_drives_conformance() {
        let mut report = ValidationReport::new();
        report.push(Diagnostic::warning("obu-header/test-warning", "a warning"));
        assert!(report.is_conformant());

        let strict = RenderOptions {
            max_diagnostics: None,
            summary_only: true,
            acceptable: Some(false),
        };
        let text = report.render_text(&strict);
        assert!(text.contains("NOT conformant"), "{text}");
        assert!(!report.rendered(&strict).summary.unwrap().conformant);

        let default = RenderOptions {
            summary_only: true,
            ..RenderOptions::default()
        };
        assert!(
            report
                .render_text(&default)
                .contains("conformant: no errors found")
        );
        assert!(report.rendered(&default).summary.unwrap().conformant);
    }

    #[test]
    fn capped_json_includes_full_summary() {
        let report = report();
        let opts = RenderOptions {
            max_diagnostics: Some(1),
            summary_only: false,
            acceptable: Some(false),
        };
        let rendered = report.rendered(&opts);
        assert_eq!(rendered.diagnostics.len(), 1);
        assert!(rendered.truncation.is_some());
        let summary = rendered
            .summary
            .expect("capped output carries the full summary");
        assert_eq!(summary.errors, 2);
        assert_eq!(summary.warnings, 1);
        assert!(!summary.conformant);
    }
}
