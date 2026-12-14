// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Committed conformance-corpus runner (`cargo xtask conformance`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;

use crate::util::{cargo_bin, load_toml};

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

/// Expected validation outcome for a vector (`"clean"` or `{ diagnostics = [...] }`).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum Expect {
    Clean(CleanTag),
    Diagnostics { diagnostics: Vec<String> },
}

/// Literal `"clean"` tag for [`Expect::Clean`].
#[derive(Debug, Deserialize)]
pub(crate) enum CleanTag {
    #[serde(rename = "clean")]
    Clean,
}

#[derive(Debug, Deserialize)]
struct ValidationReportJson {
    #[serde(default)]
    diagnostics: Vec<DiagnosticJson>,
}

#[derive(Debug, Deserialize)]
struct DiagnosticJson {
    rule_id: String,
    severity: JsonSeverity,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
enum JsonSeverity {
    Error,
    Warning,
    Info,
}

/// Validates every committed conformance vector against `tests/conformance/manifest.toml`.
pub(crate) fn run_conformance(root: &Path) -> Result<()> {
    let conformance_root = root.join("tests/conformance");
    let manifest_path = conformance_root.join("manifest.toml");
    let manifest: Manifest = load_toml(&manifest_path)?;
    if manifest.vector.is_empty() {
        bail!(
            "manifest {} has no [[vector]] entries",
            manifest_path.display()
        );
    }
    let splot_bin = build_splot_binary(root, false)?;
    let mut failures = 0usize;
    eprintln!(
        "conformance: validating {} committed vector(s) (no AVM)",
        manifest.vector.len()
    );
    for entry in &manifest.vector {
        let got = validate_vector(&splot_bin, &conformance_root.join(&entry.path))
            .with_context(|| format!("failed to validate committed vector {}", entry.path))?;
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
                failures += 1;
            }
        }
    }
    if failures == 0 {
        eprintln!("conformance: ok ({} vector(s))", manifest.vector.len());
        Ok(())
    } else {
        bail!("conformance: {failures} vector(s) failed")
    }
}

fn check_entry(expect: &Expect, got: &BTreeSet<String>) -> Result<(), String> {
    match expect {
        Expect::Clean(CleanTag::Clean) if got.is_empty() => Ok(()),
        Expect::Clean(CleanTag::Clean) => {
            Err(format!("expected `clean` but got error(s): {got:?}"))
        }
        Expect::Diagnostics { diagnostics } if diagnostics.is_empty() => {
            Err("empty `diagnostics` set; use `expect = \"clean\"` instead".to_owned())
        }
        Expect::Diagnostics { diagnostics } => {
            let want: BTreeSet<_> = diagnostics.iter().collect();
            if got.iter().eq(want.iter().copied()) {
                Ok(())
            } else {
                Err(format!("expected diagnostics {want:?}, got {got:?}"))
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct CargoArtifact {
    reason: String,
    target: CargoArtifactTarget,
    executable: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CargoArtifactTarget {
    name: String,
}

/// Builds the `splot` binary (`--release` when `release`) and returns its executable path.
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
    let output = Command::new(cargo_bin())
        .current_dir(root)
        .args(&args)
        .output()
        .context("failed to spawn `cargo build -p splot-cli`")?;
    if !output.status.success() {
        bail!(
            "`cargo build -p splot-cli` failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let stdout =
        String::from_utf8(output.stdout).context("cargo build JSON output was not UTF-8")?;
    for line in stdout.lines() {
        if let Ok(a) = serde_json::from_str::<CargoArtifact>(line)
            && a.reason == "compiler-artifact"
            && a.target.name == "splot"
            && let Some(exe) = a.executable
        {
            return Ok(PathBuf::from(exe));
        }
    }
    Err(anyhow!(
        "cargo build did not report a `splot` executable artifact"
    ))
}

fn validate_vector(splot_bin: &Path, vector: &Path) -> Result<BTreeSet<String>> {
    let output = Command::new(splot_bin)
        .args(["validate", "--json"])
        .arg(vector)
        .output()
        .with_context(|| format!("failed to spawn {} validate", splot_bin.display()))?;
    let stdout = String::from_utf8(output.stdout)
        .context("splot validate --json produced non-UTF-8 output")?;
    let report: ValidationReportJson = serde_json::from_str(&stdout)
        .with_context(|| format!("failed to parse splot validate --json output: {stdout}"))?;
    Ok(report
        .diagnostics
        .into_iter()
        .filter(|d| d.severity == JsonSeverity::Error)
        .map(|d| d.rule_id)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diags(items: &[&str]) -> Expect {
        Expect::Diagnostics {
            diagnostics: items.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn ids(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn expect_checking_and_manifest_parsing() -> Result<()> {
        let clean = Expect::Clean(CleanTag::Clean);
        assert!(check_entry(&clean, &ids(&[])).is_ok());
        assert!(check_entry(&clean, &ids(&["ivf/truncated-frame-payload"])).is_err());
        let one = diags(&["ivf/truncated-frame-payload"]);
        assert!(check_entry(&one, &ids(&["ivf/truncated-frame-payload"])).is_ok());
        assert!(check_entry(&one, &ids(&[])).is_err());
        assert!(
            check_entry(
                &one,
                &ids(&["ivf/truncated-frame-payload", "bitstream/parse-error"])
            )
            .is_err()
        );
        assert!(check_entry(&diags(&[]), &ids(&[])).is_err());

        let manifest: Manifest = toml::from_str(
            "[[vector]]\npath = \"a.ivf\"\ndescription = \"c\"\nexpect = \"clean\"\n\
             [[vector]]\npath = \"b.ivf\"\ndescription = \"n\"\nexpect = { diagnostics = [\"ivf/truncated-frame-payload\"] }\n",
        )?;
        assert_eq!(manifest.vector.len(), 2);
        assert!(matches!(
            manifest.vector[0].expect,
            Expect::Clean(CleanTag::Clean)
        ));
        match &manifest.vector[1].expect {
            Expect::Diagnostics { diagnostics } => {
                assert_eq!(diagnostics.as_slice(), ["ivf/truncated-frame-payload"]);
            }
            Expect::Clean(_) => bail!("second entry should be a diagnostics arm"),
        }
        Ok(())
    }
}
