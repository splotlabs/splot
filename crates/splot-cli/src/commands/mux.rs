// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Multistream AV2 Annex B muxing (`splot mux`).

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use clap::Error;

use super::arg_spec::{Kind, Spec, arg_spec, impl_spec_args};

/// Arguments for multistream Annex B muxing.
pub(crate) struct MuxArgs {
    inputs: Vec<PathBuf>,
    output: PathBuf,
    xlayers: Option<Vec<u8>>,
    layer_records: u8,
    atlas: bool,
    doh_constraint: bool,
}

const MUX_SPECS: &[Spec] = &[
    arg_spec!("inputs", "Input Annex B AV2 streams (2 to 8 files)", value_name: Some("INPUT"), required: true, kind: Kind::PositionalManyPath),
    arg_spec!("output", "Write the muxed Annex B bitstream to this file", short: Some('o'), value_name: Some("FILE"), required: true, kind: Kind::Path),
    arg_spec!("xlayers", "Comma-separated extended layer IDs (0..=30), one per input (default: 0,1,...)", value_name: Some("LIST"), kind: Kind::CommaRange(0, 30)),
    arg_spec!("layer-records", "Global layer records: 0 = MSDO only, 1 = MSDO + global LCR, 2 = MSDO + global LCR + OPS", value_name: Some("LAYER_RECORDS"), default: Some("0"), kind: Kind::Range(0, 2)),
    arg_spec!(
        "atlas",
        "Emit a global multistream mode-3 OBU_ATLAS_SEGMENT arranging inputs side-by-side"
    ),
    arg_spec!(
        "doh-constraint",
        "Enforce display order hint (DOH) alignment across sub-streams and set the DOH constraint flag"
    ),
];

impl_spec_args!(MuxArgs, MUX_SPECS, |cmd| cmd, |m| {
    let output = m
        .path("output")
        .ok_or_else(|| Error::new(clap::error::ErrorKind::MissingRequiredArgument))?;
    Ok(Self {
        inputs: m.paths("inputs"),
        output,
        xlayers: m
            .0
            .contains_id("xlayers")
            .then(|| m.many("xlayers", |s| s.parse().ok())),
        layer_records: m.opt("layer-records").unwrap_or(0),
        atlas: m.flag("atlas"),
        doh_constraint: m.flag("doh-constraint"),
    })
});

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
