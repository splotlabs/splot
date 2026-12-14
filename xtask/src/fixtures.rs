// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Committed fixture-manifest gate (`cargo xtask check-fixtures`).

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Result, bail};
use serde::Deserialize;

use crate::conformance::Expect;
use crate::util::{fail_if_nonempty, is_sha256_hex, load_toml, run_git, sha256_hex};

const PARSE_ERR: &str = "bitstream/parse-error";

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
#[serde(rename_all = "kebab-case")]
enum Category {
    Valid,
    ValidationError,
    ParseError,
}

fn validate_metadata(e: &FixtureEntry) -> Vec<String> {
    let (mut p, lbl) = (
        Vec::new(),
        if e.name.is_empty() { &e.path } else { &e.name },
    );
    if e.name.is_empty() {
        p.push(format!("fixture `{}` has empty name", e.path));
    }
    if e.description.trim().is_empty() {
        p.push(format!("fixture `{lbl}` has empty description"));
    }
    if e.path.is_empty() || e.path.contains('/') || e.path.starts_with('.') {
        p.push(format!(
            "fixture `{lbl}`: path `{}` must be a bare filename under tests/fixtures/",
            e.path
        ));
    }
    if !is_sha256_hex(&e.sha256, true) {
        p.push(format!("fixture `{lbl}`: bad sha256 `{}`", e.sha256));
    }
    if let Expect::Diagnostics { diagnostics } = &e.expect
        && diagnostics.is_empty()
    {
        p.push(format!("fixture `{lbl}`: empty `diagnostics` set"));
    }
    let is_parse = matches!(&e.expect, Expect::Diagnostics { diagnostics } if diagnostics.len() == 1 && diagnostics[0] == PARSE_ERR);
    match (e.category, &e.expect) {
        (Category::Valid, Expect::Clean(_)) => {}
        (Category::Valid, _) => p.push(format!(
            "fixture `{lbl}`: `valid` requires `expect = \"clean\"`"
        )),
        (Category::ParseError, _) if is_parse => {}
        (Category::ParseError, _) => p.push(format!(
            "fixture `{lbl}`: `parse-error` requires `[\"{PARSE_ERR}\"]`"
        )),
        (Category::ValidationError, Expect::Diagnostics { diagnostics })
            if !diagnostics.is_empty() && !is_parse => {}
        (Category::ValidationError, _) => p.push(format!(
            "fixture `{lbl}`: `validation-error` requires non-parse diagnostics"
        )),
    }
    p
}

pub(crate) fn check_fixtures(root: &Path) -> Result<()> {
    let dir = root.join("tests/fixtures");
    let mp = dir.join("MANIFEST.toml");
    let m: Manifest = load_toml(&mp)?;
    if m.fixture.is_empty() {
        bail!("manifest {} has no [[fixture]] entries", mp.display());
    }
    let tracked: BTreeSet<String> = run_git(root, &["ls-files", "tests/fixtures"])?
        .lines()
        .filter_map(|l| l.trim().strip_prefix("tests/fixtures/"))
        .filter(|rel| Path::new(rel).extension().and_then(|e| e.to_str()) == Some("av2"))
        .map(str::to_owned)
        .collect();
    let (mut probs, mut names, mut paths) = (Vec::new(), BTreeSet::new(), BTreeSet::new());
    for e in &m.fixture {
        probs.extend(validate_metadata(e));
        if !e.name.is_empty() && !names.insert(e.name.as_str()) {
            probs.push(format!("duplicate fixture name `{}`", e.name));
        }
        if !e.path.is_empty() && !paths.insert(e.path.as_str()) {
            probs.push(format!("duplicate fixture path `{}`", e.path));
        }
        if !e.path.is_empty() && !tracked.contains(&e.path) {
            probs.push(format!(
                "fixture `{}`: path `{}` is not git-tracked",
                e.name, e.path
            ));
            continue;
        }
        match std::fs::read(dir.join(&e.path)) {
            Ok(bytes) if sha256_hex(&bytes) != e.sha256 => probs.push(format!(
                "fixture `{}` ({}): sha256 mismatch",
                e.name, e.path
            )),
            Ok(_) => {}
            Err(_) => probs.push(format!("fixture `{}`: could not read `{}`", e.name, e.path)),
        }
    }
    for rel in tracked.iter().filter(|r| !paths.contains(r.as_str())) {
        probs.push(format!(
            "committed fixture `{rel}` missing from MANIFEST.toml"
        ));
    }
    fail_if_nonempty(
        "",
        &probs,
        format_args!("check-fixtures: {} problem(s)", probs.len()),
    )?;
    eprintln!("check-fixtures: ok ({} fixture(s))", m.fixture.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::CleanTag;

    fn entry(category: Category, expect: Expect) -> FixtureEntry {
        FixtureEntry {
            name: "x".into(),
            path: "x.av2".into(),
            sha256: "0".repeat(64),
            description: "d".into(),
            category,
            expect,
        }
    }
    fn diags(ids: &[&str]) -> Expect {
        Expect::Diagnostics {
            diagnostics: ids.iter().map(|&s| s.into()).collect(),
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
        let clean = || Expect::Clean(CleanTag::Clean);
        for (cat, exp) in [
            (Category::Valid, clean()),
            (Category::ParseError, diags(&[PARSE_ERR])),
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
            (Category::ParseError, diags(&[PARSE_ERR, "x/y"])),
            (Category::ValidationError, diags(&[PARSE_ERR])),
            (Category::ValidationError, clean()),
            (Category::ValidationError, diags(&[])),
        ] {
            assert!(!validate_metadata(&entry(cat, exp)).is_empty());
        }
        for bad in ["./conformant.av2", "sub/x.av2", "../x.av2", ".hidden.av2"] {
            let mut e = entry(Category::Valid, clean());
            e.path = bad.into();
            assert!(!validate_metadata(&e).is_empty(), "{bad}");
        }
        let m: Manifest = toml::from_str(
            "[[fixture]]\nname=\"a\"\npath=\"a.av2\"\nsha256=\"0000000000000000000000000000000000000000000000000000000000000000\"\ndescription=\"c\"\ncategory=\"valid\"\nexpect=\"clean\"\n[[fixture]]\nname=\"b\"\npath=\"b.av2\"\nsha256=\"1111111111111111111111111111111111111111111111111111111111111111\"\ndescription=\"n\"\ncategory=\"validation-error\"\nexpect={diagnostics=[\"celu/missing-output-frame-unit\"]}\n",
        )?;
        assert!(m.fixture.len() == 2 && m.fixture[0].category == Category::Valid);
        assert!(matches!(
            m.fixture[0].expect,
            Expect::Clean(CleanTag::Clean)
        ));
        Ok(())
    }
}
