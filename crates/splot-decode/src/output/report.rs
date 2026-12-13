// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Collects one caller-defined value and the visible geometry of each output frame.

use core::num::NonZeroUsize;

use splot_recon::{PixelFormat, Plane};

use crate::bitstream::byte_stream::UnitSource;
use crate::error::Result;
use crate::{DecodeOptions, PictureFrame};

/// Ordered results for the raw intermediate frames of one decode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodeFrameReport<T> {
    /// Resolved worker count for this decode.
    pub threads: NonZeroUsize,
    /// Frames in output order.
    pub frames: Vec<DecodeFrameSummary<T>>,
}

/// Visible geometry and layer metadata paired with a caller-defined value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodeFrameSummary<T> {
    /// Zero-based output-process order index.
    pub output_index: u64,
    /// Visible luma crop origin, in samples.
    pub visible_luma_left: u32,
    /// Visible luma crop origin, in samples.
    pub visible_luma_top: u32,
    /// Visible luma width, in samples.
    pub visible_luma_width: u32,
    /// Visible luma height, in samples.
    pub visible_luma_height: u32,
    /// Visible chroma crop origin, omitted for monochrome output.
    pub chroma_left: Option<u32>,
    /// Visible chroma crop origin, omitted for monochrome output.
    pub chroma_top: Option<u32>,
    /// Visible chroma width, omitted for monochrome output.
    pub chroma_width: Option<u32>,
    /// Visible chroma height, omitted for monochrome output.
    pub chroma_height: Option<u32>,
    /// Decoded sample bit depth.
    pub bit_depth: u8,
    /// Decoded output pixel format.
    pub pixel_format: PixelFormat,
    /// Extended layer that produced this picture.
    pub extended_layer_id: crate::ExtendedLayerId,
    /// Embedded layer that produced this picture.
    pub embedded_layer_id: crate::EmbeddedLayerId,
    /// Atlas associations at the position of this picture.
    pub atlas_associations: Vec<crate::AtlasAssociation>,
    /// The value returned by the caller for this frame.
    pub value: T,
}

pub(crate) fn collect<T>(
    source: &mut dyn UnitSource,
    options: &DecodeOptions,
    threads: NonZeroUsize,
    session: &crate::pipeline::DecodeSession,
    mut summarize: impl FnMut(PictureFrame<'_>) -> T,
) -> Result<DecodeFrameReport<T>> {
    let mut completed = Vec::new();
    crate::pipeline::emit_frames(
        source,
        &options.with_skip_film_grain(true),
        session,
        crate::pipeline::OutputProgress::Buffered,
        |_| Ok(()),
        |output, frame, _| {
            let frame = frame.as_picture_frame();
            completed.push(summary(
                frame,
                output,
                completed.len() as u64,
                summarize(frame),
            ));
            Ok(())
        },
    )?;
    Ok(DecodeFrameReport {
        threads,
        frames: completed,
    })
}

fn summary<T>(
    frame: PictureFrame<'_>,
    output: &crate::pipeline::PipelineFrame,
    output_index: u64,
    value: T,
) -> DecodeFrameSummary<T> {
    let (frame, chroma) = match frame {
        PictureFrame::Eight(frame) => (frame.info(), frame.u().map(Plane::visible_size)),
        PictureFrame::Ten(frame) => (frame.info(), frame.u().map(Plane::visible_size)),
    };
    let visible = frame.visible_luma_rect();
    DecodeFrameSummary {
        output_index,
        extended_layer_id: output.extended_layer_id,
        embedded_layer_id: output.embedded_layer_id,
        atlas_associations: output.output_effects.atlas.clone(),
        visible_luma_left: visible.x() as u32,
        visible_luma_top: visible.y() as u32,
        visible_luma_width: visible.width() as u32,
        visible_luma_height: visible.height() as u32,
        chroma_left: chroma
            .map(|_| (visible.x() >> usize::from(frame.pixel_format().subsampling_x())) as u32),
        chroma_top: chroma
            .map(|_| (visible.y() >> usize::from(frame.pixel_format().subsampling_y())) as u32),
        chroma_width: chroma.map(|size| size.width() as u32),
        chroma_height: chroma.map(|size| size.height() as u32),
        bit_depth: frame.bit_depth().bits(),
        pixel_format: frame.pixel_format(),
        value,
    }
}

#[cfg(test)]
#[path = "report_tests.rs"]
mod tests;
