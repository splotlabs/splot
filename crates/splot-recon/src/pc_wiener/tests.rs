// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compact scalar-oracle tests for AV2 § 7.20.4 PC-Wiener classification and filtering.

use super::*;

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
            let params = classify_params(w, h, depth, base_q_idx);
            let skip_w = cell_cols + 4;
            let skip_grid: Vec<u8> = (0..(cell_rows + 4) * skip_w)
                .map(|i| ((i + usize::from(kind)) & 1) as u8)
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
                    let r = run.row.min(cell_rows + 3);
                    let c = run.col.min(cell_cols + 3);
                    Ok(&skip_grid[r * skip_w + c..r * skip_w + c + run.len])
                },
                table,
                &mut cls_scratch,
                &mut cls_sub,
            )
            .unwrap();
            assert_eq!(
                sub,
                scalar_classify_grid(&rows, &params, (cell_cols, cell_rows), &skip_grid, table),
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
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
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
    for w in [16usize, 32, 64] {
        let cells = w / PC_WIENER_BLOCK_SIZE;
        let params = classify_params(w, w, BitDepth::Eight, 110);
        let skip_stride = cells + 4;
        let skip: Vec<u8> = (0..skip_stride * skip_stride)
            .map(|i| (i & 1) as u8)
            .collect();
        time_skip_sums(backend, &params, cells, skip_stride, &skip, &fixture);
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

fn time_skip_sums(
    backend: SimdBackend,
    params: &PcWienerClassifyParams,
    cells: usize,
    skip_stride: usize,
    skip: &[u8],
    base: &Fixture<'_>,
) {
    const GUARD: u8 = u8::MAX;
    let w = cells * PC_WIENER_BLOCK_SIZE;
    let label = format!("recon/pc_wiener_skip_sums/{w}x{w}");
    if !selected_case(&label) {
        return;
    }
    let skip: Vec<_> = skip
        .iter()
        .enumerate()
        .map(|(i, &flag)| flag ^ u8::from((i / skip_stride) % 3 == 1))
        .collect();
    let stride = tx_skip::sums_stride(cells);
    let isa = backend.kind().as_str();
    let fixture = Fixture {
        workload_id: &label,
        descriptor: &format!(
            r#"{{"version":1,"parity":true,"operation":"tx-skip-window-sums","cell_shape":[{cells},{cells}],"source_shape":[{skip_stride},{skip_stride}],"source_stride":{skip_stride},"output_stride":{stride},"origin":[0,0],"window":[6,6],"split_block_edges":true,"block_end_x":{},"stripe_end_y":{},"tile_end_y":{},"pattern":"alternating-with-inverted-rows","guard":{GUARD},"blocks_per_call":{}}}"#,
            params.block_end_x,
            params.luma_stripe_end_y,
            params.tile_end_y,
            cells * cells,
        ),
        input_fingerprint: fingerprint(skip.iter().copied()),
        implementation: &format!("pc-wiener.skip-sums.{isa}"),
        source: KernelSource::generic(isa),
        production_dispatch: false,
        ..*base
    };
    let run = |scratch: &mut Vec<u8>| {
        tx_skip::window_sums(
            backend,
            params,
            cells,
            cells,
            true,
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
            params,
            cells,
            cells,
            true,
            &mut |run| Ok(skip_run(&skip, skip_stride, run)),
            &mut scratch,
        )
        .unwrap();
        assert_eq!(sums.len(), stride * cells);
        let fetched = PcWienerClassifyParams {
            block_end_x: w,
            ..*params
        };
        for (i, &sum) in sums.iter().enumerate() {
            let column = i % stride;
            let row = i / stride;
            let limit = if column < cells { params } else { &fetched };
            let cell = [(4 * column) as isize, (4 * row) as isize];
            assert_eq!(
                sum,
                scalar_skip_sum(limit, cell, &skip, skip_stride),
                "cell {column}, {row}"
            );
        }
        assert_eq!(scratch.capacity(), capacity);
    }) {
        return;
    }
    measure_case(&label, &fixture, || {
        std::hint::black_box(run(std::hint::black_box(&mut scratch)));
    });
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
