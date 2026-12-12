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
use crate::pipeline::PipelineDecodedFrame;

pub(crate) fn write_raw_stream_from_plan(
    source: &mut dyn UnitSource,
    options: &DecodeOptions,
    session: &crate::pipeline::DecodeSession,
    progress: crate::pipeline::OutputProgress,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let mut seen_xlayer = None;
    crate::pipeline::emit_frames(
        source,
        options,
        session,
        progress,
        |_| Ok(()),
        |output, frame, pool| {
            super::track_flat_output_xlayer(&mut seen_xlayer, output.extended_layer_id)?;
            match &frame {
                PipelineDecodedFrame::Eight(f) => write_raw_frame(f.get(), writer)?,
                PipelineDecodedFrame::Ten(f) => write_raw_frame(f.get(), writer)?,
            }
            frame.recycle_display(output, options, pool);
            Ok(())
        },
    )
}

pub(crate) fn discard_raw_stream_from_plan(
    source: &mut dyn UnitSource,
    options: &DecodeOptions,
    session: &crate::pipeline::DecodeSession,
) -> Result<()> {
    crate::pipeline::emit_frames(
        source,
        options,
        session,
        crate::pipeline::OutputProgress::Buffered,
        |_| Ok(()),
        |output, frame, pool| {
            frame.recycle_display(output, options, pool);
            Ok(())
        },
    )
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
