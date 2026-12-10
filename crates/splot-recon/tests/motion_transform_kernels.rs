// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Isolated motion compensation, optical flow and residual-transform timings.
#![cfg(test)]

#[path = "motion_transform_kernels/blocks.rs"]
mod blocks;
#[path = "../../../tests/perf/kernel_backend.rs"]
mod common;
#[path = "motion_transform_kernels/subpel.rs"]
mod interpolation;
#[path = "../../../tests/perf/kernel_timing.rs"]
mod kernel_timing;
#[path = "motion_transform_kernels/matrix.rs"]
mod matrix;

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
    let mut wide = [0u16; 32 * 32];
    let p = SubpelPredictParams {
        interp: InterpolationFilter::Bilinear,
        ..predict_params(depth, 16)
    };
    let p1 = SubpelPredictParams {
        start_x: p.start_x + 1200,
        ..p
    };
    let mut windows = [[T::default(); REFINEMV_SEARCH_AREA]; 2];
    let [first, second] = &mut windows;
    for size in [16, 24] {
        let near = SubpelPredictParams {
            w: size,
            h: size,
            first_x: 13,
            first_y: 13,
            last_x: 11 + size as i32,
            last_y: 11 + size as i32,
            ..p
        };
        let far = SubpelPredictParams {
            start_x: near.start_x + 256,
            ..near
        };
        for (case, other, centre) in [("search", far, false), ("centre", near, true)] {
            measure(&format!("refinemv/{}/{case}{size}", depth.bits()), || {
                black_box(
                    refinemv_search_windows_with(
                        backend,
                        black_box([&view; 2]),
                        black_box([&near, &other]),
                        centre,
                        depth,
                        [first, second],
                    )
                    .unwrap(),
                );
            });
        }
    }
    let mut carry = BilinearOverlapCarry::default();
    let overlap = SubpelPredictParams { w: 12, h: 12, ..p };
    let adjacent = SubpelPredictParams {
        start_x: p.start_x + (8 << 10),
        ..overlap
    };
    measure(&format!("tip/{}/overlap-12x12-pair", depth.bits()), || {
        for params in [&overlap, &adjacent] {
            assert!(
                subpel_predict_12x12_bilinear_overlap_into_with(
                    backend,
                    black_box(&view),
                    black_box(params),
                    black_box(&mut wide),
                    12,
                    &mut carry
                )
                .unwrap()
            );
        }
    });
    if depth == BitDepth::Eight {
        interpolation::bilinear(backend, &pixels, &view, &p);
        for size in [12, 20] {
            measure(&format!("refinemv/8/sad{size}"), || {
                black_box(
                    refinemv_area_sad_u8_with(
                        backend,
                        black_box([&view; 2]),
                        [[12, 12], [13, 13]],
                        [size, size],
                    )
                    .unwrap(),
                );
            });
        }
    }
    interpolation::cells(backend, depth, &pixels, &view, [&p, &p1]);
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

fn flow<T: ReconSample>(backend: SimdBackend, depth: BitDepth) {
    let pixels = samples::<T>(depth);
    let mut scratch = OptflowScratch::default();
    for (size, unit) in [(8, 4), (8, 8), (16, 8), (32, 8)] {
        measure(
            &format!("optflow/{}/{size}x{size}/unit{unit}", depth.bits()),
            || {
                black_box(
                    derive_optflow_mv_deltas_into_with(
                        backend,
                        black_box([&pixels, &pixels]),
                        [0, 65],
                        64,
                        [size, size],
                        unit,
                        depth,
                        [-1, 1],
                        &mut scratch,
                    )
                    .unwrap(),
                );
            },
        );
    }
    if let Some(words) = T::u16_slice(&pixels) {
        let rows = std::array::from_fn(|r| {
            std::array::from_fn(|y| std::array::from_fn(|x| words[(y + r) * 64 + x + r]))
        });
        measure("optflow/10/packed8", || {
            black_box(
                optflow_unit_8x8_u16_with(backend, black_box(rows), depth, [-1, 1], None).unwrap(),
            );
        });
        let mut close = rows[0];
        for row in &mut close[..5] {
            row[0] ^= 4;
        }
        let pair = [rows[0], close];
        let probe = |threshold| {
            optflow_unit_8x8_u16_with(backend, black_box(pair), depth, [-1, 1], Some(threshold))
                .unwrap()
        };
        assert!(probe(5).is_some());
        assert!(probe(6).is_none());
        measure("optflow/10/packed8-sad-only", || {
            black_box(probe(6));
        });
    } else if let Some(bytes) = T::u8_slice(&pixels) {
        let rows = std::array::from_fn(|r| {
            std::array::from_fn(|y| {
                u64::from_le_bytes(std::array::from_fn(|x| bytes[(y + r) * 64 + x + r]))
            })
        });
        measure("optflow/8/packed8", || {
            black_box(optflow_unit_8x8_u8_with(backend, black_box(rows), [-1, 1], None).unwrap());
        });
        let mut close = rows[0];
        for row in &mut close[..5] {
            *row ^= 1;
        }
        let pair = [rows[0], close];
        let probe = |threshold| {
            optflow_unit_8x8_u8_with(backend, black_box(pair), [-1, 1], Some(threshold)).unwrap()
        };
        assert!(probe(5).is_some());
        assert!(probe(6).is_none());
        measure("optflow/8/packed8-sad-only", || {
            black_box(probe(6));
        });
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn motion() {
    let backend = selected_backend().backend();
    subpel::<u8>(backend, BitDepth::Eight);
    subpel::<u16>(backend, BitDepth::Ten);
    interpolation::byte_depth_in_words(backend);
    warp::<u8>(backend, BitDepth::Eight);
    warp::<u16>(backend, BitDepth::Ten);
    flow::<u8>(backend, BitDepth::Eight);
    flow::<u16>(backend, BitDepth::Ten);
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
