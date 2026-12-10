// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Run with `cargo test --release -p splot-encode --lib encoder_kernel_timings -- --ignored --nocapture --test-threads=1`.
//! Set `SPLOT_KERNEL` to a case name substring to measure just matching cases.

use std::hint::black_box;

#[path = "../../../../tests/perf/kernel_timing.rs"]
pub(super) mod kernel_timing;

use splot_recon::{
    BitDepth, InverseTransform1dType, InverseTransform2dDim, SecondaryInverseTransform,
    TransformClass, secondary_transform_layout,
};

use super::*;
use kernel_timing::{Fixture, KernelSource, fingerprint, measure_case, selected_case, verify_case};

const MASK_LENGTHS: [usize; 9] = [7, 8, 9, 15, 16, 17, 64, 256, 1024];

fn measure<T>(label: &str, mut run: impl FnMut() -> T) {
    kernel_timing::measure(label, || {
        black_box(run());
    });
}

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

fn time_diff_mask(depth: BitDepth, implementation: &str, src: &[u16], pred: &[u16]) {
    let len = src.len();
    let shift = u32::from(depth.bits()) - 8;
    let label = format!("encode/{}/diff_mask/{len}/{implementation}", depth.bits());
    if !selected_case(&label) {
        return;
    }
    let mut out = vec![255; len + 1];
    if implementation == "reference" {
        measure_case(&label, None, || {
            compound::diff_mask_scalar(black_box(src), black_box(pred), shift, black_box(&mut out));
            black_box(&out);
        });
        return;
    }
    let descriptor = format!(
        r#"{{"version":1,"operation":"encoder-diff-mask","bit_depth":{},"sample_count":{len},
        "input_sample_bytes":2,"output_sample_bytes":1,"offsets":[0,0,0],"units":"samples",
        "pattern":"lcg","seeds":[1,7],"shift":{shift},"guard":255,"cache_mode":"repeated",
        "mutable_state":"overwrite","logical_bytes_per_call":{},"pixels_per_call":{len},"parity":true}}"#,
        depth.bits(),
        len * 5
    )
    .replace('\n', "");
    let level = fearless_simd::Level::baseline();
    let resolved = match level {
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
    };
    let workload_id = format!("encode/{}/diff_mask/{len}", depth.bits());
    let fixture = Fixture {
        workload_id: &workload_id,
        descriptor: &descriptor,
        input_fingerprint: fingerprint(
            src.iter()
                .chain(pred)
                .flat_map(|v| v.to_le_bytes())
                .chain(out.iter().copied()),
        ),
        implementation: "encoder-diff-mask",
        source: match resolved {
            "fallback" => KernelSource::Scalar,
            "unknown" => KernelSource::Unknown,
            isa => KernelSource::GenericSimd(isa),
        },
        requested_policy: "auto",
        resolved_backend: resolved,
        production_dispatch: false,
    };
    if verify_case(&label, &fixture, || {
        let policy = std::env::var("SPLOT_SIMD").unwrap_or_else(|_| String::from("auto"));
        assert_eq!(
            policy, "auto",
            "The {label} fixture uses the build baseline. Select auto."
        );
        check_diff_mask(&label, src, pred, shift);
    }) {
        return;
    }
    measure_case(&label, Some(&fixture), || {
        compound::diff_mask_simd(black_box(src), black_box(pred), shift, black_box(&mut out));
        black_box(&out);
    });
}

fn dispatched(depth: BitDepth, kernels: &dyn EncoderKernels, implementation: &str) {
    let kernels = black_box(kernels);
    let src = samples(2048, depth, 1);
    let pred = samples(2048, depth, 7);
    let source_row = &src[..256];
    let prediction_row = &pred[..256];
    let coefficients: Vec<_> = source_row
        .iter()
        .zip(prediction_row)
        .map(|(&a, &b)| i32::from(a) - i32::from(b))
        .collect();
    let other_coefficients: Vec<_> = coefficients.iter().copied().rev().collect();
    let mut ints = [0; 256];
    let mut levels = ints;
    let mut words = [0u32; 256];
    let mut bytes = [0u8; 256];
    let mut half = [0u16; 256];
    macro_rules! time {
        ($name:expr, $body:expr) => {
            measure(
                &format!("encode/{}/{}/{}", depth.bits(), $name, implementation),
                || $body,
            );
        };
    }
    for side in [4, 8, 32] {
        let dims = BlockDims::new(side, side).unwrap();
        let stride = side + 5;
        let mut out = vec![0; side * side];
        time!(
            &format!("sad/{side}"),
            kernels.sad(&src, stride, &pred, stride, dims)
        );
        time!(
            &format!("sse/{side}"),
            kernels.sse(&src, stride, &pred, stride, dims)
        );
        time!(
            &format!("satd/{side}"),
            kernels.satd(&src, stride, &pred, stride, dims)
        );
        time!(
            &format!("residual/{side}"),
            kernels.residual(&src, stride, &pred, stride, dims, &mut out)
        );
        time!(
            &format!("sad_row/{side}"),
            kernels.sad_row(&src, stride, &pred, stride + 16, dims, &mut words[..16])
        );
    }
    for (name, width) in [("sse_row", 256), ("sse_row/136", 136), ("sse_row/9", 9)] {
        time!(
            name,
            kernels.sse_row(&source_row[..width], &prediction_row[..width])
        );
    }
    let dct = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
    let tx = ForwardTransform2d::new(4, 4, dct, dct, depth).unwrap();
    time!(
        "forward_transform_2d",
        kernels
            .forward_transform_2d(&tx, &coefficients, &mut ints)
            .unwrap()
    );
    let small_tx = ForwardTransform2d::new(2, 2, dct, dct, depth).unwrap();
    time!(
        "forward_transform_2d/4x4",
        kernels
            .forward_transform_2d(&small_tx, &coefficients[..16], &mut ints[..16])
            .unwrap()
    );
    let quantizer = Quantizer::new(160, 240, 2, depth, 96).unwrap();
    time!(
        "quantize",
        kernels
            .quantize(&quantizer, &coefficients, &mut levels, &mut ints)
            .unwrap()
    );
    time!(
        "quantize_error",
        kernels
            .quantize_error(&quantizer, &coefficients, &mut levels, &mut ints)
            .unwrap()
    );
    let zeros = [0; 256];
    time!(
        "quantize/zero",
        kernels
            .quantize(&quantizer, &zeros, &mut levels, &mut ints)
            .unwrap()
    );
    time!(
        "quantize_error/zero",
        kernels
            .quantize_error(&quantizer, &zeros, &mut levels, &mut ints)
            .unwrap()
    );
    let weights = std::array::from_fn::<_, 256, _>(|i| 24 + (i % 24) as u8);
    let quantizer = quantizer.with_weights(Some(&weights)).unwrap();
    time!(
        "quantize_weighted",
        kernels
            .quantize(&quantizer, &coefficients, &mut levels, &mut ints)
            .unwrap()
    );
    time!(
        "quantize_error_weighted",
        kernels
            .quantize_error(&quantizer, &coefficients, &mut levels, &mut ints)
            .unwrap()
    );
    let layout = secondary_transform_layout(&SecondaryInverseTransform {
        w: 8,
        h: 8,
        n: 20,
        kernel: 1,
        sec_tx_type: 2,
        primary_scan_class: TransformClass::TwoD,
        transpose: false,
        bit_depth: depth,
    })
    .unwrap();
    time!("forward_ist", {
        ints.copy_from_slice(&coefficients);
        kernels.forward_ist(&layout, &mut ints).unwrap();
    });
    for (name, len) in [("compound_terms", 256), ("compound_terms/60", 60)] {
        time!(
            name,
            kernels.compound_terms(
                &source_row[..len],
                (prediction_row, &src[1..257]),
                &mut ints,
                &mut levels
            )
        );
    }
    let mask: Vec<_> = source_row.iter().map(|x| (x % 65) as u8).collect();
    for (name, len) in [("mask_moments", 256), ("mask_moments/60", 60)] {
        time!(
            name,
            kernels.mask_moments(&mask[..len], &coefficients, &other_coefficients)
        );
    }
    for len in MASK_LENGTHS {
        time_diff_mask(depth, implementation, &src[..len], &pred[..len]);
    }
    time!(
        "cctx_stats",
        kernels.cctx_stats(&coefficients, &other_coefficients)
    );
    for (name, len) in [("cctx_stats/64", 64), ("cctx_stats/60", 60)] {
        time!(
            name,
            kernels.cctx_stats(&coefficients[..len], &other_coefficients[..len])
        );
    }
    for (name, len) in [("cctx_rotate", 256), ("cctx_rotate/60", 60)] {
        time!(name, {
            ints[..len].copy_from_slice(&coefficients[..len]);
            levels[..len].copy_from_slice(&other_coefficients[..len]);
            kernels.cctx_rotate(&mut ints[..len], &mut levels[..len], [181, 181]);
        });
    }
    for (name, len) in [("block_colours/many", 64), ("block_colours/many/60", 60)] {
        time!(name, kernels.block_colours(&source_row[..len], 8));
    }
    let four_colours = source_row[..64]
        .iter()
        .map(|x| (x % 4) * 63)
        .collect::<Vec<_>>();
    time!(
        "block_colours/four",
        kernels.block_colours(&four_colours, 8)
    );
    for (name, len) in [("nearest_colours", 256), ("nearest_colours/17", 17)] {
        time!(
            name,
            kernels.nearest_colours(&source_row[..len], &prediction_row[..8], &mut bytes)
        );
    }
    for count in [2, 4, 8] {
        let palette: Vec<_> = (0..count)
            .map(|i| (i as u32 * u32::from(depth.max_sample()) / (count - 1) as u32) as u16)
            .collect();
        for len in [15, 16, 17, 64, 256] {
            time!(
                &format!("nearest_colours/sorted{count}/{len}"),
                kernels.nearest_colours(&source_row[..len], &palette, &mut bytes[..len])
            );
        }
    }
    let rows: Vec<_> = src.iter().map(|&x| u32::from(x)).collect();
    for (columns, row_case, column_case) in [
        (256, "row_hashes", "column_hashes"),
        (57, "row_hashes/57", "column_hashes/57"),
        (5, "row_hashes/5", "column_hashes/5"),
    ] {
        let hash_rows = std::array::from_fn(|i| &rows[i * columns..][..columns]);
        time!(
            row_case,
            kernels.row_hashes(&src[..columns + 7], &mut words[..columns])
        );
        time!(
            column_case,
            kernels.column_hashes(hash_rows, &mut words[..columns])
        );
    }
    for (name, chroma_width, weights) in [
        ("cfl_downsample", 128, &[[1, 2, 1]; 3]),
        (
            "cfl_downsample/31",
            31,
            &crate::encoder_syntax::CFL_FILTERS_420[1],
        ),
        (
            "cfl_downsample/4",
            4,
            &crate::encoder_syntax::CFL_FILTERS_420[1],
        ),
    ] {
        let luma_width = 2 * chroma_width;
        let luma_rows = [
            &src[..luma_width],
            &pred[..luma_width],
            &src[1..=luma_width],
        ];
        time!(
            name,
            kernels.cfl_downsample(weights, luma_rows, &mut ints[..chroma_width])
        );
    }
    let branches = tcq::Branches {
        dist: std::array::from_fn(|i| std::array::from_fn(|j| u64::from(source_row[8 * i + j]))),
        rate: std::array::from_fn(|i| {
            std::array::from_fn(|j| u32::from(prediction_row[8 * i + j]))
        }),
    };
    time!(
        "tcq_step",
        kernels.tcq_step(&[80; tcq::STATES], &branches, 300)
    );
    if depth == BitDepth::Eight {
        let plane: Vec<_> = src.iter().map(|&x| x as u8).collect();
        let reference: Vec<_> = pred.iter().map(|&x| x as u8).collect();
        let mut sads = [[0; 4]; 16];
        time!(
            "sad8x8_x4",
            kernels.sad8x8_x4((&plane, 32), (&reference, 35), 4, &mut sads)
        );
        time!(
            "sad8x8_x4/one_column",
            kernels.sad8x8_x4((&plane, 8), (&reference, 11), 1, &mut sads[..1])
        );
        kernels.sad8x8_x4((&plane, 32), (&reference, 35), 4, &mut sads);
        let mut sums = [[0; 4]; 4];
        time!("sad_quads", kernels.sad_quads(&sads, 4, &mut sums));
        let mut best = [motion::Motion::NONE; 16];
        time!("keep_best", {
            best.fill(motion::Motion::NONE);
            kernels.keep_best(&sads, [7, -2], &mut best);
        });
        for (name, len) in [
            ("downscale_row", 256),
            ("downscale_row/100", 100),
            ("downscale_row/9", 9),
        ] {
            time!(
                name,
                kernels.downscale_row(&plane[..2 * len], &reference[..2 * len], &mut bytes)
            );
        }
    }
    let errors = std::array::from_fn(|i| u32::from(source_row[i]));
    let distances = std::array::from_fn(|i| u32::from(prediction_row[i]));
    let mut weights = [0; 16];
    time!(
        "tf_weights",
        kernels.tf_weights(&errors, &distances, 240, &mut weights)
    );
    for (name, len) in [
        ("tf_accumulate", 256),
        ("tf_accumulate/68", 68),
        ("tf_accumulate/4", 4),
    ] {
        time!(
            name,
            kernels.tf_accumulate(&source_row[..len], 231, &mut words[..len])
        );
    }
    let accum: Vec<_> = source_row.iter().map(|&x| u32::from(x) * 2281).collect();
    for (name, width) in [
        ("tf_normalize", 16),
        ("tf_normalize/4", 4),
        ("tf_normalize/64", 64),
        ("tf_normalize/68", 68),
    ] {
        time!(
            name,
            kernels.tf_normalize(&accum[..width], 2281, &mut half[..width])
        );
    }
    time!(
        "tf_accumulate/row",
        kernels.tf_accumulate(&source_row[..16], 231, &mut words[..16])
    );
}

fn standalone(depth: BitDepth) {
    let source = samples(256, depth, 1);
    let reference = samples(256, depth, 17);
    let center = samples(256, depth, 72);
    let bits = u32::from(depth.bits());
    let max = (1u16 << bits) - 1;
    let err: Vec<_> = source
        .iter()
        .zip(&reference)
        .map(|(&source, &reference)| source as i16 - reference as i16)
        .collect();
    let target: Vec<_> = err.iter().map(|&x| i32::from(x)).collect();
    let mut stats = ccso::CcsoStats::<{ ccso::CLASSES }>::default();
    let mut bo = ccso::CcsoStats::<{ ccso::BO_CLASSES }>::default();
    macro_rules! time {
        ($name:expr, $body:expr) => {
            measure(&format!("encode/{}/{}", depth.bits(), $name), || $body);
        };
    }
    for (width, edge_case, band_case) in [
        (256, "ccso", "ccso_bo"),
        (72, "ccso/72", "ccso_bo/72"),
        (36, "ccso/36", "ccso_bo/36"),
        (8, "ccso/8", "ccso_bo/8"),
        (4, "ccso/4", "ccso_bo/4"),
    ] {
        let row = ccso::CcsoRow {
            center: &source[..width],
            tap0: &reference[..width],
            tap1: &center[..width],
            source: &reference[..width],
            filtered: &source[..width],
        };
        time!(
            edge_case,
            ccso::accumulate_simd(black_box(row), 8, bits - 3, black_box(&mut stats))
        );
        time!(
            band_case,
            ccso::accumulate_simd(black_box(row), 8, bits - 6, black_box(&mut bo))
        );
    }
    let mut sums = [0; 5];
    for (name, width) in [("gdf", 256), ("gdf/13", 13), ("gdf/5", 5)] {
        let pixel_rows = (&source[..width], &err[..width], &reference[..width]);
        time!(
            name,
            gdf::scale_sse_simd(
                black_box(pixel_rows),
                (12 - bits, max),
                black_box(&mut sums)
            )
        );
    }
    let residual = std::array::from_fn(|i| target[i]);
    for direction in [
        None,
        Some(splot_recon::DpcmDirection::Horizontal),
        Some(splot_recon::DpcmDirection::Vertical),
    ] {
        time!(
            &format!("forward_lossless_4x4/{direction:?}"),
            forward_lossless_4x4(black_box(&residual), black_box(direction))
        );
    }
    let mut half = [0; 128];
    time!(
        "rounded_half_row",
        motion::rounded_half_row(black_box(&source), &reference, black_box(&mut half))
    );
    let mut features_out = Vec::with_capacity(256);
    for (width, pair_case, difference_case) in [
        (256, "wiener_pair_features", "wiener_differences"),
        (36, "wiener_pair_features/36", "wiener_differences/36"),
        (9, "wiener_pair_features/9", "wiener_differences/9"),
    ] {
        let (plus, minus, middle) = (&source[..width], &reference[..width], &center[..width]);
        time!(
            pair_case,
            wiener::pair_features(black_box(plus), minus, middle, black_box(&mut features_out))
        );
        time!(
            difference_case,
            wiener::differences(black_box(plus), minus, black_box(&mut features_out))
        );
    }
    let unit_source = samples(64 * 64, depth, 19);
    let unit_reference = samples(64 * 64, depth, 27);
    let rows: Vec<_> = (0..18)
        .map(|offset| {
            (0..unit_source.len())
                .map(|i| {
                    i32::from(unit_source[(i + offset) % unit_source.len()])
                        - i32::from(unit_reference[i])
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let features: [&[i32]; 16] = std::array::from_fn(|i| &rows[i][..256]);
    let bound = 4 * u64::from(max).pow(2);
    let mut accumulator = wiener::WienerAccumulator::<16>::new(bound);
    let mut wiener_stats = wiener::WienerStats::new(16);
    time!(
        "wiener_luma",
        accumulator.add(black_box(&features), &target, black_box(&mut wiener_stats))
    );
    let clustered = std::array::from_fn::<_, 16, _>(|y| {
        std::array::from_fn::<_, 16, _>(|x| ((y / 4) * 64 + (x / 4) * 16) as u8)
    });
    let dispersed = std::array::from_fn::<_, 16, _>(|y| {
        std::array::from_fn::<_, 16, _>(|x| ((16 * y + x) * 149 + 13) as u8)
    });
    let feature_rows: Vec<[&[i32]; 16]> = (0..64)
        .map(|y| std::array::from_fn(|i| &rows[i][y * 64..][..64]))
        .collect();
    let unit_target: Vec<_> = samples(64 * 64, depth, 31)
        .iter()
        .zip(&unit_reference)
        .map(|(&sample, &reference)| i32::from(sample) - i32::from(reference))
        .collect();
    let target_rows = unit_target.as_chunks::<64>().0;
    for (name, map) in [("clustered", clustered), ("dispersed", dispersed)] {
        let mut classes =
            wiener::WienerClassAccumulator::<16>::new(splot_recon::PC_WIENER_LUT_CLASSES, bound);
        let mut class_stats =
            vec![wiener::WienerStats::new(16); splot_recon::PC_WIENER_LUT_CLASSES];
        time!(&format!("wiener_class/{name}"), {
            for y in 0..64 {
                classes.add(
                    black_box(&feature_rows[y]),
                    &target_rows[y],
                    &map[y / 4],
                    black_box(&mut class_stats),
                );
            }
            classes.flush(&mut class_stats)
        });
    }
    let mut accumulator = wiener::WienerAccumulator::<18>::new(bound);
    let mut wiener_stats = wiener::WienerStats::new(18);
    for (name, width) in [
        ("wiener_chroma", 256),
        ("wiener_chroma/36", 36),
        ("wiener_chroma/4", 4),
    ] {
        let features = std::array::from_fn(|i| &rows[i][..width]);
        time!(
            name,
            accumulator.add(
                black_box(&features),
                &target[..width],
                black_box(&mut wiener_stats)
            )
        );
    }
    black_box(accumulator);
}

#[test]
#[ignore = "isolated kernel timings"]
fn encoder_kernel_timings() {
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        dispatched(depth, kernels(), "simd");
        dispatched(depth, &ScalarKernels, "reference");
        standalone(depth);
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
