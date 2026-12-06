// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot-decode` - the AV2 decode driver.
//!
//! This crate coordinates parsed AV2 bitstream facts from `splot-core` with
//! reconstruction and output state from `splot-recon`. It owns the structured
//! `decode/unsupported-feature` diagnostic API, local resource-limit policy
//! types, and a bounded raw byte stream planner. It also exposes a
//! [`DecodeContext`]/[`DecodeRuntimeConfig`] pair that owns the decode
//! threads. The stream planners consume either bounded
//! raw bytes or already parsed `splot-core` stream facts; the runtime decodes
//! planned streams to hash, raw, or Y4M byte output, or discards decoded output.
//! [`encoder_syntax`] exposes shared coding-block value types for block evidence
//! and encoder decision traces.
//! Enable the `block-evidence` Cargo feature to capture bounded block records.
//!
//! Feature tracking: `INFRA-DECODER-CRATE-SCAFFOLDING`,
//! `DECODE-UNSUPPORTED-DIAGNOSTIC-API`, `DECODE-LIMITS-RUNTIME-API`,
//! `DECODE-STREAM-STATE-PLANNER`, `DECODE-BYTE-STREAM-PLANNER`,
//! `DECODE-MINIMAL-TIER-RUNTIME-SUCCESS`,
//! `DECODE-GENERAL-INTRA-FRAME-FRONTIER`,
//! `DECODE-MINIMAL-RAW-RUNTIME-OUTPUT`,
//! `DECODE-Y4M-RUNTIME-OUTPUT`.
//!
//! Licensed under PolyForm Noncommercial 1.0.0; commercial use requires a
//! separate written license from Bartosz Tomczyk.

/// Stable rule id for the current unsupported decode diagnostic.
pub const UNSUPPORTED_FEATURE_RULE_ID: &str = "decode/unsupported-feature";

/// Runs `$body` with `$simd` bound to the baseline SIMD token: the AVX2
/// token directly where the baseline has it, since the closure `dispatch!`
/// wraps its body in is not inlined, else through `dispatch!`.
#[cfg(all(test, target_arch = "x86_64"))]
macro_rules! baseline_simd {
    ($simd:ident => $body:expr) => {
        match fearless_simd::Level::baseline().as_avx2() {
            Some($simd) => $body,
            None => fearless_simd::dispatch!(fearless_simd::Level::baseline(), $simd => $body),
        }
    };
}

#[cfg(all(test, target_arch = "aarch64"))]
macro_rules! baseline_simd {
    ($simd:ident => $body:expr) => {
        match fearless_simd::Level::baseline().as_neon() {
            Some($simd) => $body,
            None => fearless_simd::dispatch!(fearless_simd::Level::baseline(), $simd => $body),
        }
    };
}

/// [`baseline_simd`] for targets without an AVX2 or NEON baseline.
#[cfg(all(test, not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
macro_rules! baseline_simd {
    ($simd:ident => $body:expr) => {
        fearless_simd::dispatch!(fearless_simd::Level::baseline(), $simd => $body)
    };
}
#[cfg(test)]
pub(crate) use baseline_simd;

#[doc(hidden)]
pub mod bitstream;
#[cfg(feature = "block-evidence")]
pub mod block_evidence;
#[doc(hidden)]
pub mod codec_shared;
pub mod context;
mod decoder;
pub mod diagnostic;
pub mod encoder_syntax;
pub mod error;
#[doc(hidden)]
pub mod filters;
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
#[path = "../../../fuzz/decode_tile_payload_harness.rs"]
pub mod fuzzing;
pub mod hash_report;
mod output;
#[doc(hidden)]
pub mod pipeline;
#[doc(hidden)]
pub mod prediction;
#[doc(hidden)]
pub mod reference;
#[doc(hidden)]
pub mod residual;
pub mod runtime;
mod support;
#[cfg(test)]
#[path = "test_support_tests.rs"]
mod test_support;
#[doc(hidden)]
pub mod tile;

pub use bitstream::stream_plan;
pub use context::DecodeContext;
use core::fmt;
pub use decoder::{
    AtlasComposite, AtlasCompositionError, AtlasCompositor, AtlasResamplingFilter, BaseQuantizer,
    BaseQuantizerOrigin, CodedFrameEvent, DataProps, Decoder, DecoderSettings, FilmGrainState,
    ObuLocation, ParseAtlasResamplingFilterError, Picture, PictureFrame, PictureProvenance,
    PictureSamples, ResamplingFunction, SendStatus,
};
pub use diagnostic::{
    DecodeDiagnosticDetails, DecodeDiagnosticReport, DecodeMalformedSourceDetails,
    DecodeOutputErrorDetails, DecodeResourceLimitDetails, DecodeUnsupportedStructureDetails,
    MALFORMED_SOURCE_RULE_ID, OUTPUT_ERROR_RULE_ID, RESOURCE_LIMIT_RULE_ID,
};
pub use error::DecoderStateError;
pub use error::{DecodeError, DecodeHeaderStateError, DecodeReferenceStateError, Result};
pub use error::{DecodeOutputError, DecodeOutputOperation, DecodeUnsupportedFeature};
pub use hash_report::{
    DECODE_HASH_REPORT_BYTE_STREAM_ID, DECODE_HASH_REPORT_CONTRACT_ID,
    DECODE_HASH_REPORT_CONTRACT_VERSION, DECODE_HASH_REPORT_HASH_ALGORITHM_ID,
    DECODE_HASH_REPORT_RAW_INTERMEDIATE_OUTPUT_VARIANT, DECODE_HASH_REPORT_SHA256_DIGEST_HEX_LEN,
    DecodeHashEntry, DecodeHashFrame, DecodeHashReport, DecodeOutputVariant,
};
pub use pipeline::atlas::{AtlasAssociation, AtlasLayout, ExternalAtlases};
pub use reference::observation::{
    ReferenceFrameEvent, ReferenceMapping, ReferenceMappingOrigin, ReferencePicture,
    ReferenceSlotState, ReferenceSnapshot,
};
pub use runtime::DecodeRuntimeConfig;
pub use splot_core::headers::frame::FrameType;
pub use splot_core::simd::{CpuCapabilities, SelectedBackend, SimdPolicy, UnsupportedBackendError};
pub use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, TemporalLayerId};
pub use splot_parallel::{FrameDelay, ThreadCount};
pub use splot_recon::Y4mFrameRate;
pub use splot_recon::{
    BitDepth, PLANE_ALIGNMENT, PixelFormat, PlaneId, PlaneRect, PlaneRef, ReconSample,
};
pub use stream_plan::{
    DecodeIvfFrameContext, DecodeLayerSelection, DecodeObuSourceKind, DecodePlannedObu,
    DecodePlannedObuRole, DecodeSourceIssue, DecodeSourceIssueKind, DecodeStreamInput,
    DecodeStreamPlan, DecodeUnsupportedReason, DecodeUnsupportedStructure, EmbeddedLayerSelection,
    ExtendedLayerSelection, OperatingPointSelection, OperatingPointTracker, TemporalLayerSelection,
};

mod limits;

pub use limits::{
    DecodeLimitCheck, DecodeLimitError, DecodeLimitName, DecodeLimitOp, DecodeLimitResult,
    DecodeLimitThreshold, DecodeLimitUnit, DecodeLimits, DecodeOptions,
};

/// Severity for a [`DecodeDiagnostic`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DecodeSeverity {
    /// A fatal diagnostic that exits the requested decode operation.
    Error,
}

impl DecodeSeverity {
    /// Returns the stable text representation used by CLI rendering and JSON.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "Error",
        }
    }
}

impl fmt::Display for DecodeSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured diagnostic emitted by the decoder-facing API and rendered by the
/// CLI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct DecodeDiagnostic {
    /// Stable, machine-readable diagnostic rule id.
    pub rule_id: &'static str,
    /// Diagnostic severity.
    pub severity: DecodeSeverity,
    /// Optional AV2 spec section associated with the diagnostic.
    pub spec_section: Option<&'static str>,
    /// Human-readable diagnostic message.
    pub message: &'static str,
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/perf/kernel_timing.rs"]
mod kernel_timing;

#[cfg(test)]
#[path = "../../../tests/perf/kernel_backend.rs"]
mod kernel_backend;
