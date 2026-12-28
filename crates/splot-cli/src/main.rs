// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot` — a thin command-line interface over the `splot-*` library crates.
//!
//! This binary only parses arguments, reads/writes files, and calls into the libraries. All codec and validation logic lives in the library crates.

use std::io::Write as _;
use std::process::ExitCode;

use clap::{Arg, CommandFactory as _, FromArgMatches as _, Parser, Subcommand};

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
    /// Decode an AV2 stream to Y4M, raw samples or hashes (experimental, AV2 subset).
    #[command(visible_alias = "dec")]
    Decode(commands::decode::DecodeArgs),
    /// Compose a multistream atlas and write raw planar samples.
    Compose(commands::compose::ComposeArgs),
    /// Encode a Y4M file to an AV2 IVF or Annex B stream.
    #[command(visible_alias = "enc")]
    Encode(Box<commands::encode::EncodeCommand>),
    /// Mux independent Annex B AV2 streams into a multistream bitstream.
    Mux(commands::mux::MuxArgs),
    /// Print the XPSNR and the PSNR of a decoded Y4M file. `cargo xtask bd-rate` uses it.
    #[command(hide = true)]
    Xpsnr(commands::xpsnr::XpsnrArgs),
    /// Describe a validator diagnostic rule id (or list them all).
    Explain(commands::explain::ExplainArgs),
}

/// Breaks the long help of `arg` at 80 columns, 10 of which clap indents. Clap itself breaks lines only with one more dependency.
fn wrap_long_help(arg: Arg) -> Arg {
    let Some(help) = arg.get_long_help().map(ToString::to_string) else {
        return arg;
    };
    let (mut wrapped, mut column) = (String::new(), 0);
    for word in help.split_inclusive(char::is_whitespace) {
        if column > 0 && column + word.trim_end().len() > 70 {
            wrapped.truncate(wrapped.trim_end().len());
            wrapped.push('\n');
            column = 0;
        }
        wrapped.push_str(word);
        column = if word.ends_with('\n') {
            0
        } else {
            column + word.len()
        };
    }
    arg.long_help(wrapped)
}

fn main() -> ExitCode {
    let mut command = Cli::command();
    if std::env::args_os().any(|arg| arg == "--help" || arg == "help") {
        command = command.mut_subcommands(|command| command.mut_args(wrap_long_help));
    }
    let cli = Cli::from_arg_matches(&command.get_matches_mut())
        .unwrap_or_else(|error| error.format(&mut command).exit());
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
