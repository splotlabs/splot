// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot explain` — describe a validator diagnostic rule id (or list them all).

use std::io::{self, BufWriter, Write as _};
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::Args;
use splot_validate::explain;

/// Arguments for `splot explain`.
#[derive(Args, Debug)]
pub(crate) struct ExplainArgs {
    /// The diagnostic rule id to describe (e.g. `obu-header/global-xlayer-required`). Omit it with `--list` to enumerate every rule id instead.
    #[arg(value_name = "RULE_ID")]
    rule_id: Option<String>,
    /// List every known rule id instead of describing one.
    #[arg(long, conflicts_with = "rule_id")]
    list: bool,
    /// Emit the output as JSON.
    #[arg(long)]
    json: bool,
}

pub(crate) fn run(args: &ExplainArgs) -> Result<ExitCode> {
    let mut out = BufWriter::new(io::stdout().lock());
    if args.list {
        if args.json {
            serde_json::to_writer_pretty(&mut out, explain::all())?;
            writeln!(out)?;
        } else {
            for info in explain::all() {
                writeln!(out, "{}", info.rule_id)?;
            }
        }
    } else {
        let Some(rule_id) = args.rule_id.as_deref() else {
            bail!("provide a rule id to explain, or `--list` to see them all");
        };
        let Some(info) = explain::explain(rule_id) else {
            let hints = explain::did_you_mean(rule_id);
            let hint = if hints.is_empty() {
                "run `splot explain --list` to see every rule id".to_owned()
            } else {
                format!(
                    "did you mean: {}? (run `splot explain --list` to see all)",
                    hints.join(", ")
                )
            };
            bail!("unknown rule id `{rule_id}`; {hint}");
        };
        if args.json {
            serde_json::to_writer_pretty(&mut out, info)?;
            writeln!(out)?;
        } else {
            writeln!(
                out,
                "{}\n  severity: {}\n  section:  {}\n  summary:  {}\n\nFull registry: docs/DIAGNOSTICS.md",
                info.rule_id,
                info.severity,
                info.section.unwrap_or("(none recorded)"),
                info.summary
            )?;
        }
    }
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}
