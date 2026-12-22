// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Non-bitstream runtime configuration for the decode driver.

use splot_core::simd::SimdPolicy;
use splot_parallel::{FrameDelay, ThreadCount};

pub_structs! {
    /// Runtime (non-bitstream) decode knobs.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct DecodeRuntimeConfig {
        /// Worker threads that decode; `Auto`, the default, uses one per available logical core.
        pub thread_count: ThreadCount,
        /// Most frames in flight at once; `Auto`, the default, uses the thread count.
        pub frame_delay: FrameDelay,
        /// SIMD backend to use; the default picks the best one of the host.
        pub simd_policy: SimdPolicy,
    }
}
impl DecodeRuntimeConfig {
    pub_getters! {
        "Builds a runtime config with the given thread-count policy." #[must_use] fn new(thread_count: ThreadCount) -> Self => Self { thread_count, frame_delay: FrameDelay::Auto, simd_policy: SimdPolicy::Auto };
        "Returns the config with the given frame-pipelining depth policy." #[must_use] fn with_frame_delay(self, frame_delay: FrameDelay) -> Self => Self { frame_delay, ..self };
        "Returns the config with the given startup SIMD backend policy." #[must_use] const fn with_simd_policy(self, simd_policy: SimdPolicy) -> Self => Self { simd_policy, ..self };
    }
}
