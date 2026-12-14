// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Source-file size budget check.

use std::path::Path;

use anyhow::{Result, bail};

use crate::util::{read_text, rel_slash_path, tracked_files};

const SOFT_LINE_LIMIT: usize = 1_000;
const HARD_LINE_LIMIT: usize = 2_500;

#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceFileLineCount {
    path: String,
    lines: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SourceLineReport {
    soft_warnings: Vec<SourceFileLineCount>,
    hard_violations: Vec<SourceFileLineCount>,
}

/// Checks Rust source files against the source-line budget.
pub(crate) fn check_source_lines(root: &Path) -> Result<()> {
    let counts: Vec<SourceFileLineCount> = tracked_files(root, &["*.rs"], Some("rs"))?
        .into_iter()
        .map(|path| {
            Ok(SourceFileLineCount {
                path: rel_slash_path(root, &path),
                lines: read_text(&path)?.lines().count(),
            })
        })
        .collect::<Result<_>>()?;
    let report = evaluate_source_lines(&counts);
    for w in &report.soft_warnings {
        eprintln!(
            "source-line advisory: {} has {} line(s), above soft limit {SOFT_LINE_LIMIT}",
            w.path, w.lines
        );
    }
    for v in &report.hard_violations {
        eprintln!(
            "source-line hard violation: {} has {} line(s), above hard cap {HARD_LINE_LIMIT}",
            v.path, v.lines
        );
    }
    if !report.hard_violations.is_empty() {
        bail!(
            "check-source-lines: {} hard violation(s)",
            report.hard_violations.len()
        );
    }
    eprintln!(
        "check-source-lines: ok ({} file(s), {} advisory warning(s))",
        counts.len(),
        report.soft_warnings.len()
    );
    Ok(())
}

fn evaluate_source_lines(files: &[SourceFileLineCount]) -> SourceLineReport {
    let mut report = SourceLineReport::default();
    for file in files {
        let entry = SourceFileLineCount {
            path: file.path.replace('\\', "/"),
            lines: file.lines,
        };
        if entry.lines > SOFT_LINE_LIMIT {
            report.soft_warnings.push(entry.clone());
        }
        if entry.lines > HARD_LINE_LIMIT {
            report.hard_violations.push(entry);
        }
    }
    report.soft_warnings.sort_by(|a, b| a.path.cmp(&b.path));
    report.hard_violations.sort_by(|a, b| a.path.cmp(&b.path));
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, lines: usize) -> SourceFileLineCount {
        SourceFileLineCount {
            path: path.to_owned(),
            lines,
        }
    }

    #[test]
    fn enforces_inclusive_soft_and_hard_limits_with_normalized_paths() {
        let soft = evaluate_source_lines(&[file("src/lib.rs", SOFT_LINE_LIMIT + 1)]);
        assert_eq!(soft.soft_warnings, [file("src/lib.rs", 1_001)]);
        assert!(soft.hard_violations.is_empty());
        let hard = evaluate_source_lines(&[file("src/lib.rs", HARD_LINE_LIMIT + 1)]);
        assert_eq!(hard.hard_violations, [file("src/lib.rs", 2_501)]);
        let eq = evaluate_source_lines(&[
            file("src/soft.rs", SOFT_LINE_LIMIT),
            file(r"src\hard.rs", HARD_LINE_LIMIT),
        ]);
        assert_eq!(eq.soft_warnings, [file("src/hard.rs", HARD_LINE_LIMIT)]);
        assert!(eq.hard_violations.is_empty());
    }
}
