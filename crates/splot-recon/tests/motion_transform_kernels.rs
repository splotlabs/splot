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
#[path = "../../../tests/perf/kernel_timing.rs"]
mod kernel_timing;
#[path = "motion_transform_kernels/matrix.rs"]
mod matrix;
#[path = "motion_transform_kernels/refinement.rs"]
mod refinement;
#[path = "motion_transform_kernels/residual.rs"]
mod residual;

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

fn subpel<T: ReconSample>(backend: SimdBackend, depth: BitDepth) {
    let pixels = samples::<T>(depth);
    let view = PlaneSlice::from_contiguous(&pixels, 64, 64).unwrap();
    let mut out = [T::default(); 32 * 32];
    let mut wide = [0u16; 32 * 32];
    let mut prep = [0i32; 32 * 32];
    for size in [4, 8, 16, 32] {
        let p = predict_params(depth, size);
        let prefix = format!("subpel/{}/{size}x{size}", depth.bits());
        for (case, x, y, step) in [
            ("copy", 12288, 12288, 1024),
            ("horizontal", p.start_x, 12288, 1024),
            ("vertical", 12288, p.start_y, 1024),
            ("two-pass", p.start_x, p.start_y, 1024),
            ("scaled", p.start_x, p.start_y, 1100),
            ("border", -320, -640, 1024),
        ] {
            let params = SubpelPredictParams {
                start_x: x,
                start_y: y,
                step_x: step,
                ..p
            };
            measure(&format!("{prefix}/{case}"), || {
                subpel_predict_block_strided_into_with(
                    backend,
                    black_box(&view),
                    black_box(&params),
                    black_box(&mut out),
                    size,
                )
                .unwrap();
            });
        }
        let params1 = SubpelPredictParams {
            start_x: p.start_x + 256,
            ..p
        };
        let integer = SubpelPredictParams {
            start_x: 12 << 10,
            start_y: 12 << 10,
            ..p
        };
        let other_integer = SubpelPredictParams {
            start_x: 15 << 10,
            ..integer
        };
        for (case, first, second, weight) in [
            ("compound-pair", &p, &params1, 8),
            ("compound-fullpel-average", &integer, &other_integer, 8),
            ("compound-fullpel-weighted", &integer, &other_integer, 6),
        ] {
            if case != "compound-pair" && size > 8 {
                continue;
            }
            measure(&format!("{prefix}/{case}"), || {
                assert!(
                    subpel_predict_block_compound_average_fast_validated_strided_into_with(
                        backend,
                        black_box(&view),
                        black_box(first),
                        black_box(&view),
                        black_box(second),
                        weight,
                        black_box(&mut out),
                        size
                    )
                    .unwrap()
                );
                black_box(&out[..size * size]);
            });
        }
        measure(&format!("{prefix}/compound-prep"), || {
            subpel_predict_block_compound_intermediate_into_with(
                backend,
                black_box(&view),
                black_box(&p),
                None,
                black_box(&mut prep),
                size,
            )
            .unwrap();
        });
        if let Some(bytes) = T::u8_slice_mut(&mut out) {
            let mut narrow = [0i16; 32 * 32];
            let pred = &mut narrow[..size * size];
            measure(&format!("{prefix}/compound-prep-i16"), || {
                subpel_predict_block_compound_intermediate_into_with(
                    backend,
                    black_box(&view),
                    black_box(&p),
                    None,
                    black_box(&mut *pred),
                    size,
                )
                .unwrap();
                black_box(&*pred);
            });
            subpel_predict_block_compound_intermediate_into_with(
                backend, &view, &params1, None, pred, size,
            )
            .unwrap();
            measure(&format!("{prefix}/compound-average-i16"), || {
                subpel_predict_block_compound_average_strided_into_with(
                    backend,
                    black_box(&view),
                    black_box(&p),
                    black_box(&*pred),
                    8,
                    None,
                    black_box(&mut *bytes),
                    size,
                )
                .unwrap();
                black_box(&*bytes);
            });
        }
        let pred0 = &mut prep[..size * size];
        subpel_predict_block_compound_intermediate_into_with(
            backend, &view, &params1, None, pred0, size,
        )
        .unwrap();
        measure(&format!("{prefix}/compound-average"), || {
            subpel_predict_block_compound_average_strided_into_with(
                backend,
                black_box(&view),
                black_box(&p),
                black_box(&*pred0),
                8,
                None,
                black_box(&mut out),
                size,
            )
            .unwrap();
        });
    }
    let p = SubpelPredictParams {
        interp: InterpolationFilter::Bilinear,
        ..predict_params(depth, 16)
    };
    let p1 = SubpelPredictParams {
        start_x: p.start_x + 1200,
        ..p
    };
    if depth == BitDepth::Eight {
        measure("subpel/8/bilinear16", || {
            assert!(subpel_predict_bilinear_u8_with(
                backend,
                black_box(&view),
                black_box(&p),
                black_box(&mut wide),
                16
            ));
        });
    }
    for size in [4, 8] {
        let mut cells = CompoundCells::default();
        for row in [0, size] {
            for col in [0, size] {
                assert!(cells.push(
                    [row, col],
                    [
                        ([p.start_x, p.start_y], [0, 0, 63, 63]),
                        ([p1.start_x, p1.start_y], [0, 0, 63, 63])
                    ]
                ));
            }
        }
        let views = [view; 2];
        measure(&format!("subpel/{}/cells{size}-four", depth.bits()), || {
            let written = subpel_compound_cells_with(
                backend,
                [
                    Some((black_box(&views), black_box(&mut out), size * 2)),
                    None,
                ],
                InterpolationFilter::EightTap,
                size,
                black_box(&mut cells),
                (8, depth),
            );
            assert_eq!(written[0][0], 15);
        });
    }
}

fn warp<T: ReconSample>(backend: SimdBackend, depth: BitDepth) {
    let pixels = samples::<T>(depth);
    let view = PlaneSlice::from_contiguous(&pixels, 64, 64).unwrap();
    let mut out = [T::default(); 64];
    let mut intermediate = [0; 64];
    let unit = IDENTITY_WARP_PARAMS[2];
    for (name, model, pos) in [
        ("translation", [20480, 12288, unit, 0, 0, unit], 16),
        ("two-tap", [unit + 511, 65_535, unit, 0, 0, unit], 16),
        (
            "row-invariant",
            [unit, -2 * unit, unit + 256, 0, 192, unit],
            16,
        ),
        (
            "sheared",
            [20480, 12288, unit + 700, -900, 1100, unit - 600],
            16,
        ),
        (
            "border",
            [20480, 12288, unit + 700, -900, 1100, unit - 600],
            0,
        ),
    ] {
        let p = WarpPredictBlockParams {
            warp_params: model,
            block_x: pos,
            block_y: pos,
            subsampling_x: 0,
            subsampling_y: 0,
            reference_scale_x: 1 << 14,
            reference_scale_y: 1 << 14,
            first_x: 0,
            first_y: 0,
            last_x: 63,
            last_y: 63,
            bit_depth: depth,
        };
        let prepared = PreparedWarpPrediction::new(&p).unwrap();
        let prefix = format!("warp/{}/{name}", depth.bits());
        measure(&format!("{prefix}/clipped"), || {
            prepared
                .predict_clipped_into_with(
                    backend,
                    black_box(&view),
                    [pos as usize, pos as usize, 8, 8],
                    black_box(&mut out),
                    8,
                )
                .unwrap();
        });
        measure(&format!("{prefix}/compound"), || {
            prepared
                .predict_block_into_with(
                    backend,
                    black_box(&view),
                    pos,
                    pos,
                    true,
                    black_box(&mut intermediate),
                )
                .unwrap();
        });
        measure(&format!("{prefix}/extended"), || {
            black_box(
                ext_warp_predict_unit_with(backend, black_box(&view), black_box(&p), 0, 0, false)
                    .unwrap(),
            );
        });
    }
    let scaled = WarpPredictBlockParams {
        warp_params: IDENTITY_WARP_PARAMS,
        block_x: 0,
        block_y: 0,
        subsampling_x: 0,
        subsampling_y: 0,
        reference_scale_x: 2 << 14,
        reference_scale_y: 2 << 14,
        first_x: 0,
        first_y: 0,
        last_x: 63,
        last_y: 63,
        bit_depth: depth,
    };
    measure(&format!("warp/{}/scaled/extended", depth.bits()), || {
        black_box(
            ext_warp_predict_unit_with(backend, black_box(&view), black_box(&scaled), 0, 0, false)
                .unwrap(),
        );
    });
}

#[test]
#[ignore = "isolated kernel timing"]
fn motion() {
    let selection = policy_and_backend();
    let backend = selection.1.backend();
    subpel::<u8>(backend, BitDepth::Eight);
    subpel::<u16>(backend, BitDepth::Ten);
    warp::<u8>(backend, BitDepth::Eight);
    warp::<u16>(backend, BitDepth::Ten);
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
