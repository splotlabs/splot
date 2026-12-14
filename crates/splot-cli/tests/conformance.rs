// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Validates the committed conformance corpus (CONF-AVM-VALID-STREAMS).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use splot_validate::Validator;

fn collect_vectors(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_vectors(&p, out);
        } else if p
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e, "ivf" | "av2" | "obu"))
        {
            out.push(p);
        }
    }
}

#[test]
fn conformance_corpus_matches_manifest() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance")
        .canonicalize()
        .expect("conformance dir");
    let m: toml::Table =
        toml::from_str(&std::fs::read_to_string(root.join("manifest.toml")).expect("read"))
            .expect("parse");
    let vecs = m["vector"].as_array().expect("vector array");
    assert!(!vecs.is_empty());
    let (mut saw_clean, mut saw_diag, v, mut paths) =
        (false, false, Validator::new(false), BTreeSet::new());
    for entry in vecs {
        let rel = entry["path"].as_str().expect("path");
        let vp = root.join(rel);
        paths.insert(vp.clone());
        let bytes = std::fs::read(&vp).unwrap_or_else(|e| panic!("read {}: {e}", vp.display()));
        let report = v.validate_bytes(&bytes);
        let got: BTreeSet<&str> = report.errors().map(|d| d.rule_id.as_str()).collect();
        if entry["expect"].as_str() == Some("clean") {
            saw_clean = true;
            assert!(got.is_empty(), "{rel} expected clean, got {got:?}");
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
                "{rel} want {want:?}, got {got:?}"
            );
        }
    }
    assert!(saw_clean && saw_diag);
    let mut committed = Vec::new();
    collect_vectors(&root.join("vectors"), &mut committed);
    let orphans: Vec<_> = committed.iter().filter(|p| !paths.contains(*p)).collect();
    assert!(
        orphans.is_empty(),
        "committed vectors missing from manifest.toml: {orphans:?}"
    );
}
