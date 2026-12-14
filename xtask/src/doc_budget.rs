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

pub(crate) fn check_doc_budget(root: &Path) -> Result<()> {
    let budget: Budget = load_toml(&root.join(BUDGET_PATH))?;
    let entries: Vec<(String, usize)> = tracked_files(root, &["*.md"], None)?
        .into_iter()
        .map(|p| Ok((rel_slash_path(root, &p), read_text(&p)?.lines().count())))
        .collect::<Result<_>>()?;
    let (files, lines, largest, problems) = evaluate_doc_budget(&budget, &entries);
    if problems.is_empty() {
        eprintln!("check-doc-budget: ok ({files} manual markdown file(s), {lines} line(s))");
        return Ok(());
    }
    for p in &problems {
        eprintln!("error: {p}");
    }
    if !largest.is_empty() {
        eprintln!("largest counted manual docs:");
        for (path, n) in &largest {
            eprintln!("{n:6} {path}");
        }
    }
    bail!("check-doc-budget: documentation budget failed")
}

fn evaluate_doc_budget(
    b: &Budget,
    entries: &[(String, usize)],
) -> (usize, usize, Vec<(String, usize)>, Vec<String>) {
    let (mut manual, mut probs) = (Vec::new(), Vec::new());
    for (path, n) in entries {
        if matches_any(&b.generated_status_docs, path) {
            probs.push(format!(
                "{path} is generated status markdown; generate it on demand instead"
            ));
        }
        if matches_any(&b.banned_paths, path) {
            probs.push(format!("{path} matches a banned documentation path"));
        }
        if matches_any(&b.exclude, path) {
            continue;
        }
        manual.push((path.clone(), *n));
        if !b.allowed_manual_docs.is_empty() && !matches_any(&b.allowed_manual_docs, path) {
            probs.push(format!(
                "{path} is counted manual markdown but is not in allowed_manual_docs"
            ));
        }
    }
    let (files, lines): (usize, usize) = (manual.len(), manual.iter().map(|(_, n)| *n).sum());
    if files > b.max_manual_markdown_files {
        probs.push(format!(
            "{files} manual markdown files exceed the budget of {}",
            b.max_manual_markdown_files
        ));
    }
    if lines > b.max_manual_markdown_lines {
        probs.push(format!(
            "{lines} manual markdown lines exceed the budget of {}",
            b.max_manual_markdown_lines
        ));
    }
    manual.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    manual.truncate(10);
    (files, lines, manual, probs)
}

fn matches_any(patterns: &[String], path: &str) -> bool {
    patterns.iter().any(|p| matches_pattern(p, path))
}

fn matches_pattern(pattern: &str, path: &str) -> bool {
    let (pat, p) = (
        pattern.replace('\\', "/").to_ascii_lowercase(),
        path.replace('\\', "/").to_ascii_lowercase(),
    );
    let base = p.rsplit('/').next().unwrap_or(&p);
    if let Some(pfx) = pat.strip_suffix("/**") {
        let pfx = pfx.trim_end_matches('/');
        return p == pfx || p.starts_with(&format!("{pfx}/"));
    }
    if let Some(pfx) = pat.strip_suffix('*')
        && !pfx.contains('*')
    {
        return p.starts_with(pfx) || base.starts_with(pfx);
    }
    if let Some((pfx, rest)) = pat.split_once("**/*")
        && let Some(m) = rest.strip_suffix("*.md")
    {
        return p.starts_with(pfx) && base.contains(m);
    }
    if let Some((pfx, sfx)) = pat.split_once('*')
        && !sfx.contains('*')
    {
        return (p.starts_with(pfx) && p.ends_with(sfx))
            || (base.starts_with(pfx) && base.ends_with(sfx));
    }
    p == pat
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_exclusions_rejections_and_globs() {
        let s = |xs: &[&str]| xs.iter().map(|&x| x.to_owned()).collect();
        let e = |xs: &[(&str, usize)]| {
            xs.iter()
                .map(|&(p, n)| (p.to_owned(), n))
                .collect::<Vec<_>>()
        };
        let b = Budget {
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
        };
        assert!(
            matches_any(&b.exclude, "docs/spec/av2/1.0.0/index.md")
                && matches_any(&b.exclude, "LICENSE.md")
        );
        assert!(
            !matches_any(&b.exclude, "openspec/specs/process/spec.md")
                && matches_any(&b.banned_paths, "openspec/specs/process/spec.md")
        );
        let over = evaluate_doc_budget(
            &b,
            &e(&[
                ("README.md", 4),
                ("docs/README.md", 4),
                ("docs/EXTRA.md", 1),
            ]),
        )
        .3;
        for n in [
            "not in allowed_manual_docs",
            "manual markdown files exceed",
            "manual markdown lines exceed",
        ] {
            assert!(over.iter().any(|p| p.contains(n)), "{n}");
        }
        let banned = evaluate_doc_budget(
            &b,
            &e(&[
                ("docs/FEATURE-STATUS.md", 4),
                ("docs/ROADMAP.md", 4),
                ("docs/archive/old.md", 4),
                (".codex/skills/splot-doc-audit/SKILL.md", 4),
                ("openspec/changes/archive/old/proposal.md", 4),
            ]),
        )
        .3;
        assert!(
            banned.len() >= 5
                && banned
                    .iter()
                    .any(|p| p.contains("generated status markdown"))
        );
        assert!(
            banned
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
