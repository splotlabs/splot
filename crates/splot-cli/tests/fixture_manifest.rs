// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Checks fixture manifest outcomes against the validator (XTASK-CHECK-FIXTURES).

use std::collections::BTreeSet;
use std::path::Path;

use splot_validate::Validator;

#[test]
fn fixture_manifest_outcomes_match_validator() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .canonicalize()
        .expect("fixtures dir");
    let m: toml::Table =
        toml::from_str(&std::fs::read_to_string(root.join("MANIFEST.toml")).expect("read"))
            .expect("parse");
    let fixtures = m["fixture"].as_array().expect("fixture array");
    assert!(!fixtures.is_empty());
    let (mut saw_clean, mut saw_diag, v, mut paths) =
        (false, false, Validator::new(false), BTreeSet::new());
    for entry in fixtures {
        let (name, rel) = (
            entry["name"].as_str().expect("name"),
            entry["path"].as_str().expect("path"),
        );
        paths.insert(rel.to_owned());
        let fp = root.join(rel);
        let bytes = std::fs::read(&fp).unwrap_or_else(|e| panic!("read {}: {e}", fp.display()));
        let report = v.validate_bytes(&bytes);
        let got: BTreeSet<&str> = report.errors().map(|d| d.rule_id.as_str()).collect();
        if entry["expect"].as_str() == Some("clean") {
            saw_clean = true;
            assert!(got.is_empty(), "`{name}` expected clean, got {got:?}");
        } else {
            saw_diag = true;
            let want: BTreeSet<&str> = entry["expect"]["diagnostics"]
                .as_array()
                .expect("diagnostics")
                .iter()
                .map(|x| x.as_str().expect("id"))
                .collect();
            assert!(
                !want.is_empty() && got == want,
                "`{name}` want {want:?}, got {got:?}"
            );
        }
    }
    assert!(saw_clean && saw_diag);
    let orphans: Vec<_> = std::fs::read_dir(&root)
        .expect("read fixtures")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("av2"))
        .map(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .expect("utf8")
                .to_owned()
        })
        .filter(|n| !paths.contains(n))
        .collect();
    assert!(
        orphans.is_empty(),
        "fixtures missing from MANIFEST.toml: {orphans:?}"
    );
}
