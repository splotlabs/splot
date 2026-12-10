// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Isolated motion compensation, optical flow and residual-transform timings.
#![cfg(test)]

#[path = "motion_transform_kernels/blocks.rs"]
mod blocks;
#[path = "../../../tests/perf/kernel_backend.rs"]
mod common;
#[path = "motion_transform_kernels/flow.rs"]
mod flow;
#[path = "motion_transform_kernels/subpel.rs"]
mod interpolation;
#[path = "../../../tests/perf/kernel_timing.rs"]
mod kernel_timing;
#[path = "motion_transform_kernels/matrix.rs"]
mod matrix;
#[path = "motion_transform_kernels/refinement.rs"]
mod refinement;
#[path = "motion_transform_kernels/warp.rs"]
mod warp;

use common::{policy_and_backend, selected_backend};
use kernel_timing::measure;
use splot_core::simd::{ResolvedBackend, SimdBackend, SimdPolicy};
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

fn checked_motion<O: ?Sized>(
    label: &str,
    descriptor: &str,
    input_fingerprint: u64,
    implementation: &str,
    output: &mut O,
    run: impl FnMut(&mut O),
    check: impl FnOnce(&O),
) {
    let fixture = motion_fixture(label, descriptor, input_fingerprint, implementation, true);
    kernel_timing::checked_case(label, &fixture, output, run, |out, ()| check(out));
}

fn motion_fixture<'a>(
    workload_id: &'a str,
    descriptor: &'a str,
    input_fingerprint: u64,
    implementation: &'a str,
    production_dispatch: bool,
) -> kernel_timing::Fixture<'a> {
    let (policy, resolved) = common::policy_and_backend();
    kernel_timing::Fixture {
        workload_id,
        descriptor,
        input_fingerprint,
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation,
        production_dispatch,
    }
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

fn subpel<T: ReconSample + Eq + std::fmt::Debug>(backend: SimdBackend, depth: BitDepth) {
    let pixels = samples::<T>(depth);
    let view = PlaneSlice::from_contiguous(&pixels, 64, 64).unwrap();
    interpolation::square(backend, depth, &pixels, &view);
    let p = SubpelPredictParams {
        interp: InterpolationFilter::Bilinear,
        ..predict_params(depth, 16)
    };
    let p1 = SubpelPredictParams {
        start_x: p.start_x + 1200,
        ..p
    };
    if depth == BitDepth::Eight {
        interpolation::bilinear(backend, &pixels, &view, &p);
    }
    interpolation::cells(backend, depth, &pixels, &view, [&p, &p1]);
}

#[test]
#[ignore = "isolated kernel timing"]
fn motion() {
    let backend = selected_backend().backend();
    subpel::<u8>(backend, BitDepth::Eight);
    subpel::<u16>(backend, BitDepth::Ten);
    interpolation::byte_depth_in_words(backend);
    refinement::refinement::<u8>(backend, BitDepth::Eight);
    refinement::refinement::<u16>(backend, BitDepth::Ten);
    warp::warp::<u8>(backend, BitDepth::Eight);
    warp::warp::<u16>(backend, BitDepth::Ten);
    flow::flow::<u8>(backend, BitDepth::Eight);
    flow::flow::<u16>(backend, BitDepth::Ten);
}

/// Exercises both IST coefficient representations and the transposed output map
/// on each of the small and large kernel tables.
fn ist_layouts(backend: SimdBackend, kernels: KernelSelection, params: SecondaryInverseTransform) {
    let w = params.w;
    let area = w * w;
    for wide in [false, true] {
        if wide && params.bit_depth == BitDepth::Eight {
            continue;
        }
        let quant: [i32; 32] = std::array::from_fn(|i| {
            let value = if wide { 7000 } else { 100 } + 11 * i as i32;
            if i % 2 == 0 { value } else { -value }
        });
        let dc = dequant_coefficient(quant[0], 192, 4, params.bit_depth);
        assert_eq!(i16::try_from(dc).is_err(), wide);
        let prefix = format!("ist/{}/{w}x{w}", params.bit_depth.bits());
        let mut plain = [0; 64];
        let mut out = [0; 64];
        for transpose in [false, true] {
            let params = SecondaryInverseTransform {
                transpose,
                ..params
            };
            let run = |out: &mut [i32]| {
                secondary_inverse_transform_scan_with(
                    backend,
                    kernels,
                    black_box(&quant[..params.n]),
                    (192, 224, 4),
                    black_box(&params),
                    out,
                )
                .unwrap()
            };
            run(&mut out[..area]);
            if transpose {
                for (i, &v) in plain[..area].iter().enumerate() {
                    assert_eq!(v, out[(i % w) * w + i / w]);
                }
                assert_ne!(out[..area], plain[..area]);
            } else {
                plain = out;
            }
            let name = match (wide, transpose) {
                (false, false) => continue,
                (false, true) => "scan-transposed",
                (true, false) => "scan-wide",
                (true, true) => "scan-wide-transposed",
            };
            measure(&format!("{prefix}/{name}"), || {
                black_box(run(&mut out[..area]));
                black_box(&out[..area]);
            });
        }
    }
}

/// Timed additions restore the active input block. The copy-only case measures that cost.
fn transforms<T: ReconSample>(selection: (SimdPolicy, ResolvedBackend), depth: BitDepth) {
    let (_, resolved) = selection;
    let (backend, kernels) = (resolved.backend(), KernelSelection::of(resolved));
    let coefs = quantized_samples(depth);
    let prediction = samples::<T>(depth);
    let mut dst = vec![T::default(); prediction.len()];
    let quant: Vec<_> = (0..1024).map(|i| i % 255 - 123).collect();
    let mut dequant = [0; 1024];
    let mut chroma = [0; 1024];
    let mut residual = [0; 4096];
    let mut scratch = [[0; 1024]; 2];
    let flat = FlatDequant::new(192, 224, 4).unwrap();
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
            measure(&format!("{prefix}/{case}"), || {
                inverse_transform_2d_outer_with_scratch_and_backend(
                    backend,
                    black_box(&params),
                    black_box(&coefs[..area]),
                    black_box(&mut residual[..w * w]),
                    &mut scratch[0],
                )
                .unwrap();
            });
        }
        let Some(add) = InverseTransformAdd::new(0, log, log, false) else {
            continue;
        };
        let prediction = &prediction[..w * w];
        let dst = &mut dst[..prediction.len()];
        let restore = |out: &mut [T]| out.copy_from_slice(black_box(prediction));
        matrix::transform_adds(selection, depth, w, &coefs[..area], prediction, false);
        for (name, ty, ddt) in [
            ("identity", 9, false),
            ("adst", 3, false),
            ("fdst", 6, false),
            ("ddtx", 3, true),
            ("fddt", 6, true),
        ] {
            if w > 16 || (ddt && w == 4) {
                continue;
            }
            let add = InverseTransformAdd::new(ty, log, log, ddt).unwrap();
            measure(&format!("{prefix}/add-{name}"), || {
                restore(dst);
                assert!(add.add_with(
                    backend,
                    black_box(&coefs[..area]),
                    (Some(flat), depth),
                    black_box(&mut *dst),
                    w,
                    &mut scratch
                ));
            });
        }
        let params = DequantBlockParams {
            dc_quant: 192,
            ac_quant: 224,
            tx_width: w,
            tx_height: w,
            dq_denom: 4,
            bit_depth: depth,
            qm: None,
        };
        for (name, qm) in [
            ("flat", None),
            (
                "builtin",
                Some(QmDequant {
                    seg_level: 0,
                    plane_is_chroma: false,
                    qm_offset: usize::try_from(QM_OFFSET[tx_size_index(log, log).unwrap()])
                        .unwrap(),
                    user: None,
                }),
            ),
            (
                "user",
                Some(QmDequant {
                    seg_level: 0,
                    plane_is_chroma: false,
                    qm_offset: 0,
                    user: Some(QmUserPlane {
                        width: 8,
                        height: 8,
                        values: (1..=64).collect(),
                    }),
                }),
            ),
        ] {
            let mut params = DequantBlockParams {
                qm,
                ..params.clone()
            };
            measure(&format!("dequant/{}/{w}x{w}/{name}", depth.bits()), || {
                black_box(
                    dequantize_block_with(
                        backend,
                        black_box(&params),
                        black_box(&quant[..area - 3]),
                        black_box(&mut dequant[..area]),
                    )
                    .unwrap(),
                );
            });
            if let Some(qm) = &mut params.qm {
                qm.plane_is_chroma = true;
            }
            measure(&format!("cctx/{}/{w}x{w}/{name}", depth.bits()), || {
                black_box(
                    dequantize_cctx_pair_with(
                        backend,
                        black_box([&params; 2]),
                        black_box([&coefs[..area - 3], &coefs[1..area / 2]]),
                        CCTX_MTX[1],
                        black_box([&mut dequant[..area], &mut chroma[..area]]),
                    )
                    .unwrap(),
                );
            });
        }
        let params = SecondaryInverseTransform {
            w,
            h: w,
            n: if w == 4 { 8 } else { 32 },
            kernel: 0,
            sec_tx_type: 1,
            primary_scan_class: TransformClass::TwoD,
            transpose: false,
            bit_depth: depth,
        };
        if w <= 8 {
            ist_layouts(backend, kernels, params);
        }
        measure(&format!("ist/{}/{w}x{w}/scan", depth.bits()), || {
            black_box(
                secondary_inverse_transform_scan_with(
                    backend,
                    kernels,
                    black_box(&coefs[..params.n]),
                    (192, 224, 4),
                    black_box(&params),
                    black_box(&mut dequant[..area]),
                )
                .unwrap(),
            );
        });
        measure(&format!("ist/{}/{w}x{w}/add", depth.bits()), || {
            restore(dst);
            assert!(
                add.add_secondary_quant_with(
                    backend,
                    kernels,
                    ((192, 224, 4), black_box(&params)),
                    SecondaryQuant::Scan(black_box(&coefs[..params.n])),
                    &mut dequant[..area],
                    (black_box(&mut *dst), w),
                    &mut scratch
                )
                .unwrap()
            );
        });
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn residual() {
    let selection = policy_and_backend();
    transforms::<u8>(selection, BitDepth::Eight);
    transforms::<u16>(selection, BitDepth::Ten);
}
