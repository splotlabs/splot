// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Duplicate-code budget gate (`cargo xtask check-duplication`).

use std::path::Path;

use anyhow::{Context as _, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::util::{enforce_budget as check_budget, load_toml, require_tools, run_checked};

pub(crate) const DUPEHOUND: (&str, &str) = ("dupehound", "`cargo install dupehound`");
const BUDGET_PATH: &str = "tools/dupehound/budget.toml";

#[derive(Deserialize)]
struct Budget {
    max_deletable_lines: u64,
    max_total_deletable_lines: u64,
}

pub(crate) fn check_duplication(root: &Path) -> Result<()> {
    require_tools(&[DUPEHOUND])?;
    let budget: Budget = load_toml(&root.join(BUDGET_PATH))?;
    for (excl, unit, key, ceiling) in [
        (
            true,
            "deletable duplicate lines",
            "max_deletable_lines",
            budget.max_deletable_lines,
        ),
        (
            false,
            "total deletable duplicate lines (incl. tests)",
            "max_total_deletable_lines",
            budget.max_total_deletable_lines,
        ),
    ] {
        let actual = scan_deletable_lines(root, excl)?;
        eprintln!("{}", enforce_kind(unit, key, actual, ceiling)?);
    }
    Ok(())
}

fn scan_deletable_lines(root: &Path, exclude_tests: bool) -> Result<u64> {
    let root_s = root.to_string_lossy();
    let mut args = vec!["scan", root_s.as_ref()];
    let disp = if exclude_tests {
        args.extend([
            "--exclude-tests",
            "--exclude",
            "*_tests.rs",
            "--exclude",
            "*/tests.rs",
        ]);
        "dupehound scan <root> --exclude-tests --exclude '*_tests.rs' --exclude '*/tests.rs' --json"
    } else {
        "dupehound scan <root> --json"
    };
    args.push("--json");
    eprintln!("> {disp}");
    let out = run_checked("dupehound", None, &[], &args)?;
    let v: Value =
        serde_json::from_slice(&out.stdout).with_context(|| format!("parse JSON from `{disp}`"))?;
    let count = |table: &str, key: &str| {
        v[table][key]
            .as_u64()
            .with_context(|| format!("missing {table}.{key}"))
    };
    eprintln!(
        "check-duplication: compared {} functions; those in macro calls are not seen",
        count("stats", "functions")?
    );
    count("score", "deletable_lines")
}

fn enforce_kind(unit: &str, key: &str, actual: u64, ceiling: u64) -> Result<String> {
    check_budget(
        "check-duplication",
        unit,
        actual,
        ceiling,
        &format!(
            ".\n     New code duplicates existing code; reuse it instead of raising {BUDGET_PATH}."
        ),
        &format!(".\n     Ratchet down: lower {key} in {BUDGET_PATH} to {actual}."),
    )
}

#[cfg(test)]
mod tests {
    use super::enforce_kind;

    #[test]
    fn enforces_over_at_and_under_budget() {
        for (unit, key) in [
            ("deletable duplicate lines", "max_deletable_lines"),
            (
                "total deletable duplicate lines (incl. tests)",
                "max_total_deletable_lines",
            ),
        ] {
            let err = enforce_kind(unit, key, 101, 100).unwrap_err().to_string();
            assert!(
                err.contains("exceed the budget of 100") && err.contains("+1 over"),
                "{err}"
            );
            assert!(
                enforce_kind(unit, key, 100, 100)
                    .unwrap()
                    .contains("at budget")
                    && enforce_kind(unit, key, 0, 0).unwrap().contains("at budget")
            );
            let under = enforce_kind(unit, key, 90, 100).unwrap();
            assert!(under.contains("10 under") && under.contains(&format!("lower {key}")));
        }
    }
}
