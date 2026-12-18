// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AI-slop comment gate (`cargo xtask check-ai-slop`).

use std::path::Path;

use anyhow::{Result, bail};

use crate::comment_density::{
    CommentKind, GATED_SOURCE_PATHSPECS, is_generated_source, scan_comment_lines,
};
use crate::util::{display_path, read_text, tracked_files};

const BANNED_WORDS: &[&str] = &[
    "formerly",
    "this refactor",
    "this used to",
    "used to be",
    "old behavior",
    "old behaviour",
    "not yet fixtured",
];
const BANNED_PREFIXES: &[&str] = &["oracle fixture", "verified fixture", "pinned by fixture"];

pub(crate) fn check_ai_slop(root: &Path) -> Result<()> {
    let (mut scanned, mut violations) = (0usize, Vec::new());
    for path in tracked_files(root, GATED_SOURCE_PATHSPECS, Some("rs"))? {
        let text = read_text(&path)?;
        if is_generated_source(&text) {
            continue;
        }
        scanned += 1;
        let disp = display_path(root, &path);
        scan_comment_lines(&text, |kind, line_no, line| {
            if !matches!(kind, CommentKind::Spdx)
                && let Some(m) = banned_marker(line)
            {
                violations.push(format!("{disp}:{line_no}: banned comment phrase `{m}`"));
            }
        });
    }
    if violations.is_empty() {
        eprintln!("check-ai-slop: ok (0 banned comment phrases in {scanned} tracked Rust files)");
        Ok(())
    } else {
        bail!(
            "check-ai-slop: {} banned comment phrase(s):\n{}",
            violations.len(),
            violations.join("\n")
        )
    }
}

fn banned_marker(comment: &str) -> Option<&'static str> {
    let low = comment.to_ascii_lowercase();
    let non_ident = |t: &str| {
        t.chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
    };
    BANNED_WORDS
        .iter()
        .copied()
        .find(|p| at_boundary(&low, p, non_ident))
        .or_else(|| {
            BANNED_PREFIXES
                .iter()
                .copied()
                .find(|p| at_boundary(&low, p, |_| true))
        })
        .or_else(|| {
            at_boundary(&low, "round-", |t| {
                t.as_bytes().first().is_some_and(u8::is_ascii_digit)
            })
            .then_some("round-<n> (development round)")
        })
        .or_else(|| {
            at_boundary(&low, "pr", |t| {
                t.trim_start_matches(' ')
                    .strip_prefix('#')
                    .is_some_and(|r| {
                        r.trim_start_matches(' ')
                            .as_bytes()
                            .first()
                            .is_some_and(u8::is_ascii_digit)
                    })
            })
            .then_some("PR #<n> (pull-request reference)")
        })
}

fn at_boundary(hay: &str, needle: &str, tail_ok: impl Fn(&str) -> bool) -> bool {
    hay.match_indices(needle).any(|(at, m)| {
        !hay[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
            && tail_ok(&hay[at + m.len()..])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn markers(text: &str) -> Vec<&'static str> {
        let mut found = Vec::new();
        scan_comment_lines(text, |k, _, l| {
            if !matches!(k, CommentKind::Spdx)
                && let Some(m) = banned_marker(l)
            {
                found.push(m);
            }
        });
        found
    }

    #[test]
    fn flags_banned_phrases_and_ignores_clean_comments_and_strings() {
        for p in BANNED_WORDS.iter().chain(BANNED_PREFIXES) {
            assert!(p.is_ascii() && *p == p.to_ascii_lowercase(), "{p}");
        }
        for (src, exp) in [
            ("// formerly returned None\n", "formerly"),
            (
                "/// see round-7 F2 regression\n",
                "round-<n> (development round)",
            ),
            (
                "// tracked in PR #1234\n",
                "PR #<n> (pull-request reference)",
            ),
            ("/// this refactor preserves bytes\n", "this refactor"),
            (
                "/// admits exactly the verified fixture\n",
                "verified fixture",
            ),
            ("/// lacks oracle fixtures\n", "oracle fixture"),
            ("/// this used to work\n", "this used to"),
            ("/// the old behavior was wrong\n", "old behavior"),
            ("let x = compute(); // formerly returned None\n", "formerly"),
            ("fn f() {} // this refactor split it\n", "this refactor"),
            ("let x = 0; /* formerly 1 */\n", "formerly"),
            ("/* note:\nthis used to panic\n*/\n", "this used to"),
            ("let _ = /* ok */ // formerly\n", "formerly"),
        ] {
            assert_eq!(markers(src), [exp], "{src}");
        }
        for clean in [
            "/// the previously decoded U-plane EOB\n",
            "/// positioned at the partition frontier\n",
            "/// the subset only supports DC-only blocks\n",
            "/// deferred until the borrows release\n",
            "/// a round-trip safety check\n",
            "/// caused to be slow\n",
            "/// the expr #1 operand\n",
            "let sample = \"formerly banned\";\n",
            "const P: &str = \"oracle fixture\";\n",
            "let u = \"http://oracle fixture\";\n",
            "/// the old behavioral model is fine\n",
            "/// this refactored cleanly\n",
            "let _ = /* ok */ \"formerly\";\n",
        ] {
            assert!(markers(clean).is_empty(), "{clean}");
        }
    }
}
