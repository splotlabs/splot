// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Multistream AV2 Annex B muxing (`splot mux`).

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use clap::Args;

/// Arguments for multistream Annex B muxing.
#[derive(Args, Debug)]
pub(crate) struct MuxArgs {
    /// Input Annex B AV2 streams (2 to 8 files).
    #[arg(required = true, value_name = "INPUT")]
    inputs: Vec<PathBuf>,
    /// Write the muxed Annex B bitstream to this file.
    #[arg(short, long, value_name = "FILE")]
    output: PathBuf,
    /// Comma-separated extended layer IDs (0..=30), one per input (default: 0,1,...).
    #[arg(long, value_delimiter = ',', value_name = "LIST", value_parser = clap::value_parser!(u8).range(0..=30))]
    xlayers: Option<Vec<u8>>,
    /// Global layer records: 0 = MSDO only, 1 = MSDO + global LCR, 2 = MSDO + global LCR + OPS.
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=2))]
    layer_records: u8,
    /// Emit a global multistream mode-3 OBU_ATLAS_SEGMENT arranging inputs side-by-side.
    #[arg(long)]
    atlas: bool,
    /// Enforce display order hint (DOH) alignment across sub-streams and set the DOH constraint flag.
    #[arg(long)]
    doh_constraint: bool,
}

#[cold]
#[inline(never)]
pub(crate) fn run(args: &MuxArgs) -> Result<ExitCode> {
    let muxed = splot_encode::cli_driver::mux_files(
        &args.inputs,
        args.xlayers.as_deref(),
        args.layer_records,
        args.atlas,
        args.doh_constraint,
    )
    .map_err(anyhow::Error::msg)?;
    super::decode::publish_composite(&args.output, |writer| {
        writer
            .write_all(&muxed)
            .with_context(|| format!("failed to write output file: {}", args.output.display()))
    })?;
    Ok(ExitCode::SUCCESS)
}
