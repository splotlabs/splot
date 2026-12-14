// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Manual documentation budget gate (`cargo xtask check-doc-budget`).

use std::path::Path;

use anyhow::{Result, bail};
use serde::Deserialize;

use crate::util::{load_toml, read_text, rel_slash_path, tracked_files};

const BUDGET_PATH: &str = "tools/docs/budget.toml";

#[derive(Debug, Deserialize)]
struct Budget {
    max_manual_markdown_files: usize,
    max_manual_markdown_lines: usize,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    allowed_manual_docs: Vec<String>,
    #[serde(default)]
    banned_paths: Vec<String>,
    #[serde(default)]
    generated_status_docs: Vec<String>,
}

#[derive(Debug, Clone)]
struct MarkdownEntry {
    path: String,
    lines: usize,
}

struct BudgetReport {
    manual_files: usize,
    manual_lines: usize,
    largest: Vec<MarkdownEntry>,
    problems: Vec<String>,
}

/// Verifies committed manual markdown stays within the documentation budget.
pub(crate) fn check_doc_budget(root: &Path) -> Result<()> {
    let budget: Budget = load_toml(&root.join(BUDGET_PATH))?;
    let entries: Vec<MarkdownEntry> = tracked_files(root, &["*.md"], None)?
        .into_iter()
        .map(|path| {
            let text = read_text(&path)?;
            Ok(MarkdownEntry {
                path: rel_slash_path(root, &path),
                lines: text.lines().count(),
            })
        })
        .collect::<Result<_>>()?;
    let report = evaluate_doc_budget(&budget, &entries);
    if report.problems.is_empty() {
        eprintln!(
            "check-doc-budget: ok ({} manual markdown file(s), {} line(s))",
            report.manual_files, report.manual_lines
        );
        return Ok(());
    }
    for problem in &report.problems {
        eprintln!("error: {problem}");
    }
    if !report.largest.is_empty() {
        eprintln!("largest counted manual docs:");
        for entry in &report.largest {
            eprintln!("{:6} {}", entry.lines, entry.path);
        }
    }
    bail!("check-doc-budget: documentation budget failed")
}

fn evaluate_doc_budget(budget: &Budget, entries: &[MarkdownEntry]) -> BudgetReport {
    let (mut manual, mut problems) = (Vec::new(), Vec::new());
    for entry in entries {
        if matches_any(&budget.generated_status_docs, &entry.path) {
            problems.push(format!(
                "{} is generated status markdown; generate it on demand instead",
                entry.path
            ));
        }
        if matches_any(&budget.banned_paths, &entry.path) {
            problems.push(format!(
                "{} matches a banned documentation path",
                entry.path
            ));
        }
        if matches_any(&budget.exclude, &entry.path) {
            continue;
        }
        manual.push(entry.clone());
        if !budget.allowed_manual_docs.is_empty()
            && !matches_any(&budget.allowed_manual_docs, &entry.path)
        {
            problems.push(format!(
                "{} is counted manual markdown but is not in allowed_manual_docs",
                entry.path
            ));
        }
    }
    let manual_files = manual.len();
    let manual_lines: usize = manual.iter().map(|e| e.lines).sum();
    if manual_files > budget.max_manual_markdown_files {
        problems.push(format!(
            "{manual_files} manual markdown files exceed the budget of {}",
            budget.max_manual_markdown_files
        ));
    }
    if manual_lines > budget.max_manual_markdown_lines {
        problems.push(format!(
            "{manual_lines} manual markdown lines exceed the budget of {}",
            budget.max_manual_markdown_lines
        ));
    }
    manual.sort_by(|a, b| b.lines.cmp(&a.lines).then_with(|| a.path.cmp(&b.path)));
    manual.truncate(10);
    BudgetReport {
        manual_files,
        manual_lines,
        largest: manual,
        problems,
    }
}

fn matches_any(patterns: &[String], path: &str) -> bool {
    patterns.iter().any(|p| matches_pattern(p, path))
}

fn matches_pattern(pattern: &str, path: &str) -> bool {
    let pattern = pattern.replace('\\', "/").to_ascii_lowercase();
    let path = path.replace('\\', "/").to_ascii_lowercase();
    let basename = path.rsplit('/').next().unwrap_or(&path);
    if let Some(prefix) = pattern.strip_suffix("/**") {
        let prefix = prefix.trim_end_matches('/');
        return path == prefix || path.starts_with(&format!("{prefix}/"));
    }
    if let Some(prefix) = pattern.strip_suffix('*')
        && !prefix.contains('*')
    {
        return path.starts_with(prefix) || basename.starts_with(prefix);
    }
    if let Some((prefix, rest)) = pattern.split_once("**/*")
        && let Some(marker) = rest.strip_suffix("*.md")
    {
        return path.starts_with(prefix) && basename.contains(marker);
    }
    if let Some((prefix, suffix)) = pattern.split_once('*')
        && !suffix.contains('*')
    {
        return (path.starts_with(prefix) && path.ends_with(suffix))
            || (basename.starts_with(prefix) && basename.ends_with(suffix));
    }
    path == pattern
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget() -> Budget {
        let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_owned()).collect();
        Budget {
            max_manual_markdown_files: 2,
            max_manual_markdown_lines: 8,
            exclude: s(&["docs/spec/av2/1.0.0/**", "LICENSE*"]),
            allowed_manual_docs: s(&["README.md", "docs/README.md"]),
            banned_paths: s(&[
                ".codex/skills/**",
                "docs/archive/**",
                "openspec/changes/archive/**",
                "openspec/**",
                "docs/**/*roadmap*.md",
            ]),
            generated_status_docs: s(&["docs/feature-status.md"]),
        }
    }

    fn entry(path: &str, lines: usize) -> MarkdownEntry {
        MarkdownEntry {
            path: path.to_owned(),
            lines,
        }
    }

    #[test]
    fn budget_exclusions_rejections_and_globs() {
        let b = budget();
        assert!(matches_any(&b.exclude, "docs/spec/av2/1.0.0/index.md"));
        assert!(matches_any(&b.exclude, "LICENSE.md"));
        assert!(!matches_any(&b.exclude, "openspec/specs/process/spec.md"));
        assert!(matches_any(
            &b.banned_paths,
            "openspec/specs/process/spec.md"
        ));

        let over = evaluate_doc_budget(
            &b,
            &[
                entry("README.md", 4),
                entry("docs/README.md", 4),
                entry("docs/EXTRA.md", 1),
            ],
        );
        for needle in [
            "not in allowed_manual_docs",
            "manual markdown files exceed",
            "manual markdown lines exceed",
        ] {
            assert!(over.problems.iter().any(|p| p.contains(needle)), "{needle}");
        }

        let banned = evaluate_doc_budget(
            &b,
            &[
                entry("docs/FEATURE-STATUS.md", 4),
                entry("docs/ROADMAP.md", 4),
                entry("docs/archive/old.md", 4),
                entry(".codex/skills/splot-doc-audit/SKILL.md", 4),
                entry("openspec/changes/archive/old/proposal.md", 4),
            ],
        );
        assert!(banned.problems.len() >= 5);
        assert!(
            banned
                .problems
                .iter()
                .any(|p| p.contains("generated status markdown"))
        );
        assert!(
            banned
                .problems
                .iter()
                .filter(|p| p.contains("banned documentation path"))
                .count()
                >= 4
        );

        for (pat, path, want) in [
            (
                "docs/spec/av2/1.0.0/**",
                "docs/spec/av2/1.0.0/index.md",
                true,
            ),
            ("LICENSE*", "LICENSE.md", true),
            ("docs/**/*roadmap*.md", "docs/ROADMAP.md", true),
            ("docs/archive/**", "docs/archive/a.md", true),
            (
                "openspec/changes/archive/**",
                "openspec/changes/archive/old/proposal.md",
                true,
            ),
            (
                ".codex/skills/**",
                ".codex/skills/splot-doc-audit/SKILL.md",
                true,
            ),
            ("docs/archive/**", "docs/ARCHITECTURE.md", false),
        ] {
            assert_eq!(matches_pattern(pat, path), want, "{pat} vs {path}");
        }
    }
}
