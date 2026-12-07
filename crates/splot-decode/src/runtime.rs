// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Non-bitstream runtime configuration for the decode driver.

use splot_core::simd::SimdPolicy;
use splot_parallel::{FrameDelay, ThreadCount};

/// Runtime (non-bitstream) decode knobs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct DecodeRuntimeConfig {
    /// Worker-thread policy. Defaults to [`ThreadCount::Auto`].
    pub thread_count: ThreadCount,
    /// Frame-pipelining depth policy.
    pub frame_delay: FrameDelay,
    /// Startup SIMD backend policy. Defaults to [`SimdPolicy::Auto`].
    pub simd_policy: SimdPolicy,
}

impl DecodeRuntimeConfig {
    /// Builds a runtime config with the given thread-count policy.
    #[must_use]
    pub fn new(thread_count: ThreadCount) -> Self {
        Self {
            thread_count,
            frame_delay: FrameDelay::Auto,
            simd_policy: SimdPolicy::Auto,
        }
    }

    /// Returns the config with the given frame-pipelining depth policy.
    #[must_use]
    pub fn with_frame_delay(mut self, frame_delay: FrameDelay) -> Self {
        self.frame_delay = frame_delay;
        self
    }

    /// Returns the config with the given startup SIMD backend policy.
    #[must_use]
    pub const fn with_simd_policy(mut self, simd_policy: SimdPolicy) -> Self {
        self.simd_policy = simd_policy;
        self
    }
}
