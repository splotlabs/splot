// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::filters::gdf::simd::{WINDOW_ROWS, sym_rows, sym_rows_portable};

#[derive(Clone, Copy)]
enum Kernel {
    Target,
    Portable,
}

impl Kernel {
    fn run(
        self,
        backend: splot_core::simd::SimdBackend,
        window: &[&[u16; 28]; WINDOW_ROWS],
        output: [&mut [u16; 16]; 2],
        classes: &[GdfClass; 8],
        block: &GdfBlock,
        params: &GdfSymParams,
    ) {
        match self {
            Self::Target => sym_rows(backend, window, output, classes, block, params),
            Self::Portable => sym_rows_portable(backend, window, output, classes, block, params),
        }
    }
}

/// The target's kernel and the portable one.
const KERNELS: [Kernel; 2] = [Kernel::Target, Kernel::Portable];

/// A two-row window of `width` samples with the full tap reach around it.
fn test_source(width: usize, max_sample: u16, case: usize) -> (Vec<u16>, usize) {
    let stride = width + GDF_READ_RADIUS * 2;
    let samples = (0..stride * (2 + GDF_READ_RADIUS * 2))
        .map(|index| match case {
            0 => 0,
            1 => max_sample,
            2 => {
                if index.is_multiple_of(2) {
                    0
                } else {
                    max_sample
                }
            }
            3 => ((index * 73 + index / stride * 29) % (usize::from(max_sample) + 1)) as u16,
            _ => {
                let depth = usize::from(max_sample) + 1;
                let spread =
                    [9, 100, 256, 400, depth * 5 / 32, depth * 25 / 64][case - 4].min(depth);
                (usize::from(max_sample) / 3 + (index * 73 + index / stride * 29) % spread) as u16
            }
        })
        .collect();
    (samples, stride)
}

fn test_block(width: usize, bit_depth: BitDepth, ref_dst_idx: usize, qp_idx: usize) -> GdfBlock {
    GdfBlock {
        x: 0,
        y: 0,
        width,
        height: 2,
        frame_width: width,
        frame_height: 2,
        base_stride: width,
        bit_depth,
        qp_idx,
        ref_dst_idx,
        pix_scale: 4,
        max_sample: i32::from(bit_depth.max_sample()),
    }
}

const ORIGIN: (usize, usize) = (GDF_READ_RADIUS, GDF_READ_RADIUS);

/// Filters two rows at `ORIGIN` with `wide` and with the scalar `gdf_sample`.
fn filter_both_ways<const W: usize, const WIN: usize>(
    samples: &[u16],
    stride: usize,
    block: &GdfBlock,
    classes: &[GdfClass],
    wide: impl FnOnce(&[&[u16; WIN]; WINDOW_ROWS], [&mut [u16; W]; 2]),
) -> ([[u16; W]; 2], [[u16; W]; 2]) {
    let source = GdfSource {
        samples,
        stride,
        origin_x: 0,
        origin_y: 0,
    };
    let origin = ORIGIN;
    let max_sample = block.max_sample as usize;
    let base_luma: Vec<u16> = (0..W * 2)
        .map(|index| ((index * 61) % max_sample) as u16)
        .collect();
    let base = core::array::from_fn(|row| core::array::from_fn(|col| base_luma[row * W + col]));
    let rows = source_rows(&source, origin, WIN).expect("valid rows");
    let window = window_at::<WIN>(&rows, 0).expect("valid window");
    let mut filtered = base;
    let [top, bottom] = &mut filtered;
    wide(&window, [top, bottom]);
    let tap_offsets = gdf_tap_offsets(stride).expect("valid tap offsets");
    let scalar = core::array::from_fn(|row| {
        core::array::from_fn(|col| {
            let position = (origin.0 + col, origin.1 + row);
            let class = classes[col >> 1];
            gdf_sample(
                &base_luma,
                &source,
                &tap_offsets,
                block,
                row,
                col,
                position,
                class,
            )
        })
    });
    (filtered, scalar)
}

fn scalar_output<T: ReconSample>(
    source: &GdfSource<'_>,
    origin: (usize, usize),
    classes: &[GdfClass],
    block: &GdfBlock,
    initial: &[T],
) -> Vec<u16> {
    let base: Vec<_> = initial.iter().map(|x| x.to_u16()).collect();
    let mut expected = base.clone();
    let offsets = gdf_tap_offsets(source.stride).unwrap();
    for row in 0..block.height {
        for col in 0..block.width {
            let class = classes[(row / 2) * (block.width / 2) + col / 2];
            expected[row * block.base_stride + block.x + col] = gdf_sample(
                &base,
                source,
                &offsets,
                block,
                row,
                col,
                (origin.0 + col, origin.1 + row),
                class,
            );
        }
    }
    expected
}

/// Class patterns of eight class blocks: each class alone, then mixes.
fn class_patterns() -> [[u8; 8]; 7] {
    [
        [0; 8],
        [1; 8],
        [2; 8],
        [3; 8],
        [0, 2, 0, 2, 2, 0, 2, 0],
        [0, 1, 2, 3, 3, 2, 1, 0],
        [3, 0, 2, 1, 1, 3, 0, 2],
    ]
}

#[test]
fn sixteen_lanes_match_scalar_samples_for_all_tables_and_classes() {
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        for case in 0..10 {
            let (samples, stride) = test_source(16, bit_depth.max_sample(), case);
            for ref_dst_idx in 0..GDF_ALPHA.len() {
                for qp_idx in 0..GDF_ALPHA[0].len() {
                    let block = test_block(16, bit_depth, ref_dst_idx, qp_idx);
                    let params = GdfSymParams::new(&block);
                    for (pattern, kernel) in class_patterns()
                        .into_iter()
                        .flat_map(|pattern| KERNELS.map(|kernel| (pattern, kernel)))
                    {
                        let classes: [GdfClass; 8] = core::array::from_fn(|index| {
                            let delta = i32::try_from(index).unwrap_or_default() * 37;
                            GdfClass::new(pattern[index], 511 - delta)
                        });
                        let (actual, expected) = filter_both_ways::<16, 28>(
                            &samples,
                            stride,
                            &block,
                            &classes,
                            |window, output| {
                                crate::test_support::with_auto_backend!(backend => {
                                    kernel.run(backend, window, output, &classes, &block, &params);
                                });
                            },
                        );
                        assert_eq!(
                            actual, expected,
                            "{bit_depth:?}, case {case}, reference {ref_dst_idx}, qp {qp_idx}, \
                             classes {pattern:?}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn flat_and_low_contrast_windows_match_scalar_samples() {
    let stride = 16 + GDF_READ_RADIUS * 2;
    let far = (ORIGIN.1 + 1 + TAP_REACH) * stride + ORIGIN.0 + 15;
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        for ref_dst_idx in 0..GDF_ALPHA.len() {
            for qp_idx in 0..GDF_ALPHA[0].len() {
                for pix_scale in 1..=4 {
                    let block = GdfBlock {
                        pix_scale,
                        ..test_block(16, bit_depth, ref_dst_idx, qp_idx)
                    };
                    let params = GdfSymParams::new(&block);
                    let (bound, limit) = simd::zero_limits(&block);
                    let boundary = bound.max(0) as u16;
                    let spread = core::array::from_fn(|i| i as i32 * 1500);
                    let edge = core::array::from_fn(|i| if i < 4 { limit } else { -limit });
                    let beyond =
                        core::array::from_fn(|i| if i < 4 { limit + 1 } else { -limit - 1 });
                    for (range, gradient) in [
                        (0, [0; 8]),
                        (0, spread),
                        (1, [0; 8]),
                        (1, spread),
                        (boundary, edge),
                        (boundary, beyond),
                        (boundary + 1, edge),
                    ] {
                        let base = bit_depth.max_sample() / 3;
                        let mut samples = vec![base; stride * (2 + GDF_READ_RADIUS * 2)];
                        if range > 1 {
                            for (i, sample) in samples.iter_mut().enumerate() {
                                *sample = base
                                    + ((i * 73 + i / stride * 29) % (usize::from(range) + 1))
                                        as u16;
                            }
                        }
                        samples[far] = base + range;
                        let classes: [GdfClass; 8] = core::array::from_fn(|index| {
                            GdfClass::new((index % 4) as u8, gradient[index])
                        });
                        for kernel in KERNELS {
                            let (actual, expected) = filter_both_ways::<16, 28>(
                                &samples,
                                stride,
                                &block,
                                &classes,
                                |window, output| {
                                    crate::test_support::with_auto_backend!(backend => {
                                        kernel.run(backend, window, output, &classes, &block, &params);
                                    });
                                },
                            );
                            assert_eq!(
                                actual, expected,
                                "{bit_depth:?} range={range} gradient={gradient:?} scale={pix_scale} ref={ref_dst_idx} qp={qp_idx}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn narrow_widths_match_scalar_samples_for_all_tables() {
    let classes = [
        GdfClass::new(0, 511),
        GdfClass::new(1, 389),
        GdfClass::new(2, 257),
        GdfClass::new(3, 127),
    ];
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        for case in 0..4 {
            for ref_dst_idx in 0..GDF_ALPHA.len() {
                for qp_idx in 0..GDF_ALPHA[0].len() {
                    narrow_case::<8, 20>(bit_depth, case, ref_dst_idx, qp_idx, &classes);
                    let pair = [classes[3 - case], classes[case]];
                    narrow_case::<4, 16>(bit_depth, case, ref_dst_idx, qp_idx, &pair);
                    narrow_case::<2, 14>(bit_depth, case, ref_dst_idx, qp_idx, &pair[1..]);
                }
            }
        }
    }
}

fn narrow_case<const W: usize, const WIN: usize>(
    bit_depth: BitDepth,
    case: usize,
    ref_dst_idx: usize,
    qp_idx: usize,
    classes: &[GdfClass],
) {
    let (samples, stride) = test_source(W, bit_depth.max_sample(), case);
    let block = test_block(W, bit_depth, ref_dst_idx, qp_idx);
    let params = GdfSymParams::new(&block);
    let (actual, expected) = filter_both_ways::<W, WIN>(
        &samples,
        stride,
        &block,
        classes,
        |window, [top, bottom]| {
            let rows = window.map(|row| &row[..]);
            let result = crate::test_support::with_auto_backend!(backend => {
                sym_rows_narrow(backend, &rows, 0, W, [top, bottom], classes, &block, &params)
            });
            assert!(result.is_some());
        },
    );
    assert_eq!(actual, expected, "width {W}, {bit_depth:?}, case {case}");
}

#[test]
fn segment_columns_with_two_wide_tail_match_scalar_samples() {
    let (width, height) = (22, 2);
    let stride = width + GDF_READ_RADIUS * 2;
    let samples: Vec<u16> = (0..stride * (height + GDF_READ_RADIUS * 2))
        .map(|index| ((index * 73 + index / stride * 29) % 256) as u16)
        .collect();
    let radius = GDF_READ_RADIUS as isize;
    let source = GdfSource {
        samples: &samples,
        stride,
        origin_x: -radius,
        origin_y: -radius,
    };
    let block = GdfBlock {
        pix_scale: 2,
        max_sample: 255,
        ..test_block(width, BitDepth::Eight, 0, 1)
    };
    let classes: Vec<GdfClass> = (0..width / 2)
        .map(|col| GdfClass::new(if col < 8 { 1 } else { (col % 4) as u8 }, 37 * col as i32))
        .collect();
    let base: Vec<u16> = (0..width * height)
        .map(|index| ((index * 61) % 255) as u16)
        .collect();
    let origin = (GDF_READ_RADIUS, GDF_READ_RADIUS);
    let expected = scalar_output(&source, origin, &classes, &block, &base);
    let mut actual = base;
    let result = compute_enabled_segment(&source, &mut actual, &classes, &block, origin, 0..width);
    assert!(result.is_ok());
    assert_eq!(actual, expected);
}

#[test]
fn band_classes_match_reference_over_chunks_and_tail() {
    let mut scratch = simd::ClassScratch::default();
    let inputs = [(2, 2), (6, 4), (14, 2), (20, 4), (34, 6), (64, 2)].map(|(width, height)| {
        let stride = width + GDF_READ_RADIUS * 2;
        let samples: Vec<u16> = (0..stride * (height + GDF_READ_RADIUS * 2))
            .map(|index| ((index * 73 + index / stride * 29) % 1024) as u16)
            .collect();
        (width, height, samples, stride)
    });
    let (max_horizontal_gradient, stride) = test_source(16, 1023, 2);
    let extreme = (16, 2, max_horizontal_gradient, stride);
    for (width, height, samples, stride) in inputs.into_iter().chain([extreme]) {
        let radius = GDF_READ_RADIUS as isize;
        let source = GdfSource {
            samples: &samples,
            stride,
            origin_x: -radius,
            origin_y: -radius,
        };
        let grad_cols = width + 2;
        let mut grad = Vec::new();
        band_gradients(&source, ORIGIN, height + 2, grad_cols, &mut grad).expect("valid gradients");
        for ref_dst_idx in 0..GDF_ALPHA.len() {
            for qp_idx in 0..GDF_ALPHA[0].len() {
                let block = GdfBlock {
                    height,
                    frame_height: height,
                    ..test_block(width, BitDepth::Ten, ref_dst_idx, qp_idx)
                };
                let mut expected = Vec::new();
                band_classes(&grad, grad_cols, &block, &mut expected).expect("valid reference");
                let mut actual = Vec::new();
                let result =
                    band_classes_from_source(&source, ORIGIN, &block, &mut actual, &mut scratch);
                assert!(result.is_ok());
                assert_eq!(
                    actual, expected,
                    "width {width}, reference {ref_dst_idx}, qp {qp_idx}"
                );
            }
        }
    }
}

#[test]
fn filter_run_matches_scalar_samples_with_band_classes() {
    let mut scratch = simd::ClassScratch::default();
    for (width, height, bit_depth) in [
        (38, 4, BitDepth::Eight),
        (48, 4, BitDepth::Eight),
        (simd::TILE_COLS, 2, BitDepth::Eight),
        (64, 6, BitDepth::Ten),
        (6, 2, BitDepth::Ten),
    ] {
        let max_sample = bit_depth.max_sample();
        let stride = width + GDF_READ_RADIUS * 2;
        let samples: Vec<u16> = (0..stride * (height + GDF_READ_RADIUS * 2))
            .map(|index| ((index * 73 + index / stride * 29) % 1024) as u16)
            .collect();
        let radius = GDF_READ_RADIUS as isize;
        let source = GdfSource {
            samples: &samples,
            stride,
            origin_x: -radius,
            origin_y: -radius,
        };
        let block = GdfBlock {
            height,
            frame_height: height,
            pix_scale: 3,
            max_sample: i32::from(max_sample),
            ..test_block(width, bit_depth, 1, 2)
        };
        let mut classes = Vec::new();
        let classified =
            band_classes_from_source(&source, ORIGIN, &block, &mut classes, &mut scratch);
        assert!(classified.is_ok());
        let base: Vec<u16> = (0..width * height)
            .map(|index| ((index * 61) % (usize::from(max_sample) + 1)) as u16)
            .collect();
        let expected = scalar_output(&source, ORIGIN, &classes, &block, &base);
        let mut bytes: Vec<u8> = base.iter().map(|&sample| sample as u8).collect();
        let halo_cols = width + 2 * TAP_REACH;
        let halo_rows = height + 2 * TAP_REACH;
        let inset = GDF_READ_RADIUS - TAP_REACH;
        let mut tiled_samples = vec![u16::MAX; simd::TILE_STRIDE * halo_rows];
        for (tiled, row) in tiled_samples
            .chunks_exact_mut(simd::TILE_STRIDE)
            .zip(samples.chunks_exact(stride).skip(inset))
        {
            tiled[..halo_cols].copy_from_slice(&row[inset..inset + halo_cols]);
        }
        scratch.errors = vec![0; 2 * simd::ClassScratch::error_row(width)];
        let params = simd::RunParams::new(&block);
        let mut tiled_actual = base;
        assert!(crate::test_support::with_auto_backend!(backend => {
            simd::filter_run(
                backend,
                &tiled_samples,
                (&block, &params),
                &mut tiled_actual,
                &mut scratch,
            )
            .is_some()
        }));
        assert_eq!(
            tiled_actual, expected,
            "tiled, width {width}, height {height}"
        );
        if bit_depth == BitDepth::Eight {
            assert!(crate::test_support::with_auto_backend!(backend => {
                simd::filter_run(backend, &tiled_samples, (&block, &params), &mut bytes, &mut scratch)
                    .is_some()
            }));
            let label = "tiled u8 rows";
            let bytes: Vec<u16> = bytes.into_iter().map(u16::from).collect();
            assert_eq!(bytes, expected, "{label}, width {width}, height {height}");
        }
    }
}

#[path = "gdf_bench.rs"]
mod bench;

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_gdf() {
    bench::rows();
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_gdf_tile() {
    bench::tile::<u8>(BitDepth::Eight);
    bench::tile::<u16>(BitDepth::Ten);
    for (width, clipped) in [(2, false), (4, false), (64, false), (2, true)] {
        measure_source_tile::<u8>(BitDepth::Eight, width, clipped);
        measure_source_tile::<u16>(BitDepth::Ten, width, clipped);
    }
}

fn measure_source_tile<T: ReconSample>(depth: BitDepth, width: usize, clipped: bool) {
    use crate::kernel_timing::{fingerprint, selected_case};
    use std::hint::black_box;

    let suffix = if clipped { "/clipped" } else { "" };
    let label = format!("gdf/fill-tile/{depth:?}/{width}x2{suffix}");
    if !selected_case(&label) {
        return;
    }
    let frame_width = if clipped { width } else { width + 16 };
    let frame_height = if clipped { 60 } else { 24 };
    let stripe_start = if clipped { 56 } else { 0 };
    let block = GdfBlock {
        x: if clipped { 0 } else { 8 },
        y: if clipped { stripe_start } else { 8 },
        frame_width,
        frame_height,
        base_stride: frame_width,
        ..test_block(width, depth, 1, 2)
    };
    let bounds = LoopRestorationPlaneBounds::new(
        PlaneId::Y,
        &LoopRestorationSourceBounds {
            luma_start_x: 0,
            luma_start_y: 0,
            luma_end_x: frame_width - 1,
            luma_end_y: frame_height - 1,
            luma_stripe_start_y: stripe_start,
            luma_stripe_end_y: frame_height - 1,
            subsampling_x: 0,
            subsampling_y: 0,
        },
    )
    .unwrap();
    let samples: Vec<T> = (0..frame_width * frame_height)
        .map(|i| T::try_from_u16((i * 73 + i / frame_width) as u16 & depth.max_sample()).unwrap())
        .collect();
    let deblocked: Vec<T> = samples
        .iter()
        .map(|&v| T::try_from_u16(depth.max_sample() ^ v.to_u16()).unwrap())
        .collect();
    let (cols, rows) = (width + 2 * TAP_REACH, block.height + 2 * TAP_REACH);
    let (left, top) = (
        block.x as isize - TAP_REACH as isize,
        block.y as isize - TAP_REACH as isize,
    );
    let mut output = vec![u16::MAX; rows * simd::TILE_STRIDE];
    let mut expected = output.clone();
    for (y, row) in expected.chunks_exact_mut(simd::TILE_STRIDE).enumerate() {
        for (x, value) in row[..cols].iter_mut().enumerate() {
            let sy = (top + y as isize).clamp(0, frame_height as isize - 1) as usize;
            let sx = (left + x as isize).clamp(0, frame_width as isize - 1) as usize;
            let sample = if sy < stripe_start {
                deblocked[sy.max(stripe_start - 2) * frame_width + sx]
            } else {
                samples[sy * frame_width + sx]
            };
            *value = sample.to_u16() << (10 - depth.bits());
        }
    }
    let resolved = crate::kernel_backend::policy_and_backend().1;
    let backend = resolved.backend();
    let run = |output: &mut [u16]| {
        let cdef = black_box(samples.as_slice());
        let current = black_box(deblocked.as_slice());
        fill_tile(
            backend,
            black_box(output),
            (simd::TILE_STRIDE, simd::TILE_COLS, 0),
            &bounds,
            &block,
            |kind, y| {
                let plane = match kind {
                    LoopRestorationSource::CurrFrame => current,
                    LoopRestorationSource::CdefFrame => cdef,
                };
                plane.get(y * frame_width..(y + 1) * frame_width)
            },
        )
        .unwrap()
    };
    let descriptor = format!(
        r#"{{"version":1,"operation":"gdf.fill-tile","bit_depth":{},"shape":[{width},2],"frame":[{frame_width},{frame_height}],"origin":[{left},{top}],"stripe_rows":[{stripe_start},{}],"source_stride":{frame_width},"output_stride":{},"stride_unit":"samples","output_extent":[{cols},{rows}],"pattern":"linear-73","clamp":{clipped},"cache_mode":"hot","parity":true,"samples_per_call":{}}}"#,
        depth.bits(),
        frame_height - 1,
        simd::TILE_STRIDE,
        rows * cols
    );
    let id = format!("gdf.fill-tile.{}.{}", T::TYPE_NAME, backend.kind());
    crate::test_support::check_kernel(
        &label,
        &descriptor,
        fingerprint(
            samples
                .iter()
                .chain(&deblocked)
                .flat_map(|x| x.to_u16().to_le_bytes())
                .chain(output.iter().flat_map(|x| x.to_le_bytes())),
        ),
        (&id, crate::kernel_timing::KernelSource::Composite, true),
        output.as_mut_slice(),
        run,
        |got, origin| {
            assert_eq!(origin, (left, top));
            assert_eq!(got, expected);
        },
    );
}
