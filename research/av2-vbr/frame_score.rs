// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_encode::{
    BitDepth, Config, SourceFrame,
    xpsnr::{Evaluator, Quality},
    y4m::Y4mReader,
};
use std::io::{BufReader, BufWriter, Write};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let open = |n| {
        let path = std::env::args_os()
            .nth(n)
            .ok_or("need source and reconstruction paths")?;
        Ok::<_, Box<dyn std::error::Error>>(Y4mReader::new(BufReader::new(std::fs::File::open(
            path,
        )?))?)
    };
    let (mut original, mut reconstruction) = (open(1)?, open(2)?);
    let dimensions = |h: &splot_encode::y4m::Y4mHeader| (h.width, h.height, h.format, h.bit_depth);
    let h = original.header();
    if dimensions(h) != dimensions(reconstruction.header()) {
        return Err("pixel formats differ".into());
    }
    let mut config = Config::new(h.width, h.height);
    config.chroma = h.format;
    config.bit_depth = match h.bit_depth {
        8 => BitDepth::Eight,
        10 => BitDepth::Ten,
        _ => return Err("only 8/10 bit supported".into()),
    };
    let mut score = Evaluator::new(h.frame_rate);
    let mut output = BufWriter::new(std::io::stdout().lock());
    writeln!(
        output,
        "kind,index,xpsnr_y,xpsnr_u,xpsnr_v,psnr_y,psnr_u,psnr_v"
    )?;
    let mut row = |kind: &str, index, q: Quality| {
        let ([y, u, v], [a, b, c]) = (q.xpsnr, q.psnr);
        writeln!(output, "{kind},{index},{y},{u},{v},{a},{b},{c}")
    };
    let mut i = 0;
    while let Some(planes) = reconstruction.read_frame()? {
        let frame = SourceFrame::new(&config, i, planes)?;
        let source = original.read_frame()?.ok_or("extra decoded frame")?;
        let source = SourceFrame::new(&config, i, source)?;
        row("frame", i, score.frame(source, &frame)?)?;
        i += 1;
    }
    if i == 0 || original.read_frame()?.is_some() {
        return Err("empty or incomplete reconstruction".into());
    }
    row("video", i, score.video())?;
    output.flush()?;
    Ok(())
}
