// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! A decode-driver context that owns the decode threads plus byte-consuming and parsed-stream planning entry points.

use core::num::NonZeroUsize;
use std::io::Read;

use crate::DecodeHashReport;
use crate::DecodeOptions;
use crate::bitstream::byte_stream::{ReaderUnits, UnitSource, plan_byte_stream};
use crate::bitstream::stream_plan::DecodeStreamPlan;
use crate::error::Result;
use crate::pipeline::OutputProgress;
use crate::runtime::DecodeRuntimeConfig;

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
    OutputProgress,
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

    fn run<T>(
        reader: &mut (dyn Read + Send),
        options: &DecodeOptions,
        decode: impl FnOnce(&mut dyn UnitSource) -> Result<T>,
    ) -> Result<T> {
        decode(&mut ReaderUnits::new(reader, options.limits()))
    }

    fn write_stream(
        &self,
        reader: &mut (dyn Read + Send),
        options: &DecodeOptions,
        writer: &mut (dyn std::io::Write + Send),
        progress: OutputProgress,
        write: StreamWriter,
    ) -> Result<()> {
        Self::run(reader, options, |source| {
            write(source, options, &self.session, progress, writer)
        })
    }

    /// [`Self::decode_hash_report_reader`] over in-memory bytes.
    ///
    /// # Errors
    /// See [`Self::decode_hash_report_reader`].
    pub fn decode_hash_report_bytes(
        &self,
        bytes: &[u8],
        options: DecodeOptions,
    ) -> Result<DecodeHashReport> {
        self.decode_hash_report_reader(bytes, options)
    }

    /// Decodes the supported envelope and returns a deterministic hash report.
    ///
    /// # Errors
    /// Returns [`crate::DecodeError`] for read failures, malformed sources, unsupported structures, runtime-tier rejections, resource-limit failures, thread failures, or reconstruction model errors.
    pub fn decode_hash_report_reader<R: Read + Send>(
        &self,
        mut reader: R,
        options: DecodeOptions,
    ) -> Result<DecodeHashReport> {
        Self::run(&mut reader, &options, |source| {
            crate::output::hash::decode_hash_report_from_plan(
                source,
                &options,
                self.threads(),
                &self.session,
            )
        })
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
        Self::run(&mut reader, &options, |source| {
            crate::output::raw::discard_raw_stream_from_plan(source, &options, &self.session)
        })
    }

    /// [`Self::decode_raw_reader`] over in-memory bytes.
    ///
    /// # Errors
    /// See [`Self::decode_raw_reader`].
    pub fn decode_raw_bytes<W: std::io::Write + Send>(
        &self,
        mut bytes: &[u8],
        options: DecodeOptions,
        mut writer: W,
    ) -> Result<()> {
        self.write_stream(
            &mut bytes,
            &options,
            &mut writer,
            OutputProgress::InMemory,
            crate::output::raw::write_raw_stream_from_plan,
        )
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
            OutputProgress::BeforeRead,
            crate::output::raw::write_raw_stream_from_plan,
        )
    }

    /// [`Self::decode_y4m_reader`] over in-memory bytes.
    ///
    /// # Errors
    /// See [`Self::decode_y4m_reader`].
    pub fn decode_y4m_bytes<W: std::io::Write + Send>(
        &self,
        mut bytes: &[u8],
        options: DecodeOptions,
        mut writer: W,
    ) -> Result<()> {
        self.write_stream(
            &mut bytes,
            &options,
            &mut writer,
            OutputProgress::InMemory,
            crate::output::y4m::write_y4m_stream_to_writer,
        )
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
            OutputProgress::BeforeRead,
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
