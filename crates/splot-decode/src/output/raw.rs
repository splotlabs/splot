// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Raw sample-byte output adapter.

use std::io::Write;

use splot_recon::{DecodedFrame, ReconSample};

use crate::bitstream::byte_stream::UnitSource;
use crate::error::{DecodeOutputError, DecodeOutputOperation, Result};
use crate::pipeline::PipelineDecodedFrame;
use crate::{DecodeOptions, SimdBackend};

pub(crate) fn write_raw_stream_from_plan(
    source: &mut dyn UnitSource,
    options: &DecodeOptions,
    session: &crate::pipeline::DecodeSession,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let (backend, mut seen_xlayer) = (session.backend(), None);
    crate::pipeline::emit_frames(
        source,
        options,
        session,
        crate::pipeline::OutputProgress::writer(options),
        |_| Ok(()),
        |output, frame, pool| {
            super::track_flat_output_xlayer(&mut seen_xlayer, output.extended_layer_id)?;
            match &frame {
                PipelineDecodedFrame::Eight(f) => write_raw_frame(backend, f.get(), writer)?,
                PipelineDecodedFrame::Ten(f) => write_raw_frame(backend, f.get(), writer)?,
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
    backend: SimdBackend,
    frame: &DecodedFrame<T>,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    frame
        .write_raw(backend, writer)
        .map_err(|s| DecodeOutputError::io(DecodeOutputOperation::WriteRawStream, s).into())
}
#[cfg(test)]
#[path = "raw_tests.rs"]
mod tests;
