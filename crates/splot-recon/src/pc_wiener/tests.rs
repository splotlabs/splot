// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compact scalar-oracle tests for AV2 § 7.20.4 PC-Wiener classification and filtering.

use super::*;

use crate::restoration_test_pattern::pattern_plane;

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
            let seed =
                0x517c_c1b7_2722_0a95 ^ ((pad_cls_w as u64) << 16) ^ ((pad_cls_h as u64) << 8);
            let buf = pattern_plane::<T>(pad_cls_w, pad_cls_h, depth, kind, seed);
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
        }
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_pc_wiener() {
    time_pc_wiener::<u8>(BitDepth::Eight);
    time_pc_wiener::<u16>(BitDepth::Ten);
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_pc_wiener_rows() {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};

    const W: usize = 32;
    const H: usize = 4;
    const R: usize = PC_WIENER_FILTER_TAP_RADIUS;
    const PAD: usize = W + 2 * R;
    const STRIDE: usize = W + 3;
    const GUARD: u8 = 0xa5;
    const WORK: &str = "recon/pc-wiener-rows/8bit/32x4";
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let input = pattern_plane::<u8>(PAD, H + 2 * R, BitDepth::Eight, 3, 0x517c_c1b7_2722_0a95);
    let rows: [&[u8]; H + 2 * R] = core::array::from_fn(|i| &input[i * PAD..(i + 1) * PAD]);
    let cells = [1, 2, 3, 4, 5, 6, 7, 1];
    let params = PcWienerFilter {
        width: W,
        height: H,
        output_stride: STRIDE,
        bit_depth: BitDepth::Eight,
        filter_set_index: 0,
        subclasses: &cells,
    };
    let mut expected = [GUARD; H * STRIDE + 2];
    scalar_filter_block(&mut expected[1..], &params, &rows, 0);
    let prepared =
        prepare_pc_wiener_padded_filter(expected.len() - 1, &params, (&rows, 0)).unwrap();
    let desc = format!(
        r#"{{"version":1,"parity":true,"bit_depth":8,"storage_bits":8,"width":{W},"height":{H},"source_stride":{PAD},"output_stride":{STRIDE},"output_offset":1,"guard":{GUARD},"filter_set":0,"pixels_per_call":{},"timed_work":"prepared-rows"}}"#,
        W * H,
    );
    let fixture = Fixture {
        workload_id: WORK,
        descriptor: &desc,
        input_fingerprint: fingerprint(input.iter().copied().chain(cells)),
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: "pc-wiener.rows.word-groups",
        source: KernelSource::Composite,
        production_dispatch: false,
    };
    let check = |out: &[u8; H * STRIDE + 2], wrote: bool| {
        assert!(wrote);
        assert_eq!(*out, expected);
    };
    let classes = lr_madd::Classes::Cells {
        cells: &cells,
        table: prepared.classes,
    };
    checked_case(
        &format!("{WORK}/word"),
        &fixture,
        &mut [GUARD; H * STRIDE + 2],
        |out| {
            lr_madd::filter_run::<PcTaps, _, _, PC_WIENER_WINDOW_ROWS, 22>(
                backend,
                &rows,
                H,
                (0, W),
                classes,
                (&mut out[1..], STRIDE),
                prepared.max_sample,
            )
        },
        check,
    );
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = backend.avx2_token() {
        checked_case(
            &format!("{WORK}/packed"),
            &Fixture {
                implementation: "pc-wiener.rows.packed.avx2",
                source: KernelSource::NativeSimd("avx2"),
                ..fixture
            },
            &mut [GUARD; H * STRIDE + 2],
            |out| {
                bytes::filter_groups(
                    token,
                    &rows,
                    H,
                    (0, W),
                    (&cells, &bytes::BYTE_CLASSES[0]),
                    (&mut out[1..], STRIDE),
                ) == W
            },
            check,
        );
    }
}

fn time_pc_wiener<T: ReconSample>(depth: BitDepth) {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};

    const RC: usize = PC_WIENER_CLASSIFY_READ_RADIUS;
    const RF: usize = PC_WIENER_FILTER_TAP_RADIUS;
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let set = 0;
    let table = pc_wiener_subclass_table(PC_WIENER_FULL_CLASSES, set).unwrap();
    for w in [16usize, 32, 64] {
        let cells = w / PC_WIENER_BLOCK_SIZE;
        let dim = w + 2 * RC + 4;
        let input = pattern_plane::<T>(dim, dim, depth, 3, 0x517c_c1b7_2722_0a95);
        let rows: Vec<_> = input.chunks_exact(dim).collect();
        let checked = CheckedRows::new_with(backend, &rows, depth).unwrap();
        let sample_bytes = || input.iter().flat_map(|&s| s.to_u16().to_le_bytes());
        let desc = |work: &str, extra: &str| {
            format!(
                r#"{{"version":1,"parity":true,"bit_depth":{},"storage_bits":{},"width":{w},"height":{w},"source_stride":{dim},"timed_work":"{work}"{extra}}}"#,
                depth.bits(),
                8 * size_of::<T>(),
            )
        };
        let fixture = Fixture {
            workload_id: "",
            descriptor: "",
            input_fingerprint: 0,
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            implementation: "",
            source: KernelSource::Composite,
            production_dispatch: true,
        };
        let q = 110;
        let params = PcWienerClassifyParams {
            x: 0,
            y: 0,
            bit_depth: depth,
            base_q_idx: q,
            block_start_x: 0,
            block_end_x: w + 8,
            luma_stripe_start_y: 0,
            luma_stripe_end_y: w + 8,
            tile_start_y: 0,
            tile_end_y: w + 8,
        };
        let skip_stride = cells + 4;
        let skip: Vec<u8> = (0..skip_stride * skip_stride)
            .map(|i| (i & 1) as u8)
            .collect();
        let origin = -(RC as isize);
        let classify = |(classes, scratch): &mut (Vec<u8>, PcWienerClassifyScratch)| {
            pc_wiener_classify_grid_padded_classes_into_with(
                backend,
                &params,
                cells,
                cells,
                (checked, 0, origin, origin),
                |run| {
                    let start = run.row * skip_stride + run.col;
                    Ok(&skip[start..start + run.len])
                },
                table,
                scratch,
                classes,
            )
            .unwrap();
        };
        let label = format!("recon/pc_wiener_classify/{}bit/{w}x{w}", depth.bits());
        let descriptor = desc(
            "warm-classify",
            &format!(
                r#","quantizer":{q},"filter_set":{set},"source_origin":[{origin},{origin}],"skip_stride":{skip_stride}"#
            ),
        );
        let mut state = (Vec::new(), PcWienerClassifyScratch::default());
        classify(&mut state);
        checked_case(
            &label,
            &Fixture {
                workload_id: &label,
                descriptor: &descriptor,
                input_fingerprint: fingerprint(sample_bytes().chain(skip.iter().copied())),
                implementation: "pc-wiener.classify",
                ..fixture
            },
            &mut state,
            classify,
            |(classes, _), ()| {
                assert_eq!(classes.len(), cells * cells);
                for (i, &got) in classes.iter().enumerate() {
                    let x = (4 * (i % cells)) as isize;
                    let y = (4 * (i / cells)) as isize;
                    assert_eq!(
                        got,
                        scalar_classify_cell(
                            &rows,
                            origin,
                            &params,
                            x,
                            y,
                            &skip,
                            skip_stride,
                            table
                        )
                    );
                }
            },
        );

        let stride = w + 5;
        let col = RC - RF;
        let flt_rows = &rows[col..col + w + 2 * RF];
        let checked = CheckedRows::new_with(backend, flt_rows, depth).unwrap();
        let patterns: &[(&str, u8)] = if w == 64 {
            &[("/fitting", 1), ("/one-wide-cell", 0)]
        } else {
            &[("", 0)]
        };
        for &(name, first) in patterns {
            let classes: Vec<u8> = (0..cells * cells)
                .map(|i| {
                    if i % cells == 0 {
                        first
                    } else {
                        1 + (i % 7) as u8
                    }
                })
                .collect();
            let params = PcWienerFilter {
                width: w,
                height: w,
                output_stride: stride,
                bit_depth: depth,
                filter_set_index: set,
                subclasses: &classes,
            };
            let label = format!("recon/pc_wiener_filter/{}bit/{w}x{w}{name}", depth.bits());
            let descriptor = desc(
                "filter",
                &format!(
                    r#","filter_set":{set},"source_offset":[{col},{col}],"output_stride":{stride},"guard":7,"pixels_per_call":{}"#,
                    w * w
                ),
            );
            let hash = fingerprint(sample_bytes().chain(classes.iter().copied()));
            let guard = T::try_from_u16(7).unwrap();
            checked_case(
                &label,
                &Fixture {
                    workload_id: &label,
                    descriptor: &descriptor,
                    input_fingerprint: hash,
                    implementation: "pc-wiener.filter",
                    ..fixture
                },
                &mut vec![guard; stride * w],
                |out| {
                    pc_wiener_filter_block_padded_with(backend, out, &params, (checked, col))
                        .unwrap();
                },
                |out, ()| {
                    let mut expected = vec![guard; stride * w];
                    scalar_filter_block(&mut expected, &params, flt_rows, col);
                    assert!(
                        out.iter()
                            .zip(&expected)
                            .all(|(&a, &b)| a.to_u16() == b.to_u16())
                    );
                },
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
    let good_row = vec![1023u16; 16];
    let good_rows = vec![good_row.as_slice(); 16];
    let short_rows = vec![&good_row[..4]; 4];
    assert!(matches!(
        pc_wiener_filter_block_padded(&mut out, &fparams, (&short_rows, 0)),
        Err(ReconError::InvalidBounds { .. })
    ));
    let bad_set = PcWienerFilter {
        filter_set_index: 99,
        ..fparams
    };
    assert!(matches!(
        pc_wiener_filter_block_padded(&mut out, &bad_set, (&good_rows, 0)),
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
        pc_wiener_filter_block_padded_with(backend, &mut out, &eight_bit, (checked, 0)),
        Err(ReconError::InvalidParameter { .. })
    ));
}
