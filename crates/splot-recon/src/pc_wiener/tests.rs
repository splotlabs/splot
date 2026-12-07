// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compact scalar-oracle tests for AV2 § 7.20.4 PC-Wiener classification and filtering.

use super::*;

fn pattern_plane<T: ReconSample>(w: usize, h: usize, depth: BitDepth, kind: u8) -> Vec<T> {
    let max = depth.max_sample();
    let mut state = 0x517c_c1b7_2722_0a95u64 ^ ((w as u64) << 16) ^ ((h as u64) << 8) ^ u64::from(kind);
    (0..w * h)
        .map(|i| {
            let v = match kind {
                0 => 0,
                1 => max,
                2 => if (i + (i / w)) % 2 == 0 { 0 } else { max },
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

fn check_classify_and_filter<T: ReconSample + Eq + core::fmt::Debug>(depth: BitDepth) {
    const R_CLS: usize = PC_WIENER_CLASSIFY_READ_RADIUS;
    const R_FLT: usize = PC_WIENER_FILTER_TAP_RADIUS;
    let mut cls_scratch = PcWienerClassifyScratch::default();
    let mut cls_out = Vec::new();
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
            let skip_grid: Vec<u8> = (0..(cell_rows + 4) * (cell_cols + 4))
                .map(|i| ((i + usize::from(kind)) & 1) as u8)
                .collect();
            let skip_w = cell_cols + 4;
            let origin = -(R_CLS as isize);
            let expected = pc_wiener_classify_grid(
                &params,
                cell_cols,
                cell_rows,
                |x, y| {
                    let rx = (x - origin).clamp(0, pad_cls_w as isize - 1) as usize;
                    let ry = (y - origin).clamp(0, pad_cls_h as isize - 1) as usize;
                    Ok(rows[ry][rx])
                },
                |lk| {
                    let idx = (lk.row as usize).min(cell_rows + 3) * skip_w
                        + (lk.col as usize).min(cell_cols + 3);
                    Ok(i32::from(skip_grid[idx]))
                },
            )
            .unwrap();
            let got = pc_wiener_classify_grid_padded_into(
                &params,
                cell_cols,
                cell_rows,
                (&rows, 0, origin, origin),
                |lk| {
                    let idx = (lk.row as usize).min(cell_rows + 3) * skip_w
                        + (lk.col as usize).min(cell_cols + 3);
                    Ok(i32::from(skip_grid[idx]))
                },
                &mut cls_scratch,
                &mut cls_out,
            )
            .unwrap();
            assert_eq!(got, expected.as_slice(), "classify {w}x{h} {depth:?} kind={kind}");

            let sub = pc_wiener_classify_grid_padded_classes_into(
                &params,
                cell_cols,
                cell_rows,
                (&rows, 0, origin, origin),
                |run| {
                    let r = (run.row as usize).min(cell_rows + 3);
                    let c = (run.col as usize).min(cell_cols + 3);
                    Ok(&skip_grid[r * skip_w + c..r * skip_w + c + run.len])
                },
                table,
                &mut cls_scratch,
                &mut cls_sub,
            )
            .unwrap();
            let exp_sub: Vec<u8> = expected.iter().map(|c| table[usize::from(c.class)]).collect();
            assert_eq!(sub, exp_sub.as_slice());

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
            pc_wiener_filter_block(&mut ref_out, &fparams, |x, y| {
                Ok(flt_rows[(y + R_FLT as isize) as usize][col_off + (x + R_FLT as isize) as usize])
            })
            .unwrap();
            pc_wiener_filter_block_padded(&mut got_out, &fparams, (flt_rows, col_off)).unwrap();
            assert_eq!(got_out, ref_out, "filter {w}x{h} {depth:?} kind={kind}");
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
    let bad_set = PcWienerFilter { filter_set_index: 99, ..fparams };
    assert!(matches!(
        pc_wiener_filter_block_padded(&mut out, &bad_set, (&rows, 0)),
        Err(ReconError::InvalidBounds { .. })
    ));
}
