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
    /// The authoritative pass/fail decision.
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
    /// Whether the report passes under [`RenderOptions::acceptable`] or error-free status.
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
        let (mut errors, mut warnings) = (0, 0);
        for d in &self.diagnostics {
            errors += usize::from(d.severity == Severity::Error);
            warnings += usize::from(d.severity == Severity::Warning);
        }
        ReportSummary {
            errors,
            warnings,
            info: self.diagnostics.len() - errors - warnings,
            conformant: acceptable.unwrap_or(errors == 0),
        }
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
            for d in self.diagnostics.iter().take(cap) {
                writeln!(out, "{d}")?;
            }
            let omitted = self.diagnostics.len().saturating_sub(cap);
            if omitted > 0 {
                writeln!(
                    out,
                    "... {omitted} more diagnostic(s) not shown (--max-diagnostics {cap})"
                )?;
            }
        }
        let s = self.build_summary(options.acceptable);
        writeln!(
            out,
            "{} error(s), {} warning(s), {} info",
            s.errors, s.warnings, s.info
        )?;
        writeln!(
            out,
            "{}",
            if s.conformant {
                "conformant: no errors found"
            } else {
                "NOT conformant"
            }
        )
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
        RenderedReport {
            summary: truncation
                .is_some()
                .then(|| self.build_summary(options.acceptable)),
            diagnostics,
            truncation,
        }
    }
}

impl fmt::Display for ValidationReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fmt_text(f, &RenderOptions::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostic::Diagnostic;
    use splot_core::span::ByteOffset;

    #[test]
    fn text_and_json_render_modes() {
        let mut rep = ValidationReport::new();
        rep.push(Diagnostic::warning(
            "obu-header/test-warning",
            "first warning",
        ));
        rep.push(
            Diagnostic::error("obu-header/test-error-1", "first error")
                .with_byte_offset(ByteOffset::new(3)),
        );
        rep.push(Diagnostic::error("obu-header/test-error-2", "second error"));
        let text = |r: &ValidationReport, o: &RenderOptions| {
            let mut b = Vec::new();
            r.write_text(&mut b, o).unwrap();
            String::from_utf8(b).unwrap()
        };
        let opts = |max_diagnostics, summary_only, acceptable| RenderOptions {
            max_diagnostics,
            summary_only,
            acceptable,
        };
        assert_eq!(text(&rep, &RenderOptions::default()), format!("{rep}"));
        let t1 = text(&rep, &opts(Some(1), false, None));
        assert!(
            t1.contains("obu-header/test-warning")
                && !t1.contains("obu-header/test-error-2")
                && t1.contains("... 2 more diagnostic(s) not shown (--max-diagnostics 1)")
                && t1.contains("2 error(s), 1 warning(s), 0 info")
                && t1.contains("NOT conformant")
        );
        let ts = text(&rep, &opts(None, true, None));
        assert!(
            !ts.contains("obu-header/test-error-1")
                && !ts.contains("not shown")
                && ts.contains("NOT conformant")
        );
        let r0 = rep.rendered(&RenderOptions::default());
        assert!(r0.diagnostics.len() == 3 && r0.summary.is_none() && r0.truncation.is_none());
        let r2 = rep.rendered(&opts(Some(2), false, None));
        let tr = r2.truncation.unwrap();
        assert_eq!(
            (r2.diagnostics.len(), tr.shown, tr.total, tr.omitted),
            (2, 2, 3, 1)
        );
        let rs = rep.rendered(&opts(Some(1), true, None));
        let s = rs.summary.unwrap();
        assert!(
            rs.diagnostics.is_empty()
                && rs.truncation.is_none()
                && (s.errors, s.warnings, s.conformant) == (2, 1, false)
        );
        let o0 = opts(Some(0), false, None);
        let rz = rep.rendered(&o0);
        assert!(
            text(&rep, &o0).contains("... 3 more diagnostic(s) not shown (--max-diagnostics 0)")
                && rz.diagnostics.is_empty()
                && rz.truncation.map(|t| t.omitted) == Some(3)
        );
        let rc = rep.rendered(&opts(Some(1), false, Some(false)));
        let sc = rc.summary.unwrap();
        assert!(
            rc.diagnostics.len() == 1
                && rc.truncation.is_some()
                && (sc.errors, sc.warnings, sc.conformant) == (2, 1, false)
        );
        let mut w = ValidationReport::new();
        w.push(Diagnostic::warning("obu-header/test-warning", "a warning"));
        assert!(w.is_conformant() && w.summary().warnings == 1);
        let (strict, def) = (opts(None, true, Some(false)), opts(None, true, None));
        assert!(
            text(&w, &strict).contains("NOT conformant")
                && !w.rendered(&strict).summary.unwrap().conformant
        );
        assert!(
            text(&w, &def).contains("conformant: no errors found")
                && w.rendered(&def).summary.unwrap().conformant
        );
    }
}
