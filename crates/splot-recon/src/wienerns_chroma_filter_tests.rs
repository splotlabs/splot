// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compact scalar-oracle tests for AV2 § 7.20.3 chroma non-separable Wiener filtering.

use super::*;

fn pattern_plane<T: ReconSample>(
    w: usize,
    h: usize,
    depth: BitDepth,
    kind: u8,
    salt: u64,
) -> Vec<T> {
    let max = depth.max_sample();
    let mut state = 0x2545_f491_4f6c_dd1du64 ^ salt ^ ((w as u64) << 12) ^ u64::from(kind);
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

fn check_chroma<T: ReconSample + Eq + core::fmt::Debug>(depth: BitDepth) {
    const R: usize = WIENER_NS_CHROMA_TAP_RADIUS;
    let coeffs_with_luma: [i16; WIENER_NS_CHROMA_COEFFS] = [
        3, -2, 5, -1, 4, -3, 2, -2, 3, -1, 1, -1, 2, -2, 1, -1, 2, -1,
    ];
    let coeffs_chroma_only: [i16; WIENER_NS_CHROMA_COEFFS] =
        [3, -2, 5, -1, 4, -3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut scratch = WienerNsChromaScratch::default();

    for (sub_x, sub_y) in [(1u8, 1u8), (1, 0), (0, 0)] {
        for ds_idx in 0..=3u8 {
            for (w, h) in [(1, 1), (4, 4), (7, 5), (17, 9)] {
                let cpw = w + 2 * R;
                let cph = h + 2 * R;
                let lpw = cpw << sub_x;
                let lph = cph << sub_y;
                let stride = w + 3;
                let origin_x = 4usize;
                let origin_y = 4usize;
                for kind in 0..4u8 {
                    let cbuf = pattern_plane::<T>(cpw, cph, depth, kind, 1);
                    let lbuf = pattern_plane::<T>(lpw, lph, depth, kind, 2);
                    let crows: Vec<&[T]> = cbuf.chunks_exact(cpw).collect();
                    let lrows: Vec<&[T]> = lbuf.chunks_exact(lpw).collect();
                    let luma_origin_x = (origin_x as isize - R as isize) << sub_x;
                    let luma_origin_y = (origin_y as isize - R as isize) << sub_y;
                    for (coeffs, pass_luma) in
                        [(&coeffs_with_luma, true), (&coeffs_chroma_only, false)]
                    {
                        let params = WienerNsChromaFilter {
                            x: origin_x,
                            y: origin_y,
                            width: w,
                            height: h,
                            output_stride: stride,
                            bit_depth: depth,
                            coeffs,
                            subsampling_x: sub_x,
                            subsampling_y: sub_y,
                            luma_start_x: 0,
                            luma_end_x: (origin_x + w + 8) << sub_x,
                            mi_rows: ((origin_y + h + 8) << sub_y).div_ceil(4),
                            cfl_ds_filter_index: ds_idx,
                        };
                        let mut ref_out = vec![T::default(); h * stride];
                        let mut got_out = vec![T::default(); h * stride];
                        wiener_ns_filter_chroma_block(
                            &mut ref_out,
                            &params,
                            |x, y| {
                                let cx = (x - (origin_x as isize - R as isize))
                                    .clamp(0, cpw as isize - 1)
                                    as usize;
                                let cy = (y - (origin_y as isize - R as isize))
                                    .clamp(0, cph as isize - 1)
                                    as usize;
                                crows[cy][cx]
                            },
                            |x, y| {
                                let lx = (x - luma_origin_x).clamp(0, lpw as isize - 1) as usize;
                                let ly = (y - luma_origin_y).clamp(0, lph as isize - 1) as usize;
                                lrows[ly][lx]
                            },
                        )
                        .unwrap();
                        wiener_ns_filter_chroma_block_padded_into(
                            &mut got_out,
                            &params,
                            (&crows, 0),
                            pass_luma.then_some((&lrows, 0)),
                            &mut scratch,
                        )
                        .unwrap();
                        assert_eq!(
                            got_out, ref_out,
                            "chroma {w}x{h} {depth:?} sub=({sub_x},{sub_y}) ds={ds_idx} kind={kind}"
                        );
                        if pass_luma {
                            got_out.fill(T::default());
                            wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with(
                                crate::test_backend(),
                                &mut got_out,
                                &params,
                                (&crows, 0),
                                &scratch,
                            )
                            .unwrap();
                            assert_eq!(got_out, ref_out, "prepared luma {w}x{h} {depth:?}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn wiener_ns_chroma_matches_scalar_oracle_across_depths_subsampling_and_patterns() {
    check_chroma::<u8>(BitDepth::Eight);
    check_chroma::<u16>(BitDepth::Eight);
    check_chroma::<u16>(BitDepth::Ten);
}

#[test]
fn wiener_ns_chroma_rejects_invalid_inputs() {
    let mut scratch = WienerNsChromaScratch::default();
    let coeffs = [1i16; WIENER_NS_CHROMA_COEFFS];
    let row = vec![1024u16; 32];
    let rows = vec![row.as_slice(); 32];
    let params = WienerNsChromaFilter {
        x: 4,
        y: 4,
        width: 4,
        height: 4,
        output_stride: 4,
        bit_depth: BitDepth::Ten,
        coeffs: &coeffs,
        subsampling_x: 1,
        subsampling_y: 1,
        luma_start_x: 0,
        luma_end_x: 63,
        mi_rows: 16,
        cfl_ds_filter_index: 0,
    };
    let mut out = vec![0u16; 16];
    assert!(matches!(
        wiener_ns_filter_chroma_block_padded_into(
            &mut out,
            &params,
            (&rows, 0),
            Some((&rows, 0)),
            &mut scratch
        ),
        Err(ReconError::SampleOutOfRange { .. })
    ));
    let bad_ds = WienerNsChromaFilter {
        cfl_ds_filter_index: 4,
        ..params
    };
    assert!(matches!(
        wiener_ns_filter_chroma_block_padded_into(
            &mut out,
            &bad_ds,
            (&rows, 0),
            Some((&rows, 0)),
            &mut scratch
        ),
        Err(ReconError::InvalidParameter { .. })
    ));
    assert!(matches!(
        wiener_ns_filter_chroma_block_padded_into(
            &mut out,
            &params,
            (&rows[..2], 0),
            None,
            &mut scratch
        ),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
    let luma_eight = WienerNsChromaLumaWindow {
        bit_depth: BitDepth::Eight,
        ..params.luma_window()
    };
    let luma = vec![255u16; 32];
    let eight_bit_rows = vec![luma.as_slice(); 32];
    wiener_ns_chroma_luma_window_with(
        crate::test_backend(),
        &luma_eight,
        &eight_bit_rows,
        &mut scratch,
    )
    .unwrap();
    let chroma = vec![0u16; 32];
    let chroma_rows = vec![chroma.as_slice(); 32];
    assert!(matches!(
        wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with(
            crate::test_backend(),
            &mut out,
            &params,
            (&chroma_rows, 0),
            &scratch
        ),
        Err(ReconError::InvalidParameter { .. })
    ));
}
