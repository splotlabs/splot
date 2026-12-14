// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Release size budgets (`cargo xtask check-binary-size`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use crate::util::{cargo_bin, load_toml, target_profile_dir};

const BUDGET_REL: &str = "tests/perf/binary-size.toml";
const SLACK_BYTES: u64 = 100_000;

#[derive(Deserialize)]
struct Budgets {
    budget: BTreeMap<String, u64>,
    capi_budget: BTreeMap<String, u64>,
}

/// Release artifact selection for `check-binary-size`.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Artifact {
    Cli,
    Capi,
}

/// Builds and checks the release `splot` binary and/or `libsplot_capi` library against size budgets.
pub(crate) fn check_binary_size(root: &Path, artifact: Option<Artifact>) -> Result<()> {
    let budgets: Budgets = load_toml(&root.join(BUDGET_REL))?;
    let target = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
    if artifact != Some(Artifact::Capi) {
        let cli = crate::conformance::build_splot_binary(root, true)?;
        check_artifact("splot", &cli, budgets.budget.get(&target).copied(), &target)?;
    }
    if artifact != Some(Artifact::Cli) {
        let capi = build_capi(root)?;
        check_artifact(
            "libsplot_capi",
            &capi,
            budgets.capi_budget.get(&target).copied(),
            &target,
        )?;
    }
    Ok(())
}

fn build_capi(root: &Path) -> Result<PathBuf> {
    let status = Command::new(cargo_bin())
        .current_dir(root)
        .args(["build", "--release", "-p", "splot-capi", "--locked"])
        .status()
        .context("failed to run cargo build")?;
    if !status.success() {
        bail!("cargo build --release -p splot-capi failed");
    }
    Ok(target_profile_dir(root, "release").join(format!(
        "{}splot_capi{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )))
}

fn check_artifact(artifact: &str, path: &Path, budget: Option<u64>, target: &str) -> Result<()> {
    let size = std::fs::metadata(path)
        .with_context(|| format!("failed to read {}", path.display()))?
        .len();
    let mut line = verdict(artifact, size, budget, target)?;
    if let Some(sections) = section_summary(path) {
        line.push_str(&sections);
    }
    println!("{line}");
    Ok(())
}

fn verdict(artifact: &str, size: u64, budget: Option<u64>, target: &str) -> Result<String> {
    let Some(budget) = budget else {
        bail!(
            "{target}: {artifact} is {size} bytes and {BUDGET_REL} has no budget for this target"
        );
    };
    if size > budget {
        bail!(
            "{target}: {artifact} is {size} bytes, {} over the budget of {budget}; \
             remove the growth, or raise the budget in {BUDGET_REL} and give the reason in the PR",
            size - budget
        );
    }
    let mut line = format!("{target}: {artifact} is {size} bytes (budget {budget})");
    if budget - size > SLACK_BYTES {
        line.push_str("; lower the budget to keep the saving");
    }
    Ok(line)
}

fn section_summary(path: &Path) -> Option<String> {
    let output = Command::new("readelf")
        .args(["-SW"])
        .arg(path)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
        .and_then(|s| parse_elf_sections(&s))
}

fn parse_elf_sections(readelf_output: &str) -> Option<String> {
    let (mut text_bytes, mut rodata_bytes) = (None, None);
    for line in readelf_output.lines() {
        let Some((_, after_nr)) = line.split_once(']') else {
            continue;
        };
        let mut cols = after_nr.split_whitespace();
        let Some(name @ (".text" | ".rodata")) = cols.next() else {
            continue;
        };
        let Some(size) = cols.nth(3).and_then(|h| u64::from_str_radix(h, 16).ok()) else {
            continue;
        };
        if name == ".text" {
            text_bytes = Some(size);
        } else {
            rodata_bytes = Some(size);
        }
    }
    match (text_bytes, rodata_bytes) {
        (Some(t), Some(r)) => Some(format!(" (.text {t}, .rodata {r})")),
        (Some(t), None) => Some(format!(" (.text {t})")),
        (None, Some(r)) => Some(format!(" (.rodata {r})")),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_elf_sections, verdict};

    #[test]
    fn verdicts_and_readelf_parsing() {
        assert!(verdict("splot", 101, Some(100), "x86_64-linux").is_err());
        assert!(verdict("libsplot_capi", 101, Some(100), "x86_64-linux").is_err());
        assert!(verdict("splot", 100, None, "riscv64-linux").is_err());
        let exact = verdict("splot", 100, Some(100), "x86_64-linux").unwrap();
        assert!(exact.contains("splot is 100 bytes") && !exact.contains("lower"));
        let slack = verdict("libsplot_capi", 100, Some(200_000), "x86_64-linux").unwrap();
        assert!(slack.contains("libsplot_capi is 100 bytes") && slack.contains("lower the budget"));
        let sample = concat!(
            "  [ 0] NULL 0 0 0 0 0 0 0\n",
            "  [10] .rodata PROGBITS 00001e40 001e40 1378cc 00 AMS 0 0 32\n",
            "  [16] .text PROGBITS 0018bc50 18ac50 64f863 00 AX 0 0 16\n",
        );
        assert_eq!(
            parse_elf_sections(sample).as_deref(),
            Some(" (.text 6617187, .rodata 1276108)")
        );
    }
}
