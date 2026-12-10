// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Isolated motion compensation, optical flow and residual-transform timings.
#![cfg(test)]

#[path = "motion_transform_kernels/blocks.rs"]
mod blocks;
#[path = "motion_transform_kernels/coefficients.rs"]
mod coefficients;
#[path = "../../../tests/perf/kernel_backend.rs"]
mod common;
#[path = "motion_transform_kernels/flow.rs"]
mod flow;
#[path = "motion_transform_kernels/ist.rs"]
mod ist;
#[path = "../src/secondary_transform_reference_tests.rs"]
mod ist_reference;
#[path = "../../../tests/perf/kernel_timing.rs"]
mod kernel_timing;
#[path = "motion_transform_kernels/matrix.rs"]
mod matrix;
#[path = "motion_transform_kernels/refinement.rs"]
mod refinement;
#[path = "motion_transform_kernels/residual.rs"]
mod residual;
#[path = "motion_transform_kernels/subpel.rs"]
mod subpel;
#[path = "../src/subpel_mc/filters.rs"]
mod subpel_filters;
#[path = "support/subpel_oracle.rs"]
mod subpel_oracle;
use subpel_filters::SUBPEL_FILTERS;
#[path = "motion_transform_kernels/warp.rs"]
mod warp;

#[path = "../src/inverse_transform_reference_tests.rs"]
mod transform_reference;

use common::policy_and_backend;
use kernel_timing::{Fixture, KernelSource};
use splot_core::simd::{ResolvedBackend, SimdBackend, SimdPolicy};
use splot_recon::*;
use std::hint::black_box;

const SAMPLE_SEED: u32 = 0x1234_5678;

type Selection = (SimdPolicy, ResolvedBackend);

fn production_fixture<'a>(
    (policy, resolved): Selection,
    label: &'a str,
    descriptor: &'a str,
    input_fingerprint: u64,
    (implementation, source): (&'a str, KernelSource<'a>),
) -> Fixture<'a> {
    Fixture {
        workload_id: label,
        descriptor,
        input_fingerprint,
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation,
        source,
        production_dispatch: true,
    }
}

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

fn predict_params(bit_depth: BitDepth, size: usize) -> SubpelPredictParams {
    SubpelPredictParams {
        interp: InterpolationFilter::EightTap,
        w: size,
        h: size,
        start_x: 12 * 1024 + 320,
        start_y: 12 * 1024 + 640,
        step_x: 1024,
        step_y: 1024,
        first_x: 0,
        first_y: 0,
        last_x: 63,
        last_y: 63,
        bit_depth,
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn motion() {
    let selection = policy_and_backend();
    subpel::cases::<u8>(selection, BitDepth::Eight);
    subpel::cases::<u16>(selection, BitDepth::Ten);
    warp::warp::<u8>(selection, BitDepth::Eight);
    warp::warp::<u16>(selection, BitDepth::Ten);
    flow::flow::<u8>(selection, BitDepth::Eight);
    flow::flow::<u16>(selection, BitDepth::Ten);
    refinement::refinement::<u8>(selection, BitDepth::Eight);
    refinement::refinement::<u16>(selection, BitDepth::Ten);
}

/// Timed additions restore the active input block. The copy-only case measures that cost.
fn transforms<T: ReconSample>(selection: (SimdPolicy, ResolvedBackend), depth: BitDepth) {
    let coefs = quantized_samples(depth);
    for [w, h] in [[64usize, 8usize], [8, 64], [16, 8], [8, 16]] {
        let params =
            InverseTransform2dOuter::resolve(0, w.ilog2(), h.ilog2(), false, false, depth, None)
                .unwrap();
        let label = format!("transform/{}/{w}x{h}/dct", depth.bits());
        residual::case(&label, selection, &params, &coefs[..w.min(32) * h.min(32)]);
    }
    for (name, direction) in [
        ("post-dpcm-h", DpcmDirection::Horizontal),
        ("post-dpcm-v", DpcmDirection::Vertical),
    ] {
        let params =
            InverseTransform2dOuter::resolve(0, 3, 3, false, false, depth, Some(direction))
                .unwrap();
        let label = format!("transform/{}/8x8/{name}", depth.bits());
        residual::case(&label, selection, &params, &coefs[..16]);
    }
    let prediction = samples::<T>(depth);
    coefficients::run(selection, depth, &coefs);
    for log in 2u32..=6 {
        let w = 1usize << log;
        let size = w.min(32);
        let area = size * size;
        let prefix = format!("transform/{}/{w}x{w}", depth.bits());
        for (case, ty, lossless, dpcm) in [
            ("dct", 0, false, None),
            ("identity", 9, false, None),
            ("shift", 9, true, None),
            ("dpcm-h", 9, true, Some(DpcmDirection::Horizontal)),
            ("dpcm-v", 9, true, Some(DpcmDirection::Vertical)),
            ("walsh", 0, true, None),
        ] {
            if case == "walsh" && w != 4 {
                continue;
            }
            let params =
                InverseTransform2dOuter::resolve(ty, log, log, false, lossless, depth, dpcm)
                    .unwrap();
            residual::case(
                &format!("{prefix}/{case}"),
                selection,
                &params,
                &coefs[..area],
            );
        }
        if w > 32 {
            continue;
        }
        let prediction = &prediction[..w * w];
        matrix::transform_adds(selection, depth, w, &coefs[..area], prediction, false);
        ist::run(selection, depth, w, &coefs[..area], prediction);
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn residual() {
    let selection = policy_and_backend();
    transforms::<u8>(selection, BitDepth::Eight);
    transforms::<u16>(selection, BitDepth::Ten);
}
