// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AI-slop comment gate (`cargo xtask check-ai-slop`).

use std::path::Path;

use anyhow::{Result, bail};

use crate::comment_density::{
    CommentKind, GATED_SOURCE_PATHSPECS, is_generated_source, scan_comment_lines,
};
use crate::util::{display_path, read_text, tracked_files};

const BANNED_WORD_PHRASES: &[&str] = &[
    "formerly",
    "this refactor",
    "this used to",
    "used to be",
    "old behavior",
    "old behaviour",
    "not yet fixtured",
];
const BANNED_PREFIX_PHRASES: &[&str] = &["oracle fixture", "verified fixture", "pinned by fixture"];

/// Verifies no banned slop phrase appears in a tracked-source comment.
pub(crate) fn check_ai_slop(root: &Path) -> Result<()> {
    let (mut scanned, mut violations) = (0usize, Vec::new());
    for path in tracked_files(root, GATED_SOURCE_PATHSPECS, Some("rs"))? {
        let text = read_text(&path)?;
        if is_generated_source(&text) {
            continue;
        }
        scanned += 1;
        let displayed = display_path(root, &path);
        scan_comment_lines(&text, |kind, line_no, line| {
            if !matches!(kind, CommentKind::Spdx)
                && let Some(marker) = banned_marker(line)
            {
                violations.push(format!(
                    "{displayed}:{line_no}: banned comment phrase `{marker}`"
                ));
            }
        });
    }
    if violations.is_empty() {
        eprintln!("check-ai-slop: ok (0 banned comment phrases in {scanned} tracked Rust files)");
        Ok(())
    } else {
        bail!(
            "check-ai-slop: {} banned comment phrase(s); replace history/diary prose with a current invariant, a capability, or an `AV2 §` anchor:\n{}",
            violations.len(),
            violations.join("\n")
        )
    }
}

fn banned_marker(comment: &str) -> Option<&'static str> {
    let lower = comment.to_ascii_lowercase();
    if let Some(&p) = BANNED_WORD_PHRASES.iter().find(|p| {
        contains_at_word_boundary(&lower, p, |tail| {
            tail.chars()
                .next()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
        })
    }) {
        return Some(p);
    }
    if let Some(&p) = BANNED_PREFIX_PHRASES
        .iter()
        .find(|p| contains_at_word_boundary(&lower, p, |_| true))
    {
        return Some(p);
    }
    if contains_at_word_boundary(&lower, "round-", |t| {
        t.as_bytes().first().is_some_and(u8::is_ascii_digit)
    }) {
        return Some("round-<n> (development round)");
    }
    if contains_at_word_boundary(&lower, "pr", |t| {
        t.trim_start_matches(' ')
            .strip_prefix('#')
            .is_some_and(|r| {
                r.trim_start_matches(' ')
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_digit)
            })
    }) {
        return Some("PR #<n> (pull-request reference)");
    }
    None
}

fn contains_at_word_boundary(haystack: &str, needle: &str, tail_ok: impl Fn(&str) -> bool) -> bool {
    haystack.match_indices(needle).any(|(at, matched)| {
        let preceded = haystack[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_');
        !preceded && tail_ok(&haystack[at + matched.len()..])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn markers(text: &str) -> Vec<&'static str> {
        let mut found = Vec::new();
        scan_comment_lines(text, |kind, _, line| {
            if !matches!(kind, CommentKind::Spdx)
                && let Some(m) = banned_marker(line)
            {
                found.push(m);
            }
        });
        found
    }

    #[test]
    fn flags_banned_phrases_and_ignores_clean_comments_and_strings() {
        for phrase in BANNED_WORD_PHRASES.iter().chain(BANNED_PREFIX_PHRASES) {
            assert!(
                phrase.is_ascii() && *phrase == phrase.to_ascii_lowercase(),
                "{phrase}"
            );
        }
        for (src, expected) in [
            ("// formerly returned None\n", vec!["formerly"]),
            (
                "/// see round-7 F2 regression\n",
                vec!["round-<n> (development round)"],
            ),
            (
                "// tracked in PR #1234\n",
                vec!["PR #<n> (pull-request reference)"],
            ),
            ("/// this refactor preserves bytes\n", vec!["this refactor"]),
            (
                "/// admits exactly the verified fixture\n",
                vec!["verified fixture"],
            ),
            ("/// lacks oracle fixtures\n", vec!["oracle fixture"]),
            ("/// this used to work\n", vec!["this used to"]),
            ("/// the old behavior was wrong\n", vec!["old behavior"]),
            (
                "let x = compute(); // formerly returned None\n",
                vec!["formerly"],
            ),
            (
                "fn f() {} // this refactor split it\n",
                vec!["this refactor"],
            ),
            ("let x = 0; /* formerly 1 */\n", vec!["formerly"]),
            ("/* note:\nthis used to panic\n*/\n", vec!["this used to"]),
            ("let _ = /* ok */ // formerly\n", vec!["formerly"]),
        ] {
            assert_eq!(markers(src), expected, "{src}");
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
