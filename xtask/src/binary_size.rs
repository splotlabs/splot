// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Release size budgets (`cargo xtask check-binary-size`).

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use crate::util::{cargo_bin, load_toml, run_checked, run_cmd, target_profile_dir};

const BUDGET_REL: &str = "tests/perf/binary-size.toml";
const SLACK_BYTES: u64 = 100_000;

#[derive(Deserialize)]
struct Budgets {
    budget: BTreeMap<String, u64>,
    capi_budget: BTreeMap<String, u64>,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Artifact {
    Cli,
    Capi,
}

pub(crate) fn check_binary_size(root: &Path, artifact: Option<Artifact>) -> Result<()> {
    let budgets: Budgets = load_toml(&root.join(BUDGET_REL))?;
    let mut target = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
    if target == "x86_64-linux" && !cfg!(target_feature = "avx2") {
        target.push_str("-portable");
    }
    if artifact != Some(Artifact::Capi) {
        let cli = crate::conformance::build_splot_binary(root, &["--release"])?;
        check_artifact("splot", &cli, budgets.budget.get(&target).copied(), &target)?;
    }
    if artifact != Some(Artifact::Cli) {
        run_checked(
            cargo_bin(),
            Some(root),
            &[],
            ["build", "--release", "-p", "splot-capi", "--locked"],
        )?;
        let capi = target_profile_dir(root, "release").join(format!(
            "{}splot_capi{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        ));
        let limit = budgets.capi_budget.get(&target).copied();
        check_artifact("libsplot_capi", &capi, limit, &target)?;
    }
    Ok(())
}

fn check_artifact(artifact: &str, path: &Path, budget: Option<u64>, target: &str) -> Result<()> {
    let size = std::fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .len();
    let mut line = verdict(artifact, size, budget, target)?;
    if let Ok(out) = run_cmd("readelf", None, &[], [OsStr::new("-SW"), path.as_os_str()])
        && out.status.success()
        && let Ok(s) = String::from_utf8(out.stdout)
        && let Some(secs) = parse_elf_sections(&s)
    {
        line.push_str(&secs);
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
            "{target}: {artifact} is {size} bytes, {} over budget {budget}",
            size - budget
        );
    }
    let slack = if budget - size > SLACK_BYTES {
        "; lower the budget to keep the saving"
    } else {
        ""
    };
    Ok(format!(
        "{target}: {artifact} is {size} bytes (budget {budget}){slack}"
    ))
}

fn parse_elf_sections(output: &str) -> Option<String> {
    let (mut text, mut rodata) = (None, None);
    for line in output.lines() {
        let Some((_, after)) = line.split_once(']') else {
            continue;
        };
        let mut cols = after.split_whitespace();
        let Some(name @ (".text" | ".rodata")) = cols.next() else {
            continue;
        };
        if let Some(sz) = cols.nth(3).and_then(|h| u64::from_str_radix(h, 16).ok()) {
            *(if name == ".text" {
                &mut text
            } else {
                &mut rodata
            }) = Some(sz);
        }
    }
    match (text, rodata) {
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
        let sample = "  [ 0] NULL 0 0 0 0 0 0 0\n  [10] .rodata PROGBITS 00001e40 001e40 1378cc 00 AMS 0 0 32\n  [16] .text PROGBITS 0018bc50 18ac50 64f863 00 AX 0 0 16\n";
        assert_eq!(
            parse_elf_sections(sample).as_deref(),
            Some(" (.text 6617187, .rodata 1276108)")
        );
    }
}
