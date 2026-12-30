// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compact scalar-oracle tests for AV2 § 7.20.4 PC-Wiener classification and filtering.

use super::*;
use crate::ReconError;

#[path = "../../tests/support/pc_wiener_oracle.rs"]
mod oracle;

use crate::kernel_timing::{
    Fixture, KernelSource, fingerprint, measure_case, selected_case, verify_case,
};
use crate::restoration_test_pattern::pattern_plane;
use oracle::{
    classify_params, scalar_classify_grid, scalar_filter_block, scalar_skip_sum, skip_run,
};

fn check_classify_and_filter<T: ReconSample + Eq + core::fmt::Debug>(depth: BitDepth) {
    const R_CLS: usize = PC_WIENER_CLASSIFY_READ_RADIUS;
    const R_FLT: usize = PC_WIENER_FILTER_TAP_RADIUS;
    let backend = crate::test_backend();
    let (mut cls_scratch, mut cls_sub) = (PcWienerClassifyScratch::default(), Vec::new());
    let filter_set = pc_wiener_filter_set_index(128);
    let table = pc_wiener_subclass_table(PC_WIENER_FULL_CLASSES, filter_set).unwrap();
    for (width, height) in [(4usize, 4usize), (7, 5), (16, 12), (33, 9)] {
        let (cell_cols, cell_rows) = (
            width.div_ceil(PC_WIENER_BLOCK_SIZE),
            height.div_ceil(PC_WIENER_BLOCK_SIZE),
        );
        let (pad_cls_w, pad_cls_h) = (width + 2 * R_CLS + 4, height + 2 * R_CLS + 4);
        for kind in 0..4u8 {
            let seed =
                0x517c_c1b7_2722_0a95 ^ ((pad_cls_w as u64) << 16) ^ ((pad_cls_h as u64) << 8);
            let buf = pattern_plane::<T>(pad_cls_w, pad_cls_h, depth, kind, seed);
            let rows: Vec<&[T]> = buf.chunks_exact(pad_cls_w).collect();
            let params = classify_params(width, height, depth, 128);
            let skip_w = cell_cols + 4;
            let skip_grid: Vec<u8> = (0..(cell_rows + 4) * skip_w)
                .map(|idx| ((idx + usize::from(kind)) & 1) as u8)
                .collect();
            let origin = -(R_CLS as isize);
            let checked = CheckedRows::new_with(backend, &rows, depth).unwrap();
            let sub = pc_wiener_classify_grid_padded_classes_into_with(
                backend,
                &params,
                cell_cols,
                cell_rows,
                (checked, 0, origin, origin),
                |run| {
                    Ok(&skip_grid
                        [run.row.min(cell_rows + 3) * skip_w + run.col.min(cell_cols + 3)..]
                        [..run.len])
                },
                table,
                &mut cls_scratch,
                &mut cls_sub,
            )
            .unwrap();
            assert_eq!(
                sub,
                scalar_classify_grid(&rows, &params, (cell_cols, cell_rows), &skip_grid, table),
                "classify {width}x{height} {depth:?} kind={kind}"
            );
            let flt_stride = width + 5;
            let fparams = PcWienerFilter {
                width,
                height,
                output_stride: flt_stride,
                bit_depth: depth,
                filter_set_index: filter_set,
                subclasses: sub,
            };
            let (mut ref_out, mut got_out) = (
                vec![T::default(); height * flt_stride],
                vec![T::default(); height * flt_stride],
            );
            let col_off = R_CLS - R_FLT;
            let flt_rows = &rows[col_off..col_off + height + 2 * R_FLT];
            scalar_filter_block(&mut ref_out, &fparams, flt_rows, col_off);
            let flt_checked = CheckedRows::new_with(backend, flt_rows, depth).unwrap();
            pc_wiener_filter_block_padded_with(
                backend,
                &mut got_out,
                &fparams,
                (flt_checked, col_off),
            )
            .unwrap();
            assert_eq!(
                got_out, ref_out,
                "filter {width}x{height} {depth:?} kind={kind}"
            );
        }
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_pc_wiener() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let base = Fixture {
        workload_id: "",
        descriptor: "",
        input_fingerprint: 0,
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: "",
        source: KernelSource::Composite,
        production_dispatch: true,
    };
    for (width, height) in [
        (16usize, 16usize),
        (32, 32),
        (64, 64),
        (128, 8),
        (128, 56),
        (128, 64),
        (256, 8),
        (256, 56),
        (256, 64),
        (512, 56),
        (512, 64),
    ] {
        const GUARD: u8 = u8::MAX;
        let cells = width / PC_WIENER_BLOCK_SIZE;
        let rows = height / PC_WIENER_BLOCK_SIZE;
        let label = format!("recon/pc_wiener_skip_sums/{width}x{height}");
        if !selected_case(&label) {
            continue;
        }
        let mut params = classify_params(width, height, BitDepth::Eight, 110);
        if width > 64 {
            params.block_end_x = width - 1;
            params.luma_stripe_end_y = height - 1;
            params.tile_end_y = height - 1;
        }
        let skip_stride = cells + 4;
        let skip: Vec<u8> = (0..skip_stride * skip_stride)
            .map(|idx| ((idx & 1) as u8) ^ u8::from((idx / skip_stride) % 3 == 1))
            .collect();
        let stride = tx_skip::sums_stride(cells);
        let backend = resolved.without_avx512();
        #[cfg(target_arch = "x86_64")]
        let backend = if tx_skip::wide_rows_token(resolved, stride, rows).is_some() {
            resolved
        } else {
            backend
        };
        let isa = backend.kind().as_str();
        let fixture = Fixture {
            workload_id: &label,
            descriptor: &format!(
                r#"{{"version":1,"parity":true,"operation":"tx-skip-window-sums","cell_shape":[{cells},{rows}],"source_shape":[{skip_stride},{skip_stride}],"source_stride":{skip_stride},"output_stride":{stride},"origin":[0,0],"window":[6,6],"split_block_edges":true,"block_end_x":{},"stripe_end_y":{},"tile_end_y":{},"pattern":"alternating-with-inverted-rows","guard":{GUARD},"blocks_per_call":{}}}"#,
                params.block_end_x,
                params.luma_stripe_end_y,
                params.tile_end_y,
                cells * rows,
            ),
            input_fingerprint: fingerprint(skip.iter().copied()),
            implementation: &format!("pc-wiener.skip-sums.{isa}"),
            source: KernelSource::generic(isa),
            production_dispatch: false,
            ..base
        };
        let run = |scratch: &mut Vec<u8>| {
            tx_skip::window_sums(
                backend,
                &params,
                cells,
                rows,
                &mut |run| Ok(skip_run(&skip, skip_stride, run)),
                scratch,
            )
            .unwrap()
            .len()
        };
        let mut scratch = Vec::new();
        run(&mut scratch);
        let capacity = scratch.capacity();
        scratch.fill(GUARD);
        if verify_case(&label, &fixture, || {
            let sums = tx_skip::window_sums(
                backend,
                &params,
                cells,
                rows,
                &mut |run| Ok(skip_run(&skip, skip_stride, run)),
                &mut scratch,
            )
            .unwrap();
            assert_eq!(sums.len(), stride * rows);
            let fetched = PcWienerClassifyParams {
                block_end_x: width,
                ..params
            };
            for (idx, &sum) in sums.iter().enumerate() {
                let (column, row) = (idx % stride, idx / stride);
                let limit = if column < cells { &params } else { &fetched };
                assert_eq!(
                    sum,
                    scalar_skip_sum(
                        limit,
                        [(4 * column) as isize, (4 * row) as isize],
                        &skip,
                        skip_stride
                    ),
                    "cell {column}, {row}"
                );
            }
            assert_eq!(scratch.capacity(), capacity);
        }) {
            continue;
        }
        measure_case(&label, &fixture, || {
            std::hint::black_box(run(std::hint::black_box(&mut scratch)));
        });
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_pc_wiener_rows() {
    use lr_madd::row_fixture::{Rows, checked_word_rows};
    const W: usize = 32;
    const H: usize = 4;
    const R: usize = PC_WIENER_FILTER_TAP_RADIUS;
    const PAD: usize = W + 2 * R;
    const STRIDE: usize = W + 3;
    const GUARD: u8 = 0xa5;
    const WORK: &str = "recon/pc-wiener-rows/8bit/32x4";
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.without_avx512();
    let input = pattern_plane::<u8>(PAD, H + 2 * R, BitDepth::Eight, 3, 0x517c_c1b7_2722_0a95);
    let rows: [&[u8]; H + 2 * R] = core::array::from_fn(|idx| &input[idx * PAD..(idx + 1) * PAD]);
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
        implementation: "pc-wiener.rows.packed.avx2",
        source: KernelSource::NativeSimd("avx2"),
        production_dispatch: false,
    };
    let word_rows = || Rows {
        window: &rows,
        classes: lr_madd::Classes::Cells {
            cells: &cells,
            table: prepared.classes,
        },
        width: W,
        height: H,
        stride: STRIDE,
        max_sample: prepared.max_sample,
    };
    checked_word_rows::<PcTaps, PC_WIENER_WINDOW_ROWS, 22, _>(
        backend,
        "pc-wiener.rows",
        word_rows,
        &fixture,
        &desc,
        &expected,
        |out| {
            lr_madd::filter_run::<PcTaps, _, _, PC_WIENER_WINDOW_ROWS, 22>(
                backend,
                &rows,
                H,
                (0, W),
                word_rows().classes,
                (&mut out[1..], STRIDE),
                prepared.max_sample,
            )
        },
    );
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = backend.avx2_token() {
        crate::kernel_timing::checked_case(
            &format!("{WORK}/packed"),
            &fixture,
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
            |out, wrote| {
                assert!(wrote);
                assert_eq!(*out, expected);
            },
        );
    }
}

#[test]
fn skip_sums_match_clipped_and_aligned_grids() {
    const STRIDE: usize = 148;
    const ROWS: usize = 16;
    let backend = crate::test_backend();
    let mut scratch = Vec::new();
    for kind in 0..4 {
        let mut grid = pattern_plane::<u8>(
            STRIDE,
            ROWS + 2,
            BitDepth::Eight,
            kind,
            0x517c_c1b7_2722_0a95,
        );
        for bit in &mut grid {
            *bit &= 1;
        }
        for (cells, rows) in [1, 4, 7, 16, 17, 32, 48, 64, 96, 128]
            .into_iter()
            .flat_map(|cells| [2, 3, 14, ROWS].map(|rows| (cells, rows)))
        {
            for (x, y) in [(0, 0), (4, 1), (60, 2), (64, 3), (64, 0)] {
                let params = PcWienerClassifyParams {
                    x: x as isize,
                    y: y as isize,
                    block_start_x: x & !63,
                    block_end_x: x + 4 * cells - 1,
                    luma_stripe_end_y: y + 4 * rows - 1,
                    tile_end_y: y + 4 * rows - 1,
                    ..classify_params(4 * cells, 4 * rows, BitDepth::Eight, 110)
                };
                let sums = tx_skip::window_sums(
                    backend,
                    &params,
                    cells,
                    rows,
                    &mut |run| Ok(skip_run(&grid, STRIDE, run)),
                    &mut scratch,
                )
                .unwrap();
                for (j, row) in sums.chunks_exact(tx_skip::sums_stride(cells)).enumerate() {
                    for (i, &sum) in row[..cells].iter().enumerate() {
                        let pos = [(x + 4 * i) as isize, (y + 4 * j) as isize];
                        assert_eq!(sum, scalar_skip_sum(&params, pos, &grid, STRIDE));
                    }
                }
            }
        }
    }
}

#[test]
fn skip_sums_validate_only_visible_cells() {
    let backend = crate::test_backend();
    for cells in [16, 32, 64] {
        let params = classify_params(4 * cells, 4, BitDepth::Eight, 110);
        let mut row = vec![0; cells + 1];
        row[cells] = 2;
        let mut scratch = Vec::new();
        let mut sums = |data: &[u8]| {
            tx_skip::window_sums(backend, &params, cells, 1, &mut |_| Ok(data), &mut scratch)
                .map(|_| ())
        };
        sums(&row).unwrap();
        row[cells - 1] = 2;
        assert!(matches!(
            sums(&row),
            Err(ReconError::InvalidParameter { .. })
        ));
        assert!(sums(&row[..cells]).is_err());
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
    let backend = crate::test_backend();
    let fparams = PcWienerFilter {
        width: 4,
        height: 4,
        output_stride: 4,
        bit_depth: BitDepth::Ten,
        filter_set_index: 0,
        subclasses: &[0],
    };
    let mut out = vec![0u16; 16];
    let good = vec![1023u16; 16];
    let mut bad = good.clone();
    bad[5] = 1024;
    assert!(matches!(
        CheckedRows::new_with(backend, &[good.as_slice(), bad.as_slice()], BitDepth::Ten),
        Err(ReconError::SampleOutOfRange {
            sample_index: 21,
            value: 1024,
            ..
        })
    ));
    assert!(matches!(
        CheckedRows::new_with(backend, &[good.as_slice()], BitDepth::Eight),
        Err(ReconError::SampleOutOfRange { value: 1023, .. })
    ));
    let good_rows = [good.as_slice(); 16];
    let checked = CheckedRows::new_with(backend, &good_rows, BitDepth::Ten).unwrap();
    assert_eq!(
        checked.sub_rows(2, 14).map(|rows| rows.rows().len()),
        Some(12)
    );
    assert!(checked.sub_rows(4, 17).is_none());
    let short_rows = [&good[..4]; 4];
    let short_checked = CheckedRows::new_with(backend, &short_rows, BitDepth::Ten).unwrap();
    assert!(matches!(
        pc_wiener_filter_block_padded_with(backend, &mut out, &fparams, (short_checked, 0)),
        Err(ReconError::InvalidBounds { .. })
    ));
    assert!(matches!(
        pc_wiener_filter_block_padded_with(
            backend,
            &mut out,
            &PcWienerFilter {
                filter_set_index: 99,
                ..fparams
            },
            (checked, 0)
        ),
        Err(ReconError::InvalidBounds { .. })
    ));
    assert!(matches!(
        pc_wiener_filter_block_padded_with(
            backend,
            &mut out,
            &PcWienerFilter {
                bit_depth: BitDepth::Eight,
                ..fparams
            },
            (checked, 0)
        ),
        Err(ReconError::InvalidParameter { .. })
    ));
}
