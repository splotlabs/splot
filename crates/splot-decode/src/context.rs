// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! A decode-driver context that owns the decode threads plus byte-consuming and parsed-stream planning entry points.

use core::num::NonZeroUsize;
use std::io::Read;

use crate::DecodeOptions;
use crate::bitstream::byte_stream::{ReaderUnits, UnitSource, plan_byte_stream};
use crate::bitstream::stream_plan::DecodeStreamPlan;
use crate::error::Result;
use crate::runtime::DecodeRuntimeConfig;
use crate::{DecodeFrameReport, PictureFrame};

/// A decode context.
#[derive(Debug)]
pub struct DecodeContext {
    runtime: DecodeRuntimeConfig,
    threads: NonZeroUsize,
    session: crate::pipeline::DecodeSession,
}

use splot_core::simd::SelectedBackend;

type StreamWriter = fn(
    &mut dyn UnitSource,
    &DecodeOptions,
    &crate::pipeline::DecodeSession,
    &mut (dyn std::io::Write + Send),
) -> Result<()>;

impl DecodeContext {
    /// Creates a decode context, validates its SIMD policy, and starts its row scheduler.
    ///
    /// # Errors
    /// Returns [`crate::DecodeError::UnsupportedBackend`] if the requested SIMD policy cannot run on this host, or [`crate::DecodeError::Pool`] if a worker thread cannot start.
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

    /// The concrete SIMD backend selected when this context opened.
    #[must_use]
    pub const fn selected_backend(&self) -> SelectedBackend {
        self.session.backend().kind()
    }

    /// The resolved, non-zero requested frame-pipelining policy.
    #[must_use]
    pub fn frame_delay(&self) -> NonZeroUsize {
        self.session.frame_delay()
    }

    /// The runtime (non-bitstream) configuration.
    #[must_use]
    pub fn runtime(&self) -> &DecodeRuntimeConfig {
        &self.runtime
    }

    /// The resolved, non-zero thread count.
    #[must_use]
    pub fn threads(&self) -> NonZeroUsize {
        self.threads
    }

    /// Builds a deterministic plan over raw AV2 Annex B or IVF bytes.
    ///
    /// # Errors
    /// Returns [`crate::DecodeError`] for malformed sources, unsupported structures, local decode resource-limit failures, or pool failures.
    pub fn plan_bytes(bytes: &[u8], options: DecodeOptions) -> Result<DecodeStreamPlan> {
        plan_byte_stream(bytes, &options)
    }

    fn write_stream(
        &self,
        reader: &mut (dyn Read + Send),
        options: &DecodeOptions,
        writer: &mut (dyn std::io::Write + Send),
        write: StreamWriter,
    ) -> Result<()> {
        let mut source = ReaderUnits::new(reader, options.limits());
        write(&mut source, options, &self.session, writer)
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

    /// Collects one value per visible output frame before film-grain synthesis.
    ///
    /// The callback borrows each frame in output order. A later decode error discards
    /// the report but cannot undo side effects of earlier callbacks.
    ///
    /// # Errors
    /// Returns a decode error for invalid input, I/O failures, unsupported features or resource limits.
    pub fn decode_frame_report_reader<R: Read + Send, T>(
        &self,
        mut reader: R,
        options: DecodeOptions,
        summarize: impl FnMut(PictureFrame<'_>) -> T,
    ) -> Result<DecodeFrameReport<T>> {
        let mut source = ReaderUnits::new(&mut reader, options.limits());
        crate::output::report::collect(
            &mut source,
            &options,
            self.threads(),
            &self.session,
            summarize,
        )
    }

    /// Decodes the supported envelope and discards each displayed frame.
    ///
    /// # Errors
    /// Returns [`crate::DecodeError`] for read failures, malformed sources, unsupported structures, runtime-tier rejections, resource-limit failures, thread failures, or reconstruction model errors.
    pub fn decode_discard_reader<R: Read + Send>(
        &self,
        mut reader: R,
        options: DecodeOptions,
    ) -> Result<()> {
        let mut source = ReaderUnits::new(&mut reader, options.limits());
        crate::output::raw::discard_raw_stream_from_plan(&mut source, &options, &self.session)
    }

    /// [`Self::decode_raw_reader`] over in-memory bytes.
    ///
    /// # Errors
    /// See [`Self::decode_raw_reader`].
    pub fn decode_raw_bytes<W: std::io::Write + Send>(
        &self,
        bytes: &[u8],
        options: DecodeOptions,
        writer: W,
    ) -> Result<()> {
        self.decode_raw_reader(bytes, options.with_independent_input(true), writer)
    }

    /// Decodes the supported envelope and streams raw sample bytes.
    ///
    /// # Errors
    /// Returns [`crate::DecodeError`] for read failures, malformed sources, unsupported structures, runtime-tier rejections, resource-limit failures, thread failures, reconstruction model errors, raw serialization errors, or caller-writer I/O errors.
    pub fn decode_raw_reader<R: Read + Send, W: std::io::Write + Send>(
        &self,
        mut reader: R,
        options: DecodeOptions,
        mut writer: W,
    ) -> Result<()> {
        self.write_stream(
            &mut reader,
            &options,
            &mut writer,
            crate::output::raw::write_raw_stream_from_plan,
        )
    }

    /// [`Self::decode_y4m_reader`] over in-memory bytes.
    ///
    /// # Errors
    /// See [`Self::decode_y4m_reader`].
    pub fn decode_y4m_bytes<W: std::io::Write + Send>(
        &self,
        bytes: &[u8],
        options: DecodeOptions,
        writer: W,
    ) -> Result<()> {
        self.decode_y4m_reader(bytes, options.with_independent_input(true), writer)
    }

    /// Decodes the supported envelope and streams a Y4M stream.
    ///
    /// # Errors
    /// Returns [`crate::DecodeError`] for read failures, malformed sources, unsupported structures, runtime-tier rejections, resource-limit failures, thread failures, reconstruction model errors, Y4M serialization errors, or caller-writer I/O errors.
    pub fn decode_y4m_reader<R: Read + Send, W: std::io::Write + Send>(
        &self,
        mut reader: R,
        options: DecodeOptions,
        mut writer: W,
    ) -> Result<()> {
        self.write_stream(
            &mut reader,
            &options,
            &mut writer,
            crate::output::y4m::write_y4m_stream_to_writer,
        )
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
