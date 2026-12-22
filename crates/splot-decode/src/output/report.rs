// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Collects one caller-defined value and the visible geometry of each output frame.

use core::num::NonZeroUsize;

use splot_recon::{PixelFormat, Plane};

use crate::bitstream::byte_stream::UnitSource;
use crate::error::Result;
use crate::{DecodeOptions, PictureFrame};

macro_rules! pub_generic_structs {
    ($($(#[$m:meta])* pub struct $n:ident<T> { $($(#[$fm:meta])* pub $f:ident : $t:ty),* $(,)? })*) => {$(
        $(#[$m])*
        pub struct $n<T> { $($(#[$fm])* pub $f: $t,)* }
    )*};
}
pub_generic_structs! {
    /// Ordered results for the raw intermediate frames of one decode.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct DecodeFrameReport<T> {
        /// Worker threads that the decode used.
        pub threads: NonZeroUsize,
        /// One summary per picture, in output order.
        pub frames: Vec<DecodeFrameSummary<T>>,
    }
    /// Visible geometry and layer metadata paired with a caller-defined value.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct DecodeFrameSummary<T> {
        /// Zero-based position of the picture in output order.
        pub output_index: u64,
        /// Left edge of the visible area, in luma samples.
        pub visible_luma_left: u32,
        /// Top edge of the visible area, in luma samples.
        pub visible_luma_top: u32,
        /// Width of the visible area, in luma samples.
        pub visible_luma_width: u32,
        /// Height of the visible area, in luma samples.
        pub visible_luma_height: u32,
        /// Left edge of the visible area, in chroma samples; `None` for a monochrome picture.
        pub chroma_left: Option<u32>,
        /// Top edge of the visible area, in chroma samples; `None` for a monochrome picture.
        pub chroma_top: Option<u32>,
        /// Width of the visible area, in chroma samples; `None` for a monochrome picture.
        pub chroma_width: Option<u32>,
        /// Height of the visible area, in chroma samples; `None` for a monochrome picture.
        pub chroma_height: Option<u32>,
        /// Bits per sample, 8 or 10.
        pub bit_depth: u8,
        /// Chroma format of the picture.
        pub pixel_format: PixelFormat,
        /// Extended layer of the picture.
        pub extended_layer_id: crate::ExtendedLayerId,
        /// Embedded layer of the picture.
        pub embedded_layer_id: crate::EmbeddedLayerId,
        /// Atlases that the picture belongs to.
        pub atlas_associations: Vec<crate::AtlasAssociation>,
        /// What the caller's function returned for the picture.
        pub value: T,
    }
}
pub(crate) fn collect<T>(
    source: &mut dyn UnitSource,
    options: &DecodeOptions,
    threads: NonZeroUsize,
    session: &crate::pipeline::DecodeSession,
    mut summarize: impl FnMut(PictureFrame<'_>) -> T,
) -> Result<DecodeFrameReport<T>> {
    let mut frames = Vec::new();
    crate::pipeline::emit_frames(
        source,
        &options.with_skip_film_grain(true),
        session,
        crate::pipeline::OutputProgress::Buffered,
        |_| Ok(()),
        |output, frame, _| {
            let pf = frame.as_picture_frame();
            frames.push(summary(pf, output, frames.len() as u64, summarize(pf)));
            Ok(())
        },
    )?;
    Ok(DecodeFrameReport { threads, frames })
}
fn summary<T>(
    frame: PictureFrame<'_>,
    output: &crate::pipeline::PipelineFrame,
    output_index: u64,
    value: T,
) -> DecodeFrameSummary<T> {
    let (info, chroma) = match frame {
        PictureFrame::Eight(f) => (f.info(), f.u().map(Plane::visible_size)),
        PictureFrame::Ten(f) => (f.info(), f.u().map(Plane::visible_size)),
    };
    let visible = info.visible_luma_rect();
    let fmt = info.pixel_format();
    DecodeFrameSummary {
        output_index,
        extended_layer_id: output.extended_layer_id,
        embedded_layer_id: output.embedded_layer_id,
        atlas_associations: output.output_effects.atlas.clone(),
        visible_luma_left: visible.x() as u32,
        visible_luma_top: visible.y() as u32,
        visible_luma_width: visible.width() as u32,
        visible_luma_height: visible.height() as u32,
        chroma_left: chroma.map(|_| (visible.x() >> usize::from(fmt.subsampling_x())) as u32),
        chroma_top: chroma.map(|_| (visible.y() >> usize::from(fmt.subsampling_y())) as u32),
        chroma_width: chroma.map(|s| s.width() as u32),
        chroma_height: chroma.map(|s| s.height() as u32),
        bit_depth: info.bit_depth().bits(),
        pixel_format: fmt,
        value,
    }
}
#[cfg(test)]
#[path = "report_tests.rs"]
mod tests;
