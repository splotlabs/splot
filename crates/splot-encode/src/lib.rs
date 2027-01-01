// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot-encode` — AV2 encoder API.
//!
//! [`Encoder`] takes owned [`SourceFrame`]s built for a validated [`Config`]
//! and returns one [`Packet`] (an AV2 Annex B temporal unit) per frame, with
//! [`FrameStats`]; from another thread a [`CancelToken`] stops it and a
//! [`Progress`] reads how far it has come. [`trace`] captures a bounded
//! record of its decisions.
//! [`y4m::Y4mReader`] reads input and [`ivf::IvfWriter`] writes
//! output. Speed presets are rows of [`PRESETS`]; rate control goes through
//! [`RateController`], fed by a lookahead that detects scene cuts and models
//! how much later frames reuse each frame. The key-frame tile writer takes CDF rows, contexts and
//! partition rules from `crate::encoder_syntax`; every coded frame is
//! tested against the decoders' output.
//!
//! Licensed under PolyForm Noncommercial 1.0.0; commercial use requires a
//! separate written license from Bartosz Tomczyk.

pub(crate) fn parse_simd_policy(value: &str) -> Option<splot_core::simd::SimdPolicy> {
    match value {
        "auto" => Some(splot_core::simd::SimdPolicy::Auto),
        "sse2" => Some(splot_core::simd::SimdPolicy::Sse2),
        "avx2" => Some(splot_core::simd::SimdPolicy::Avx2),
        "avx512" => Some(splot_core::simd::SimdPolicy::Avx512),
        "neon" => Some(splot_core::simd::SimdPolicy::Neon),
        _ => None,
    }
}

/// The backend that `SPLOT_SIMD` asks for, else the best one of the host. Without an explicit
/// request, a host below Ice Lake gets no AVX-512 kernels.
#[inline]
pub(crate) fn simd_backend() -> Option<splot_core::simd::SimdBackend> {
    use splot_core::simd::{SimdPolicy, detect_capabilities, resolve_backend};
    static BACKEND: std::sync::OnceLock<Option<splot_core::simd::SimdBackend>> =
        std::sync::OnceLock::new();
    *BACKEND.get_or_init(|| {
        let explicit = std::env::var("SPLOT_SIMD")
            .ok()
            .as_deref()
            .and_then(parse_simd_policy);
        let backend = resolve_backend(explicit.unwrap_or(SimdPolicy::Auto))
            .or_else(|_| resolve_backend(SimdPolicy::Auto))
            .ok()?;
        let wide =
            explicit == Some(SimdPolicy::Avx512) || detect_capabilities().has_avx512_icelake();
        Some(if wide {
            backend
        } else {
            backend.without_avx512()
        })
    })
}

#[cfg(test)]
pub(crate) fn test_simd_backend() -> splot_core::simd::SimdBackend {
    simd_backend().expect("supported host SIMD backend")
}

/// Stable in-place sort for small slices (`<= ~64` items) without pulling in
/// `core::slice::sort`'s multi-kilobyte driftsort monomorphization per type.
#[inline]
pub(crate) fn sort_small_by<T>(slice: &mut [T], mut less: impl FnMut(&T, &T) -> bool) {
    for i in 1..slice.len() {
        let mut j = i;
        while j > 0 && less(&slice[j], &slice[j - 1]) {
            slice.swap(j - 1, j);
            j -= 1;
        }
    }
}

#[inline]
pub(crate) fn sort_small_by_key<T, K: Ord>(slice: &mut [T], mut key: impl FnMut(&T) -> K) {
    sort_small_by(slice, |a, b| key(a) < key(b));
}

#[inline]
pub(crate) fn sort_small<T: Ord>(slice: &mut [T]) {
    sort_small_by(slice, |a, b| a < b);
}

macro_rules! debug_as_display {
    ($($t:ty),+ $(,)?) => {
        $(impl core::fmt::Debug for $t {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                core::fmt::Display::fmt(self, f)
            }
        })+
    };
}
debug_as_display!(
    Error,
    headers::EncoderHeaderError,
    PresetError,
    tile_writer::TileWriterError,
    encoder_syntax::EncoderSyntaxError,
    y4m::Y4mError,
);

mod bridge;
mod bru;
pub mod cancel;
mod cfl_filter;
#[doc(hidden)]
pub mod cli_driver;
mod coded_state;
pub mod config;
pub mod content;
pub mod encoder;
#[doc(hidden)]
pub mod encoder_syntax;
pub mod error;
pub mod extraction;
mod fast_hash;
mod fast_md;
#[cfg(test)]
mod fast_md_tests;
pub mod frame;
mod global_motion;
mod global_motion_search;
mod gop;
mod grain;
pub(crate) mod headers;
mod hme;
mod intra_frame;
#[cfg(test)]
mod intra_sota_tests;
mod intrabc;
pub mod ivf;
mod kernels;
mod level;
mod lookahead;
mod loop_filter;
mod mode_decision;
mod motion_search;
pub mod mux;
mod mvd_interp_search;
mod padded_source;
mod palette;
mod placed;
pub mod preset;
pub mod progress;
pub mod rate_control;
mod rd;
mod resize;
mod screen;
mod segmentation;
pub mod stats;
#[doc(hidden)]
pub mod symbol_encoder;
mod temporal_filter;
#[cfg(test)]
mod test_support;
mod tile_writer;
mod tip_frame;
mod tpl;
pub mod trace;
mod tx_choice;
mod tx_partition;
mod user_qm;
mod warp;
mod wavefront;
#[doc(hidden)]
pub mod write;
pub mod xpsnr;
pub mod y4m;

pub use cancel::CancelToken;
pub use config::{
    Config, ContentClass, FilmGrainBlockSize, MAX_FRAME_DIMENSION, PresetOrigin, RateControlMode,
    ResolvedConfig, ResolvedPreset, TileLayout, Tune,
};
pub use content::{
    ChromaSamplePosition, ContentDescription, ContentLightLevel, FrameHash, FrameMetadata,
    KeyFrameMetadata, MasteringDisplay,
};
pub use encoder::{Encoder, Packet, PacketDelay, StatsSink};
pub use error::{Error, Result};
pub use frame::{SourceFrame, SourcePlanes};
pub use mux::{MuxOptions, MuxStream, mux_streams};
pub use preset::{PRESETS, Preset, PresetError, PresetParams};
pub use progress::Progress;
pub use rate_control::{
    Cbr, ConstantQp, Crf, FirstPass, FramePlanInfo, FrameType, RateController, Vbr, max_qindex,
};
pub use splot_core::headers::sequence::{CroppingWindow, LevelIdx, ProfileIdc, Tier};
pub use splot_parallel::ThreadCount;
pub use splot_recon::{BitDepth, PixelFormat, PlaneRect, PlaneSize};
pub use stats::FrameStats;
pub use trace::{
    DecisionEvent, DecisionKind, DecisionTrace, DecisionTraceRequest, DecisionTraceStatus,
    DecisionTraceStop,
};
