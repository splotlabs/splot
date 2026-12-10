// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compact scalar-oracle tests for AV2 § 7.20.3 luma non-separable Wiener filtering.

use super::*;

use crate::restoration_test_pattern::pattern_plane;

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_wiener_luma() {
    time_luma::<u8>(BitDepth::Eight);
    time_luma::<u16>(BitDepth::Ten);
}

fn time_luma<T: ReconSample>(depth: BitDepth) {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};

    const R: usize = WIENER_NS_LUMA_TAP_RADIUS;
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    for w in [16usize, 32] {
        let padded = w + 2 * R;
        let stride = w + 3;
        let input = pattern_plane::<T>(padded, padded, depth, 3, 0x9e37_79b9_7f4a_7c15);
        let rows: Vec<_> = input.chunks_exact(padded).collect();
        let flat_row = vec![T::try_from_u16(depth.max_sample()).unwrap(); padded];
        let flat_rows = vec![flat_row.as_slice(); padded];
        let cols = w / 4;
        let cells: Vec<u8> = (0..cols * cols).map(|i| (i & 1) as u8).collect();
        let classes: Vec<_> = (0..w * w)
            .map(|i| usize::from(cells[(i / w / 4) * cols + (i % w / 4)]))
            .collect();
        for (name, mixed, wide_coeffs, kind) in [
            ("wiener_ns_luma", false, false, 3),
            ("wiener_ns_luma_cells", true, false, 3),
            ("wiener_ns_luma_coefficient_decline", false, true, 3),
            ("wiener_ns_luma_flat", false, false, 1),
        ] {
            if wide_coeffs && (depth != BitDepth::Eight || w != 32) {
                continue;
            }
            let rows = if kind == 1 { &flat_rows } else { &rows };
            let checked = CheckedRows::new_with(backend, rows, depth).unwrap();
            let coeffs = [
                [if wide_coeffs { 17 } else { 1 }; WIENER_NS_LUMA_COEFFS],
                [-2; WIENER_NS_LUMA_COEFFS],
            ];
            let params = WienerNsLumaFilter {
                width: w,
                height: w,
                output_stride: stride,
                bit_depth: depth,
                coeffs_by_class: &coeffs[..1 + usize::from(mixed)],
                subclasses: None,
            };
            let label = format!("recon/{name}/{}bit/{w}x{w}", depth.bits());
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{},"storage_bits":{},"width":{w},"height":{w},"source_stride":{padded},"output_stride":{stride},"class_cells":{mixed},"wide_coefficients":{wide_coeffs},"pattern":{kind},"guard":7,"pixels_per_call":{},"timed_work":"warm-filter"}}"#,
                depth.bits(),
                size_of::<T>() * 8,
                w * w,
            );
            let hash = fingerprint(
                rows.iter()
                    .flat_map(|row| row.iter().flat_map(|&s| s.to_u16().to_le_bytes()))
                    .chain(
                        params
                            .coeffs_by_class
                            .iter()
                            .flatten()
                            .flat_map(|&c| c.to_le_bytes()),
                    )
                    .chain(
                        cells
                            .iter()
                            .copied()
                            .take(if mixed { cells.len() } else { 0 }),
                    ),
            );
            let guard = T::try_from_u16(7).unwrap();
            let mut state = (vec![guard; stride * w], WienerNsLumaScratch::default());
            let run = |(out, scratch): &mut (Vec<T>, WienerNsLumaScratch)| {
                if mixed {
                    wiener_ns_filter_luma_block_padded_cells_into_with(
                        backend,
                        out,
                        &params,
                        (checked, 0),
                        &cells,
                        scratch,
                    )
                } else {
                    wiener_ns_filter_luma_block_padded_into_with(
                        backend,
                        out,
                        &params,
                        (checked, 0),
                        scratch,
                    )
                }
                .unwrap();
            };
            run(&mut state);
            state.0.fill(guard);
            checked_case(
                &label,
                &Fixture {
                    workload_id: &label,
                    descriptor: &descriptor,
                    input_fingerprint: hash,
                    requested_policy: policy.as_str(),
                    resolved_backend: resolved.name(),
                    implementation: "wiener.ns.luma.dispatch",
                    source: KernelSource::Composite,
                    production_dispatch: true,
                },
                &mut state,
                run,
                |(out, _), ()| {
                    let mut expected = vec![guard; stride * w];
                    let oracle = WienerNsLumaFilter {
                        subclasses: mixed.then_some(&classes),
                        ..params
                    };
                    wiener_ns_filter_luma_block(&mut expected, &oracle, |x, y| {
                        rows[(y + R as isize) as usize][(x + R as isize) as usize]
                    })
                    .unwrap();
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

fn check_luma<T: ReconSample + Eq + core::fmt::Debug>(depth: BitDepth) {
    const R: usize = WIENER_NS_LUMA_TAP_RADIUS;
    let coeffs: [[i16; WIENER_NS_LUMA_COEFFS]; 3] = [
        [2, -4, 6, -3, 1, 5, -2, 3, -1, 4, -2, 1, 2, -1, 3, -2],
        [-3, 5, -2, 4, -1, 2, 3, -4, 2, -1, 3, -2, -1, 2, -2, 1],
        [0; WIENER_NS_LUMA_COEFFS],
    ];
    let mut scratch = WienerNsLumaScratch::default();
    for (w, h) in [(1, 1), (4, 4), (7, 5), (16, 8), (33, 12)] {
        let pw = w + 2 * R;
        let ph = h + 2 * R;
        let stride = w + 3;
        let cell_cols = w.div_ceil(4);
        let cell_rows = h.div_ceil(4);
        let cells: Vec<u8> = (0..cell_cols * cell_rows).map(|i| (i % 3) as u8).collect();
        let cells_ref = &cells;
        let per_sample: Vec<usize> = (0..h)
            .flat_map(|r| {
                (0..w).map(move |c| usize::from(cells_ref[(r / 4) * cell_cols + (c / 4)]))
            })
            .collect();
        for kind in 0..4u8 {
            let seed = 0x9e37_79b9_7f4a_7c15 ^ ((pw as u64) << 12);
            let buf = pattern_plane::<T>(pw, ph, depth, kind, seed);
            let rows: Vec<&[T]> = buf.chunks_exact(pw).collect();
            let params_uniform = WienerNsLumaFilter {
                width: w,
                height: h,
                output_stride: stride,
                bit_depth: depth,
                coeffs_by_class: &coeffs[..1],
                subclasses: None,
            };
            let mut ref_out = vec![T::default(); h * stride];
            let mut got_out = vec![T::default(); h * stride];
            wiener_ns_filter_luma_block(&mut ref_out, &params_uniform, |x, y| {
                rows[(y + R as isize) as usize][(x + R as isize) as usize]
            })
            .unwrap();
            wiener_ns_filter_luma_block_padded_into(
                &mut got_out,
                &params_uniform,
                (&rows, 0),
                &mut scratch,
            )
            .unwrap();
            assert_eq!(got_out, ref_out, "uniform {w}x{h} {depth:?} kind={kind}");

            let params_cls = WienerNsLumaFilter {
                coeffs_by_class: &coeffs,
                subclasses: Some(&per_sample),
                ..params_uniform
            };
            ref_out.fill(T::default());
            got_out.fill(T::default());
            wiener_ns_filter_luma_block(&mut ref_out, &params_cls, |x, y| {
                rows[(y + R as isize) as usize][(x + R as isize) as usize]
            })
            .unwrap();
            wiener_ns_filter_luma_block_padded_into(
                &mut got_out,
                &params_cls,
                (&rows, 0),
                &mut scratch,
            )
            .unwrap();
            assert_eq!(got_out, ref_out, "per-sample {w}x{h} {depth:?} kind={kind}");

            let mut cell_out = vec![T::default(); h * stride];
            let params_cells = WienerNsLumaFilter {
                subclasses: None,
                ..params_cls
            };
            wiener_ns_filter_luma_block_padded_cells_into(
                &mut cell_out,
                &params_cells,
                (&rows, 0),
                &cells,
                &mut scratch,
            )
            .unwrap();
            assert_eq!(cell_out, ref_out, "cells {w}x{h} {depth:?} kind={kind}");

            if depth == BitDepth::Eight {
                let mut u8_out = vec![0u8; h * stride];
                wiener_ns_filter_luma_block_padded_u8_into(
                    &mut u8_out,
                    &params_cls,
                    (&rows, 0),
                    &mut scratch,
                )
                .unwrap();
                let exp_u8: Vec<u8> = ref_out.iter().map(|s| s.to_u16() as u8).collect();
                assert_eq!(u8_out, exp_u8);
                u8_out.fill(0);
                wiener_ns_filter_luma_block_padded_cells_u8_into(
                    &mut u8_out,
                    &params_cells,
                    (&rows, 0),
                    &cells,
                    &mut scratch,
                )
                .unwrap();
                assert_eq!(u8_out, exp_u8);
            }
        }
    }
}

#[test]
fn wiener_ns_luma_matches_scalar_oracle_across_depths_shapes_and_patterns() {
    check_luma::<u8>(BitDepth::Eight);
    check_luma::<u16>(BitDepth::Eight);
    check_luma::<u16>(BitDepth::Ten);
}

#[test]
fn wiener_ns_luma_rejects_invalid_inputs() {
    let mut scratch = WienerNsLumaScratch::default();
    let coeffs = [[0i16; WIENER_NS_LUMA_COEFFS]];
    let row = vec![1024u16; 16];
    let rows = vec![row.as_slice(); 16];
    let params = WienerNsLumaFilter {
        width: 4,
        height: 4,
        output_stride: 4,
        bit_depth: BitDepth::Ten,
        coeffs_by_class: &coeffs,
        subclasses: None,
    };
    let mut out = vec![0u16; 16];
    assert!(matches!(
        wiener_ns_filter_luma_block_padded_into(&mut out, &params, (&rows, 0), &mut scratch),
        Err(ReconError::SampleOutOfRange { .. })
    ));
    let good_row = vec![1023u16; 16];
    let rows = vec![good_row.as_slice(); 16];
    let empty = WienerNsLumaFilter {
        coeffs_by_class: &[],
        ..params
    };
    assert!(matches!(
        wiener_ns_filter_luma_block_padded_into(&mut out, &empty, (&rows, 0), &mut scratch),
        Err(ReconError::InvalidParameter { .. })
    ));
    assert!(matches!(
        wiener_ns_filter_luma_block_padded_into(&mut out, &params, (&rows[..2], 0), &mut scratch),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
}
