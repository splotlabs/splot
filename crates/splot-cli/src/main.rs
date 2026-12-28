// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot` — a thin command-line interface over the `splot-*` library crates.
//!
//! This binary only parses arguments, reads/writes files, and calls into the libraries. All codec and validation logic lives in the library crates.

use std::io::Write as _;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

mod commands;
mod progress;

/// splot — an AV2 encoder, decoder, validator and inspector.
#[derive(Parser, Debug)]
#[command(
    name = "splot",
    version,
    about = "splot — an AV2 encoder, decoder, validator and inspector",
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
    /// Validate an AV2 length-delimited bitstream without decoding its samples; `splot decode --verify` checks the frame hashes.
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
    /// List the fields of an encoder preset, for `splot encode --preset-set`.
    Presets(commands::presets::PresetsArgs),
    /// Mux independent Annex B AV2 streams into a multistream bitstream.
    Mux(commands::mux::MuxArgs),
    /// Print the XPSNR and the PSNR of a decoded Y4M file. `cargo xtask bd-rate` uses it.
    #[command(hide = true)]
    Xpsnr(commands::xpsnr::XpsnrArgs),
    /// Describe a validator diagnostic rule id (or list them all).
    Explain(commands::explain::ExplainArgs),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Decode and encode recurse through the partition walk; the main thread's
    // stack is platform-sized, so only those commands run on a worker-sized one.
    let result = match cli.command {
        Command::Validate(args) => commands::validate::run(&args),
        Command::Inspect(args) => commands::inspect::run(&args),
        Command::Compose(args) => commands::compose::run(&args),
        Command::Decode(args) => {
            splot_parallel::run_on_thread("splot-main", move || commands::decode::run(&args))
                .unwrap_or_else(|error| Err(error.into()))
        }
        Command::Encode(args) => {
            splot_parallel::run_on_thread("splot-main", move || commands::encode::run(&args))
                .unwrap_or_else(|error| Err(error.into()))
        }
        Command::Presets(args) => commands::presets::run(&args),
        Command::Mux(args) => commands::mux::run(&args),
        Command::Xpsnr(args) => commands::xpsnr::run(&args),
        Command::Explain(args) => commands::explain::run(&args),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "error: {error:#}");
            ExitCode::from(2)
        }
    }
}
