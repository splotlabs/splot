// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compact scalar-oracle tests for AV2 § 7.20.4 PC-Wiener classification and filtering.

use super::*;

fn pattern_plane<T: ReconSample>(w: usize, h: usize, depth: BitDepth, kind: u8) -> Vec<T> {
    let max = depth.max_sample();
    let mut state =
        0x517c_c1b7_2722_0a95u64 ^ ((w as u64) << 16) ^ ((h as u64) << 8) ^ u64::from(kind);
    (0..w * h)
        .map(|i| {
            let v = match kind {
                0 => 0,
                1 => max,
                2 => {
                    if (i + (i / w)).is_multiple_of(2) {
                        0
                    } else {
                        max
                    }
                }
                _ => {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    (state as u16) % (max + 1)
                }
            };
            T::try_from_u16(v).unwrap()
        })
        .collect()
}

#[expect(clippy::too_many_arguments)]
fn scalar_classify_cell<T: ReconSample>(
    rows: &[&[T]],
    origin: isize,
    params: &PcWienerClassifyParams,
    cx: isize,
    cy: isize,
    skip_grid: &[u8],
    skip_w: usize,
    subclasses: &[u8; PC_WIENER_LUT_CLASSES],
) -> u8 {
    let at = |x: isize, y: isize| -> i32 {
        i32::from(rows[(y - origin) as usize][(x - origin) as usize].to_u16())
    };
    let mut f = [0i32; PC_WIENER_NUM_FEATURES];
    let mut skip_sum = 0i32;
    let blk_x0 = ((cx as usize) >> 6) << 6;
    let blk_x1 = (blk_x0 + 63).min(params.block_end_x);
    for dy in -1..5isize {
        for dx in -1..5isize {
            let fx = (cx + dx).min(params.block_end_x as isize + 2);
            let fy = cy + dy;
            let c = at(fx, fy);
            f[1] += (at(fx, fy - 1) + at(fx, fy + 1) - 2 * c).abs();
            f[2] += (at(fx + 1, fy - 1) + at(fx - 1, fy + 1) - 2 * c).abs();
            f[3] += (at(fx - 1, fy - 1) + at(fx + 1, fy + 1) - 2 * c).abs();
            let sx = ((cx + dx).clamp(blk_x0 as isize, blk_x1 as isize) as usize) >> 2;
            let sy = ((cy + dy).clamp(
                params.luma_stripe_start_y as isize,
                params.luma_stripe_end_y as isize,
            ) as usize)
                .clamp(params.tile_start_y, params.tile_end_y)
                >> 2;
            skip_sum += i32::from(skip_grid[sy * skip_w + sx]);
        }
    }
    let scale_shift = u32::from(params.bit_depth.bits() - 8);
    let offsets = qval_tx_skip_offsets(
        params.base_q_idx,
        skip_sum * PC_WIENER_NORMALIZER[PC_WIENER_NUM_FEATURES],
        params.bit_depth,
    )
    .unwrap();
    let mut lut_input = 0usize;
    for i in 0..PC_WIENER_NUM_FEATURES {
        let nf = round2_i32(f[i] * PC_WIENER_NORMALIZER[i], scale_shift);
        let q = (round2_signed_i32(nf + offsets[i], PC_WIENER_PREC_FEATURE).clamp(0, 255) >> 5)
            as usize;
        lut_input += q << (9 - 3 * i);
    }
    subclasses[usize::from(PC_WIENER_LUT_TO_CLASS[lut_input])]
}

fn scalar_filter_block<T: ReconSample>(
    out: &mut [T],
    params: &PcWienerFilter<'_>,
    rows: &[&[T]],
    col_off: usize,
) {
    const R: isize = PC_WIENER_FILTER_TAP_RADIUS as isize;
    let filters = &PC_WIENER_FILTERS[params.filter_set_index];
    let sub_cols = params.width.div_ceil(PC_WIENER_BLOCK_SIZE);
    let max = i32::from(params.bit_depth.max_sample());
    let at = |x: isize, y: isize| -> i32 {
        i32::from(rows[(y + R) as usize][col_off + (x + R) as usize].to_u16())
    };
    for r in 0..params.height {
        for c in 0..params.width {
            let cls = usize::from(params.subclasses[(r / 4) * sub_cols + c / 4]);
            let coeffs = &filters[cls];
            let center = at(c as isize, r as isize);
            let mut sum = (center << PC_WIENER_PREC_BITS) + center * coeffs[12];
            for (&(dy, dx), &coeff) in PC_WIENER_CONFIG.iter().zip(coeffs) {
                sum += (at(c as isize + dx, r as isize + dy)
                    + at(c as isize - dx, r as isize - dy))
                    * coeff;
            }
            let sample = round2_i32(sum, PC_WIENER_PREC_BITS).clamp(0, max) as u16;
            out[r * params.output_stride + c] = T::try_from_u16(sample).unwrap();
        }
    }
}

fn check_classify_and_filter<T: ReconSample + Eq + core::fmt::Debug>(depth: BitDepth) {
    const R_CLS: usize = PC_WIENER_CLASSIFY_READ_RADIUS;
    const R_FLT: usize = PC_WIENER_FILTER_TAP_RADIUS;
    let mut cls_scratch = PcWienerClassifyScratch::default();
    let mut cls_sub = Vec::new();
    let base_q_idx = 128;
    let filter_set = pc_wiener_filter_set_index(base_q_idx);
    let table = pc_wiener_subclass_table(PC_WIENER_FULL_CLASSES, filter_set).unwrap();

    for (w, h) in [(4usize, 4usize), (7, 5), (16, 12), (33, 9)] {
        let cell_cols = w.div_ceil(PC_WIENER_BLOCK_SIZE);
        let cell_rows = h.div_ceil(PC_WIENER_BLOCK_SIZE);
        let pad_cls_w = w + 2 * R_CLS + 4;
        let pad_cls_h = h + 2 * R_CLS + 4;
        for kind in 0..4u8 {
            let buf = pattern_plane::<T>(pad_cls_w, pad_cls_h, depth, kind);
            let rows: Vec<&[T]> = buf.chunks_exact(pad_cls_w).collect();
            let params = PcWienerClassifyParams {
                x: 0,
                y: 0,
                bit_depth: depth,
                base_q_idx,
                block_start_x: 0,
                block_end_x: w + 8,
                luma_stripe_start_y: 0,
                luma_stripe_end_y: h + 8,
                tile_start_y: 0,
                tile_end_y: h + 8,
            };
            let skip_w = cell_cols + 4;
            let skip_grid: Vec<u8> = (0..(cell_rows + 4) * skip_w)
                .map(|i| ((i + usize::from(kind)) & 1) as u8)
                .collect();
            let origin = -(R_CLS as isize);
            let sub = pc_wiener_classify_grid_padded_classes_into(
                &params,
                cell_cols,
                cell_rows,
                (&rows, 0, origin, origin),
                |run| {
                    let r = run.row.min(cell_rows + 3);
                    let c = run.col.min(cell_cols + 3);
                    Ok(&skip_grid[r * skip_w + c..r * skip_w + c + run.len])
                },
                table,
                &mut cls_scratch,
                &mut cls_sub,
            )
            .unwrap();
            let (rows_ref, skip_ref) = (rows.as_slice(), skip_grid.as_slice());
            let exp_sub: Vec<u8> = (0..cell_rows)
                .flat_map(|cr| {
                    (0..cell_cols).map(move |cc| {
                        scalar_classify_cell(
                            rows_ref,
                            origin,
                            &params,
                            (cc * 4) as isize,
                            (cr * 4) as isize,
                            skip_ref,
                            skip_w,
                            table,
                        )
                    })
                })
                .collect();
            assert_eq!(
                sub,
                exp_sub.as_slice(),
                "classify {w}x{h} {depth:?} kind={kind}"
            );

            let flt_stride = w + 5;
            let fparams = PcWienerFilter {
                width: w,
                height: h,
                output_stride: flt_stride,
                bit_depth: depth,
                filter_set_index: filter_set,
                subclasses: sub,
            };
            let mut ref_out = vec![T::default(); h * flt_stride];
            let mut got_out = vec![T::default(); h * flt_stride];
            let flt_rows = &rows[R_CLS - R_FLT..R_CLS - R_FLT + h + 2 * R_FLT];
            let col_off = R_CLS - R_FLT;
            scalar_filter_block(&mut ref_out, &fparams, flt_rows, col_off);
            pc_wiener_filter_block_padded(&mut got_out, &fparams, (flt_rows, col_off)).unwrap();
            assert_eq!(got_out, ref_out, "filter {w}x{h} {depth:?} kind={kind}");
            let checked =
                crate::CheckedRows::new_with(crate::test_backend(), flt_rows, depth).unwrap();
            got_out.fill(T::default());
            pc_wiener_filter_block_padded_checked_with(
                crate::test_backend(),
                &mut got_out,
                &fparams,
                (checked, col_off),
            )
            .unwrap();
            assert_eq!(
                got_out, ref_out,
                "checked filter {w}x{h} {depth:?} kind={kind}"
            );
        }
    }
}

#[test]
fn pc_wiener_matches_scalar_oracle_across_depths_shapes_and_patterns() {
    check_classify_and_filter::<u8>(BitDepth::Eight);
    check_classify_and_filter::<u16>(BitDepth::Eight);
    check_classify_and_filter::<u16>(BitDepth::Ten);
}

#[test]
fn pc_wiener_rejects_invalid_bounds_and_out_of_range_samples() {
    let bad_row = vec![1024u16; 16];
    let rows = vec![bad_row.as_slice(); 16];
    let fparams = PcWienerFilter {
        width: 4,
        height: 4,
        output_stride: 4,
        bit_depth: BitDepth::Ten,
        filter_set_index: 0,
        subclasses: &[0],
    };
    let mut out = vec![0u16; 16];
    assert!(matches!(
        pc_wiener_filter_block_padded(&mut out, &fparams, (&rows, 0)),
        Err(ReconError::SampleOutOfRange { .. })
    ));
    let short_rows = vec![&bad_row[..4]; 4];
    assert!(matches!(
        pc_wiener_filter_block_padded(&mut out, &fparams, (&short_rows, 0)),
        Err(ReconError::InvalidBounds { .. })
    ));
    let bad_set = PcWienerFilter {
        filter_set_index: 99,
        ..fparams
    };
    assert!(matches!(
        pc_wiener_filter_block_padded(&mut out, &bad_set, (&rows, 0)),
        Err(ReconError::InvalidBounds { .. })
    ));
}

#[test]
fn checked_rows_reject_out_of_range_samples_and_other_bit_depths() {
    let backend = crate::test_backend();
    let good = vec![1023u16; 16];
    let mut bad = good.clone();
    bad[5] = 1024;
    let rows = [good.as_slice(), bad.as_slice()];
    assert!(matches!(
        crate::CheckedRows::new_with(backend, &rows, BitDepth::Ten),
        Err(ReconError::SampleOutOfRange {
            sample_index: 21,
            value: 1024,
            ..
        })
    ));
    assert!(matches!(
        crate::CheckedRows::new_with(backend, &rows[..1], BitDepth::Eight),
        Err(ReconError::SampleOutOfRange { value: 1023, .. })
    ));
    let wide = [good.as_slice(); 16];
    let checked = crate::CheckedRows::new_with(backend, &wide, BitDepth::Ten).unwrap();
    assert_eq!(
        checked.sub_rows(2, 14).map(|rows| rows.rows().len()),
        Some(12)
    );
    assert!(checked.sub_rows(4, 17).is_none());
    let eight_bit = PcWienerFilter {
        width: 4,
        height: 4,
        output_stride: 4,
        bit_depth: BitDepth::Eight,
        filter_set_index: 0,
        subclasses: &[0],
    };
    let mut out = vec![0u16; 16];
    assert!(matches!(
        pc_wiener_filter_block_padded_checked_with(backend, &mut out, &eight_bit, (checked, 0)),
        Err(ReconError::InvalidParameter { .. })
    ));
}
