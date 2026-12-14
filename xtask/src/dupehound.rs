// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Duplicate-code budget gate (`cargo xtask check-duplication`).

use std::path::Path;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use serde_json::Value;

use crate::tool_available;
use crate::util::{enforce_budget as check_budget, load_toml, run_cmd};

const BUDGET_PATH: &str = "tools/dupehound/budget.toml";

#[derive(Deserialize)]
struct Budget {
    max_deletable_lines: u64,
}

pub(crate) fn check_duplication(root: &Path) -> Result<()> {
    if !tool_available("dupehound") {
        eprintln!(
            "ci: `dupehound` not installed; skipping `dupehound scan`.\n     install: `cargo install dupehound`"
        );
        return Ok(());
    }
    let budget: Budget = load_toml(&root.join(BUDGET_PATH))?;
    let disp = "dupehound scan <root> --exclude-tests --exclude '*_tests.rs' --exclude '*/tests.rs' --json";
    eprintln!("> {disp}");
    let out = run_cmd(
        "dupehound",
        None,
        &[],
        &[
            "scan",
            &root.to_string_lossy(),
            "--exclude-tests",
            "--exclude",
            "*_tests.rs",
            "--exclude",
            "*/tests.rs",
            "--json",
        ],
    )?;
    if !out.status.success() {
        bail!(
            "`{disp}` failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let v: Value =
        serde_json::from_slice(&out.stdout).with_context(|| format!("parse JSON from `{disp}`"))?;
    let actual = v["score"]["deletable_lines"]
        .as_u64()
        .context("missing score.deletable_lines")?;
    eprintln!("{}", enforce_budget(actual, budget.max_deletable_lines)?);
    Ok(())
}

fn enforce_budget(actual: u64, ceiling: u64) -> Result<String> {
    check_budget(
        "check-duplication",
        "deletable duplicate lines",
        actual,
        ceiling,
        &format!(
            ".\n     New code duplicates existing code; reuse it instead of raising {BUDGET_PATH}."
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
        assert!(
            enforce_budget(100, 100).unwrap().contains("at budget")
                && enforce_budget(0, 0).unwrap().contains("at budget")
        );
        let under = enforce_budget(90, 100).unwrap();
        assert!(under.contains("10 under") && under.contains("lower max_deletable_lines"));
    }
}
