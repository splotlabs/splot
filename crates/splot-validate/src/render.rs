// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Render-time presentation options for a [`ValidationReport`].

use core::fmt;

use serde::Serialize;

use crate::diagnostic::{Diagnostic, Severity, ValidationReport};

/// How to present a [`ValidationReport`]. The default is the full, uncapped output.
#[derive(Debug, Clone, Copy, Default)]
pub struct RenderOptions {
    /// Show at most this many diagnostics, with a truncation notice for the rest.
    pub max_diagnostics: Option<usize>,
    /// Show only the summary counts and the conformance line, no per-diagnostic lines.
    pub summary_only: bool,
    /// The authoritative pass/fail decision (e.g.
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
    /// The pass/fail decision: [`RenderOptions::acceptable`] when set (so it tracks the exit code under `--strict`), otherwise whether the report has no errors.
    pub conformant: bool,
}

/// Truncation metadata, present only when `--max-diagnostics` actually capped the diagnostic list.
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

    /// Renders the report as text under `options`.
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
        struct Text<'a>(&'a ValidationReport, &'a RenderOptions);
        impl fmt::Display for Text<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt_text(f, self.1)
            }
        }
        write!(out, "{}", Text(self, options))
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
        let mut r = ValidationReport::new();
        r.push(Diagnostic::warning(
            "obu-header/test-warning",
            "first warning",
        ));
        r.push(
            Diagnostic::error("obu-header/test-error-1", "first error")
                .with_byte_offset(ByteOffset::new(3)),
        );
        r.push(Diagnostic::error("obu-header/test-error-2", "second error"));
        r
    }
    fn opts(
        max_diagnostics: Option<usize>,
        summary_only: bool,
        acceptable: Option<bool>,
    ) -> RenderOptions {
        RenderOptions {
            max_diagnostics,
            summary_only,
            acceptable,
        }
    }
    #[test]
    fn default_render_text_equals_display() {
        let r = report();
        assert_eq!(r.render_text(&RenderOptions::default()), format!("{r}"));
    }
    #[test]
    fn max_diagnostics_caps_and_notes_omitted() {
        let t = report().render_text(&opts(Some(1), false, None));
        assert!(t.contains("obu-header/test-warning") && !t.contains("obu-header/test-error-2"));
        assert!(t.contains("... 2 more diagnostic(s) not shown (--max-diagnostics 1)"));
        assert!(t.contains("2 error(s), 1 warning(s), 0 info") && t.contains("NOT conformant"));
    }
    #[test]
    fn summary_only_omits_diagnostic_lines() {
        let t = report().render_text(&opts(None, true, None));
        assert!(!t.contains("obu-header/test-error-1") && !t.contains("not shown"));
        assert!(t.contains("2 error(s), 1 warning(s), 0 info") && t.contains("NOT conformant"));
    }
    #[test]
    fn rendered_default_has_all_diagnostics_no_extras() {
        let rep = report();
        let ren = rep.rendered(&RenderOptions::default());
        assert_eq!(ren.diagnostics.len(), 3);
        assert!(ren.summary.is_none() && ren.truncation.is_none());
    }
    #[test]
    fn rendered_cap_sets_truncation_from_full_report() {
        let rep = report();
        let ren = rep.rendered(&opts(Some(2), false, None));
        let tr = ren.truncation.unwrap();
        assert_eq!(
            (ren.diagnostics.len(), tr.shown, tr.total, tr.omitted),
            (2, 2, 3, 1)
        );
    }
    #[test]
    fn rendered_summary_only_omits_diagnostics_keeps_key() {
        let rep = report();
        let ren = rep.rendered(&opts(Some(1), true, None));
        let s = ren.summary.unwrap();
        assert!(ren.diagnostics.is_empty() && ren.truncation.is_none());
        assert_eq!((s.errors, s.warnings, s.conformant), (2, 1, false));
    }
    #[test]
    fn max_zero_omits_all_without_panicking() {
        let rep = report();
        let o = opts(Some(0), false, None);
        assert!(
            rep.render_text(&o)
                .contains("... 3 more diagnostic(s) not shown (--max-diagnostics 0)")
        );
        let ren = rep.rendered(&o);
        assert!(ren.diagnostics.is_empty() && ren.truncation.map(|t| t.omitted) == Some(3));
    }
    #[test]
    fn acceptable_override_drives_conformance() {
        let mut r = ValidationReport::new();
        r.push(Diagnostic::warning("obu-header/test-warning", "a warning"));
        assert!(r.is_conformant());
        let strict = opts(None, true, Some(false));
        assert!(
            r.render_text(&strict).contains("NOT conformant")
                && !r.rendered(&strict).summary.unwrap().conformant
        );
        let def = opts(None, true, None);
        assert!(
            r.render_text(&def).contains("conformant: no errors found")
                && r.rendered(&def).summary.unwrap().conformant
        );
    }
    #[test]
    fn capped_json_includes_full_summary() {
        let rep = report();
        let ren = rep.rendered(&opts(Some(1), false, Some(false)));
        let s = ren.summary.unwrap();
        assert!(ren.diagnostics.len() == 1 && ren.truncation.is_some());
        assert_eq!((s.errors, s.warnings, s.conformant), (2, 1, false));
    }
}
