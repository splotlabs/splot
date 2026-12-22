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

#[inline]
fn resolved_encoder_simd() -> (bool, Option<splot_core::simd::ResolvedBackend>) {
    static RESOLVED: std::sync::OnceLock<(bool, Option<splot_core::simd::ResolvedBackend>)> =
        std::sync::OnceLock::new();
    *RESOLVED.get_or_init(|| {
        let explicit = std::env::var("SPLOT_SIMD")
            .ok()
            .as_deref()
            .and_then(parse_simd_policy);
        let policy = explicit.unwrap_or(splot_core::simd::SimdPolicy::Auto);
        let explicit_avx512 = explicit == Some(splot_core::simd::SimdPolicy::Avx512);
        let resolved = splot_core::simd::resolve_backend(policy)
            .ok()
            .or_else(|| splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).ok());
        (explicit_avx512, resolved)
    })
}

#[inline]
pub(crate) fn simd_backend() -> Option<splot_core::simd::SimdBackend> {
    resolved_encoder_simd()
        .1
        .map(splot_core::simd::ResolvedBackend::backend)
}

#[inline]
pub(crate) fn kernel_selection() -> splot_recon::KernelSelection {
    let (explicit_avx512, resolved) = resolved_encoder_simd();
    let Some(resolved) = resolved else {
        return splot_recon::KernelSelection::default();
    };
    #[cfg(target_arch = "x86_64")]
    if explicit_avx512 || resolved.avx512_token().is_some() {
        return splot_recon::KernelSelection::of(resolved);
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (explicit_avx512, resolved);
    splot_recon::KernelSelection::default()
}

#[cfg(test)]
pub(crate) fn test_simd_backend() -> splot_core::simd::SimdBackend {
    simd_backend().expect("supported host SIMD backend")
}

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
mod intrabc;
pub mod ivf;
mod kernels;
mod level;
mod lookahead;
mod loop_filter;
mod mode_decision;
mod motion_search;
pub mod mux;
mod padded_source;
mod palette;
pub mod preset;
pub mod progress;
pub mod rate_control;
mod rd;
mod resize;
mod screen;
mod segmentation;
pub mod stats;
#[cfg(feature = "search-observer")]
mod study;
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
mod user_qm;
mod warp;
mod wavefront;
#[doc(hidden)]
pub mod write;
pub mod y4m;

pub use cancel::CancelToken;
pub use config::{
    Config, FilmGrainBlockSize, MAX_FRAME_DIMENSION, PresetOrigin, RateControlMode, ResolvedConfig,
    ResolvedPreset, TileLayout, Tune,
};
pub use content::{
    ChromaSamplePosition, ContentDescription, ContentLightLevel, FrameHash, FrameMetadata,
    KeyFrameMetadata, MasteringDisplay,
};
pub use encoder::{Encoder, Packet, PacketDelay, StatsSink};
pub use error::{Error, Result};
pub use frame::SourceFrame;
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
