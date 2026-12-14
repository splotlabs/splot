// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Isolated motion compensation and residual-transform timings.
#![cfg(test)]

#[path = "../../../tests/perf/kernel_backend.rs"]
mod common;
#[path = "../../../tests/perf/kernel_timing.rs"]
mod kernel_timing;
#[path = "motion_transform_kernels/matrix.rs"]
mod matrix;
#[path = "../src/inverse_transform_reference_tests.rs"]
mod transform_reference;

use common::policy_and_backend;
use splot_core::simd::{ResolvedBackend, SimdPolicy};
use splot_recon::*;
use std::hint::black_box;

const SAMPLE_SEED: u32 = 0x1234_5678;

fn samples<T: ReconSample>(depth: BitDepth) -> Vec<T> {
    let mut state = SAMPLE_SEED;
    (0..64 * 64).map(|_| sample(&mut state, depth)).collect()
}

fn sample<T: ReconSample>(state: &mut u32, depth: BitDepth) -> T {
    *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    T::try_from_u16((*state >> 16) as u16 & depth.max_sample()).unwrap()
}

fn quantized_samples(depth: BitDepth) -> Vec<i32> {
    samples::<u16>(depth)
        .iter()
        .map(|&v| i32::from(v) - i32::from(depth.max_sample() / 2))
        .collect()
}

fn check_samples<T: ReconSample>(label: &str, actual: &[T], expected: &[u16]) {
    assert_eq!(actual.len(), expected.len(), "{label}");
    for (i, (&value, &want)) in actual.iter().zip(expected).enumerate() {
        assert_eq!(value.to_u16(), want, "{label}, storage offset {i}");
    }
}

fn reference_outer(params: &InverseTransform2dOuter, coefs: &[i32]) -> Vec<i32> {
    let (w, h) = (1usize << params.log2_width, 1usize << params.log2_height);
    let (aw, ah) = (w.min(32), h.min(32));
    let mut adjusted = vec![0; aw * ah];
    if params.lossless && params.plane_tx_type_is_idtx {
        let down = 3 - u32::from(aw * ah > 256);
        for (out, &c) in adjusted.iter_mut().zip(coefs) {
            *out = c >> down;
        }
    } else {
        let inner = InverseTransform2d {
            log2_width: params.log2_width,
            log2_height: params.log2_height,
            lossless: params.lossless,
            row_type: params.row_type,
            col_type: params.col_type,
            row_shift: params.row_shift,
            col_shift: params.col_shift,
            bit_depth: params.bit_depth,
        };
        transform_reference::reference_transform_2d(&inner, coefs, &mut adjusted);
    }
    for i in 0..adjusted.len() {
        match params.dpcm {
            Some(DpcmDirection::Horizontal) if i % aw != 0 => {
                adjusted[i] = adjusted[i].wrapping_add(adjusted[i - 1]);
            }
            Some(DpcmDirection::Vertical) if i >= aw => {
                adjusted[i] = adjusted[i].wrapping_add(adjusted[i - aw]);
            }
            _ => {}
        }
    }
    (0..w * h)
        .map(|i| adjusted[(i / w * ah / h) * aw + (i % w * aw / w)])
        .collect()
}

fn transforms<T: ReconSample>(
    selection: (SimdPolicy, ResolvedBackend),
    depth: BitDepth,
    check_only: bool,
) {
    let (coefs, prediction) = (quantized_samples(depth), samples::<T>(depth));
    for w in [4usize, 8, 16, 32] {
        matrix::transform_adds(
            selection,
            depth,
            w,
            &coefs[..w * w],
            &prediction[..w * w],
            check_only,
        );
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn residual() {
    let selection = policy_and_backend();
    transforms::<u8>(selection, BitDepth::Eight, false);
    transforms::<u16>(selection, BitDepth::Ten, false);
}
