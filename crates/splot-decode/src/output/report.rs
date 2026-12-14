// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Collects one caller-defined value and the visible geometry of each output frame.

use core::num::NonZeroUsize;

use splot_recon::{PixelFormat, Plane};

use crate::bitstream::byte_stream::UnitSource;
use crate::error::Result;
use crate::{DecodeOptions, PictureFrame};

macro_rules! pub_generic_structs {
    ($($(#[$m:meta])* pub struct $n:ident<T> { $(pub $f:ident : $t:ty),* $(,)? })*) => {$(
        $(#[$m])*
        pub struct $n<T> { $(#[doc = concat!("`", stringify!($f), "`.")] pub $f: $t,)* }
    )*};
}
pub_generic_structs! {
    /// Ordered results for the raw intermediate frames of one decode.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct DecodeFrameReport<T> { pub threads: NonZeroUsize, pub frames: Vec<DecodeFrameSummary<T>> }
    /// Visible geometry and layer metadata paired with a caller-defined value.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct DecodeFrameSummary<T> {
        pub output_index: u64, pub visible_luma_left: u32, pub visible_luma_top: u32,
        pub visible_luma_width: u32, pub visible_luma_height: u32,
        pub chroma_left: Option<u32>, pub chroma_top: Option<u32>,
        pub chroma_width: Option<u32>, pub chroma_height: Option<u32>,
        pub bit_depth: u8, pub pixel_format: PixelFormat,
        pub extended_layer_id: crate::ExtendedLayerId,
        pub embedded_layer_id: crate::EmbeddedLayerId,
        pub atlas_associations: Vec<crate::AtlasAssociation>, pub value: T,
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
