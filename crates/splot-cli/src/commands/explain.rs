// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot explain` — describe a validator diagnostic rule id (or list them all).
//!
//! Reads the doc-generated registry in `splot-validate` (`explain` module); it
//! changes no validator behavior and only reports what the validator already
//! documents. An unknown rule id is a clean operational error (exit 2), never a
//! panic.

use std::io::{self, BufWriter, Write as _};
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::Args;
use splot_validate::explain;

/// Arguments for `splot explain`.
#[derive(Args, Debug)]
pub(crate) struct ExplainArgs {
    /// The diagnostic rule id to describe (e.g. `obu-header/global-xlayer-required`).
    /// Omit it with `--list` to enumerate every rule id instead.
    #[arg(value_name = "RULE_ID")]
    rule_id: Option<String>,
    /// List every known rule id instead of describing one.
    #[arg(long)]
    list: bool,
    /// Emit the output as JSON.
    #[arg(long)]
    json: bool,
}

/// Runs `splot explain`.
///
/// Exit codes: `0` on a successful describe/list; `2` (via an `Err`) for an unknown
/// rule id or a missing argument.
///
/// # Errors
/// Returns an error for an unknown rule id, a missing rule id without `--list`, or
/// a JSON serialization failure.
pub(crate) fn run(args: &ExplainArgs) -> Result<ExitCode> {
    if args.list {
        list(args.json)?;
        return Ok(ExitCode::SUCCESS);
    }

    let Some(rule_id) = args.rule_id.as_deref() else {
        bail!("provide a rule id to explain, or `--list` to see them all");
    };

    let Some(info) = explain::explain(rule_id) else {
        let hints = explain::did_you_mean(rule_id);
        let suggestion = if hints.is_empty() {
            "run `splot explain --list` to see every rule id".to_owned()
        } else {
            format!(
                "did you mean: {}? (run `splot explain --list` to see all)",
                hints.join(", ")
            )
        };
        bail!("unknown rule id `{rule_id}`; {suggestion}");
    };

    let mut out = BufWriter::new(io::stdout().lock());
    if args.json {
        serde_json::to_writer_pretty(&mut out, info)?;
        writeln!(out)?;
    } else {
        print_info(&mut out, info)?;
    }
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}

/// Lists every known rule id (text: one id per line; JSON: the full catalog).
fn list(json: bool) -> Result<()> {
    let mut out = BufWriter::new(io::stdout().lock());
    if json {
        serde_json::to_writer_pretty(&mut out, explain::all())?;
        writeln!(out)?;
    } else {
        for info in explain::all() {
            writeln!(out, "{}", info.rule_id)?;
        }
    }
    out.flush()?;
    Ok(())
}

/// Writes the human-readable description of one diagnostic to `out`.
fn print_info(out: &mut impl io::Write, info: &splot_validate::DiagnosticInfo) -> io::Result<()> {
    writeln!(out, "{}", info.rule_id)?;
    writeln!(out, "  severity: {}", info.severity)?;
    match info.section {
        Some(section) => writeln!(out, "  section:  {section}")?,
        None => writeln!(out, "  section:  (none recorded)")?,
    }
    writeln!(out, "  summary:  {}", info.summary)?;
    writeln!(out, "\nFull registry: docs/DIAGNOSTICS.md")
}
