// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Raw sample-byte output adapter.
//!
//! Feature tracking: `DECODE-MINIMAL-RAW-RUNTIME-OUTPUT`.

use std::io::Write;

use splot_recon::{DecodedFrame, DecodedFrameHashInput, ReconSample};

use crate::DecodeOptions;
use crate::bitstream::byte_stream::UnitSource;
use crate::error::{DecodeOutputError, DecodeOutputOperation, Result};
use crate::output::film_grain::{GrainPlanes, write_pipeline_display};

pub(crate) fn write_raw_stream_from_plan(
    source: &mut dyn UnitSource,
    options: &DecodeOptions,
    session: &crate::pipeline::DecodeSession,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let mut spare = GrainPlanes::default();
    let (backend, kernels) = (session.backend().backend(), session.kernels());
    let mut seen_xlayer = None;
    crate::pipeline::emit_frames(
        source,
        options,
        session,
        |_| Ok(()),
        |output| {
            super::track_flat_output_xlayer(&mut seen_xlayer, output.extended_layer_id)?;
            let frame = output.ready_frame()?;
            write_pipeline_display(
                backend,
                kernels,
                &frame,
                output.output_grain(options),
                &mut spare,
                &mut *writer,
                |writer, display| write_raw_frame(display, writer),
                |writer, display| write_raw_frame(display, writer),
            )
        },
    )?;
    Ok(())
}

pub(crate) fn discard_raw_stream_from_plan(
    source: &mut dyn UnitSource,
    options: &DecodeOptions,
    session: &crate::pipeline::DecodeSession,
) -> Result<()> {
    let mut spare = GrainPlanes::default();
    let (backend, kernels) = (session.backend().backend(), session.kernels());
    crate::pipeline::emit_frames(
        source,
        options,
        session,
        |_| Ok(()),
        |output| {
            let grain = output.output_grain(options);
            write_pipeline_display(
                backend,
                kernels,
                &output.ready_frame()?,
                grain,
                &mut spare,
                &mut (),
                |(), _| Ok(()),
                |(), _| Ok(()),
            )
        },
    )?;
    Ok(())
}

fn write_raw_frame<T: ReconSample>(
    frame: &DecodedFrame<T>,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let raw = DecodedFrameHashInput::new(frame);
    raw.write_to(writer)
        .map_err(|source| DecodeOutputError::io(DecodeOutputOperation::WriteRawStream, source))?;
    Ok(())
}

#[cfg(test)]
#[path = "raw_tests.rs"]
mod tests;
