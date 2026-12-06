// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

fn classify_padded<T: ReconSample>(
    params: &PcWienerClassifyParams,
    cell_cols: usize,
    cell_rows: usize,
    source: &PcWienerClassifyPaddedSource<'_, T>,
    tx_skip: impl FnMut(PcWienerTxSkipLookup) -> Result<i32>,
) -> Result<Vec<PcWienerClassification>> {
    let mut scratch = PcWienerClassifyScratch::default();
    let mut output = Vec::new();
    pc_wiener_classify_grid_padded_into(
        params,
        cell_cols,
        cell_rows,
        source,
        tx_skip,
        &mut scratch,
        &mut output,
    )
    .map(<[_]>::to_vec)
}

#[test]
fn classify_read_radius_covers_lead_lag_neighborhood() {
    assert_eq!(
        PC_WIENER_CLASSIFY_READ_RADIUS,
        (PC_WIENER_LAG + 1).unsigned_abs()
    );
    assert!(PC_WIENER_CLASSIFY_READ_RADIUS >= (PC_WIENER_LEAD + 1).unsigned_abs());
}

fn params(bit_depth: BitDepth) -> PcWienerClassifyParams {
    PcWienerClassifyParams {
        x: 4,
        y: 4,
        bit_depth,
        base_q_idx: 0,
        block_start_x: 0,
        block_end_x: 63,
        luma_stripe_start_y: 0,
        luma_stripe_end_y: 63,
        tile_start_y: 0,
        tile_end_y: 63,
    }
}

#[test]
fn flat_source_without_skips_classifies_to_lut_zero() {
    let result =
        pc_wiener_classify::<u8, _, _>(&params(BitDepth::Eight), |_, _| Ok(12), |_| Ok(0)).unwrap();

    assert_eq!(result.raw_features, [0, 0, 0, 0]);
    assert_eq!(result.features, [0, 0, 0, 0]);
    assert_eq!(result.raw_tx_skip_sum, 0);
    assert_eq!(result.tx_skip, 0);
    assert_eq!(result.lut_input, 0);
    assert_eq!(result.class, 83);
}

#[test]
fn quadratic_ten_bit_source_accumulates_features_and_tx_skip() {
    let result = pc_wiener_classify::<u16, _, _>(
        &params(BitDepth::Ten),
        |x, y| {
            let x = i32::try_from(x).unwrap();
            let y = i32::try_from(y).unwrap();
            Ok(u16::try_from(100 + x * x + 2 * y * y + 3 * x * y).unwrap())
        },
        |_| Ok(1),
    )
    .unwrap();

    assert_eq!(result.raw_features, [0, 144, 0, 432]);
    assert_eq!(result.features, [0, 134_604, 0, 331_992]);
    assert_eq!(result.raw_tx_skip_sum, 36);
    assert_eq!(result.tx_skip, 252);
    assert_eq!(result.lut_input, 128);
    assert_eq!(result.class, 243);
}

#[test]
fn maximum_ten_bit_feature_window_fits_i32_classification_state() {
    let result = pc_wiener_classify::<u16, _, _>(
        &params(BitDepth::Ten),
        |_, y| Ok(if y & 1 == 0 { 1023 } else { 0 }),
        |_| Ok(1),
    )
    .unwrap();

    assert_eq!(result.raw_features, [0, 73_656, 73_656, 73_656]);
    assert_eq!(result.features, [0, 68_849_946, 60_269_022, 56_604_636]);
    assert_eq!(result.raw_tx_skip_sum, 36);
    assert_eq!(result.tx_skip, 252);
}

#[test]
fn maximum_ten_bit_pooled_grid_matches_scalar_cells() {
    let mut params = params(BitDepth::Ten);
    params.base_q_idx = 200;
    let source = |_: isize, y: isize| Ok(if y & 1 == 0 { 1023u16 } else { 0 });
    let grid = pc_wiener_classify_grid::<u16, _, _>(&params, 9, 2, source, |_| Ok(1)).unwrap();
    for (index, cell) in grid.iter().enumerate() {
        let mut single = params;
        single.x += isize::try_from(index % 9 * PC_WIENER_BLOCK_SIZE).unwrap();
        single.y += isize::try_from(index / 9 * PC_WIENER_BLOCK_SIZE).unwrap();
        assert_eq!(
            *cell,
            pc_wiener_classify::<u16, _, _>(&single, source, |_| Ok(1)).unwrap()
        );
        assert_eq!(cell.raw_features, [0, 73_656, 73_656, 73_656]);
    }
}

#[test]
fn grid_classification_matches_scalar_cells_and_reuses_features() {
    let mut params = params(BitDepth::Eight);
    params.x = 52;
    params.block_end_x = 61;
    let cell_cols = 5;
    let cell_rows = 3;
    let source = |x: isize, y: isize| {
        let value = (3 * x + 5 * y + x * y).rem_euclid(200) + 20;
        Ok(u8::try_from(value).unwrap())
    };
    let tx_skip =
        |lookup: PcWienerTxSkipLookup| Ok(i32::try_from((lookup.row + lookup.col) & 1).unwrap());
    let mut grid_source_calls = 0;
    let grid = pc_wiener_classify_grid::<u8, _, _>(
        &params,
        cell_cols,
        cell_rows,
        |x, y| {
            grid_source_calls += 1;
            source(x, y)
        },
        tx_skip,
    )
    .unwrap();

    let mut scalar_source_calls = 0;
    let mut scalar = Vec::new();
    for row in 0..cell_rows {
        for col in 0..cell_cols {
            let mut cell = params;
            cell.x += isize::try_from(col * PC_WIENER_BLOCK_SIZE).unwrap();
            cell.y += isize::try_from(row * PC_WIENER_BLOCK_SIZE).unwrap();
            scalar.push(
                pc_wiener_classify::<u8, _, _>(
                    &cell,
                    |x, y| {
                        scalar_source_calls += 1;
                        source(x, y)
                    },
                    tx_skip,
                )
                .unwrap(),
            );
        }
    }

    assert_eq!(grid, scalar);
    assert_eq!(grid_source_calls, 240);
    assert!(grid_source_calls * 7 < scalar_source_calls);
}

#[test]
fn grid_classification_matches_scalar_cells_across_shapes_and_clamps() {
    let source = |x: isize, y: isize| {
        Ok(u8::try_from((7 * x - 11 * y + 3 * x * y).rem_euclid(233) + 11).unwrap())
    };
    let tx_skip =
        |lookup: PcWienerTxSkipLookup| Ok(i32::from((lookup.row * 3 + lookup.col * 5) % 3 == 1));
    for cell_cols in (1..=10usize).chain([15, 16, 17, 31, 33, 65]) {
        for cell_rows in 1..=4usize {
            for (x, block_start_x) in [(8, 0), (64, 64), (66, 64)] {
                for block_end_offset in [2usize, 7, 27, 63, 200] {
                    let mut params = params(BitDepth::Eight);
                    params.x = x;
                    params.y = 8;
                    params.base_q_idx = 96;
                    params.block_start_x = block_start_x;
                    params.block_end_x = block_start_x + block_end_offset;
                    let grid = pc_wiener_classify_grid::<u8, _, _>(
                        &params, cell_cols, cell_rows, source, tx_skip,
                    )
                    .unwrap();
                    let mut scalar = Vec::new();
                    for row in 0..cell_rows {
                        for col in 0..cell_cols {
                            let mut cell = params;
                            cell.x += isize::try_from(col * PC_WIENER_BLOCK_SIZE).unwrap();
                            cell.y += isize::try_from(row * PC_WIENER_BLOCK_SIZE).unwrap();
                            scalar.push(
                                pc_wiener_classify::<u8, _, _>(&cell, source, tx_skip).unwrap(),
                            );
                        }
                    }
                    assert_eq!(
                        grid, scalar,
                        "{cell_cols}x{cell_rows} x {x} block {block_start_x}+{block_end_offset}"
                    );
                }
            }
        }
    }
}

#[test]
fn tx_skip_lookup_clips_to_block_stripe_and_tile_bounds() {
    let params = PcWienerClassifyParams {
        x: 70,
        y: -4,
        bit_depth: BitDepth::Eight,
        base_q_idx: 0,
        block_start_x: 64,
        block_end_x: 80,
        luma_stripe_start_y: 4,
        luma_stripe_end_y: 20,
        tile_start_y: 8,
        tile_end_y: 16,
    };
    let mut first = None;
    pc_wiener_classify::<u8, _, _>(
        &params,
        |_, _| Ok(0),
        |lookup| {
            first.get_or_insert(lookup);
            Ok(0)
        },
    )
    .unwrap();

    assert_eq!(
        first,
        Some(PcWienerTxSkipLookup {
            x: 69,
            y: 8,
            row: 2,
            col: 17,
        })
    );
}

#[test]
fn rejects_source_samples_outside_bit_depth() {
    let err = pc_wiener_classify::<u16, _, _>(&params(BitDepth::Eight), |_, _| Ok(256), |_| Ok(0))
        .unwrap_err();

    assert_eq!(
        err,
        ReconError::PcWienerSourceSampleOutOfRange {
            x: 3,
            y: 3,
            value: 256,
            max: 255,
        }
    );
}

#[test]
fn propagates_source_sample_errors() {
    let err = pc_wiener_classify::<u8, _, _>(
        &params(BitDepth::Eight),
        |_, _| {
            Err(ReconError::ArithmeticOverflow {
                context: "test source sample",
            })
        },
        |_| Ok(0),
    )
    .unwrap_err();

    assert_eq!(
        err,
        ReconError::ArithmeticOverflow {
            context: "test source sample",
        }
    );
}

#[test]
fn propagates_tx_skip_lookup_errors() {
    let err = pc_wiener_classify::<u8, _, _>(
        &params(BitDepth::Eight),
        |_, _| Ok(0),
        |_| {
            Err(ReconError::ArithmeticOverflow {
                context: "test tx-skip lookup",
            })
        },
    )
    .unwrap_err();

    assert_eq!(
        err,
        ReconError::ArithmeticOverflow {
            context: "test tx-skip lookup",
        }
    );
}

#[test]
fn rejects_non_boolean_tx_skip_values() {
    let err = pc_wiener_classify::<u8, _, _>(&params(BitDepth::Eight), |_, _| Ok(0), |_| Ok(2))
        .unwrap_err();

    assert_eq!(
        err,
        ReconError::PcWienerInvalidTxSkip {
            x: 3,
            y: 3,
            row: 0,
            col: 0,
            value: 2,
        }
    );
}

#[test]
fn rejects_u8_storage_for_ten_bit_classification() {
    let err = pc_wiener_classify::<u8, _, _>(&params(BitDepth::Ten), |_, _| Ok(0), |_| Ok(0))
        .unwrap_err();

    assert_eq!(
        err,
        ReconError::SampleTypeUnsupportedBitDepth {
            sample_type: "u8",
            bit_depth: BitDepth::Ten,
        }
    );
}

#[test]
fn rejects_inverted_bounds() {
    let mut params = params(BitDepth::Eight);
    params.block_start_x = 12;
    params.block_end_x = 10;
    let err = pc_wiener_classify::<u8, _, _>(&params, |_, _| Ok(0), |_| Ok(0)).unwrap_err();

    assert_eq!(
        err,
        ReconError::PcWienerInvalidBounds {
            field: "block x range",
        }
    );
}

#[test]
fn fixed_filter_matches_hand_computed_quadratic_sample() {
    let mut output = [0u16; 1];
    let params = PcWienerFilter {
        width: 1,
        height: 1,
        output_stride: 1,
        bit_depth: BitDepth::Ten,
        filter_set_index: 0,
        subclass_block_size: 1,
        subclasses: &[2],
    };
    pc_wiener_filter_block(&mut output, &params, |x, y| {
        u16::try_from(500 + 10 * x * x + 20 * y * y + 5 * x * y).map_err(|_| {
            ReconError::ArithmeticOverflow {
                context: "test PC-Wiener source",
            }
        })
    })
    .unwrap();

    assert_eq!(output, [499]);
}

#[test]
fn fixed_filter_rejects_out_of_range_subclass_without_writing() {
    let mut output = [7u8; 1];
    let params = PcWienerFilter {
        width: 1,
        height: 1,
        output_stride: 1,
        bit_depth: BitDepth::Eight,
        filter_set_index: 0,
        subclass_block_size: 1,
        subclasses: &[PC_WIENER_FULL_CLASSES as u8],
    };
    let err = pc_wiener_filter_block(&mut output, &params, |_, _| Ok(0)).unwrap_err();

    assert_eq!(
        err,
        ReconError::PcWienerInvalidBounds {
            field: "PC-Wiener filter index",
        }
    );
    assert_eq!(output, [7]);
}

#[test]
fn padded_u16_lane_groups_match_the_callback_reference() {
    let radius = PC_WIENER_FILTER_TAP_RADIUS;
    for &bit_depth in &[BitDepth::Eight, BitDepth::Ten] {
        let max = i64::from(bit_depth.max_sample());
        for &width in &[4, 7, 8, 16, 31, 32, 64, 67, 100, 128, 191] {
            let height = 3;
            let source_at = |x: isize, y: isize| -> u16 {
                let index = x as i64 * 7 + y as i64 * 3;
                match index.rem_euclid(4) {
                    0 => max as u16,
                    1 => 0,
                    _ => (index * 29).rem_euclid(max + 1) as u16,
                }
            };
            for (filter_set_index, run) in [(0, 1), (1, 5), (2, 16), (3, width)] {
                let sub_cols = usize::div_ceil(width, PC_WIENER_BLOCK_SIZE);
                let sub_rows = usize::div_ceil(height, PC_WIENER_BLOCK_SIZE);
                let subclasses: Vec<u8> = (0..sub_cols * sub_rows)
                    .map(|index| ((index / run) % 64) as u8)
                    .collect();
                let params = PcWienerFilter {
                    width,
                    height,
                    output_stride: width,
                    bit_depth,
                    filter_set_index,
                    subclass_block_size: PC_WIENER_BLOCK_SIZE,
                    subclasses: &subclasses,
                };
                let mut reference = vec![0u16; width * height];
                pc_wiener_filter_block(&mut reference, &params, |x, y| Ok(source_at(x, y)))
                    .unwrap();
                let stride = width + 2 * radius + 1;
                let padded: Vec<u16> = (0..(height + 2 * radius) * stride)
                    .map(|index| {
                        source_at(
                            (index % stride) as isize - radius as isize,
                            (index / stride) as isize - radius as isize,
                        )
                    })
                    .collect();
                let source_lines: Vec<_> = padded.chunks(stride).collect();
                let source =
                    PcWienerPaddedSource::from_rows(&source_lines, 0, width, height).unwrap();
                let mut actual = vec![0u16; width * height];
                pc_wiener_filter_block_padded(&mut actual, &params, &source).unwrap();
                assert_eq!(
                    actual, reference,
                    "{bit_depth:?} width {width} {filter_set_index}"
                );
                let table: Vec<&[u16]> = padded.chunks(stride).collect();
                let source = PcWienerPaddedSource::from_rows(&table[1..], 1, width - 1, 1).unwrap();
                let narrow = PcWienerFilter {
                    width: width - 1,
                    height: 1,
                    ..params
                };
                if width > 4 {
                    let mut from_table = vec![0u16; width - 1];
                    pc_wiener_filter_block_padded(&mut from_table, &narrow, &source).unwrap();
                    let mut reference = vec![0u16; width - 1];
                    pc_wiener_filter_block(&mut reference, &narrow, |x, y| {
                        Ok(source_at(x + 1, y + 1))
                    })
                    .unwrap();
                    assert_eq!(from_table, reference, "table width {width}");
                }
            }
        }
    }
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = |bound: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % bound
    };
    for &bit_depth in &[BitDepth::Eight, BitDepth::Ten] {
        let max = u64::from(bit_depth.max_sample());
        for &width in &[4, 7, 16, 31, 32, 67, 100, 191] {
            for height in [5, 7, 13] {
                let stride = width + 2 * radius;
                let padded: Vec<u16> = (0..(height + 2 * radius) * stride)
                    .map(|_| next(max + 1) as u16)
                    .collect();
                let cells =
                    width.div_ceil(PC_WIENER_BLOCK_SIZE) * height.div_ceil(PC_WIENER_BLOCK_SIZE);
                let mut subclasses = Vec::new();
                while subclasses.len() < cells {
                    let run = 1 + next(12) as usize;
                    subclasses.extend(std::iter::repeat_n(next(64) as u8, run));
                }
                for filter_set_index in 0..4 {
                    let params = PcWienerFilter {
                        width,
                        height,
                        output_stride: width,
                        bit_depth,
                        filter_set_index,
                        subclass_block_size: PC_WIENER_BLOCK_SIZE,
                        subclasses: &subclasses,
                    };
                    let mut reference = vec![0u16; width * height];
                    pc_wiener_filter_block(&mut reference, &params, |x, y| {
                        let (x, y) = (x + radius as isize, y + radius as isize);
                        Ok(padded[y as usize * stride + x as usize])
                    })
                    .unwrap();
                    let source_lines: Vec<_> = padded.chunks(stride).collect();
                    let source =
                        PcWienerPaddedSource::from_rows(&source_lines, 0, width, height).unwrap();
                    let mut actual = vec![0u16; width * height];
                    pc_wiener_filter_block_padded(&mut actual, &params, &source).unwrap();
                    assert_eq!(
                        actual, reference,
                        "random {bit_depth:?} {width}x{height} set {filter_set_index}"
                    );
                }
            }
        }
    }
}

/// Flat areas with uneven patches and a gradient filter like the per-sample
/// reference for every filter set, in `u16` and `u8` storage, also when a
/// flat chunk sits inside a subclass run.
#[test]
fn padded_flat_chunks_match_the_callback_reference() {
    let radius = PC_WIENER_FILTER_TAP_RADIUS;
    for (width, height) in [(96, 16), (67, 13), (40, 6), (1, 5), (33, 7), (65, 4)] {
        let stride = width + 2 * radius;
        let padded: Vec<u16> = (0..(height + 2 * radius) * stride)
            .map(|index| {
                let (x, y) = (index % stride, index / stride);
                match (x, y) {
                    (50..=55, 3..=5) => 900,
                    (_, 9) if x % 7 == 0 => 201,
                    _ if x + 12 >= stride => y as u16,
                    _ => 200,
                }
            })
            .collect();
        let source_at = |x: isize, y: isize| {
            let index = (y + radius as isize) as usize * stride + (x + radius as isize) as usize;
            padded[index]
        };
        let cells: Vec<u8> = (0..width.div_ceil(4) * height.div_ceil(4))
            .map(|cell| (cell / 5 % 64) as u8)
            .collect();
        for filter_set_index in 0..4 {
            for bit_depth in [BitDepth::Ten, BitDepth::Eight] {
                let params = PcWienerFilter {
                    width,
                    height,
                    output_stride: width,
                    bit_depth,
                    filter_set_index,
                    subclass_block_size: PC_WIENER_BLOCK_SIZE,
                    subclasses: &cells,
                };
                let mut reference = vec![0u16; width * height];
                pc_wiener_filter_block(&mut reference, &params, |x, y| {
                    Ok(source_at(x, y) % (bit_depth.max_sample() + 1))
                })
                .unwrap();
                let narrowed: Vec<u16> = padded
                    .iter()
                    .map(|&value| value % (bit_depth.max_sample() + 1))
                    .collect();
                let source_lines: Vec<_> = narrowed.chunks(stride).collect();
                let source =
                    PcWienerPaddedSource::from_rows(&source_lines, 0, width, height).unwrap();
                let mut actual = vec![0u16; width * height];
                pc_wiener_filter_block_padded(&mut actual, &params, &source).unwrap();
                assert_eq!(actual, reference, "{width}x{height} set {filter_set_index}");
                if bit_depth == BitDepth::Eight {
                    let bytes: Vec<u8> = narrowed.iter().map(|&value| value as u8).collect();
                    let source_lines: Vec<_> = bytes.chunks(stride).collect();
                    let source =
                        PcWienerPaddedSource::from_rows(&source_lines, 0, width, height).unwrap();
                    let mut actual = vec![0u8; width * height];
                    pc_wiener_filter_block_padded(&mut actual, &params, &source).unwrap();
                    let actual: Vec<u16> = actual.into_iter().map(u16::from).collect();
                    assert_eq!(
                        actual, reference,
                        "{width}x{height} set {filter_set_index} u8"
                    );
                }
            }
        }
    }
}

fn packed_and_strided_pc_wiener_match<T: ReconSample>(
    bit_depth: BitDepth,
    width: usize,
    height: usize,
) {
    let radius = PC_WIENER_FILTER_TAP_RADIUS;
    let source_stride = width + 2 * radius + 3;
    let source_rows = height + 2 * radius;
    let max = usize::from(bit_depth.max_sample()) + 1;
    let source_values: Vec<T> = (0..source_stride * source_rows)
        .map(|index| T::try_from_u16(((index * 37 + index / source_stride * 19) % max) as u16))
        .collect::<Result<_>>()
        .unwrap();
    let source_lines: Vec<_> = source_values.chunks(source_stride).collect();
    let source = PcWienerPaddedSource::from_rows(&source_lines, 0, width, height).unwrap();
    let subclass_cols = width.div_ceil(PC_WIENER_BLOCK_SIZE);
    let subclass_rows = height.div_ceil(PC_WIENER_BLOCK_SIZE);
    let subclasses: Vec<u8> = (0..subclass_cols * subclass_rows)
        .map(|index| (index % PC_WIENER_FULL_CLASSES) as u8)
        .collect();

    for filter_set_index in 0..4 {
        let packed_params = PcWienerFilter {
            width,
            height,
            output_stride: width,
            bit_depth,
            filter_set_index,
            subclass_block_size: PC_WIENER_BLOCK_SIZE,
            subclasses: &subclasses,
        };
        let mut packed = vec![T::default(); width * height];
        pc_wiener_filter_block_padded(&mut packed, &packed_params, &source).unwrap();

        let output_stride = width + 7;
        let strided_params = PcWienerFilter {
            output_stride,
            ..packed_params
        };
        let sentinel = T::try_from_u16(0xa5).unwrap();
        let mut strided = vec![sentinel; output_stride * height];
        pc_wiener_filter_block_padded(&mut strided, &strided_params, &source).unwrap();

        for row in 0..height {
            let expected = &packed[row * width..(row + 1) * width];
            let actual = &strided[row * output_stride..row * output_stride + width];
            assert!(
                actual
                    .iter()
                    .zip(expected)
                    .all(|(actual, expected)| actual.to_u16() == expected.to_u16()),
                "{} {bit_depth:?} {width}x{height} set {filter_set_index}",
                T::TYPE_NAME,
            );
            assert!(
                strided[row * output_stride + width..(row + 1) * output_stride]
                    .iter()
                    .all(|sample| sample.to_u16() == 0xa5),
                "destination padding changed"
            );
        }
    }
}

#[test]
fn packed_and_strided_pc_wiener_match_all_source_widths_sets_classes_and_edges() {
    for &(width, height) in &[(128, 8), (17, 7), (64, 56)] {
        packed_and_strided_pc_wiener_match::<u8>(BitDepth::Eight, width, height);
        packed_and_strided_pc_wiener_match::<u16>(BitDepth::Eight, width, height);
        packed_and_strided_pc_wiener_match::<u16>(BitDepth::Ten, width, height);
    }
}

#[test]
fn pc_wiener_filter_set_qindex_extrema_are_stable() {
    for &(qindex, expected) in &[
        (0, 0),
        (129, 0),
        (130, 1),
        (189, 1),
        (190, 2),
        (219, 2),
        (220, 3),
        (u32::MAX, 3),
    ] {
        assert_eq!(
            pc_wiener_filter_set_index(qindex),
            expected,
            "qindex {qindex}"
        );
    }
}

#[test]
fn strided_pc_wiener_validates_all_geometry_and_samples_before_writing() {
    let width = 8;
    let height = 3;
    let radius = PC_WIENER_FILTER_TAP_RADIUS;
    let source_stride = width + 2 * radius;
    let source_rows = height + 2 * radius;
    let mut source_values = vec![0u16; source_stride * source_rows];
    source_values[(source_rows - 1) * source_stride + width + 2 * radius - 1] = 256;
    let source_lines: Vec<_> = source_values.chunks(source_stride).collect();
    let source = PcWienerPaddedSource::from_rows(&source_lines, 0, width, height).unwrap();
    let subclasses = vec![0; width.div_ceil(4) * height.div_ceil(4)];
    let params = PcWienerFilter {
        width,
        height,
        output_stride: width + 3,
        bit_depth: BitDepth::Eight,
        filter_set_index: 0,
        subclass_block_size: PC_WIENER_BLOCK_SIZE,
        subclasses: &subclasses,
    };
    let mut output = vec![77u16; params.output_stride * height];

    pc_wiener_filter_block_padded(&mut output, &params, &source).unwrap();
    assert_ne!(output[0], 77);

    let used_index = (height - 1 + radius) * source_stride + radius + width - 1;
    source_values[used_index] = 256;
    let source_lines: Vec<_> = source_values.chunks(source_stride).collect();
    let source = PcWienerPaddedSource::from_rows(&source_lines, 0, width, height).unwrap();
    output.fill(77);
    assert!(pc_wiener_filter_block_padded(&mut output, &params, &source).is_err());
    assert!(output.iter().all(|&sample| sample == 77));

    let mut short_output = vec![91u16; (height - 1) * params.output_stride + width - 1];
    assert!(pc_wiener_filter_block_padded(&mut short_output, &params, &source).is_err());
    assert!(short_output.iter().all(|&sample| sample == 91));
}

#[test]
fn u8_source_strided_pc_wiener_simd_has_a_mutation_sensitive_oracle() {
    let width = 64;
    let height = 1;
    let radius = PC_WIENER_FILTER_TAP_RADIUS;
    let source_stride = width + 2 * radius;
    let source_rows = height + 2 * radius;
    let mut samples = vec![100u8; source_stride * source_rows];
    samples[(radius + 1) * source_stride + radius] = 120;
    let source_lines: Vec<_> = samples.chunks(source_stride).collect();
    let source = PcWienerPaddedSource::from_rows(&source_lines, 0, width, height).unwrap();
    let output_stride = width + 7;
    let params = PcWienerFilter {
        width,
        height,
        output_stride,
        bit_depth: BitDepth::Eight,
        filter_set_index: 0,
        subclass_block_size: PC_WIENER_BLOCK_SIZE,
        subclasses: &[0; 16],
    };
    let mut output = vec![0xa5u8; output_stride];

    pc_wiener_filter_block_padded(&mut output, &params, &source).unwrap();

    assert_eq!(&output[..2], &[111, 95]);
    assert!(output[2..width].iter().all(|&sample| sample == 100));
    assert!(output[width..].iter().all(|&sample| sample == 0xa5));
}

#[test]
fn padded_and_callback_filters_match_bit_exactly() {
    let width = 31;
    let height = 5;
    let radius = PC_WIENER_FILTER_TAP_RADIUS;
    let stride = width + 2 * radius + 1;
    let subclasses: Vec<u8> = (0..usize::div_ceil(width, PC_WIENER_BLOCK_SIZE)
        * usize::div_ceil(height, PC_WIENER_BLOCK_SIZE))
        .map(|i| (i % 5) as u8)
        .collect();
    let source_at =
        |x: isize, y: isize| -> u16 { ((x * 23 + y * 11 + 400).rem_euclid(1024)) as u16 };
    let params = PcWienerFilter {
        width,
        height,
        output_stride: width,
        bit_depth: BitDepth::Ten,
        filter_set_index: 1,
        subclass_block_size: PC_WIENER_BLOCK_SIZE,
        subclasses: &subclasses,
    };

    let mut callback_output = vec![0u16; width * height];
    pc_wiener_filter_block(&mut callback_output, &params, |x, y| Ok(source_at(x, y))).unwrap();

    let rows = height + 2 * radius;
    let mut padded = Vec::with_capacity(stride * rows);
    for row in 0..rows {
        for col in 0..stride {
            padded.push(source_at(
                col as isize - radius as isize,
                row as isize - radius as isize,
            ));
        }
    }
    let source_lines: Vec<_> = padded.chunks(stride).collect();
    let source = PcWienerPaddedSource::from_rows(&source_lines, 0, width, height).unwrap();
    let mut padded_output = vec![0u16; width * height];
    pc_wiener_filter_block_padded(&mut padded_output, &params, &source).unwrap();
    assert_eq!(callback_output, padded_output);
}

#[test]
fn cell_subclasses_match_expanded_subclasses() {
    let width = 7;
    let height = 5;
    let radius = PC_WIENER_FILTER_TAP_RADIUS;
    let stride = width + 2 * radius;
    let rows = height + 2 * radius;
    let source_values: Vec<u16> = (0..stride * rows)
        .map(|index| ((index * 37 + 29) % 1024) as u16)
        .collect();
    let source_lines: Vec<_> = source_values.chunks(stride).collect();
    let source = PcWienerPaddedSource::from_rows(&source_lines, 0, width, height).unwrap();
    let cell_subclasses = [1, 3, 4, 2];
    let expanded_subclasses: Vec<u8> = (0..height)
        .flat_map(|row| {
            (0..width).map(move |col| {
                cell_subclasses[(row / PC_WIENER_BLOCK_SIZE) * 2 + col / PC_WIENER_BLOCK_SIZE]
            })
        })
        .collect();
    let mut cell_output = vec![0u16; width * height];
    let mut expanded_output = vec![0u16; width * height];
    pc_wiener_filter_block_padded(
        &mut cell_output,
        &PcWienerFilter {
            width,
            height,
            output_stride: width,
            bit_depth: BitDepth::Ten,
            filter_set_index: 1,
            subclass_block_size: PC_WIENER_BLOCK_SIZE,
            subclasses: &cell_subclasses,
        },
        &source,
    )
    .unwrap();
    pc_wiener_filter_block(
        &mut expanded_output,
        &PcWienerFilter {
            width,
            height,
            output_stride: width,
            bit_depth: BitDepth::Ten,
            filter_set_index: 1,
            subclass_block_size: 1,
            subclasses: &expanded_subclasses,
        },
        |x, y| source.sample(x, y, width),
    )
    .unwrap();

    assert_eq!(cell_output, expanded_output);
}

#[test]
fn padded_filter_preserves_out_of_range_error_order_and_output() {
    let width = 1;
    let height = 1;
    let radius = PC_WIENER_FILTER_TAP_RADIUS;
    let stride = width + 2 * radius;
    let rows = height + 2 * radius;
    let params = PcWienerFilter {
        width,
        height,
        output_stride: width,
        bit_depth: BitDepth::Eight,
        filter_set_index: 0,
        subclass_block_size: PC_WIENER_BLOCK_SIZE,
        subclasses: &[0],
    };

    for (index, x, y) in [(radius * stride + radius, 0, 0), (radius * stride, -3, 0)] {
        let mut padded = vec![0_u16; stride * rows];
        padded[index] = 256;
        let source_lines: Vec<_> = padded.chunks(stride).collect();
        let source = PcWienerPaddedSource::from_rows(&source_lines, 0, width, height).unwrap();
        let mut output = [77_u16];
        let error = pc_wiener_filter_block_padded(&mut output, &params, &source).unwrap_err();

        assert_eq!(
            error,
            ReconError::PcWienerSourceSampleOutOfRange {
                x,
                y,
                value: 256,
                max: 255,
            }
        );
        assert_eq!(output, [77]);
    }
}

#[test]
fn padded_and_callback_classify_grids_match_bit_exactly() {
    let mut params = params(BitDepth::Ten);
    params.x = 40;
    params.y = 24;
    params.base_q_idx = 96;
    let cell_cols = 3;
    let cell_rows = 4;
    let source_at =
        |x: isize, y: isize| -> u16 { ((x * 37 + y * 19 + 512).rem_euclid(1024)) as u16 };

    let callback = pc_wiener_classify_grid::<u16, _, _>(
        &params,
        cell_cols,
        cell_rows,
        |x, y| Ok(source_at(x, y)),
        alternating_tx_skip,
    )
    .unwrap();

    let (buffer, stride, origin_x, origin_y) = padded_classify_fixture(&params);
    let source_lines: Vec<_> = buffer.chunks(stride).collect();
    let source = PcWienerClassifyPaddedSource::from_rows(
        &source_lines,
        0,
        origin_x,
        origin_y,
        params.bit_depth,
    )
    .unwrap();
    let padded =
        classify_padded(&params, cell_cols, cell_rows, &source, alternating_tx_skip).unwrap();
    assert_eq!(callback, padded);

    let shifted: Vec<Vec<u16>> = buffer
        .chunks(stride)
        .map(|row| [0, 0].into_iter().chain(row.iter().copied()).collect())
        .collect();
    let table: Vec<&[u16]> = shifted.iter().map(Vec::as_slice).collect();
    let source =
        PcWienerClassifyPaddedSource::from_rows(&table, 2, origin_x, origin_y, BitDepth::Ten)
            .unwrap();
    let from_table =
        classify_padded(&params, cell_cols, cell_rows, &source, alternating_tx_skip).unwrap();
    assert_eq!(callback, from_table);

    let mut out_of_range = shifted.clone();
    let row = usize::try_from(params.y + 4 - origin_y).unwrap();
    let col = usize::try_from(params.x + 4 - origin_x).unwrap();
    out_of_range[row][2 + col] = 1024;
    let table: Vec<&[u16]> = out_of_range.iter().map(Vec::as_slice).collect();
    let source =
        PcWienerClassifyPaddedSource::from_rows(&table, 2, origin_x, origin_y, BitDepth::Ten)
            .unwrap();
    let rejected = classify_padded(&params, cell_cols, cell_rows, &source, alternating_tx_skip);
    assert!(matches!(
        rejected,
        Err(ReconError::PcWienerSourceSampleOutOfRange { value: 1024, .. })
    ));
}

#[test]
fn rounded_lut_input_matches_spec_rounding_at_every_level_boundary() {
    let [_, n1, n2, n3, _] = PC_WIENER_NORMALIZER;
    let normalizers = [n1, n2, n3];
    let mut cache = [[0; PC_WIENER_NUM_FEATURES]; QVAL_CACHE_LEN];
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let shift = 19 + i32::from(bit_depth.bits() - 8);
        let max_raw = (PC_WIENER_WINDOW_POINTS * 4) as i32 * i32::from(bit_depth.max_sample());
        for base_q_idx in 0..=255 {
            prepare_qval_offsets_cache(base_q_idx, bit_depth, &mut cache).unwrap();
            for (tx_skip, rounding) in cache.iter().take(PC_WIENER_WINDOW_POINTS + 1).enumerate() {
                let offsets =
                    qval_tx_skip_offsets(base_q_idx, 7 * tx_skip as i32, bit_depth).unwrap();
                for level in 0..=8 {
                    for delta in -1..=1 {
                        let raw = |i: usize| {
                            let target = (level << shift) - rounding[i + 1];
                            (target / normalizers[i] + delta).clamp(0, max_raw)
                        };
                        let raw_features = [0, raw(0), raw(1), raw(2)];
                        let spec = pc_wiener_lut_input(
                            normalized_features(raw_features, bit_depth),
                            &offsets,
                        );
                        assert_eq!(
                            rounded_lut_input(raw_features, rounding, bit_depth),
                            spec,
                            "{bit_depth:?} q{base_q_idx} t{tx_skip} {raw_features:?}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn classes_from_tx_skip_runs_match_per_lookup_classifications() {
    let identity: &'static [u8; 256] =
        Box::leak(Box::new(core::array::from_fn(|class| class as u8)));
    let mut params = params(BitDepth::Ten);
    params.x = 40;
    params.y = 24;
    params.base_q_idx = 96;
    let (cell_cols, cell_rows, mut scratch) = (5, 3, PcWienerClassifyScratch::default());
    let (buffer, stride, origin_x, origin_y) = padded_classify_fixture(&params);
    let source_lines: Vec<_> = buffer.chunks(stride).collect();
    let source = PcWienerClassifyPaddedSource::from_rows(
        &source_lines,
        0,
        origin_x,
        origin_y,
        params.bit_depth,
    )
    .unwrap();
    let grid = classify_padded(&params, cell_cols, cell_rows, &source, alternating_tx_skip);
    let expected: Vec<u8> = grid.unwrap().iter().map(|cell| cell.class).collect();
    let tx_skip_grid: Vec<u8> = (0..64 * 64)
        .map(|i| ((i / 64 * 3 + i % 64) & 1) as u8)
        .collect();
    let runs = |run: PcWienerTxSkipRun| Ok(&tx_skip_grid[run.row * 64 + run.col..][..run.len]);
    let mut classes = Vec::new();
    pc_wiener_classify_grid_padded_classes_into::<u16, _>(
        &params,
        cell_cols,
        cell_rows,
        &source,
        runs,
        identity,
        &mut scratch,
        &mut classes,
    )
    .unwrap();
    assert_eq!(classes, expected);
    let invalid = [2; 64];
    let error = pc_wiener_classify_grid_padded_classes_into::<u16, _>(
        &params,
        cell_cols,
        cell_rows,
        &source,
        |run| Ok(&invalid[..run.len]),
        identity,
        &mut scratch,
        &mut classes,
    )
    .unwrap_err();
    assert!(classes.is_empty());
    assert!(matches!(
        error,
        ReconError::PcWienerInvalidTxSkip { value: 2, .. }
    ));
}

#[test]
fn tx_skip_sums_match_scalar_cells_at_every_clip() {
    let tx_skip_at = |row: usize, col: usize| ((row * 7 + col * 3 + row * col) % 5 < 2) as u8;
    let (grid_rows, grid_cols) = (48, 80);
    let tx_skip_grid: Vec<u8> = (0..grid_rows * grid_cols)
        .map(|i| tx_skip_at(i / grid_cols, i % grid_cols))
        .collect();
    let lookup = |lookup: PcWienerTxSkipLookup| Ok(i32::from(tx_skip_at(lookup.row, lookup.col)));
    let sample = |x: isize, y: isize| ((x * 37 + y * 19 + x * y).rem_euclid(1024)) as u16;
    let cases = [
        (64, 64, [64, 127], [56, 119], [0, 1023], 16, 16),
        (68, 64, [64, 127], [56, 119], [0, 1023], 15, 3),
        (192, 8, [192, 271], [0, 55], [0, 479], 20, 12),
        (0, 0, [0, 63], [0, 55], [0, 1023], 16, 14),
        (128, 52, [128, 191], [56, 119], [0, 1023], 9, 20),
        (128, 52, [128, 300], [56, 119], [0, 1023], 40, 3),
        (0, 8, [0, 63], [0, 1023], [0, 1023], 20, 2),
        (64, 56, [64, 127], [56, 119], [64, 111], 16, 16),
        (64, 72, [64, 127], [0, 55], [64, 127], 7, 5),
        (4, 8, [0, 200], [0, 1023], [0, 1023], 20, 2),
        (66, 9, [64, 127], [5, 60], [2, 61], 17, 4),
        (-4, 4, [0, 9], [0, 1023], [0, 1023], 6, 2),
    ];
    for (x, y, [block_x0, block_x1], [stripe_y0, stripe_y1], [tile_y0, tile_y1], cols, rows) in
        cases
    {
        let params = PcWienerClassifyParams {
            x,
            y,
            bit_depth: BitDepth::Ten,
            base_q_idx: 160,
            block_start_x: block_x0,
            block_end_x: block_x1,
            luma_stripe_start_y: stripe_y0,
            luma_stripe_end_y: stripe_y1,
            tile_start_y: tile_y0,
            tile_end_y: tile_y1,
        };
        let scalar = |split_blocks: bool| {
            let mut cells = Vec::new();
            for row in 0..rows {
                for col in 0..cols {
                    let mut cell = params;
                    cell.x += 4 * col as isize;
                    cell.y += 4 * row as isize;
                    if split_blocks {
                        cell.block_start_x = (cell.x as usize >> 6) << 6;
                        cell.block_end_x = block_x1.min(cell.block_start_x + 63);
                    }
                    let source = |x, y| Ok(sample(x, y));
                    cells.push(pc_wiener_classify::<u16, _, _>(&cell, source, lookup).unwrap());
                }
            }
            cells
        };
        let case = format!("{x},{y} {cols}x{rows}");
        let grid = pc_wiener_classify_grid::<u16, _, _>(
            &params,
            cols,
            rows,
            |x, y| Ok(sample(x, y)),
            lookup,
        );
        assert_eq!(grid.unwrap(), scalar(false), "{case}");
        let (origin_x, origin_y) = (x - 8, y - 8);
        let stride = 4 * cols + 16;
        let padded: Vec<u16> = (0..stride * (4 * rows + 16))
            .map(|i| {
                sample(
                    origin_x + (i % stride) as isize,
                    origin_y + (i / stride) as isize,
                )
            })
            .collect();
        let source_lines: Vec<_> = padded.chunks(stride).collect();
        let source = PcWienerClassifyPaddedSource::from_rows(
            &source_lines,
            0,
            origin_x,
            origin_y,
            params.bit_depth,
        )
        .unwrap();
        let mut scratch = PcWienerClassifyScratch::default();
        let table = super::pc_wiener_subclass_table(PC_WIENER_FULL_CLASSES, 2).unwrap();
        let mut output = Vec::new();
        let classes = pc_wiener_classify_grid_padded_classes_into::<u16, _>(
            &params,
            cols,
            rows,
            &source,
            |run| Ok(&tx_skip_grid[run.row * grid_cols + run.col..(run.row + 1) * grid_cols]),
            table,
            &mut scratch,
            &mut output,
        );
        let last_x = x + 4 * (cols as isize - 1);
        if x < 0
            || x & 3 != 0
            || (x >> 6) << 6 != block_x0 as isize
            || (last_x >> 6) << 6 > block_x1 as isize
        {
            assert!(
                matches!(classes, Err(ReconError::PcWienerInvalidBounds { .. })),
                "{case}"
            );
            continue;
        }
        let expected: Vec<u8> = scalar(true)
            .iter()
            .map(|cell| table[usize::from(cell.class)])
            .collect();
        assert_eq!(classes.unwrap(), expected, "{case}");
        let eight = PcWienerClassifyParams {
            bit_depth: BitDepth::Eight,
            ..params
        };
        let words: Vec<u16> = padded.iter().map(|&sample| sample & 255).collect();
        let bytes: Vec<u8> = words.iter().map(|&sample| sample as u8).collect();
        let word_lines: Vec<_> = words.chunks(stride).collect();
        let byte_lines: Vec<_> = bytes.chunks(stride).collect();
        let tx_skip = |run: PcWienerTxSkipRun| {
            Ok(&tx_skip_grid[run.row * grid_cols + run.col..(run.row + 1) * grid_cols])
        };
        let mut by_words = Vec::new();
        let source = PcWienerClassifyPaddedSource::from_rows(
            &word_lines,
            0,
            origin_x,
            origin_y,
            BitDepth::Eight,
        )
        .unwrap();
        pc_wiener_classify_grid_padded_classes_into::<u16, _>(
            &eight,
            cols,
            rows,
            &source,
            tx_skip,
            table,
            &mut scratch,
            &mut by_words,
        )
        .unwrap();
        let mut by_bytes = Vec::new();
        let source = PcWienerClassifyPaddedSource::from_rows(
            &byte_lines,
            0,
            origin_x,
            origin_y,
            BitDepth::Eight,
        )
        .unwrap();
        pc_wiener_classify_grid_padded_classes_into::<u8, _>(
            &eight,
            cols,
            rows,
            &source,
            tx_skip,
            table,
            &mut scratch,
            &mut by_bytes,
        )
        .unwrap();
        assert_eq!(by_bytes, by_words, "{case} u8");
    }
}

fn padded_classify_fixture(params: &PcWienerClassifyParams) -> (Vec<u16>, usize, isize, isize) {
    let origin_x = params.x - PC_WIENER_CLASSIFY_READ_RADIUS as isize;
    let origin_y = params.y - PC_WIENER_CLASSIFY_READ_RADIUS as isize;
    let stride = 64;
    let rows = 64;
    let mut buffer = Vec::with_capacity(stride * rows);
    for row in 0..rows {
        for col in 0..stride {
            let x = origin_x + col as isize;
            let y = origin_y + row as isize;
            buffer.push(((x * 37 + y * 19 + 512).rem_euclid(1024)) as u16);
        }
    }
    (buffer, stride, origin_x, origin_y)
}

fn alternating_tx_skip(lookup: PcWienerTxSkipLookup) -> Result<i32> {
    i32::try_from((lookup.row * 3 + lookup.col) & 1).map_err(|_| ReconError::ArithmeticOverflow {
        context: "test PC-Wiener tx-skip",
    })
}

#[test]
fn padded_into_reuses_capacity_from_large_to_small_grid() {
    let mut params = params(BitDepth::Eight);
    params.x = 40;
    params.y = 24;
    let (buffer, stride, origin_x, origin_y) = padded_classify_fixture(&params);
    let buffer: Vec<u8> = buffer.into_iter().map(|value| value as u8).collect();
    let source_lines: Vec<_> = buffer.chunks(stride).collect();
    let source = PcWienerClassifyPaddedSource::from_rows(
        &source_lines,
        0,
        origin_x,
        origin_y,
        params.bit_depth,
    )
    .unwrap();
    let mut scratch = PcWienerClassifyScratch::default();
    let mut output = Vec::new();
    let large_output_ptr = pc_wiener_classify_grid_padded_into::<u8, _>(
        &params,
        8,
        8,
        &source,
        alternating_tx_skip,
        &mut scratch,
        &mut output,
    )
    .unwrap()
    .as_ptr();
    let feature_ptr = scratch.feature_rows.as_ptr();
    let capacities = (
        scratch.feature_rows.capacity(),
        scratch.skip_sums.capacity(),
        output.capacity(),
    );

    let small_output_ptr = pc_wiener_classify_grid_padded_into::<u8, _>(
        &params,
        1,
        1,
        &source,
        alternating_tx_skip,
        &mut scratch,
        &mut output,
    )
    .unwrap()
    .as_ptr();

    assert_eq!(scratch.feature_rows.as_ptr(), feature_ptr);
    assert_eq!(small_output_ptr, large_output_ptr);
    assert_eq!(
        (
            scratch.feature_rows.capacity(),
            scratch.skip_sums.capacity(),
            output.capacity(),
        ),
        capacities
    );
}

#[test]
fn padded_into_clears_output_after_error_and_empty_grid() {
    let mut params = params(BitDepth::Ten);
    params.x = 40;
    params.y = 24;
    let (buffer, stride, origin_x, origin_y) = padded_classify_fixture(&params);
    let source_lines: Vec<_> = buffer.chunks(stride).collect();
    let source = PcWienerClassifyPaddedSource::from_rows(
        &source_lines,
        0,
        origin_x,
        origin_y,
        params.bit_depth,
    )
    .unwrap();
    let mut scratch = PcWienerClassifyScratch::default();
    let mut output = Vec::new();
    pc_wiener_classify_grid_padded_into::<u16, _>(
        &params,
        3,
        3,
        &source,
        alternating_tx_skip,
        &mut scratch,
        &mut output,
    )
    .unwrap();

    let error = pc_wiener_classify_grid_padded_into::<u16, _>(
        &params,
        2,
        2,
        &source,
        |_| Ok(2),
        &mut scratch,
        &mut output,
    )
    .unwrap_err();
    assert!(matches!(error, ReconError::PcWienerInvalidTxSkip { .. }));
    assert!(output.is_empty());

    let recovered = pc_wiener_classify_grid_padded_into::<u16, _>(
        &params,
        1,
        1,
        &source,
        alternating_tx_skip,
        &mut scratch,
        &mut output,
    )
    .unwrap();
    assert_eq!(recovered.len(), 1);
    let capacity = output.capacity();

    let empty = pc_wiener_classify_grid_padded_into::<u16, _>(
        &params,
        0,
        3,
        &source,
        alternating_tx_skip,
        &mut scratch,
        &mut output,
    )
    .unwrap();

    assert!(empty.is_empty());
    assert_eq!(output.capacity(), capacity);
}

#[test]
fn classify_padded_source_rejects_origin_past_region() {
    let mut params = params(BitDepth::Ten);
    params.x = 40;
    params.y = 24;
    let buffer = [0u16; 64];
    let source_lines: Vec<_> = buffer.chunks(8).collect();
    let source = PcWienerClassifyPaddedSource::from_rows(
        &source_lines,
        0,
        params.x + 100,
        params.y + 100,
        params.bit_depth,
    )
    .unwrap();
    let err = classify_padded(&params, 2, 2, &source, |lookup: PcWienerTxSkipLookup| {
        Ok(i32::from((lookup.row + lookup.col) as u8 & 1))
    })
    .unwrap_err();
    assert!(matches!(err, ReconError::PcWienerInvalidBounds { .. }));
}

#[test]
fn typed_pc_wiener_classify_and_filter_match_baseline_across_scratch_reuse() {
    use crate::lr_madd::ScalarLr;
    use splot_core::simd::{SimdBackend, SimdPolicy, resolve_backend};

    struct AutoPc<'a, T: ReconSample> {
        classify_params: &'a PcWienerClassifyParams,
        cell_cols: usize,
        cell_rows: usize,
        cls_src: &'a PcWienerClassifyPaddedSource<'a, T>,
        tx_grid: &'a [u8],
        table: &'static [u8; PC_WIENER_LUT_CLASSES],
        scratch: &'a mut PcWienerClassifyScratch,
        expected_cells: &'a [u8],
        filter_params: &'a PcWienerFilter<'a>,
        filter_src: &'a PcWienerPaddedSource<'a, T>,
        expected_filtered: &'a [u16],
    }
    impl<T: ReconSample> AutoPc<'_, T> {
        fn run(self, backend: SimdBackend) {
            let mut cells = Vec::new();
            pc_wiener_classify_grid_padded_classes_into_with(
                backend,
                self.classify_params,
                self.cell_cols,
                self.cell_rows,
                self.cls_src,
                |run| Ok(&self.tx_grid[run.row * 64 + run.col..]),
                self.table,
                self.scratch,
                &mut cells,
            )
            .unwrap();
            assert_eq!(cells, self.expected_cells);
            let mut out = vec![T::default(); self.filter_params.width * self.filter_params.height];
            pc_wiener_filter_block_padded_with(
                backend,
                &mut out,
                self.filter_params,
                self.filter_src,
            )
            .unwrap();
            let got: Vec<u16> = out.into_iter().map(ReconSample::to_u16).collect();
            assert_eq!(got, self.expected_filtered);
        }
    }

    let mut state = 0x7777_8888_9999_aaaau64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let table = pc_wiener_subclass_table(16, 1).unwrap();
    let (width, height) = (36usize, 9usize);
    let cell_cols = width / 4;
    let cell_rows = height.div_ceil(4);
    let r = PC_WIENER_CLASSIFY_READ_RADIUS.max(PC_WIENER_FILTER_TAP_RADIUS);
    let stride = width + 2 * r;
    let mut scratch = PcWienerClassifyScratch::default();
    let resolved = resolve_backend(SimdPolicy::Auto).expect("supported host baseline");
    for &bit_depth in &[BitDepth::Eight, BitDepth::Ten] {
        let classify_params = PcWienerClassifyParams {
            x: 60,
            y: 4,
            bit_depth,
            base_q_idx: 120,
            block_start_x: 0,
            block_end_x: 127,
            luma_stripe_start_y: 0,
            luma_stripe_end_y: 63,
            tile_start_y: 0,
            tile_end_y: 127,
        };
        let max = u64::from(bit_depth.max_sample()) + 1;
        let padded_u16: Vec<u16> = (0..(height + 2 * r) * stride)
            .map(|_| (next() % max) as u16)
            .collect();
        let tx_grid: Vec<u8> = (0..64 * 64).map(|idx| ((idx * 5) % 2) as u8).collect();
        let rows_u16: Vec<_> = padded_u16.chunks(stride).collect();
        let cls_src = PcWienerClassifyPaddedSource::from_rows(
            &rows_u16,
            0,
            60 - r as isize,
            4 - r as isize,
            bit_depth,
        )
        .unwrap();
        let mut expected_cells = Vec::new();
        pc_wiener_classify_grid_padded_classes_into(
            &classify_params,
            cell_cols,
            cell_rows,
            &cls_src,
            |run| Ok(&tx_grid[run.row * 64 + run.col..]),
            table,
            &mut scratch,
            &mut expected_cells,
        )
        .unwrap();
        let filter_params = PcWienerFilter {
            width,
            height,
            output_stride: width,
            bit_depth,
            filter_set_index: 1,
            subclass_block_size: 4,
            subclasses: &expected_cells,
        };
        let trim = r - PC_WIENER_FILTER_TAP_RADIUS;
        let filter_src_u16 =
            PcWienerPaddedSource::from_rows(&rows_u16[trim..], trim, width, height).unwrap();
        let mut expected_filtered = vec![0u16; width * height];
        pc_wiener_filter_block(&mut expected_filtered, &filter_params, |x, y| {
            Ok(padded_u16[(y + r as isize) as usize * stride + (x + r as isize) as usize])
        })
        .unwrap();

        AutoPc {
            classify_params: &classify_params,
            cell_cols,
            cell_rows,
            cls_src: &cls_src,
            tx_grid: &tx_grid,
            table,
            scratch: &mut scratch,
            expected_cells: &expected_cells,
            filter_params: &filter_params,
            filter_src: &filter_src_u16,
            expected_filtered: &expected_filtered,
        }
        .run(resolved.backend());
        let mut cells_scalar = Vec::new();
        classify_grid_padded_classes_with_backend(
            ScalarLr,
            &classify_params,
            cell_cols,
            cell_rows,
            &cls_src,
            |run| Ok(&tx_grid[run.row * 64 + run.col..]),
            table,
            &mut scratch,
            &mut cells_scalar,
        )
        .unwrap();
        assert_eq!(cells_scalar, expected_cells);
        let mut out_scalar = vec![0u16; width * height];
        pc_wiener_filter_block_padded_with_backend(
            ScalarLr,
            &mut out_scalar,
            &filter_params,
            &filter_src_u16,
        )
        .unwrap();
        assert_eq!(out_scalar, expected_filtered);
        AutoPc {
            classify_params: &classify_params,
            cell_cols,
            cell_rows,
            cls_src: &cls_src,
            tx_grid: &tx_grid,
            table,
            scratch: &mut scratch,
            expected_cells: &expected_cells,
            filter_params: &filter_params,
            filter_src: &filter_src_u16,
            expected_filtered: &expected_filtered,
        }
        .run(resolved.backend());
        if bit_depth == BitDepth::Eight {
            let padded_u8: Vec<u8> = padded_u16.iter().map(|&v| v as u8).collect();
            let rows_u8: Vec<_> = padded_u8.chunks(stride).collect();
            let cls_src8 = PcWienerClassifyPaddedSource::from_rows(
                &rows_u8,
                0,
                60 - r as isize,
                4 - r as isize,
                bit_depth,
            )
            .unwrap();
            let filter_src8 =
                PcWienerPaddedSource::from_rows(&rows_u8[trim..], trim, width, height).unwrap();
            AutoPc {
                classify_params: &classify_params,
                cell_cols,
                cell_rows,
                cls_src: &cls_src8,
                tx_grid: &tx_grid,
                table,
                scratch: &mut scratch,
                expected_cells: &expected_cells,
                filter_params: &filter_params,
                filter_src: &filter_src8,
                expected_filtered: &expected_filtered,
            }
            .run(resolved.backend());
        }
    }
}
