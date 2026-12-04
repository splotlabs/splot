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
                let depth_spread = (usize::from(max_sample) + 1) * 5 / 32;
                let spread =
                    [9, 100, 256, 400, depth_spread][case - 4].min(usize::from(max_sample) + 1);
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
        for case in 0..9 {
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

/// A flat window skips the taps; one sample that the farthest tap of the
/// last lane reads, one above the rest, does not. Both match the scalar
/// samples for every table and bit depth, with class gradient biases that
/// cross error-table digits and with zero biases.
#[test]
fn flat_windows_match_scalar_samples() {
    let stride = 16 + GDF_READ_RADIUS * 2;
    let far = (ORIGIN.1 + 1 + TAP_REACH) * stride + ORIGIN.0 + 15;
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        for (differ, spread) in [0, 1].into_iter().flat_map(|d| [(d, 1500), (d, 0)]) {
            let mut samples = vec![bit_depth.max_sample() / 3; stride * (2 + GDF_READ_RADIUS * 2)];
            samples[far] += differ;
            for ref_dst_idx in 0..GDF_ALPHA.len() {
                for qp_idx in 0..GDF_ALPHA[0].len() {
                    let block = test_block(16, bit_depth, ref_dst_idx, qp_idx);
                    let params = GdfSymParams::new(&block);
                    let classes: [GdfClass; 8] = core::array::from_fn(|index| {
                        let bias = i32::try_from(index * spread).unwrap_or(0);
                        GdfClass::new((index % 4) as u8, bias)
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
                            "{bit_depth:?}, differ {differ}, spread {spread}, reference \
                             {ref_dst_idx}, qp {qp_idx}"
                        );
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
    let tap_offsets = gdf_tap_offsets(stride).expect("valid tap offsets");
    let origin = (GDF_READ_RADIUS, GDF_READ_RADIUS);
    let mut expected = base.clone();
    for row in 0..height {
        for col in 0..width {
            let position = (origin.0 + col, origin.1 + row);
            expected[row * width + col] = gdf_sample(
                &base,
                &source,
                &tap_offsets,
                &block,
                row,
                col,
                position,
                classes[col >> 1],
            );
        }
    }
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
        let tap_offsets = gdf_tap_offsets(stride).expect("valid tap offsets");
        let mut expected = base.clone();
        for row in 0..height {
            for col in 0..width {
                let position = (ORIGIN.0 + col, ORIGIN.1 + row);
                let class = classes[(row >> 1) * (width >> 1) + (col >> 1)];
                expected[row * width + col] = gdf_sample(
                    &base,
                    &source,
                    &tap_offsets,
                    &block,
                    row,
                    col,
                    position,
                    class,
                );
            }
        }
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

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_gdf() {
    use crate::kernel_timing::measure;
    use std::hint::black_box;

    for (depth, (case, spread)) in [BitDepth::Eight, BitDepth::Ten]
        .into_iter()
        .flat_map(|depth| [(3, ""), (8, "/range-160")].map(|source| (depth, source)))
    {
        let (samples, stride) = test_source(16, depth.max_sample(), case);
        let source = GdfSource {
            samples: &samples,
            stride,
            origin_x: 0,
            origin_y: 0,
        };
        let rows = source_rows(&source, ORIGIN, 28).unwrap();
        let window = window_at::<28>(&rows, 0).unwrap();
        for (table, (ref_dst_idx, qp_idx)) in [("", (1, 2)), ("/table-2-5", (2, 5))] {
            let block = test_block(16, depth, ref_dst_idx, qp_idx);
            let params = GdfSymParams::new(&block);
            for (class, pattern) in [("uniform", [0; 8]), ("mixed", [0, 1, 2, 3, 3, 2, 1, 0])] {
                let classes = pattern.map(|c| GdfClass::new(c, 381));
                for (name, kernel) in [("target", Kernel::Target), ("portable", Kernel::Portable)] {
                    let backend = crate::kernel_backend::selected_backend().backend();

                    let mut out = [[0; 16]; 2];
                    let label = format!("gdf/{name}/{class}/{depth:?}/16x2{table}{spread}");
                    measure(&label, || {
                        let [a, b] = black_box(&mut out);
                        kernel.run(
                            backend,
                            black_box(&window),
                            [a, b],
                            black_box(&classes),
                            &block,
                            &params,
                        );
                    });
                }
            }
        }
    }
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_gdf_tile() {
    use crate::kernel_timing::measure;
    use std::hint::black_box;

    fn tile<T: simd::GdfSample>(depth: BitDepth) {
        let (width, height) = (64, 8);
        let block = GdfBlock {
            height,
            frame_height: height,
            ..test_block(width, depth, 1, 2)
        };
        let params = simd::RunParams::new(&block);
        let tile: Vec<_> = (0..simd::TILE_STRIDE * (height + 2 * TAP_REACH))
            .map(|i| (i * 73 + 37) as u16 & depth.max_sample())
            .collect();
        let mut scratch = simd::ClassScratch::default();
        scratch.grads.resize(
            2 * simd::ClassScratch::chunks(width / 2),
            Default::default(),
        );
        scratch
            .errors
            .resize(2 * simd::ClassScratch::error_row(width), 0);
        let mut output = vec![T::default(); width * height];
        let backend = crate::kernel_backend::selected_backend().backend();

        let mut run = || {
            simd::filter_run(
                backend,
                black_box(&tile),
                (&block, &params),
                black_box(&mut output),
                &mut scratch,
            )
        };
        assert!(run().is_some());
        measure(&format!("gdf/filter-run/{depth:?}/64x8"), || {
            black_box(run());
        });
    }
    tile::<u8>(BitDepth::Eight);
    tile::<u16>(BitDepth::Ten);
    for width in [2, 4, 64] {
        measure_source_tile::<u8>(BitDepth::Eight, width);
        measure_source_tile::<u16>(BitDepth::Ten, width);
    }
}

fn measure_source_tile<T: ReconSample>(depth: BitDepth, width: usize) {
    use crate::kernel_timing::measure;
    use std::hint::black_box;

    let frame_width = width + 16;
    let frame_height = 24;
    let block = GdfBlock {
        x: 8,
        y: 8,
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
            luma_stripe_start_y: 0,
            luma_stripe_end_y: frame_height - 1,
            subsampling_x: 0,
            subsampling_y: 0,
        },
    )
    .unwrap();
    let samples: Vec<T> = (0..frame_width * frame_height)
        .map(|i| T::try_from_u16((i * 73 + i / frame_width) as u16 & depth.max_sample()).unwrap())
        .collect();
    let (cols, rows) = (width + 2 * TAP_REACH, block.height + 2 * TAP_REACH);
    let (left, top) = (block.x - TAP_REACH, block.y - TAP_REACH);
    let mut output = vec![u16::MAX; rows * simd::TILE_STRIDE];
    let mut expected = output.clone();
    for (y, row) in expected.chunks_exact_mut(simd::TILE_STRIDE).enumerate() {
        for (x, value) in row[..cols].iter_mut().enumerate() {
            *value = samples[(top + y) * frame_width + left + x].to_u16() << (10 - depth.bits());
        }
    }
    let backend = crate::kernel_backend::selected_backend().backend();
    let run = |output: &mut [u16]| {
        let source = black_box(samples.as_slice());
        fill_tile(
            backend,
            black_box(output),
            (simd::TILE_STRIDE, simd::TILE_COLS, 0),
            &bounds,
            &block,
            |_, y| source.get(y * frame_width..(y + 1) * frame_width),
        )
        .unwrap()
    };
    assert_eq!(run(&mut output), (left as isize, top as isize));
    assert_eq!(output, expected);
    measure(&format!("gdf/fill-tile/{depth:?}/{width}x2"), || {
        black_box(run(&mut output));
    });
    assert_eq!(output, expected);
}
