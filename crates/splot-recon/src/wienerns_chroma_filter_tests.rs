// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

const ZERO_CHROMA: [i16; WIENER_NS_CHROMA_COEFFS] = [0; WIENER_NS_CHROMA_COEFFS];

fn rows<T>(samples: &[T], stride: usize) -> Vec<&[T]> {
    samples.chunks(stride).collect()
}

#[test]
fn chroma_tap_radius_covers_config_table() {
    let max_offset = WIENER_NS_CONFIG_UV
        .iter()
        .map(|&(dy, dx, _)| dy.unsigned_abs().max(dx.unsigned_abs()))
        .max()
        .unwrap();
    assert_eq!(WIENER_NS_CHROMA_TAP_RADIUS, max_offset);
}

fn chroma_params(
    width: usize,
    height: usize,
    output_stride: usize,
    bit_depth: BitDepth,
    coeffs: &[i16; WIENER_NS_CHROMA_COEFFS],
) -> WienerNsChromaFilter<'_> {
    WienerNsChromaFilter {
        x: 0,
        y: 0,
        width,
        height,
        output_stride,
        bit_depth,
        coeffs,
        subsampling_x: 0,
        subsampling_y: 0,
        luma_start_x: 0,
        luma_end_x: 15,
        mi_rows: 4,
        cfl_ds_filter_index: 0,
    }
}

#[test]
fn padded_u16_chroma_lanes_match_the_scalar_kernel() {
    const RADIUS: usize = WIENER_NS_CHROMA_TAP_RADIUS;
    let mut mixed = ZERO_CHROMA;
    for (index, coeff) in mixed.iter_mut().enumerate() {
        *coeff = (index as i16 * 13 % 41) - 20;
    }
    let extreme = [
        39, -24, 17, -14, 15, -16, 15, -16, 15, -16, 7, -8, 7, -8, 7, -8, 7, -8,
    ];
    let mut chroma_only = extreme;
    chroma_only[WIENER_NS_CHROMA_COEFF_SLOTS..].fill(0);
    for (&bit_depth, coeffs) in [BitDepth::Eight, BitDepth::Ten]
        .iter()
        .flat_map(|depth| [(depth, &mixed), (depth, &extreme), (depth, &chroma_only)])
    {
        let max = bit_depth.max_sample();
        for &width in &[
            1, 2, 3, 4, 7, 8, 9, 12, 15, 16, 17, 24, 64, 65, 70, 127, 128, 191, 200,
        ] {
            let height = 3;
            let stride = width + 2 * RADIUS;
            let plane = |seed: usize| -> Vec<u16> {
                (0..stride * (height + 2 * RADIUS))
                    .map(|index| match (index + seed) % 4 {
                        0 => max,
                        1 => 0,
                        _ => ((index * 37 + seed) % (usize::from(max) + 1)) as u16,
                    })
                    .collect()
            };
            let chroma = plane(0);
            let luma_ds = plane(3);
            let params = chroma_params(width, height, width, bit_depth, coeffs);
            let mut lanes = vec![0u16; width * height];
            let mut scalar = vec![0u16; width * height];
            filter_chroma_padded_simd(
                crate::test_backend(),
                &mut lanes,
                &params,
                &rows(&chroma, stride),
                &rows(&luma_ds, stride),
                max,
            );
            filter_chroma_padded_u16_scalar(
                &mut scalar,
                &params,
                &rows(&chroma, stride),
                &rows(&luma_ds, stride),
                max,
            );
            assert_eq!(lanes, scalar, "{bit_depth:?} width {width}");
            if bit_depth == BitDepth::Eight {
                let bytes: Vec<u8> = chroma.iter().map(|&s| s as u8).collect();
                let mut from_bytes = vec![0u16; width * height];
                filter_chroma_padded_simd(
                    crate::test_backend(),
                    &mut from_bytes,
                    &params,
                    &rows(&bytes, stride),
                    &rows(&luma_ds, stride),
                    max,
                );
                assert_eq!(from_bytes, scalar, "u8 chroma width {width}");
                let mut into_bytes = vec![0u8; width * height];
                filter_chroma_padded_simd(
                    crate::test_backend(),
                    &mut into_bytes,
                    &params,
                    &rows(&bytes, stride),
                    &rows(&luma_ds, stride),
                    max,
                );
                let widened: Vec<u16> = into_bytes.iter().map(|&s| u16::from(s)).collect();
                assert_eq!(widened, scalar, "u8 chroma into u8 width {width}");
                let mut words_into_bytes = vec![0u8; width * height];
                filter_chroma_padded_simd(
                    crate::test_backend(),
                    &mut words_into_bytes,
                    &params,
                    &rows(&chroma, stride),
                    &rows(&luma_ds, stride),
                    max,
                );
                let widened: Vec<u16> = words_into_bytes.iter().map(|&s| u16::from(s)).collect();
                assert_eq!(widened, scalar, "u16 chroma into u8 width {width}");
            }
        }
    }
}

#[test]
fn zero_coefficients_copy_source_samples() {
    let mut output = [9u8; 6];
    let params = chroma_params(2, 2, 3, BitDepth::Eight, &ZERO_CHROMA);

    wiener_ns_filter_chroma_block(
        &mut output,
        &params,
        |x, y| u8::try_from(20 + y * 10 + x).unwrap(),
        |_x, _y| 0,
    )
    .unwrap();

    assert_eq!(output, [20, 21, 9, 30, 31, 9]);
}

#[test]
fn hand_computed_chroma_tap_accumulation() {
    let mut coeffs = ZERO_CHROMA;
    coeffs[0] = 4;
    let mut output = [0u8; 1];
    let params = chroma_params(1, 1, 1, BitDepth::Eight, &coeffs);

    wiener_ns_filter_chroma_block(
        &mut output,
        &params,
        |x, y| {
            if x == 0 && y == 1 { 120 } else { 100 }
        },
        |_x, _y| 0,
    )
    .unwrap();

    assert_eq!(output, [101]);
}

#[test]
fn hand_computed_luma_tap_contribution_without_subsampling() {
    let mut coeffs = ZERO_CHROMA;
    coeffs[6] = 4;
    let mut output = [0u8; 1];
    let params = chroma_params(1, 1, 1, BitDepth::Eight, &coeffs);

    wiener_ns_filter_chroma_block(
        &mut output,
        &params,
        |_x, _y| 100,
        |x, y| {
            if x == 0 && y == 1 { 70 } else { 50 }
        },
    )
    .unwrap();

    assert_eq!(output, [101]);
}

/// Runs the 4:2:0 `get_luma_sample` single-output case for one
/// `cfl_ds_filter_index`, asserting the filtered sample lands on 101.
fn assert_luma_420_filters_to_101(cfl_ds_filter_index: u8, luma_at: impl Fn(isize, isize) -> u8) {
    let mut coeffs = ZERO_CHROMA;
    coeffs[6] = 4;
    let mut output = [0u8; 1];
    let mut params = chroma_params(1, 1, 1, BitDepth::Eight, &coeffs);
    params.subsampling_x = 1;
    params.subsampling_y = 1;
    params.luma_end_x = 7;
    params.mi_rows = 2;
    params.cfl_ds_filter_index = cfl_ds_filter_index;

    wiener_ns_filter_chroma_block(&mut output, &params, |_x, _y| 100, luma_at).unwrap();

    assert_eq!(output, [101]);
}

fn two_by_two_luma_at(x: isize, y: isize) -> u8 {
    match (x, y) {
        (0, 0) => 10,
        (1, 0) => 14,
        (0, 1) => 18,
        (1, 1) => 22,
        (0, 2) => 30,
        (1, 2) => 34,
        (0, 3) => 38,
        (1, 3) => 42,
        _ => 0,
    }
}

#[test]
fn luma_420_filter_index_zero_averages_two_by_two() {
    assert_luma_420_filters_to_101(0, two_by_two_luma_at);
}

#[test]
fn luma_420_filter_index_one_uses_vertical_left_column() {
    assert_luma_420_filters_to_101(1, |x, y| match (x, y) {
        (0, 0) => 10,
        (0, 1) => 30,
        (0, 2) => 50,
        (0, 3) => 70,
        _ => 0,
    });
}

#[test]
fn luma_420_filter_index_three_maps_to_zero() {
    assert_luma_420_filters_to_101(3, two_by_two_luma_at);
}

#[test]
fn luma_422_reads_scaled_direct_luma_sample_without_420_filter() {
    let mut coeffs = ZERO_CHROMA;
    coeffs[6] = 4;
    let mut output = [0u8; 1];
    let mut params = chroma_params(1, 1, 1, BitDepth::Eight, &coeffs);
    params.subsampling_x = 1;
    params.subsampling_y = 0;
    params.luma_end_x = 7;

    wiener_ns_filter_chroma_block(
        &mut output,
        &params,
        |_x, _y| 100,
        |x, y| {
            if x == 0 && y == 1 { 70 } else { 50 }
        },
    )
    .unwrap();

    assert_eq!(output, [101]);
}

/// A multi-sample block (shared downsampled-luma cache) must be
/// bit-identical to filtering every sample as its own 1x1 block (fresh
/// cache per sample), across chroma and luma taps at 4:2:0 subsampling.
#[test]
fn block_filtering_matches_per_sample_blocks_bit_exactly() {
    let width = 9;
    let height = 5;
    let mut coeffs = ZERO_CHROMA;
    coeffs[0] = 13;
    coeffs[2] = -7;
    coeffs[5] = 3;
    coeffs[6] = 21;
    coeffs[10] = -9;
    coeffs[17] = 5;
    let chroma_at =
        |x: isize, y: isize| -> u16 { ((x * 31 + y * 17 + 512).rem_euclid(1024)) as u16 };
    let luma_at = |x: isize, y: isize| -> u16 { ((x * 13 + y * 41 + 700).rem_euclid(1024)) as u16 };
    let mut params = chroma_params(width, height, width, BitDepth::Ten, &coeffs);
    params.x = 6;
    params.y = 4;
    params.subsampling_x = 1;
    params.subsampling_y = 1;
    params.luma_start_x = 0;
    params.luma_end_x = 63;
    params.mi_rows = 16;
    params.cfl_ds_filter_index = 0;

    let mut block_output = vec![0u16; width * height];
    wiener_ns_filter_chroma_block(&mut block_output, &params, chroma_at, luma_at).unwrap();

    for r in 0..height {
        for c in 0..width {
            let mut single = [0u16; 1];
            let mut single_params = params;
            single_params.x = params.x + c;
            single_params.y = params.y + r;
            single_params.width = 1;
            single_params.height = 1;
            single_params.output_stride = 1;
            wiener_ns_filter_chroma_block(&mut single, &single_params, chroma_at, luma_at).unwrap();
            assert_eq!(
                block_output[r * width + c],
                single[0],
                "cached block filtering diverged at ({c}, {r})"
            );
        }
    }
}

/// The padded kernel must match the callback § 7.20.3 reference across the
/// AV2 chroma formats, block positions that hit both the clipped and
/// unclipped downsample paths, and every `cfl_ds_filter_index`.
#[test]
fn padded_filter_matches_callback_path() {
    for (width, height) in [(9, 5), (21, 5), (21, 70)] {
        let mut coeffs = ZERO_CHROMA;
        for (index, coeff) in coeffs.iter_mut().enumerate() {
            *coeff = (index as i16 * 7 % 23) - 11;
        }
        let chroma_at =
            |x: isize, y: isize| -> u16 { ((x * 31 + y * 17 + 512).rem_euclid(1024)) as u16 };
        let luma_at =
            |x: isize, y: isize| -> u16 { ((x * 13 + y * 41 + 700).rem_euclid(1024)) as u16 };
        for (sub_x, sub_y) in [(1u8, 1u8), (1, 0), (0, 0)] {
            for (block_x, block_y) in [(0usize, 0usize), (8, 8)] {
                let mut params = chroma_params(width, height, width, BitDepth::Ten, &coeffs);
                params.x = block_x;
                params.y = block_y;
                params.subsampling_x = sub_x;
                params.subsampling_y = sub_y;
                params.luma_start_x = 0;
                params.luma_end_x = 64;
                params.mi_rows = 16;

                let chroma_stride = width + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
                let chroma_height = height + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
                let chroma_origin_x = params.x as isize - WIENER_NS_CHROMA_TAP_RADIUS as isize;
                let chroma_origin_y = params.y as isize - WIENER_NS_CHROMA_TAP_RADIUS as isize;
                let chroma: Vec<u16> = (0..chroma_height)
                    .flat_map(|row| {
                        (0..chroma_stride).map(move |col| {
                            chroma_at(
                                chroma_origin_x + col as isize,
                                chroma_origin_y + row as isize,
                            )
                        })
                    })
                    .collect();
                let luma_stride = chroma_stride << sub_x;
                let luma_height = chroma_height << sub_y;
                let luma_origin_x = chroma_origin_x << sub_x;
                let luma_origin_y = chroma_origin_y << sub_y;
                let luma: Vec<u16> = (0..luma_height)
                    .flat_map(|row| {
                        (0..luma_stride).map(move |col| {
                            luma_at(luma_origin_x + col as isize, luma_origin_y + row as isize)
                        })
                    })
                    .collect();
                let geometry = (width, height, (sub_x, sub_y));
                let (chroma_lines, luma_lines) =
                    (rows(&chroma, chroma_stride), rows(&luma, luma_stride));
                let sources = [WienerNsChromaPaddedSource::from_rows(
                    (&chroma_lines, 0),
                    (&luma_lines, 0),
                    geometry.0,
                    geometry.1,
                    geometry.2,
                )
                .unwrap()];
                let chroma8: Vec<u8> = chroma.iter().map(|&value| value as u8).collect();
                let luma8: Vec<u8> = luma.iter().map(|&value| value as u8).collect();
                let (chroma8_lines, luma8_lines) =
                    (rows(&chroma8, chroma_stride), rows(&luma8, luma_stride));
                let source8 = WienerNsChromaPaddedSource::from_rows(
                    (&chroma8_lines, 0),
                    (&luma8_lines, 0),
                    geometry.0,
                    geometry.1,
                    geometry.2,
                )
                .unwrap();
                let mut scratch = WienerNsChromaScratch::default();
                let mut scratch8 = WienerNsChromaScratch::default();

                for filter_index in [0, 1, 2, 3] {
                    params.cfl_ds_filter_index = filter_index;
                    let mut callback = vec![0u16; width * height];
                    wiener_ns_filter_chroma_block(&mut callback, &params, chroma_at, luma_at)
                        .unwrap();
                    for source in &sources {
                        let mut padded = vec![0u16; width * height];
                        wiener_ns_filter_chroma_block_padded_into(
                            &mut padded,
                            &params,
                            source,
                            &mut scratch,
                        )
                        .unwrap();
                        assert_eq!(
                            padded, callback,
                            "sub=({sub_x},{sub_y}) block=({block_x},{block_y}) \
                         cfl_ds_filter_index={filter_index}"
                        );
                    }
                    let mut params8 = params;
                    params8.bit_depth = BitDepth::Eight;
                    let mut callback8 = vec![0u8; width * height];
                    wiener_ns_filter_chroma_block(
                        &mut callback8,
                        &params8,
                        |x, y| chroma_at(x, y) as u8,
                        |x, y| luma_at(x, y) as u8,
                    )
                    .unwrap();
                    let mut padded8 = vec![0u8; width * height];
                    wiener_ns_filter_chroma_block_padded_into(
                        &mut padded8,
                        &params8,
                        &source8,
                        &mut scratch8,
                    )
                    .unwrap();
                    assert_eq!(padded8, callback8, "u8 cfl_ds_filter_index={filter_index}");
                }
            }
        }
    }
}

#[test]
fn padded_u16_filter_writes_strided_output() {
    let width = 65;
    let height = 3;
    let source_stride = width + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let source_rows = height + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let chroma: Vec<u16> = (0..source_stride * source_rows)
        .map(|index| (index * 37 % 1024) as u16)
        .collect();
    let luma: Vec<u16> = (0..source_stride * source_rows)
        .map(|index| (index * 53 % 1024) as u16)
        .collect();
    let (chroma_lines, luma_lines) = (rows(&chroma, source_stride), rows(&luma, source_stride));
    let source = WienerNsChromaPaddedSource::from_rows(
        (&chroma_lines, 0),
        (&luma_lines, 0),
        width,
        height,
        (0, 0),
    )
    .unwrap();
    let mut coeffs = ZERO_CHROMA;
    for (index, coeff) in coeffs.iter_mut().enumerate() {
        *coeff = (index as i16 * 7 % 23) - 11;
    }

    let mut packed_params = chroma_params(width, height, width, BitDepth::Ten, &coeffs);
    packed_params.luma_end_x = 127;
    packed_params.mi_rows = 16;
    let mut packed = vec![0; width * height];
    wiener_ns_filter_chroma_block_padded_into(
        &mut packed,
        &packed_params,
        &source,
        &mut WienerNsChromaScratch::default(),
    )
    .unwrap();

    let output_stride = width + 7;
    let mut strided_params = packed_params;
    strided_params.output_stride = output_stride;
    let mut strided = vec![u16::MAX; output_stride * height];
    let mut scratch = WienerNsChromaScratch::default();
    wiener_ns_filter_chroma_block_padded_into(&mut strided, &strided_params, &source, &mut scratch)
        .unwrap();

    for row in 0..height {
        assert_eq!(
            &strided[row * output_stride..row * output_stride + width],
            &packed[row * width..(row + 1) * width],
        );
        assert!(
            strided[row * output_stride + width..(row + 1) * output_stride]
                .iter()
                .all(|&sample| sample == u16::MAX)
        );
    }
}

fn packed_and_u16_strided_match<T: ReconSample>(
    bit_depth: BitDepth,
    width: usize,
    height: usize,
    (sub_x, sub_y): (u8, u8),
    filter_index: u8,
    coeffs: &[i16; WIENER_NS_CHROMA_COEFFS],
) {
    let max = usize::from(bit_depth.max_sample());
    let chroma_stride = width + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let chroma_rows = height + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let luma_stride = chroma_stride << sub_x;
    let luma_rows = chroma_rows << sub_y;
    let samples = |len: usize, factor: usize| {
        (0..len)
            .map(|index| T::try_from_u16(((index * factor + 17) % (max + 1)) as u16).unwrap())
            .collect::<Vec<_>>()
    };
    let chroma = samples(chroma_stride * chroma_rows, 37);
    let luma = samples(luma_stride * luma_rows, 53);
    let (chroma_lines, luma_lines) = (rows(&chroma, chroma_stride), rows(&luma, luma_stride));
    let source = WienerNsChromaPaddedSource::from_rows(
        (&chroma_lines, 0),
        (&luma_lines, 0),
        width,
        height,
        (sub_x, sub_y),
    )
    .unwrap();
    let mut packed_params = chroma_params(width, height, width, bit_depth, coeffs);
    packed_params.subsampling_x = sub_x;
    packed_params.subsampling_y = sub_y;
    packed_params.cfl_ds_filter_index = filter_index;
    packed_params.luma_end_x = (chroma_stride << sub_x) - 1;
    packed_params.mi_rows = (chroma_rows << sub_y).div_ceil(MI_SIZE);

    let mut packed = vec![0u16; width * height];
    wiener_ns_filter_chroma_block_padded_into(
        &mut packed,
        &packed_params,
        &source,
        &mut WienerNsChromaScratch::default(),
    )
    .unwrap();

    let junk = T::try_from_u16(max as u16).unwrap();
    let scatter = |lines: &[&[T]]| -> Vec<Vec<T>> {
        lines
            .iter()
            .map(|line| [&[junk; 3][..], line, &[junk; 5][..]].concat())
            .collect()
    };
    let (chroma_scattered, luma_scattered) = (scatter(&chroma_lines), scatter(&luma_lines));
    let chroma_borrowed: Vec<&[T]> = chroma_scattered.iter().map(Vec::as_slice).collect();
    let luma_borrowed: Vec<&[T]> = luma_scattered.iter().map(Vec::as_slice).collect();
    let borrowed = WienerNsChromaPaddedSource::from_rows(
        (&chroma_borrowed, 3),
        (&luma_borrowed, 3),
        width,
        height,
        (sub_x, sub_y),
    )
    .unwrap();
    let mut from_borrowed = vec![0u16; width * height];
    wiener_ns_filter_chroma_block_padded_into(
        &mut from_borrowed,
        &packed_params,
        &borrowed,
        &mut WienerNsChromaScratch::default(),
    )
    .unwrap();
    assert_eq!(
        from_borrowed,
        packed,
        "borrowed rows {} {width}x{height} sub=({sub_x},{sub_y}) filter={filter_index}",
        T::TYPE_NAME,
    );

    let stride = width + 11;
    let mut strided_params = packed_params;
    strided_params.output_stride = stride;
    let mut strided = vec![u16::MAX; stride * height];
    let mut scratch = WienerNsChromaScratch::default();
    wiener_ns_filter_chroma_block_padded_into(&mut strided, &strided_params, &source, &mut scratch)
        .unwrap();

    for row in 0..height {
        assert_eq!(
            &strided[row * stride..row * stride + width],
            &packed[row * width..(row + 1) * width],
            "{} {width}x{height} sub=({sub_x},{sub_y}) filter={filter_index}",
            T::TYPE_NAME,
        );
        assert!(
            strided[row * stride + width..(row + 1) * stride]
                .iter()
                .all(|&sample| sample == u16::MAX)
        );
    }

    if bit_depth == BitDepth::Eight {
        let mut direct_u8 = vec![0xde; stride * height];
        wiener_ns_filter_chroma_block_padded_into(
            &mut direct_u8,
            &strided_params,
            &source,
            &mut WienerNsChromaScratch::default(),
        )
        .unwrap();
        for row in 0..height {
            let expected: Vec<_> = packed[row * width..(row + 1) * width]
                .iter()
                .map(|sample| sample.to_u16() as u8)
                .collect();
            assert_eq!(
                &direct_u8[row * stride..row * stride + width],
                expected,
                "direct u8 {width}x{height} sub=({sub_x},{sub_y}) filter={filter_index}",
            );
            assert!(
                direct_u8[row * stride + width..(row + 1) * stride]
                    .iter()
                    .all(|&sample| sample == 0xde)
            );
        }
    }
}

#[test]
fn packed_and_u16_strided_chroma_outputs_match_all_runtime_shapes() {
    let mins = [
        -24, -24, -14, -14, -16, -16, -16, -16, -16, -16, -8, -8, -8, -8, -8, -8, -8, -8,
    ];
    let maxs = [
        39, 39, 17, 17, 15, 15, 15, 15, 15, 15, 7, 7, 7, 7, 7, 7, 7, 7,
    ];
    let shapes = [
        (32, 4),
        (64, 8),
        (128, 28),
        (256, 56),
        (19, 3),
        (4, 70),
        (12, 66),
    ];
    for (case, &(width, height)) in shapes.iter().enumerate() {
        for (sub_x, sub_y) in [(1, 1), (1, 0), (0, 0)] {
            for filter_index in 0..=3 {
                let coeffs = if (case + usize::from(filter_index)) % 2 == 0 {
                    &mins
                } else {
                    &maxs
                };
                packed_and_u16_strided_match::<u8>(
                    BitDepth::Eight,
                    width,
                    height,
                    (sub_x, sub_y),
                    filter_index,
                    coeffs,
                );
                packed_and_u16_strided_match::<u16>(
                    BitDepth::Ten,
                    width,
                    height,
                    (sub_x, sub_y),
                    filter_index,
                    coeffs,
                );
            }
        }
    }
}

#[test]
fn u8_source_direct_simd_u16_output_has_a_mutation_sensitive_oracle() {
    let width = 64;
    let height = 1;
    let source_stride = width + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let source_rows = height + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let mut chroma = vec![100u8; source_stride * source_rows];
    chroma[3 * source_stride + 2] = 120;
    let luma = vec![0u8; source_stride * source_rows];
    let (chroma_lines, luma_lines) = (rows(&chroma, source_stride), rows(&luma, source_stride));
    let source = WienerNsChromaPaddedSource::from_rows(
        (&chroma_lines, 0),
        (&luma_lines, 0),
        width,
        height,
        (0, 0),
    )
    .unwrap();
    let mut coeffs = ZERO_CHROMA;
    coeffs[0] = 4;
    let output_stride = width + 7;
    let params = chroma_params(width, height, output_stride, BitDepth::Eight, &coeffs);
    let mut output = vec![u16::MAX; output_stride];
    let mut scratch = WienerNsChromaScratch::default();

    wiener_ns_filter_chroma_block_padded_into(&mut output, &params, &source, &mut scratch).unwrap();

    assert_eq!(output[0], 101);
    assert!(output[1..width].iter().all(|&sample| sample == 100));
    assert!(output[width..].iter().all(|&sample| sample == u16::MAX));
}

#[test]
fn u8_source_direct_u16_output_validates_the_full_destination_first() {
    let width = 2;
    let height = 2;
    let source_stride = width + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let source_rows = height + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let chroma = vec![0u8; source_stride * source_rows];
    let luma = vec![0u8; source_stride * source_rows];
    let (chroma_lines, luma_lines) = (rows(&chroma, source_stride), rows(&luma, source_stride));
    let source = WienerNsChromaPaddedSource::from_rows(
        (&chroma_lines, 0),
        (&luma_lines, 0),
        width,
        height,
        (0, 0),
    )
    .unwrap();
    let params = chroma_params(width, height, 4, BitDepth::Eight, &ZERO_CHROMA);
    let mut output = [77u16; 5];

    let error = wiener_ns_filter_chroma_block_padded_into(
        &mut output,
        &params,
        &source,
        &mut WienerNsChromaScratch::default(),
    )
    .unwrap_err();

    assert_eq!(
        error,
        ReconError::WienerNsFilterOutputTooSmall {
            expected: 6,
            actual: 5,
        }
    );
    assert_eq!(output, [77; 5]);
}

#[test]
fn padded_u16_filter_validates_every_source_before_direct_output() {
    let width = 2;
    let height = 2;
    let source_stride = width + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let source_rows = height + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let mut chroma = vec![0u16; source_stride * source_rows];
    *chroma.last_mut().unwrap() = 1024;
    let luma = vec![0u16; source_stride * source_rows];
    let (chroma_lines, luma_lines) = (rows(&chroma, source_stride), rows(&luma, source_stride));
    let source = WienerNsChromaPaddedSource::from_rows(
        (&chroma_lines, 0),
        (&luma_lines, 0),
        width,
        height,
        (0, 0),
    )
    .unwrap();
    let params = chroma_params(width, height, width + 1, BitDepth::Ten, &ZERO_CHROMA);
    let mut output = vec![77u16; params.output_stride * height];
    let mut scratch = WienerNsChromaScratch::default();

    let error =
        wiener_ns_filter_chroma_block_padded_into(&mut output, &params, &source, &mut scratch)
            .unwrap_err();

    assert_eq!(
        error,
        ReconError::WienerNsFilterSourceSampleOutOfRange {
            x: source_stride as isize - 1,
            y: source_rows as isize - 1,
            value: 1024,
            max: 1023,
        }
    );
    assert_eq!(output, vec![77; params.output_stride * height]);
}

#[test]
fn chroma_only_source_filters_without_luma_taps_and_rejects_luma_taps() {
    let (width, height) = (9, 3);
    let stride = width + 2 * WIENER_NS_CHROMA_TAP_RADIUS;
    let chroma: Vec<u16> = (0..stride * (height + 2 * WIENER_NS_CHROMA_TAP_RADIUS))
        .map(|index| (index * 37 % 256) as u16)
        .collect();
    let chroma8: Vec<u8> = chroma.iter().map(|&value| value as u8).collect();
    let mut coeffs = [3, -2, 5, 1, -4, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let params = chroma_params(width, height, width, BitDepth::Eight, &coeffs);
    let mut expected = vec![0u8; width * height];
    wiener_ns_filter_chroma_block(
        &mut expected,
        &params,
        |x, y| chroma8[(y + 2) as usize * stride + (x + 2) as usize],
        |_x, _y| 0,
    )
    .unwrap();
    let chroma_lines = rows(&chroma, stride);
    let source =
        WienerNsChromaPaddedSource::chroma_from_rows(&chroma_lines, 0, width, height).unwrap();
    let mut simd = vec![0u8; width * height];
    wiener_ns_filter_chroma_block_padded_into(
        &mut simd,
        &params,
        &source,
        &mut WienerNsChromaScratch::default(),
    )
    .unwrap();
    assert_eq!(simd, expected);

    coeffs[WIENER_NS_CHROMA_COEFFS - 1] = 1;
    let params = chroma_params(width, height, width, BitDepth::Eight, &coeffs);
    let mut output = vec![77u8; width * height];
    let error = wiener_ns_filter_chroma_block_padded_into(
        &mut output,
        &params,
        &source,
        &mut WienerNsChromaScratch::default(),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        ReconError::WienerNsFilterOutputTooSmall { actual: 0, .. }
    ));
    assert_eq!(output, vec![77; width * height]);
}

#[test]
fn clip1_clamps_ten_bit_output() {
    let mut coeffs = ZERO_CHROMA;
    coeffs[0] = 512;
    let mut output = [0u16; 1];
    let params = chroma_params(1, 1, 1, BitDepth::Ten, &coeffs);

    wiener_ns_filter_chroma_block(
        &mut output,
        &params,
        |x, y| {
            if x == 0 && y == 1 { 1023 } else { 1000 }
        },
        |_x, _y| 0,
    )
    .unwrap();

    assert_eq!(output, [1023]);
}

#[test]
fn rejects_invalid_output_stride_fail_atomically() {
    let params = chroma_params(2, 2, 1, BitDepth::Eight, &ZERO_CHROMA);
    let mut output = [77u8; 4];

    let err =
        wiener_ns_filter_chroma_block(&mut output, &params, |_x, _y| 0, |_x, _y| 0).unwrap_err();

    assert_eq!(
        err,
        ReconError::WienerNsFilterOutputStrideTooSmall {
            stride_samples: 1,
            width: 2,
        }
    );
    assert_eq!(output, [77; 4]);
}

#[test]
fn rejects_short_output_fail_atomically() {
    let params = chroma_params(2, 2, 3, BitDepth::Eight, &ZERO_CHROMA);
    let mut output = [77u8; 4];

    let err =
        wiener_ns_filter_chroma_block(&mut output, &params, |_x, _y| 0, |_x, _y| 0).unwrap_err();

    assert_eq!(
        err,
        ReconError::WienerNsFilterOutputTooSmall {
            expected: 5,
            actual: 4,
        }
    );
    assert_eq!(output, [77; 4]);
}

#[test]
fn rejects_invalid_subsampling_fail_atomically() {
    let mut params = chroma_params(1, 1, 1, BitDepth::Eight, &ZERO_CHROMA);
    params.subsampling_x = 2;
    let mut output = [77u8; 1];

    let err =
        wiener_ns_filter_chroma_block(&mut output, &params, |_x, _y| 0, |_x, _y| 0).unwrap_err();

    assert_eq!(
        err,
        ReconError::LoopRestorationSourceInvalidSubsampling {
            subsampling_x: 2,
            subsampling_y: 0,
        }
    );
    assert_eq!(output, [77]);
}

#[test]
fn rejects_inverted_luma_x_bounds_fail_atomically() {
    let mut params = chroma_params(1, 1, 1, BitDepth::Eight, &ZERO_CHROMA);
    params.luma_start_x = 8;
    params.luma_end_x = 7;
    let mut output = [77u8; 1];

    let err =
        wiener_ns_filter_chroma_block(&mut output, &params, |_x, _y| 0, |_x, _y| 0).unwrap_err();

    assert_eq!(
        err,
        ReconError::LoopRestorationSourceInvalidBounds {
            field: "Wiener NS chroma luma x range",
        }
    );
    assert_eq!(output, [77]);
}

#[test]
fn rejects_luma_last_x_underflow_fail_atomically() {
    let mut params = chroma_params(1, 1, 1, BitDepth::Eight, &ZERO_CHROMA);
    params.subsampling_x = 1;
    params.luma_end_x = 0;
    let mut output = [77u8; 1];

    let err =
        wiener_ns_filter_chroma_block(&mut output, &params, |_x, _y| 0, |_x, _y| 0).unwrap_err();

    assert_eq!(
        err,
        ReconError::LoopRestorationSourceInvalidBounds {
            field: "Wiener NS chroma luma last x",
        }
    );
    assert_eq!(output, [77]);
}

#[test]
fn rejects_luma_last_y_underflow_fail_atomically() {
    let mut params = chroma_params(1, 1, 1, BitDepth::Eight, &ZERO_CHROMA);
    params.subsampling_y = 1;
    params.mi_rows = 0;
    let mut output = [77u8; 1];

    let err =
        wiener_ns_filter_chroma_block(&mut output, &params, |_x, _y| 0, |_x, _y| 0).unwrap_err();

    assert_eq!(
        err,
        ReconError::LoopRestorationSourceInvalidBounds {
            field: "Wiener NS chroma luma last y",
        }
    );
    assert_eq!(output, [77]);
}

#[test]
fn rejects_invalid_cfl_filter_index_fail_atomically() {
    let mut params = chroma_params(1, 1, 1, BitDepth::Eight, &ZERO_CHROMA);
    params.cfl_ds_filter_index = 4;
    let mut output = [77u8; 1];

    let err =
        wiener_ns_filter_chroma_block(&mut output, &params, |_x, _y| 0, |_x, _y| 0).unwrap_err();

    assert_eq!(
        err,
        ReconError::WienerNsFilterInvalidCflDsFilterIndex { index: 4 }
    );
    assert_eq!(output, [77]);
}

#[test]
fn rejects_source_sample_out_of_range_fail_atomically() {
    let params = chroma_params(1, 1, 1, BitDepth::Ten, &ZERO_CHROMA);
    let mut output = [77u16; 1];

    let err = wiener_ns_filter_chroma_block(&mut output, &params, |_x, _y| 1024u16, |_x, _y| 0)
        .unwrap_err();

    assert_eq!(
        err,
        ReconError::WienerNsFilterSourceSampleOutOfRange {
            x: 0,
            y: 0,
            value: 1024,
            max: 1023,
        }
    );
    assert_eq!(output, [77]);
}

#[test]
fn rejects_luma_sample_out_of_range_fail_atomically() {
    let mut coeffs = ZERO_CHROMA;
    coeffs[6] = 1;
    let params = chroma_params(1, 1, 1, BitDepth::Ten, &coeffs);
    let mut output = [77u16; 1];

    let err =
        wiener_ns_filter_chroma_block(&mut output, &params, |_x, _y| 100u16, |_x, _y| 1024u16)
            .unwrap_err();

    assert_eq!(
        err,
        ReconError::WienerNsFilterSourceSampleOutOfRange {
            x: 0,
            y: 0,
            value: 1024,
            max: 1023,
        }
    );
    assert_eq!(output, [77]);
}

#[test]
fn typed_chroma_padded_matches_oracle_across_backend_scratch_reuse() {
    use crate::lr_madd::ScalarLr;
    use splot_core::simd::{SimdBackend, SimdPolicy, resolve_backend};

    struct AutoChroma<'a, T: ReconSample> {
        params: &'a WienerNsChromaFilter<'a>,
        source: &'a WienerNsChromaPaddedSource<'a, T>,
        scratch: &'a mut WienerNsChromaScratch,
        expected: &'a [u16],
    }
    impl<T: ReconSample> AutoChroma<'_, T> {
        fn run(self, backend: SimdBackend) {
            let mut out = vec![T::default(); self.params.width * self.params.height];
            wiener_ns_filter_chroma_block_padded_into_with(
                backend,
                &mut out,
                self.params,
                self.source,
                self.scratch,
            )
            .unwrap();
            let got: Vec<u16> = out.into_iter().map(ReconSample::to_u16).collect();
            assert_eq!(got, self.expected);
        }
    }

    let mut coeffs = [0i16; WIENER_NS_CHROMA_COEFFS];
    for (i, slot) in coeffs.iter_mut().enumerate() {
        *slot = ((i as i16 * 5) % 13) - 6;
    }
    let mut state = 0x5555_1234_abcd_ef01u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let r = WIENER_NS_CHROMA_TAP_RADIUS;
    let mut scratch = WienerNsChromaScratch::default();
    let resolved = resolve_backend(SimdPolicy::Auto).expect("supported host baseline");
    for &(width, height) in &[(5usize, 3usize), (11, 4), (23, 5)] {
        for &bit_depth in &[BitDepth::Eight, BitDepth::Ten] {
            for &reads_luma in &[false, true] {
                let c_coeffs = if reads_luma {
                    coeffs
                } else {
                    core::array::from_fn(|i| if i < 6 { coeffs[i] } else { 0 })
                };
                let sub = u8::from(reads_luma);
                let mut params = chroma_params(width, height, width, bit_depth, &c_coeffs);
                params.subsampling_x = sub;
                params.subsampling_y = sub;
                params.luma_end_x = (width + r) << sub;
                params.mi_rows = ((height + r) << sub).div_ceil(4) + 2;
                let max = u64::from(bit_depth.max_sample()) + 1;
                let c_stride = width + 2 * r;
                let l_stride = (width + 2 * r) << sub;
                let c_rows = height + 2 * r;
                let l_rows = (height + 2 * r) << sub;
                let c_u16: Vec<u16> = (0..c_rows * c_stride)
                    .map(|_| (next() % max) as u16)
                    .collect();
                let l_u16: Vec<u16> = (0..l_rows * l_stride)
                    .map(|_| (next() % max) as u16)
                    .collect();
                let mut expected = vec![0u16; width * height];
                wiener_ns_filter_chroma_block(
                    &mut expected,
                    &params,
                    |x, y| c_u16[(y + r as isize) as usize * c_stride + (x + r as isize) as usize],
                    |x, y| {
                        l_u16[(y + (r << sub) as isize) as usize * l_stride
                            + (x + (r << sub) as isize) as usize]
                    },
                )
                .unwrap();
                let c_lines: Vec<_> = c_u16.chunks(c_stride).collect();
                let l_lines: Vec<_> = l_u16.chunks(l_stride).collect();
                let source = if reads_luma {
                    WienerNsChromaPaddedSource::from_rows(
                        (&c_lines, 0),
                        (&l_lines, 0),
                        width,
                        height,
                        (sub, sub),
                    )
                    .unwrap()
                } else {
                    WienerNsChromaPaddedSource::chroma_from_rows(&c_lines, 0, width, height)
                        .unwrap()
                };

                AutoChroma {
                    params: &params,
                    source: &source,
                    scratch: &mut scratch,
                    expected: &expected,
                }
                .run(resolved.backend());
                let mut out_scalar = vec![0u16; width * height];
                wiener_ns_filter_chroma_padded_with_backend(
                    ScalarLr,
                    &mut out_scalar,
                    &params,
                    &source,
                    &mut scratch,
                )
                .unwrap();
                assert_eq!(out_scalar, expected);
                AutoChroma {
                    params: &params,
                    source: &source,
                    scratch: &mut scratch,
                    expected: &expected,
                }
                .run(resolved.backend());
                if bit_depth == BitDepth::Eight {
                    let c_u8: Vec<u8> = c_u16.iter().map(|&v| v as u8).collect();
                    let l_u8: Vec<u8> = l_u16.iter().map(|&v| v as u8).collect();
                    let c_lines8: Vec<_> = c_u8.chunks(c_stride).collect();
                    let l_lines8: Vec<_> = l_u8.chunks(l_stride).collect();
                    let source8 = if reads_luma {
                        WienerNsChromaPaddedSource::from_rows(
                            (&c_lines8, 0),
                            (&l_lines8, 0),
                            width,
                            height,
                            (sub, sub),
                        )
                        .unwrap()
                    } else {
                        WienerNsChromaPaddedSource::chroma_from_rows(&c_lines8, 0, width, height)
                            .unwrap()
                    };
                    AutoChroma {
                        params: &params,
                        source: &source8,
                        scratch: &mut scratch,
                        expected: &expected,
                    }
                    .run(resolved.backend());
                }
            }
        }
    }
}

#[test]
fn downsample_luma_matches_scalar_oracle_across_subsamplings_widths_and_edges() {
    use splot_core::simd::{SimdPolicy, resolve_backend};

    for policy in [
        SimdPolicy::Auto,
        SimdPolicy::Sse2,
        SimdPolicy::Avx2,
        SimdPolicy::Avx512,
        SimdPolicy::Neon,
    ] {
        let Ok(resolved) = resolve_backend(policy) else {
            continue;
        };
        check_downsample_luma_oracle(resolved.backend());
    }
}

fn check_downsample_luma_oracle(backend: splot_core::simd::SimdBackend) {
    let coeffs = [1i16; WIENER_NS_CHROMA_COEFFS];
    let r = WIENER_NS_CHROMA_TAP_RADIUS;
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut scratch = WienerNsChromaScratch::default();
    let mut scratch8 = WienerNsChromaScratch::default();

    for (sub_x, sub_y) in [(0u8, 0u8), (1, 0), (0, 1), (1, 1)] {
        for width in [1usize, 2, 4, 7, 11, 12, 13, 15, 16, 17, 23, 32, 33] {
            let height = 3usize;
            let padded_w = width + 2 * r;
            let padded_h = height + 2 * r;
            let luma_w = padded_w << sub_x;
            let luma_h = padded_h << sub_y;
            let chroma_u16: Vec<u16> = (0..padded_w * padded_h)
                .map(|i| match i % 9 {
                    0 => 0,
                    1 => 1023,
                    _ => (next() % 1024) as u16,
                })
                .collect();
            let luma_u16: Vec<u16> = (0..luma_w * luma_h)
                .map(|i| match i % 11 {
                    0 => 0,
                    1 => 1023,
                    _ => (next() % 1024) as u16,
                })
                .collect();
            let chroma_u8: Vec<u8> = chroma_u16.iter().map(|&v| v as u8).collect();
            let luma_u8: Vec<u8> = luma_u16.iter().map(|&v| v as u8).collect();
            let chroma_rows: Vec<&[u16]> = chroma_u16.chunks(padded_w).collect();
            let luma_rows: Vec<&[u16]> = luma_u16.chunks(luma_w).collect();
            let chroma_rows8: Vec<&[u8]> = chroma_u8.chunks(padded_w).collect();
            let luma_rows8: Vec<&[u8]> = luma_u8.chunks(luma_w).collect();
            let source10 = WienerNsChromaPaddedSource::from_rows(
                (&chroma_rows, 0),
                (&luma_rows, 0),
                width,
                height,
                (sub_x, sub_y),
            )
            .unwrap();
            let source8 = WienerNsChromaPaddedSource::from_rows(
                (&chroma_rows8, 0),
                (&luma_rows8, 0),
                width,
                height,
                (sub_x, sub_y),
            )
            .unwrap();

            let max_end_x = ((width + r) << sub_x) + 16;
            let cases = [
                (4usize, 4usize, 0usize, max_end_x, 24usize),
                (0, 0, 0, ((width + r) << sub_x) - 1, 2),
                (
                    2,
                    2,
                    1,
                    ((width + r) << sub_x)
                        .saturating_sub(2)
                        .max(1 + usize::from(sub_x)),
                    ((height + r) << sub_y).div_ceil(4).max(1),
                ),
                (0, 0, 2, 2 + usize::from(sub_x), 1),
            ];
            for (x, y, luma_start_x, luma_end_x, mi_rows) in cases {
                for filter_index in 0..=3u8 {
                    let params10 = WienerNsChromaFilter {
                        x,
                        y,
                        width,
                        height,
                        output_stride: width,
                        bit_depth: BitDepth::Ten,
                        coeffs: &coeffs,
                        subsampling_x: sub_x,
                        subsampling_y: sub_y,
                        luma_start_x,
                        luma_end_x,
                        mi_rows,
                        cfl_ds_filter_index: filter_index,
                    };
                    let origin_cx = x as isize - r as isize;
                    let origin_cy = y as isize - r as isize;
                    let origin_lx = origin_cx << sub_x;
                    let origin_ly = origin_cy << sub_y;
                    let chroma_at = |cx: isize, cy: isize| {
                        let c = (cx - origin_cx) as usize;
                        let row = (cy - origin_cy) as usize;
                        chroma_u16[row * padded_w + c]
                    };
                    let luma_at = |lx: isize, ly: isize| {
                        let c = (lx - origin_lx) as usize;
                        let row = (ly - origin_ly) as usize;
                        luma_u16[row * luma_w + c]
                    };
                    let mut expected10 = vec![0u16; width * height];
                    wiener_ns_filter_chroma_block(&mut expected10, &params10, chroma_at, luma_at)
                        .unwrap();
                    let mut actual10 = vec![0u16; width * height];
                    wiener_ns_filter_chroma_block_padded_into_with(
                        backend,
                        &mut actual10,
                        &params10,
                        &source10,
                        &mut scratch,
                    )
                    .unwrap();
                    assert_eq!(
                        actual10, expected10,
                        "10-bit sub=({sub_x},{sub_y}) w={width} x={x} start={luma_start_x} end={luma_end_x} f={filter_index}"
                    );

                    let params8 = WienerNsChromaFilter {
                        bit_depth: BitDepth::Eight,
                        ..params10
                    };
                    let mut expected8 = vec![0u8; width * height];
                    wiener_ns_filter_chroma_block(
                        &mut expected8,
                        &params8,
                        |cx, cy| chroma_at(cx, cy) as u8,
                        |lx, ly| luma_at(lx, ly) as u8,
                    )
                    .unwrap();
                    let mut actual8 = vec![0u8; width * height];
                    wiener_ns_filter_chroma_block_padded_into_with(
                        backend,
                        &mut actual8,
                        &params8,
                        &source8,
                        &mut scratch8,
                    )
                    .unwrap();
                    assert_eq!(
                        actual8, expected8,
                        "8-bit sub=({sub_x},{sub_y}) w={width} x={x} start={luma_start_x} end={luma_end_x} f={filter_index}"
                    );
                }
            }
        }
    }
}

#[test]
fn wiener_ns_chroma_luma_plane_matches_scalar_get_luma_sample() {
    let mut state = 0x243f_6a88_85a3_08d3u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let max_sample = BitDepth::Ten.max_sample();
    for (sub_x, sub_y) in [(0u8, 0u8), (1, 0), (0, 1), (1, 1)] {
        for width in [0usize, 1, 2, 7, 15, 16, 17, 31, 32, 33] {
            for height in [0usize, 1, 3] {
                let luma_w = (width.max(1) << sub_x) + 1;
                let luma_h = (height.max(1) << sub_y) + 2;
                let mi_rows_full = luma_h.div_ceil(MI_SIZE).max(1);
                let luma_h = luma_h.max(mi_rows_full * MI_SIZE);
                for extra_stride in [0usize, 5] {
                    let stride = luma_w + extra_stride;
                    let mut luma = vec![u16::MAX; stride * luma_h];
                    for y in 0..luma_h {
                        for x in 0..luma_w {
                            luma[y * stride + x] = (next() % 1024) as u16;
                        }
                    }
                    let clip_cases = [
                        (luma_w - 1, mi_rows_full),
                        ((luma_w / 2).max(usize::from(sub_x)), 1),
                    ];
                    for (luma_end_x, mi_rows) in clip_cases {
                        for filter_index in 0..=3u8 {
                            let actual = wiener_ns_chroma_luma_plane(
                                (&luma, stride),
                                (width, height),
                                (sub_x, sub_y),
                                filter_index,
                                (luma_end_x, mi_rows),
                                max_sample,
                            )
                            .unwrap();
                            let context = ChromaFilterContext {
                                sample_count: 0,
                                luma_start_x: 0,
                                luma_last_x: (luma_end_x - usize::from(sub_x)) as isize,
                                luma_last_y: (mi_rows * MI_SIZE - 1 - usize::from(sub_y)) as isize,
                                subsampling_x: sub_x,
                                subsampling_y: sub_y,
                                cfl_ds_filter_index: usize::from(filter_index % 3),
                            };
                            let mut source =
                                |x: isize, y: isize| luma[y as usize * stride + x as usize];
                            let mut expected = Vec::with_capacity(width * height);
                            for y in 0..height {
                                for x in 0..width {
                                    expected.push(
                                        get_luma_sample::<u16, _>(
                                            &context,
                                            x as isize,
                                            y as isize,
                                            max_sample,
                                            &mut source,
                                        )
                                        .unwrap(),
                                    );
                                }
                            }
                            assert_eq!(
                                actual, expected,
                                "sub=({sub_x},{sub_y}) w={width} h={height} stride={stride} end={luma_end_x} mi={mi_rows} f={filter_index}"
                            );
                        }
                    }
                }
            }
        }
    }
    let mut bad = vec![0u16; 16 * 8];
    bad[5] = max_sample + 1;
    assert_eq!(
        wiener_ns_chroma_luma_plane((&bad, 16), (8, 4), (1, 1), 0, (15, 2), max_sample),
        Err(ReconError::WienerNsFilterSourceSampleOutOfRange {
            x: 5,
            y: 0,
            value: max_sample + 1,
            max: max_sample,
        })
    );
    assert!(matches!(
        wiener_ns_chroma_luma_plane((&bad[..4], 4), (8, 4), (1, 1), 0, (15, 2), max_sample),
        Err(ReconError::LoopRestorationSourceInvalidBounds { .. })
    ));
}

#[test]
fn downsample_luma_window_rejects_reversed_bounds_and_handles_disjoint_clip_spans() {
    use splot_core::simd::{SimdPolicy, resolve_backend};

    let backend = resolve_backend(SimdPolicy::Auto)
        .expect("supported host baseline")
        .backend();
    let luma: Vec<u16> = (0..64).map(|i| (i * 13) % 1024).collect();
    let rows = StridedSource {
        samples: &luma,
        stride: 16,
        width: 16,
    };
    let reversed = ChromaFilterContext {
        sample_count: 0,
        luma_start_x: 6,
        luma_last_x: 4,
        luma_last_y: 3,
        subsampling_x: 1,
        subsampling_y: 0,
        cfl_ds_filter_index: 0,
    };
    let mut out = vec![0u16; 12];
    assert!(matches!(
        downsample_luma_window(backend, &mut out, 6, rows, (0, 0), &reversed),
        Err(ReconError::LoopRestorationSourceInvalidBounds { .. })
    ));
    let right_of_window = ChromaFilterContext {
        luma_start_x: 12,
        luma_last_x: 14,
        ..reversed
    };
    downsample_luma_window(backend, &mut out, 6, rows, (0, 0), &right_of_window).unwrap();
    assert_eq!(out[..6], [luma[12]; 6]);
    assert_eq!(out[6..], [luma[16 + 12]; 6]);

    let left_of_window = ChromaFilterContext {
        luma_start_x: 0,
        luma_last_x: 2,
        ..reversed
    };
    assert!(matches!(
        downsample_luma_window(backend, &mut out, 6, rows, (4, 0), &left_of_window),
        Err(ReconError::ArithmeticOverflow { .. })
    ));
    let inside_left = ChromaFilterContext {
        luma_start_x: 0,
        luma_last_x: 0,
        ..reversed
    };
    downsample_luma_window(backend, &mut out, 6, rows, (0, 0), &inside_left).unwrap();
    assert_eq!(out[..6], [luma[0]; 6]);
    assert_eq!(out[6..], [luma[16]; 6]);
    let odd_single = ChromaFilterContext {
        luma_start_x: 1,
        luma_last_x: 1,
        ..reversed
    };
    downsample_luma_window(backend, &mut out, 6, rows, (0, 0), &odd_single).unwrap();
    assert_eq!(out[..6], [luma[1]; 6]);
    assert_eq!(out[6..], [luma[16 + 1]; 6]);

    let huge_right = ChromaFilterContext {
        sample_count: 0,
        luma_start_x: 0,
        luma_last_x: isize::MAX,
        luma_last_y: 3,
        subsampling_x: 0,
        subsampling_y: 0,
        cfl_ds_filter_index: 0,
    };
    let mut padded_out = vec![0u16; 25];
    downsample_luma_window(backend, &mut padded_out, 5, rows, (-2, 0), &huge_right).unwrap();
    assert_eq!(
        padded_out[..5],
        [luma[2], luma[2], luma[2], luma[3], luma[4]]
    );
}
