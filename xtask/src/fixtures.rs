// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Committed fixture-manifest gate (`cargo xtask check-fixtures`).

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Result, bail};
use serde::Deserialize;

use crate::conformance::Expect;
use crate::util::{fail_if_nonempty, is_sha256_hex, load_toml, run_git, sha256_hex};

const PARSE_ERROR_RULE_ID: &str = "bitstream/parse-error";

#[derive(Debug, Deserialize)]
struct Manifest {
    #[serde(default)]
    fixture: Vec<FixtureEntry>,
}

#[derive(Debug, Deserialize)]
struct FixtureEntry {
    name: String,
    path: String,
    sha256: String,
    description: String,
    category: Category,
    expect: Expect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
enum Category {
    #[serde(rename = "valid")]
    Valid,
    #[serde(rename = "validation-error")]
    ValidationError,
    #[serde(rename = "parse-error")]
    ParseError,
}

fn validate_metadata(entry: &FixtureEntry) -> Vec<String> {
    let mut problems = Vec::new();
    let label = if entry.name.is_empty() {
        &entry.path
    } else {
        &entry.name
    };
    if entry.name.is_empty() {
        problems.push(format!(
            "fixture with path `{}` has an empty name",
            entry.path
        ));
    }
    if entry.description.trim().is_empty() {
        problems.push(format!("fixture `{label}` has an empty description"));
    }
    if entry.path.is_empty() {
        problems.push(format!("fixture `{label}` has an empty path"));
    } else if entry.path.contains('/') || entry.path.starts_with('.') {
        problems.push(format!(
            "fixture `{label}`: path `{}` must be a bare filename under tests/fixtures/ (no `/` or leading `.`)",
            entry.path
        ));
    }
    if !is_sha256_hex(&entry.sha256, true) {
        problems.push(format!(
            "fixture `{label}`: sha256 `{}` is not 64 lowercase hex chars",
            entry.sha256
        ));
    }
    if let Expect::Diagnostics { diagnostics } = &entry.expect
        && diagnostics.is_empty()
    {
        problems.push(format!(
            "fixture `{label}`: empty `diagnostics` set; use `expect = \"clean\"` instead"
        ));
    }
    let is_parse_error = matches!(
        &entry.expect,
        Expect::Diagnostics { diagnostics } if diagnostics.len() == 1 && diagnostics[0] == PARSE_ERROR_RULE_ID
    );
    match (entry.category, &entry.expect) {
        (Category::Valid, Expect::Clean(_)) => {}
        (Category::Valid, Expect::Diagnostics { .. }) => {
            problems.push(format!("fixture `{label}`: category `valid` requires `expect = \"clean\"`"));
        }
        (Category::ParseError, _) if is_parse_error => {}
        (Category::ParseError, _) => problems.push(format!(
            "fixture `{label}`: category `parse-error` requires `expect = {{ diagnostics = [\"{PARSE_ERROR_RULE_ID}\"] }}`"
        )),
        (Category::ValidationError, Expect::Diagnostics { diagnostics })
            if !diagnostics.is_empty() && !is_parse_error => {}
        (Category::ValidationError, _) => problems.push(format!(
            "fixture `{label}`: category `validation-error` requires a non-empty `diagnostics` set other than the bare `{PARSE_ERROR_RULE_ID}` set"
        )),
    }
    problems
}

/// Verifies `tests/fixtures/` against `tests/fixtures/MANIFEST.toml`.
pub(crate) fn check_fixtures(root: &Path) -> Result<()> {
    let fixtures_dir = root.join("tests/fixtures");
    let manifest_path = fixtures_dir.join("MANIFEST.toml");
    let manifest: Manifest = load_toml(&manifest_path)?;
    if manifest.fixture.is_empty() {
        bail!(
            "manifest {} has no [[fixture]] entries",
            manifest_path.display()
        );
    }
    let tracked: BTreeSet<String> = run_git(root, &["ls-files", "tests/fixtures"])?
        .lines()
        .filter_map(|l| l.trim().strip_prefix("tests/fixtures/"))
        .filter(|rel| Path::new(rel).extension().and_then(|e| e.to_str()) == Some("av2"))
        .map(str::to_owned)
        .collect();
    let (mut problems, mut seen_names, mut seen_paths) =
        (Vec::new(), BTreeSet::new(), BTreeSet::new());
    for entry in &manifest.fixture {
        problems.extend(validate_metadata(entry));
        if !entry.name.is_empty() && !seen_names.insert(entry.name.as_str()) {
            problems.push(format!("duplicate fixture name `{}`", entry.name));
        }
        if !entry.path.is_empty() && !seen_paths.insert(entry.path.as_str()) {
            problems.push(format!("duplicate fixture path `{}`", entry.path));
        }
        if !entry.path.is_empty() && !tracked.contains(&entry.path) {
            problems.push(format!(
                "fixture `{}`: path `{}` is not a git-tracked tests/fixtures/*.av2 (a local file may exist untracked — `git add` it)",
                entry.name, entry.path
            ));
            continue;
        }
        match std::fs::read(fixtures_dir.join(&entry.path)) {
            Ok(bytes) => {
                let actual = sha256_hex(&bytes);
                if actual != entry.sha256 {
                    problems.push(format!(
                        "fixture `{}` ({}): sha256 mismatch — manifest {}… on-disk {}…",
                        entry.name,
                        entry.path,
                        entry.sha256.get(..8).unwrap_or(&entry.sha256),
                        actual.get(..8).unwrap_or(&actual),
                    ));
                }
            }
            Err(_) => problems.push(format!(
                "fixture `{}`: tracked path `{}` could not be read",
                entry.name, entry.path
            )),
        }
    }
    for rel in tracked.iter().filter(|r| !seen_paths.contains(r.as_str())) {
        problems.push(format!(
            "committed fixture `{rel}` is not in MANIFEST.toml (never hash-checked)"
        ));
    }
    fail_if_nonempty(
        "",
        &problems,
        format_args!("check-fixtures: {} problem(s)", problems.len()),
    )?;
    eprintln!("check-fixtures: ok ({} fixture(s))", manifest.fixture.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::CleanTag;

    fn entry(category: Category, expect: Expect) -> FixtureEntry {
        FixtureEntry {
            name: "x".to_owned(),
            path: "x.av2".to_owned(),
            sha256: "0".repeat(64),
            description: "d".to_owned(),
            category,
            expect,
        }
    }

    fn clean() -> Expect {
        Expect::Clean(CleanTag::Clean)
    }

    fn diags(ids: &[&str]) -> Expect {
        Expect::Diagnostics {
            diagnostics: ids.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn metadata_hashes_paths_and_manifest_parsing() -> Result<()> {
        assert!(
            is_sha256_hex(&"a".repeat(64), true)
                && is_sha256_hex(&"0123456789abcdef".repeat(4), true)
        );
        for bad in ["a".repeat(63), "A".repeat(64), "g".repeat(64)] {
            assert!(!is_sha256_hex(&bad, true));
        }
        for (cat, exp) in [
            (Category::Valid, clean()),
            (Category::ParseError, diags(&["bitstream/parse-error"])),
            (
                Category::ValidationError,
                diags(&["celu/missing-output-frame-unit"]),
            ),
        ] {
            assert!(validate_metadata(&entry(cat, exp)).is_empty());
        }
        for (cat, exp) in [
            (Category::Valid, diags(&["x/y"])),
            (Category::ParseError, clean()),
            (
                Category::ParseError,
                diags(&["bitstream/parse-error", "x/y"]),
            ),
            (Category::ValidationError, diags(&["bitstream/parse-error"])),
            (Category::ValidationError, clean()),
            (Category::ValidationError, diags(&[])),
        ] {
            assert!(!validate_metadata(&entry(cat, exp)).is_empty());
        }
        for bad in ["./conformant.av2", "sub/x.av2", "../x.av2", ".hidden.av2"] {
            let mut e = entry(Category::Valid, clean());
            e.path = bad.to_owned();
            assert!(!validate_metadata(&e).is_empty(), "{bad}");
        }
        let m: Manifest = toml::from_str(
            "[[fixture]]\nname=\"a\"\npath=\"a.av2\"\nsha256=\"0000000000000000000000000000000000000000000000000000000000000000\"\ndescription=\"c\"\ncategory=\"valid\"\nexpect=\"clean\"\n\
             [[fixture]]\nname=\"b\"\npath=\"b.av2\"\nsha256=\"1111111111111111111111111111111111111111111111111111111111111111\"\ndescription=\"n\"\ncategory=\"validation-error\"\nexpect={diagnostics=[\"celu/missing-output-frame-unit\"]}\n",
        )?;
        assert_eq!(
            (m.fixture.len(), m.fixture[0].category),
            (2, Category::Valid)
        );
        assert!(matches!(
            m.fixture[0].expect,
            Expect::Clean(CleanTag::Clean)
        ));
        Ok(())
    }
}
