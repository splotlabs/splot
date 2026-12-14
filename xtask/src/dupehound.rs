// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Duplicate-code budget gate (`cargo xtask check-duplication`).

use std::path::Path;
use std::process::Command;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use crate::tool_available;
use crate::util::{enforce_budget as check_budget, load_toml};

const BUDGET_PATH: &str = "tools/dupehound/budget.toml";
const TEST_MODULE_EXCLUDES: &[&str] = &["*_tests.rs", "*/tests.rs"];

#[derive(Debug, Deserialize)]
struct Budget {
    max_deletable_lines: u64,
}

#[derive(Debug, Deserialize)]
struct ScanReport {
    score: ScanScore,
}

#[derive(Debug, Deserialize)]
struct ScanScore {
    deletable_lines: u64,
}

/// Runs the duplicate-code budget gate, skipping when `dupehound` is not installed.
pub(crate) fn check_duplication(root: &Path) -> Result<()> {
    if !tool_available("dupehound") {
        eprintln!(
            "ci: `dupehound` not installed; skipping `dupehound scan` budget gate.\n     \
             install: `cargo install dupehound` (https://github.com/Rafaelpta/dupehound)"
        );
        return Ok(());
    }
    let budget: Budget = load_toml(&root.join(BUDGET_PATH))?;
    let report = scan(root)?;
    eprintln!(
        "{}",
        enforce_budget(report.score.deletable_lines, budget.max_deletable_lines)?
    );
    Ok(())
}

fn scan(root: &Path) -> Result<ScanReport> {
    let display = "dupehound scan <root> --exclude-tests --exclude '*_tests.rs' --exclude '*/tests.rs' --json";
    eprintln!("> {display}");
    let mut cmd = Command::new("dupehound");
    cmd.arg("scan").arg(root).arg("--exclude-tests");
    for pattern in TEST_MODULE_EXCLUDES {
        cmd.args(["--exclude", pattern]);
    }
    let output = cmd
        .arg("--json")
        .output()
        .with_context(|| format!("failed to spawn `{display}`"))?;
    if !output.status.success() {
        bail!(
            "`{display}` failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    serde_json::from_slice(&output.stdout)
        .with_context(|| format!("failed to parse JSON from `{display}`"))
}

fn enforce_budget(actual: u64, ceiling: u64) -> Result<String> {
    check_budget(
        "check-duplication",
        "deletable duplicate lines",
        actual,
        ceiling,
        &format!(
            ".\n     New code duplicates existing code. Reuse it instead of reimplementing, \
             or run `dupehound scan .` (and `--explain <N>`) to find the original. \
             Raising the budget in {BUDGET_PATH} is not allowed."
        ),
        &format!(".\n     Ratchet down: lower max_deletable_lines in {BUDGET_PATH} to {actual}."),
    )
}

#[cfg(test)]
mod tests {
    use super::enforce_budget;

    #[test]
    fn enforces_over_at_and_under_budget() {
        let err = enforce_budget(101, 100).unwrap_err().to_string();
        assert!(
            err.contains("exceed the budget of 100") && err.contains("+1 over"),
            "{err}"
        );
        for (a, c) in [(100, 100), (0, 0)] {
            assert!(enforce_budget(a, c).unwrap().contains("at budget"));
        }
        let under = enforce_budget(90, 100).unwrap();
        assert!(under.contains("10 under") && under.contains("lower max_deletable_lines"));
    }
}
