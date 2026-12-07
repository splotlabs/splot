// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Validates the committed conformance corpus (CONF-AVM-VALID-STREAMS).

#![expect(clippy::expect_used)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use splot_validate::Validator;

#[derive(Debug, Deserialize)]
struct Manifest {
    #[serde(default)]
    vector: Vec<VectorEntry>,
}

#[derive(Debug, Deserialize)]
struct VectorEntry {
    path: String,
    #[expect(dead_code)]
    description: String,
    expect: Expect,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Expect {
    Clean(CleanTag),
    Diagnostics { diagnostics: Vec<String> },
}

#[derive(Debug, Deserialize)]
enum CleanTag {
    #[serde(rename = "clean")]
    Clean,
}

fn conformance_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance")
        .canonicalize()
        .expect("tests/conformance/ exists")
}

#[test]
fn conformance_corpus_matches_manifest() {
    let root = conformance_root();
    let manifest_path = root.join("manifest.toml");
    let manifest_text = std::fs::read_to_string(&manifest_path).expect("read manifest.toml");
    let manifest: Manifest = toml::from_str(&manifest_text).expect("parse manifest.toml");
    assert!(
        !manifest.vector.is_empty(),
        "manifest {} has no [[vector]] entries",
        manifest_path.display()
    );
    let mut saw_clean = false;
    let mut saw_diagnostics = false;
    let validator = Validator::new(false);
    let mut manifest_paths: BTreeSet<PathBuf> = BTreeSet::new();
    for entry in &manifest.vector {
        let vector_path = root.join(&entry.path);
        manifest_paths.insert(vector_path.clone());
        let read_msg = format!("read committed vector {}", vector_path.display());
        let bytes = std::fs::read(&vector_path).expect(&read_msg);
        let report = validator.validate_bytes(&bytes);
        let got: BTreeSet<&str> = report.errors().map(|d| d.rule_id.as_str()).collect();
        match &entry.expect {
            Expect::Clean(CleanTag::Clean) => {
                saw_clean = true;
                assert!(
                    got.is_empty(),
                    "vector {} expected `clean` but the validator emitted error(s): {got:?}",
                    entry.path
                );
            }
            Expect::Diagnostics { diagnostics } => {
                saw_diagnostics = true;
                let want: BTreeSet<&str> = diagnostics.iter().map(String::as_str).collect();
                assert!(
                    !want.is_empty(),
                    "vector {} has an empty `diagnostics` set; use `expect = \"clean\"` instead",
                    entry.path
                );
                assert_eq!(
                    got, want,
                    "vector {} error rule ids mismatch: expected {want:?}, got {got:?}",
                    entry.path
                );
            }
        }
    }
    assert!(
        saw_clean,
        "manifest exercises no `clean` vector; the corpus must include at least one"
    );
    assert!(
        saw_diagnostics,
        "manifest exercises no `diagnostics` vector; the diagnostics arm would be vacuous"
    );
    let mut committed = Vec::new();
    collect_vector_files(&root.join("vectors"), &mut committed);
    let orphans: Vec<String> = committed
        .iter()
        .filter(|p| !manifest_paths.contains(*p))
        .map(|p| p.display().to_string())
        .collect();
    assert!(
        orphans.is_empty(),
        "committed vector(s) missing from manifest.toml (never validated): {orphans:?}"
    );
}

fn collect_vector_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_vector_files(&path, out);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e, "ivf" | "av2" | "obu"))
        {
            out.push(path);
        }
    }
}
