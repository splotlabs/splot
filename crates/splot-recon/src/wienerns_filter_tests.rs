// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compact scalar-oracle tests for AV2 § 7.20.3 luma non-separable Wiener filtering.

use super::*;

fn pattern_plane<T: ReconSample>(w: usize, h: usize, depth: BitDepth, kind: u8) -> Vec<T> {
    let max = depth.max_sample();
    let mut state = 0x9e37_79b9_7f4a_7c15u64 ^ ((w as u64) << 12) ^ u64::from(kind);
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
            let buf = pattern_plane::<T>(pw, ph, depth, kind);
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
