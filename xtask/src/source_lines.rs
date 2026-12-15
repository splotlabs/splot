// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Source-file size budget check.

use std::path::Path;

use anyhow::{Result, bail};

use crate::util::{read_text, rel_slash_path, tracked_files};

const SOFT_LIMIT: usize = 1_000;
const HARD_LIMIT: usize = 2_500;

pub(crate) fn check_source_lines(root: &Path) -> Result<()> {
    let counts: Vec<(String, usize)> = tracked_files(root, &["*.rs"], Some("rs"))?
        .into_iter()
        .map(|p| Ok((rel_slash_path(root, &p), read_text(&p)?.lines().count())))
        .collect::<Result<_>>()?;
    let (soft, hard) = evaluate_source_lines(&counts);
    for (p, n) in &soft {
        eprintln!("source-line advisory: {p} has {n} line(s), above {SOFT_LIMIT}");
    }
    for (p, n) in &hard {
        eprintln!("source-line hard violation: {p} has {n} line(s), above {HARD_LIMIT}");
    }
    if !hard.is_empty() {
        bail!("check-source-lines: {} hard violation(s)", hard.len());
    }
    eprintln!(
        "check-source-lines: ok ({} file(s), {} advisory warning(s))",
        counts.len(),
        soft.len()
    );
    Ok(())
}

type FileCounts = Vec<(String, usize)>;

fn evaluate_source_lines(files: &[(String, usize)]) -> (FileCounts, FileCounts) {
    let (mut soft, mut hard) = (Vec::new(), Vec::new());
    for (path, lines) in files {
        let entry = (path.replace('\\', "/"), *lines);
        if *lines > SOFT_LIMIT {
            soft.push(entry.clone());
        }
        if *lines > HARD_LIMIT {
            hard.push(entry);
        }
    }
    soft.sort_by(|a, b| a.0.cmp(&b.0));
    hard.sort_by(|a, b| a.0.cmp(&b.0));
    (soft, hard)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_inclusive_soft_and_hard_limits_with_normalized_paths() {
        let (s, h) = evaluate_source_lines(&[("src/lib.rs".into(), SOFT_LIMIT + 1)]);
        assert!(s == [("src/lib.rs".into(), 1_001)] && h.is_empty());
        assert_eq!(
            evaluate_source_lines(&[("src/lib.rs".into(), HARD_LIMIT + 1)]).1,
            [("src/lib.rs".into(), 2_501)]
        );
        let (s, h) = evaluate_source_lines(&[
            ("src/soft.rs".into(), SOFT_LIMIT),
            (r"src\hard.rs".into(), HARD_LIMIT),
        ]);
        assert!(s == [("src/hard.rs".into(), HARD_LIMIT)] && h.is_empty());
    }
}
