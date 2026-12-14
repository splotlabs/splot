// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! A decode-driver context owning decode threads and byte/reader decode entry points.

use core::num::NonZeroUsize;
use std::io::Read;

use splot_core::simd::SelectedBackend;

use crate::DecodeOptions;
use crate::bitstream::byte_stream::{ReaderUnits, UnitSource, plan_byte_stream};
use crate::bitstream::stream_plan::DecodeStreamPlan;
use crate::error::Result;
use crate::runtime::DecodeRuntimeConfig;
use crate::{DecodeFrameReport, PictureFrame};

pub_structs! {
    /// A decode context.
    #[derive(Debug)]
    pub struct DecodeContext {
        runtime: DecodeRuntimeConfig, threads: NonZeroUsize,
        session: crate::pipeline::DecodeSession,
    }
}
type StreamWriter = fn(
    &mut dyn UnitSource,
    &DecodeOptions,
    &crate::pipeline::DecodeSession,
    &mut (dyn std::io::Write + Send),
) -> Result<()>;

macro_rules! stream_decode_pair {
    ($($bytes_fn:ident, $reader_fn:ident, $writer:path, $label:literal;)+) => {$(
        #[doc = concat!("Decodes in-memory bytes and streams ", $label, ".\n\n# Errors\nSee [`Self::", stringify!($reader_fn), "`].")]
        pub fn $bytes_fn<W: std::io::Write + Send>(&self, bytes: &[u8], options: DecodeOptions, writer: W) -> Result<()> {
            self.$reader_fn(bytes, options.with_independent_input(true), writer)
        }
        #[doc = concat!("Decodes the supported envelope and streams ", $label, ".\n\n# Errors\nReturns [`crate::DecodeError`] on input, decode, or writer failures.")]
        pub fn $reader_fn<R: Read + Send, W: std::io::Write + Send>(&self, mut reader: R, options: DecodeOptions, mut writer: W) -> Result<()> {
            self.write_stream(&mut reader, &options, &mut writer, $writer)
        }
    )+};
}
impl DecodeContext {
    /// Creates a decode context, validates its SIMD policy, and starts its row scheduler.
    ///
    /// # Errors
    /// Returns [`crate::DecodeError::UnsupportedBackend`] or [`crate::DecodeError::Pool`].
    pub fn new(runtime: DecodeRuntimeConfig) -> Result<Self> {
        let backend = splot_core::simd::resolve_backend(runtime.simd_policy)?;
        let threads = runtime.thread_count.resolve();
        let frame_delay = runtime.frame_delay.resolve(threads);
        let rows = crate::pipeline::row_scheduler(threads, backend)?;
        Ok(Self {
            runtime,
            threads,
            session: crate::pipeline::DecodeSession::new(frame_delay, rows, backend),
        })
    }
    /// Supplies external atlas metadata for each decode on this context.
    #[must_use]
    pub fn with_external_atlases(mut self, atlases: crate::ExternalAtlases) -> Self {
        self.session.external_atlases = atlases;
        self
    }
    pub_getters! {
        "The concrete SIMD backend selected when this context opened." #[must_use] const fn selected_backend(&self) -> SelectedBackend => self.session.backend().kind();
        "The resolved, non-zero requested frame-pipelining policy." #[must_use] fn frame_delay(&self) -> NonZeroUsize => self.session.frame_delay();
        "The runtime (non-bitstream) configuration." #[must_use] fn runtime(&self) -> &DecodeRuntimeConfig => &self.runtime;
        "The resolved, non-zero thread count." #[must_use] fn threads(&self) -> NonZeroUsize => self.threads;
        "Builds a deterministic plan over raw AV2 Annex B or IVF bytes.\n\n# Errors\nReturns [`crate::DecodeError`] on malformed, unsupported, limit, or pool errors." fn plan_bytes(bytes: &[u8], options: DecodeOptions) -> Result<DecodeStreamPlan> => plan_byte_stream(bytes, &options);
    }
    /// [`Self::decode_frame_report_reader`] over in-memory bytes.
    ///
    /// # Errors
    /// See [`Self::decode_frame_report_reader`].
    pub fn decode_frame_report_bytes<T>(
        &self,
        bytes: &[u8],
        options: DecodeOptions,
        summarize: impl FnMut(PictureFrame<'_>) -> T,
    ) -> Result<DecodeFrameReport<T>> {
        self.decode_frame_report_reader(bytes, options, summarize)
    }
    fn write_stream(
        &self,
        reader: &mut (dyn Read + Send),
        options: &DecodeOptions,
        writer: &mut (dyn std::io::Write + Send),
        write: StreamWriter,
    ) -> Result<()> {
        write(
            &mut ReaderUnits::new(reader, options.limits()),
            options,
            &self.session,
            writer,
        )
    }
    /// Collects one value per visible output frame before film-grain synthesis.
    ///
    /// # Errors
    /// Returns a decode error on invalid input, I/O, unsupported features, or resource limits.
    pub fn decode_frame_report_reader<R: Read + Send, T>(
        &self,
        mut reader: R,
        options: DecodeOptions,
        summarize: impl FnMut(PictureFrame<'_>) -> T,
    ) -> Result<DecodeFrameReport<T>> {
        let mut src = ReaderUnits::new(&mut reader, options.limits());
        crate::output::report::collect(&mut src, &options, self.threads(), &self.session, summarize)
    }
    /// Decodes the supported envelope and discards each displayed frame.
    ///
    /// # Errors
    /// Returns [`crate::DecodeError`] on input, parse, unsupported, limit, or decode failures.
    pub fn decode_discard_reader<R: Read + Send>(
        &self,
        mut reader: R,
        options: DecodeOptions,
    ) -> Result<()> {
        let mut src = ReaderUnits::new(&mut reader, options.limits());
        crate::output::raw::discard_raw_stream_from_plan(&mut src, &options, &self.session)
    }
    stream_decode_pair! {
        decode_raw_bytes, decode_raw_reader, crate::output::raw::write_raw_stream_from_plan, "raw sample bytes";
        decode_y4m_bytes, decode_y4m_reader, crate::output::y4m::write_y4m_stream_to_writer, "a Y4M stream";
    }
    #[cfg(test)]
    pub(crate) fn decode_buffers(
        &self,
    ) -> Option<std::sync::Arc<crate::support::decode_buffers::DecodeBuffers>> {
        self.session.buffers()
    }
}
#[cfg(test)]
#[path = "context_tests.rs"]
mod tests;
