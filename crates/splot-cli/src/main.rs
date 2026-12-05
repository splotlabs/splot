// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot` — a thin command-line interface over the `splot-*` library crates.
//!
//! This binary only parses arguments, reads/writes files,
//! and calls into the libraries. All codec and validation logic lives in the
//! library crates.

use std::process::ExitCode;

use clap::{Parser, Subcommand};

mod commands;

/// splot — an AV2 bitstream validator, inspector, and experimental decoder.
#[derive(Parser, Debug)]
#[command(
    name = "splot",
    version,
    about = "splot — an AV2 bitstream validator, inspector, and experimental decoder",
    propagate_version = true,
    after_help = "Licensed for noncommercial use only under PolyForm Noncommercial 1.0.0.\nCommercial use of ANY component (validator, inspector, encoder, CLI) requires a\nseparate written commercial license from Bartosz Tomczyk: bartekplus@gmail.com."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Top-level subcommands.
#[derive(Subcommand, Debug)]
enum Command {
    /// Validate an AV2 length-delimited bitstream.
    #[command(visible_aliases = ["val", "check"])]
    Validate(commands::validate::ValidateArgs),
    /// Print OBUs and headers from a bitstream.
    #[command(visible_alias = "dump")]
    Inspect(commands::inspect::InspectArgs),
    /// Decode the currently supported experimental AV2 subset.
    #[command(visible_alias = "dec")]
    Decode(commands::decode::DecodeArgs),
    /// Compose a multistream atlas and write raw planar samples.
    Compose(commands::compose::ComposeArgs),
    /// Encode a Y4M file to an AV2 IVF or Annex B stream.
    #[command(visible_alias = "enc")]
    Encode(Box<commands::encode::EncodeArgs>),
    /// Mux independent Annex B AV2 streams into a multistream bitstream.
    Mux(commands::mux::MuxArgs),
    /// Describe a validator diagnostic rule id (or list them all).
    Explain(commands::explain::ExplainArgs),
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    // The decode driver recurses through the partition walk; the main thread's
    // stack is platform-sized, so the command runs on a worker-sized one.
    let result = splot_parallel::run_on_thread("splot-main", || match cli.command {
        Command::Validate(args) => commands::validate::run(&args),
        Command::Inspect(args) => commands::inspect::run(&args),
        Command::Compose(args) => commands::compose::run(&args),
        Command::Decode(args) => commands::decode::run(&args),
        Command::Encode(args) => commands::encode::run(&args),
        Command::Mux(args) => commands::mux::run(&args),
        Command::Explain(args) => commands::explain::run(&args),
    });
    let result = match result {
        Ok(result) => result,
        Err(error) => Err(error.into()),
    };

    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::from(2)
        }
    }
}
