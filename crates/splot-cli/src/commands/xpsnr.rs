// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Quality of a decoded video (`splot xpsnr`).

use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::Args;

/// Arguments for the quality of a decoded video.
#[derive(Args, Debug)]
pub(crate) struct XpsnrArgs {
    /// Y4M file with the source frames. It can have more frames than the decoded file.
    source: PathBuf,
    /// Y4M file with the decoded frames.
    decoded: PathBuf,
}

pub(crate) fn run(args: &XpsnrArgs) -> Result<ExitCode> {
    let (frames, quality) = splot_encode::cli_driver::compare_files(&args.source, &args.decoded)
        .map_err(anyhow::Error::msg)?;
    let ([y, u, v], [psnr_y, psnr_u, psnr_v]) = (quality.xpsnr, quality.psnr);
    writeln!(
        std::io::stdout(),
        "frames,xpsnr_y,xpsnr_u,xpsnr_v,psnr_y,psnr_u,psnr_v\n\
         {frames},{y:.6},{u:.6},{v:.6},{psnr_y:.6},{psnr_u:.6},{psnr_v:.6}"
    )?;
    Ok(ExitCode::SUCCESS)
}
