// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compact scalar-oracle tests for AV2 § 7.20.3 luma non-separable Wiener filtering.

use super::*;
use crate::math::round2_i32;
use crate::restoration_test_pattern::pattern_plane;

pub(super) fn reference_luma<T: ReconSample>(
    out: &mut [T],
    params: &WienerNsLumaFilter<'_>,
    cells: Option<&[u8]>,
    rows: &[&[T]],
) {
    let r = WIENER_NS_LUMA_TAP_RADIUS as isize;
    let (max_sample, cell_cols) = (
        i32::from(params.bit_depth.max_sample()),
        params.width.div_ceil(4),
    );
    for row in 0..params.height {
        for col in 0..params.width {
            let class = cells.map_or(0, |vals| usize::from(vals[(row / 4) * cell_cols + col / 4]));
            let coeffs = &params.coeffs_by_class[class];
            let at = |dy: isize, dx: isize| {
                i32::from(
                    rows[(row as isize + r + dy) as usize][(col as isize + r + dx) as usize]
                        .to_u16(),
                )
            };
            let center = at(0, 0);
            let mut sum = center << WIENER_NS_PREC_BITS;
            for &(dy, dx, coeff_idx) in &WIENER_NS_CONFIG_Y_PAIRS {
                sum += (at(dy, dx) + at(-dy, -dx) - 2 * center) * i32::from(coeffs[coeff_idx]);
            }
            out[row * params.output_stride + col] =
                T::try_from_u16(round2_i32(sum, WIENER_NS_PREC_BITS).clamp(0, max_sample) as u16)
                    .unwrap();
        }
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_wiener_luma() {
    time_luma::<u8>(BitDepth::Eight);
    time_luma::<u16>(BitDepth::Ten);
}

fn time_luma<T: ReconSample + Eq + core::fmt::Debug>(depth: BitDepth) {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
    const R: usize = WIENER_NS_LUMA_TAP_RADIUS;
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.without_avx512();
    for width in [16usize, 32] {
        let (padded, stride, cols) = (width + 2 * R, width + 3, width / 4);
        let input = pattern_plane::<T>(padded, padded, depth, 3, 0x9e37_79b9_7f4a_7c15);
        let rows: Vec<_> = input.chunks_exact(padded).collect();
        let flat_row = vec![T::try_from_u16(depth.max_sample()).unwrap(); padded];
        let flat_rows = vec![flat_row.as_slice(); padded];
        let cells: Vec<u8> = (0..cols * cols).map(|idx| (idx & 1) as u8).collect();
        for (name, mixed, wide_coeffs, kind) in [
            ("wiener_ns_luma", false, false, 3),
            ("wiener_ns_luma_cells", true, false, 3),
            ("wiener_ns_luma_coefficient_decline", false, true, 3),
            ("wiener_ns_luma_flat", false, false, 1),
        ] {
            if wide_coeffs && (depth != BitDepth::Eight || width != 32) {
                continue;
            }
            let rows = if kind == 1 { &flat_rows } else { &rows };
            let checked = CheckedRows::new_with(backend, rows, depth).unwrap();
            let coeffs = [
                [if wide_coeffs { 17 } else { 1 }; WIENER_NS_LUMA_COEFFS],
                [-2; WIENER_NS_LUMA_COEFFS],
            ];
            let params = WienerNsLumaFilter {
                width,
                height: width,
                output_stride: stride,
                bit_depth: depth,
                coeffs_by_class: &coeffs[..=usize::from(mixed)],
            };
            let label = format!("recon/{name}/{}bit/{width}x{width}", depth.bits());
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{},"storage_bits":{},"width":{width},"height":{width},"source_stride":{padded},"output_stride":{stride},"class_cells":{mixed},"wide_coefficients":{wide_coeffs},"pattern":{kind},"guard":7,"pixels_per_call":{},"timed_work":"warm-filter"}}"#,
                depth.bits(),
                size_of::<T>() * 8,
                width * width,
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
            let mut state = (vec![guard; stride * width], WienerNsLumaScratch::default());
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
                    let mut expected = vec![guard; stride * width];
                    reference_luma(&mut expected, &params, mixed.then_some(&cells), rows);
                    assert_eq!(out, &expected);
                },
            );
        }
    }
}

fn check_luma<T: ReconSample + Eq + core::fmt::Debug>(depth: BitDepth) {
    const R: usize = WIENER_NS_LUMA_TAP_RADIUS;
    #[cfg(target_arch = "x86_64")]
    let backends = [
        Some(crate::test_backend()),
        crate::wide_kernels::test_support::avx512_backend(),
    ];
    #[cfg(not(target_arch = "x86_64"))]
    let backends = [Some(crate::test_backend())];
    let coeffs: [[i16; WIENER_NS_LUMA_COEFFS]; 3] = [
        [2, -4, 6, -3, 1, 5, -2, 3, -1, 4, -2, 1, 2, -1, 3, -2],
        [-3, 5, -2, 4, -1, 2, 3, -4, 2, -1, 3, -2, -1, 2, -2, 1],
        [0; WIENER_NS_LUMA_COEFFS],
    ];
    let mut scratch = WienerNsLumaScratch::default();
    for backend in backends.into_iter().flatten() {
        for (width, height) in [
            (1, 1),
            (4, 4),
            (7, 5),
            (16, 8),
            (32, 4),
            (33, 12),
            (48, 5),
            (64, 8),
        ] {
            let mut coeffs = coeffs;
            if width == 32 {
                coeffs[0][14..].fill(0);
            }
            let (pw, ph, stride) = (width + 2 * R, height + 2 * R, width + 3);
            let cells: Vec<u8> = (0..width.div_ceil(4) * height.div_ceil(4))
                .map(|idx| {
                    if width == 32 {
                        [0, 2, 0, 2, 0, 2, 0, 1][idx]
                    } else {
                        (idx % 3) as u8
                    }
                })
                .collect();
            for kind in 0..4u8 {
                let buf = pattern_plane::<T>(
                    pw,
                    ph,
                    depth,
                    kind,
                    0x9e37_79b9_7f4a_7c15 ^ ((pw as u64) << 12),
                );
                let rows: Vec<&[T]> = buf.chunks_exact(pw).collect();
                let checked = CheckedRows::new_with(backend, &rows, depth).unwrap();
                let params_u = WienerNsLumaFilter {
                    width,
                    height,
                    output_stride: stride,
                    bit_depth: depth,
                    coeffs_by_class: &coeffs[..1],
                };
                let (mut ref_out, mut got_out) = (
                    vec![T::default(); height * stride],
                    vec![T::default(); height * stride],
                );
                reference_luma(&mut ref_out, &params_u, None, &rows);
                wiener_ns_filter_luma_block_padded_into_with(
                    backend,
                    &mut got_out,
                    &params_u,
                    (checked, 0),
                    &mut scratch,
                )
                .unwrap();
                assert_eq!(
                    got_out, ref_out,
                    "uniform {width}x{height} {depth:?} kind={kind}"
                );
                let params_c = WienerNsLumaFilter {
                    coeffs_by_class: &coeffs,
                    ..params_u
                };
                ref_out.fill(T::default());
                got_out.fill(T::default());
                reference_luma(&mut ref_out, &params_c, Some(&cells), &rows);
                wiener_ns_filter_luma_block_padded_cells_into_with(
                    backend,
                    &mut got_out,
                    &params_c,
                    (checked, 0),
                    &cells,
                    &mut scratch,
                )
                .unwrap();
                assert_eq!(
                    got_out, ref_out,
                    "cells {width}x{height} {depth:?} kind={kind}"
                );
            }
        }
    }
}

#[test]
fn wiener_ns_luma_matches_scalar_oracle_across_depths_shapes_and_patterns() {
    check_luma::<u8>(BitDepth::Eight);
    check_luma::<u16>(BitDepth::Eight);
    check_luma::<u16>(BitDepth::Ten);
    #[cfg(target_arch = "x86_64")]
    if let Some(avx512) = crate::wide_kernels::test_support::avx512_backend()
        && let Some(v4) = avx512.avx512_v4()
    {
        const R: usize = WIENER_NS_LUMA_TAP_RADIUS;
        let coeffs: [[i16; WIENER_NS_LUMA_COEFFS]; 2] = [
            [2, -4, 6, -3, 1, 5, -2, 3, -1, 4, -2, 1, 2, -1, 3, -2],
            [-3, 5, -2, 4, -1, 2, 3, -4, 2, -1, 3, -2, -1, 2, 0, 0],
        ];
        let (width, height, stride) = (48usize, 4usize, 51usize);
        let (pw, ph) = (width + 2 * R, height + 2 * R);
        let buf = pattern_plane::<u16>(pw, ph, BitDepth::Ten, 3, 0x9e37_79b9_7f4a_7c15);
        let rows: Vec<&[u16]> = buf.chunks_exact(pw).collect();
        let cells: Vec<u8> = (0..width / 4).map(|i| (i & 1) as u8).collect();
        let params = WienerNsLumaFilter {
            width,
            height,
            output_stride: stride,
            bit_depth: BitDepth::Ten,
            coeffs_by_class: &coeffs,
        };
        let mut scratch = WienerNsLumaScratch::default();
        let layout = LumaSubclassLayout::Cells {
            values: &cells,
            cols: width / 4,
        };
        prepare_luma_classes(avx512, height * stride, &params, layout, &mut scratch).unwrap();
        let (mut want, mut got) = (vec![0u16; height * stride], vec![0u16; height * stride]);
        reference_luma(&mut want, &params, Some(&cells), &rows);
        let ok = crate::avx512_v4::wiener_luma_u16_run(
            v4,
            &rows,
            height,
            (0, width),
            lr_madd::Classes::Cells {
                cells: &cells,
                table: &scratch.prepared_classes,
            },
            (&mut got, stride),
            BitDepth::Ten.max_sample(),
        );
        assert!(ok);
        assert_eq!(got, want);
    }
}

#[test]
fn wiener_ns_luma_rejects_invalid_inputs() {
    let backend = crate::test_backend();
    let mut scratch = WienerNsLumaScratch::default();
    let coeffs = [[0i16; WIENER_NS_LUMA_COEFFS]];
    let (bad_row, good_row) = (vec![1024u16; 16], vec![1023u16; 16]);
    let (bad_rows, good_rows) = (vec![bad_row.as_slice(); 16], vec![good_row.as_slice(); 16]);
    let params = WienerNsLumaFilter {
        width: 4,
        height: 4,
        output_stride: 4,
        bit_depth: BitDepth::Ten,
        coeffs_by_class: &coeffs,
    };
    let mut out = vec![0u16; 16];
    assert!(matches!(
        CheckedRows::new_with(backend, &bad_rows, BitDepth::Ten),
        Err(ReconError::SampleOutOfRange { .. })
    ));
    let checked = CheckedRows::new_with(backend, &good_rows, BitDepth::Ten).unwrap();
    assert!(matches!(
        wiener_ns_filter_luma_block_padded_into_with(
            backend,
            &mut out,
            &WienerNsLumaFilter {
                coeffs_by_class: &[],
                ..params
            },
            (checked, 0),
            &mut scratch
        ),
        Err(ReconError::InvalidParameter { .. })
    ));
    let short = CheckedRows::new_with(backend, &good_rows[..2], BitDepth::Ten).unwrap();
    assert!(matches!(
        wiener_ns_filter_luma_block_padded_into_with(
            backend,
            &mut out,
            &params,
            (short, 0),
            &mut scratch
        ),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
}
