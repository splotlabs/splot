// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Committed conformance-corpus runner (`cargo xtask conformance`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::Value;

use crate::util::{cargo_bin, load_toml, run_cmd};

#[derive(Debug, Deserialize)]
struct Manifest {
    #[serde(default)]
    vector: Vec<VectorEntry>,
}

#[derive(Debug, Deserialize)]
struct VectorEntry {
    path: String,
    description: String,
    expect: Expect,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum Expect {
    Clean(CleanTag),
    Diagnostics { diagnostics: Vec<String> },
}

#[derive(Debug, Deserialize)]
pub(crate) enum CleanTag {
    #[serde(rename = "clean")]
    Clean,
}

pub(crate) fn run_conformance(root: &Path) -> Result<()> {
    let croot = root.join("tests/conformance");
    let mpath = croot.join("manifest.toml");
    let m: Manifest = load_toml(&mpath)?;
    if m.vector.is_empty() {
        bail!("manifest {} has no [[vector]] entries", mpath.display());
    }
    let (splot, mut fails) = (build_splot_binary(root, false)?, 0usize);
    eprintln!(
        "conformance: validating {} committed vector(s) (no AVM)",
        m.vector.len()
    );
    for entry in &m.vector {
        let got = validate_vector(&splot, &croot.join(&entry.path))
            .with_context(|| format!("failed to validate {}", entry.path))?;
        let label = entry.description.lines().next().unwrap_or("").trim();
        match check_entry(&entry.expect, &got) {
            Ok(()) => {
                let expect = match &entry.expect {
                    Expect::Clean(CleanTag::Clean) => "clean".to_owned(),
                    Expect::Diagnostics { diagnostics } => format!("diagnostics {diagnostics:?}"),
                };
                eprintln!("  PASS  {}  [{expect}]  — {label}", entry.path);
            }
            Err(reason) => {
                eprintln!("  FAIL  {}  — {reason}", entry.path);
                fails += 1;
            }
        }
    }
    if fails == 0 {
        eprintln!("conformance: ok ({} vector(s))", m.vector.len());
        Ok(())
    } else {
        bail!("conformance: {fails} vector(s) failed")
    }
}

fn check_entry(expect: &Expect, got: &BTreeSet<String>) -> Result<(), String> {
    match expect {
        Expect::Clean(CleanTag::Clean) if got.is_empty() => Ok(()),
        Expect::Clean(CleanTag::Clean) => {
            Err(format!("expected `clean` but got error(s): {got:?}"))
        }
        Expect::Diagnostics { diagnostics } if diagnostics.is_empty() => {
            Err("empty `diagnostics` set".to_owned())
        }
        Expect::Diagnostics { diagnostics } => {
            let want: BTreeSet<_> = diagnostics.iter().collect();
            if got.iter().eq(want.iter().copied()) {
                Ok(())
            } else {
                Err(format!("expected {want:?}, got {got:?}"))
            }
        }
    }
}

pub(crate) fn build_splot_binary(root: &Path, release: bool) -> Result<PathBuf> {
    let mut args = vec![
        "build",
        "--locked",
        "-p",
        "splot-cli",
        "--bin",
        "splot",
        "--message-format=json",
    ];
    if release {
        args.push("--release");
    }
    let out = run_cmd(&cargo_bin(), Some(root), &[], &args)?;
    if !out.status.success() {
        bail!(
            "`cargo build -p splot-cli` failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    for line in String::from_utf8(out.stdout)
        .context("non-UTF-8 cargo JSON")?
        .lines()
    {
        if let Ok(v) = serde_json::from_str::<Value>(line)
            && v["reason"] == "compiler-artifact"
            && v["target"]["name"] == "splot"
            && let Some(exe) = v["executable"].as_str()
        {
            return Ok(PathBuf::from(exe));
        }
    }
    Err(anyhow!(
        "cargo build did not report a `splot` executable artifact"
    ))
}

fn validate_vector(splot: &Path, vector: &Path) -> Result<BTreeSet<String>> {
    let out = run_cmd(
        &splot.to_string_lossy(),
        None,
        &[],
        &["validate", "--json", &vector.to_string_lossy()],
    )?;
    let stdout = String::from_utf8(out.stdout).context("non-UTF-8 validate JSON")?;
    let v: Value =
        serde_json::from_str(&stdout).with_context(|| format!("bad validate JSON: {stdout}"))?;
    Ok(v["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| d["severity"] == "Error")
        .filter_map(|d| d["rule_id"].as_str().map(str::to_owned))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diags(items: &[&str]) -> Expect {
        Expect::Diagnostics {
            diagnostics: items.iter().map(|&s| s.into()).collect(),
        }
    }
    fn ids(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|&s| s.into()).collect()
    }

    #[test]
    fn expect_checking_and_manifest_parsing() -> Result<()> {
        let clean = Expect::Clean(CleanTag::Clean);
        assert!(
            check_entry(&clean, &ids(&[])).is_ok()
                && check_entry(&clean, &ids(&["ivf/truncated-frame-payload"])).is_err()
        );
        let one = diags(&["ivf/truncated-frame-payload"]);
        assert!(
            check_entry(&one, &ids(&["ivf/truncated-frame-payload"])).is_ok()
                && check_entry(&one, &ids(&[])).is_err()
        );
        assert!(
            check_entry(
                &one,
                &ids(&["ivf/truncated-frame-payload", "bitstream/parse-error"])
            )
            .is_err()
                && check_entry(&diags(&[]), &ids(&[])).is_err()
        );
        let m: Manifest = toml::from_str(
            "[[vector]]\npath = \"a.ivf\"\ndescription = \"c\"\nexpect = \"clean\"\n[[vector]]\npath = \"b.ivf\"\ndescription = \"n\"\nexpect = { diagnostics = [\"ivf/truncated-frame-payload\"] }\n",
        )?;
        assert!(
            m.vector.len() == 2 && matches!(m.vector[0].expect, Expect::Clean(CleanTag::Clean))
        );
        match &m.vector[1].expect {
            Expect::Diagnostics { diagnostics } => {
                assert_eq!(diagnostics.as_slice(), ["ivf/truncated-frame-payload"]);
            }
            Expect::Clean(_) => bail!("second entry should be a diagnostics arm"),
        }
        Ok(())
    }
}
