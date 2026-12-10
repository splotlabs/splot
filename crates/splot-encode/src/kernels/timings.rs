// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Run with `cargo test --release -p splot-encode --lib encoder_kernel_timings -- --ignored --nocapture --test-threads=1`.
//! Set `SPLOT_KERNEL` to a case name substring to measure just matching cases.

pub(super) mod registration;

use std::hint::black_box;

#[path = "../../../../tests/perf/kernel_timing.rs"]
#[allow(
    dead_code,
    reason = "Each test target uses a subset of the shared timing helpers."
)]
pub(super) mod kernel_timing;

use splot_recon::BitDepth;

use super::*;
use kernel_timing::{Fixture, KernelSource};

const MASK_LENGTHS: [usize; 9] = [7, 8, 9, 15, 16, 17, 64, 256, 1024];

fn samples(len: usize, depth: BitDepth, mut state: u32) -> Vec<u16> {
    (0..len)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> (32 - depth.bits())) as u16
        })
        .collect()
}

fn check_diff_mask(label: &str, src: &[u16], pred: &[u16], shift: u32) {
    let [mut reference, mut actual] = std::array::from_fn(|_| vec![255; src.len() + 1]);
    ScalarKernels.diff_mask(src, pred, shift, &mut reference);
    compound::diff_mask_simd(src, pred, shift, &mut actual);
    for (i, (&value, &want)) in actual.iter().zip(&reference).enumerate() {
        assert_eq!(value, want, "{label}, storage offset {i}");
    }
}

fn build_backend() -> &'static str {
    let level = fearless_simd::Level::baseline();
    match level {
        #[cfg(target_arch = "aarch64")]
        fearless_simd::Level::Neon(_) => "neon",
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        fearless_simd::Level::Avx512(_) => "avx512",
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        fearless_simd::Level::Avx2(_) => "avx2",
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        fearless_simd::Level::Sse4_2(_) => "sse4.2",
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        fearless_simd::Level::Sse2(_) => "sse2",
        #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
        fearless_simd::Level::WasmSimd128(_) => "simd128",
        _ if level.is_fallback() => "fallback",
        _ => "unknown",
    }
}

#[test]
#[ignore = "isolated kernel timings"]
fn encoder_kernel_timings() {
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        registration::register(depth, &samples(2048, depth, 1), &samples(2048, depth, 7));
    }
}

#[test]
fn diff_mask_matches_reference_at_timing_sizes() {
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        let mut source = samples(1024, depth, 1);
        let mut prediction = samples(1024, depth, 7);
        let max = (1u16 << depth.bits()) - 1;
        source[..4].copy_from_slice(&[0, max, max, 0]);
        prediction[..4].copy_from_slice(&[max, 0, max, 0]);
        let shift = u32::from(depth.bits()) - 8;
        for len in MASK_LENGTHS {
            let label = format!("{depth:?}, {len} samples");
            check_diff_mask(&label, &source[..len], &prediction[..len], shift);
        }
    }
}
