// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

fn default_params(block_x: i32, block_y: i32, ref_w: i32, ref_h: i32) -> WarpPredictBlockParams {
    WarpPredictBlockParams {
        warp_params: IDENTITY_WARP_PARAMS,
        block_x,
        block_y,
        subsampling_x: 0,
        subsampling_y: 0,
        reference_scale_x: 1 << REF_SCALE_SHIFT,
        reference_scale_y: 1 << REF_SCALE_SHIFT,
        first_x: 0,
        first_y: 0,
        last_x: ref_w - 1,
        last_y: ref_h - 1,
        bit_depth: BitDepth::Eight,
    }
}

fn fill_plane(len: usize, max: u16, kind: usize, seed: &mut u32) -> Vec<u16> {
    (0..len)
        .map(|i| match kind {
            0 => 0,
            1 => max,
            2 => {
                if i & 1 == 0 {
                    0
                } else {
                    max
                }
            }
            _ => {
                *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((*seed >> 16) % (u32::from(max) + 1)) as u16
            }
        })
        .collect()
}

#[test]
fn warp_sections_clipped_blocks_and_models_match_oracle() {
    #[cfg(target_arch = "aarch64")]
    for cap in [0, 1] {
        crate::subpel_mc::dot::with_family_cap(cap, sections_match_oracle);
    }
    #[cfg(not(target_arch = "aarch64"))]
    sections_match_oracle();
}

fn sections_match_oracle() {
    let backend = crate::test_backend();
    assert_eq!(WARPED_FILTERS.len(), 449);
    assert_eq!(warped_filter_row(0).len(), WARP_FILTER_TAPS);
    assert!(warp_shear_is_valid(IDENTITY_WARP_PARAMS));
    assert!(!warp_shear_is_valid([0, 0, 1 << 16, 1 << 16, 0, 1 << 16]));

    let mut seed = 0x1234_5678u32;
    let models = [
        IDENTITY_WARP_PARAMS,
        [1 << 15, -(1 << 15), 1 << 16, 0, 0, 1 << 16],
        [3 << 16, -2 << 16, 1 << 16, 0, 0, 1 << 16],
        [0, 0, (1 << 16) + 2048, 0, 0, 1 << 16],
        [
            17_000,
            -13_000,
            (1 << 16) + 1536,
            -1024,
            1024,
            (1 << 16) - 1280,
        ],
    ];
    for bd in [BitDepth::Eight, BitDepth::Ten] {
        let max = bd.max_sample();
        for kind in 0..4 {
            let (rw, rh) = (40usize, 36usize);
            let samples = fill_plane(rw * rh, max, kind, &mut seed);
            let plane8 = (bd == BitDepth::Eight).then(|| {
                let s8: Vec<u8> = samples.iter().map(|&v| v as u8).collect();
                crate::Plane::from_vec(
                    crate::PlaneSize::new(rw, rh).unwrap(),
                    rw,
                    crate::PlaneRect::new(0, 0, rw, rh).unwrap(),
                    s8,
                )
                .unwrap()
            });
            let plane16 = crate::Plane::from_vec(
                crate::PlaneSize::new(rw, rh).unwrap(),
                rw,
                crate::PlaneRect::new(0, 0, rw, rh).unwrap(),
                samples,
            )
            .unwrap();
            let view16 = plane16.as_plane_ref();
            for (mi, &model) in models.iter().enumerate() {
                let shear = setup_shear(model).unwrap();
                let shear = [shear.alpha, shear.beta, shear.gamma, shear.delta];
                for (bx, by) in [(0, 0), (8, 8), (32, 28)] {
                    let mut params = default_params(bx, by, rw as i32, rh as i32);
                    params.warp_params = model;
                    params.bit_depth = bd;
                    let is_compound = mi % 2 == 1;
                    let round1 = if is_compound {
                        INTER_ROUND1_COMPOUND
                    } else {
                        INTER_ROUND1_NON_COMPOUND
                    };
                    let want = oracle::section_with_shear(&view16, &params, round1, shear);
                    let mut got = [0; WARPED_BLOCK_SIZE * WARPED_BLOCK_SIZE];
                    warp_predict_block_into_with(backend, &view16, &params, is_compound, &mut got)
                        .unwrap();
                    assert_eq!(got, want, "{bd:?} kind={kind} m={mi} ({bx},{by})");
                    if let Some(p8) = &plane8 {
                        let mut got8 = [0; WARPED_BLOCK_SIZE * WARPED_BLOCK_SIZE];
                        warp_predict_block_into_with(
                            backend,
                            &p8.as_plane_ref(),
                            &params,
                            is_compound,
                            &mut got8,
                        )
                        .unwrap();
                        assert_eq!(got8, want);
                    }
                }
                let mut params = default_params(4, 4, rw as i32, rh as i32);
                params.warp_params = model;
                params.bit_depth = bd;
                let prep = PreparedWarpPrediction::new(&params).unwrap();
                for (bw, bh) in [(8usize, 8usize), (16, 16), (24, 12), (12, 10)] {
                    let stride = bw + 3;
                    let mut out = vec![0u16; stride * bh];
                    prep.predict_clipped_into_with(
                        backend,
                        &view16,
                        [4, 4, bw, bh],
                        &mut out,
                        stride,
                    )
                    .unwrap();
                    for sy in (0..bh).step_by(8) {
                        for sx in (0..bw).step_by(8) {
                            let sp = WarpPredictBlockParams {
                                block_x: (4 + sx) as i32,
                                block_y: (4 + sy) as i32,
                                ..params
                            };
                            let want = oracle::section_with_shear(
                                &view16,
                                &sp,
                                INTER_ROUND1_NON_COMPOUND,
                                shear,
                            );
                            for r in 0..(bh - sy).min(8) {
                                for c in 0..(bw - sx).min(8) {
                                    let exp = want[r * 8 + c].clamp(0, i32::from(max)) as u16;
                                    assert_eq!(out[(sy + r) * stride + sx + c], exp);
                                }
                            }
                        }
                    }
                    if let Some(p8) = &plane8 {
                        let mut o8 = vec![0u8; stride * bh];
                        prep.predict_clipped_into_with(
                            backend,
                            &p8.as_plane_ref(),
                            [4, 4, bw, bh],
                            &mut o8,
                            stride,
                        )
                        .unwrap();
                        for r in 0..bh {
                            for c in 0..bw {
                                assert_eq!(u16::from(o8[r * stride + c]), out[r * stride + c]);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn ext_warp_and_validation_match_oracle() {
    let backend = crate::test_backend();
    let mut seed = 0x55aa_99ccu32;
    let (rw, rh) = (32usize, 32usize);
    for bd in [BitDepth::Eight, BitDepth::Ten] {
        for kind in [2, 3] {
            let samples = fill_plane(rw * rh, bd.max_sample(), kind, &mut seed);
            let plane = crate::Plane::from_vec(
                crate::PlaneSize::new(rw, rh).unwrap(),
                rw,
                crate::PlaneRect::new(0, 0, rw, rh).unwrap(),
                samples,
            )
            .unwrap();
            let view = plane.as_plane_ref();
            for (sx, sy) in [
                (1 << REF_SCALE_SHIFT, 1 << REF_SCALE_SHIFT),
                (1 << (REF_SCALE_SHIFT - 1), (3 << (REF_SCALE_SHIFT - 1))),
                (2 << REF_SCALE_SHIFT, 1 << REF_SCALE_SHIFT),
            ] {
                for (bx, by) in [(0, 0), (8, 8)] {
                    let mut params = default_params(bx, by, rw as i32, rh as i32);
                    params.warp_params =
                        [12_345, -23_456, (1 << 16) + 900, -700, 500, (1 << 16) - 800];
                    params.reference_scale_x = sx;
                    params.reference_scale_y = sy;
                    params.bit_depth = bd;
                    for compound in [false, true] {
                        let got =
                            ext_warp_predict_unit_with(backend, &view, &params, 1, 1, compound)
                                .unwrap();
                        let shift = if compound {
                            INTER_ROUND1_COMPOUND
                        } else {
                            INTER_ROUND1_NON_COMPOUND
                        };
                        let want = oracle::extended(&view, &params, 1, 1, shift);
                        assert_eq!(got, want);
                    }
                    for [bw, bh] in [[8usize, 4], [4, 8]] {
                        let stride = bw + 3;
                        let mut got_u16 = vec![0x5Au16; bh * stride];
                        let mut want_u16 = vec![0x5Au16; bh * stride];
                        let mut got_comp = vec![0i32; bw * bh];
                        let mut want_comp = vec![0i32; bw * bh];
                        for i4 in 0..bh / 4 {
                            for j4 in 0..bw / 4 {
                                let nc = oracle::extended(
                                    &view,
                                    &params,
                                    i4,
                                    j4,
                                    INTER_ROUND1_NON_COMPOUND,
                                );
                                let cp =
                                    oracle::extended(&view, &params, i4, j4, INTER_ROUND1_COMPOUND);
                                for r in 0..4 {
                                    for c in 0..4 {
                                        want_u16[(i4 * 4 + r) * stride + j4 * 4 + c] = nc[r * 4 + c]
                                            .clamp(0, i32::from(bd.max_sample()))
                                            as u16;
                                        want_comp[(i4 * 4 + r) * bw + j4 * 4 + c] = cp[r * 4 + c];
                                    }
                                }
                            }
                        }
                        let bounds = |_, _| [0, 0, rw as i32 - 1, rh as i32 - 1];
                        ext_warp_predict_block_with(
                            backend,
                            &view,
                            &params,
                            [bw, bh],
                            bounds,
                            ExtWarpOutput::Clipped {
                                output: &mut got_u16,
                                stride,
                            },
                        )
                        .unwrap();
                        assert_eq!(got_u16, want_u16);
                        ext_warp_predict_block_with(
                            backend,
                            &view,
                            &params,
                            [bw, bh],
                            bounds,
                            ExtWarpOutput::Compound(&mut got_comp),
                        )
                        .unwrap();
                        assert_eq!(got_comp, want_comp);
                        if bd == BitDepth::Eight {
                            let u8_samples: Vec<u8> = plane.as_plane_ref().rows_from(0).unwrap().0
                                [..rw * rh]
                                .iter()
                                .map(|&v| v as u8)
                                .collect();
                            let u8_view =
                                crate::PlaneSlice::from_contiguous(&u8_samples, rw, rh).unwrap();
                            let mut got_u8 = vec![0x5Au8; bh * stride];
                            ext_warp_predict_block_with(
                                backend,
                                &u8_view,
                                &params,
                                [bw, bh],
                                bounds,
                                ExtWarpOutput::Clipped {
                                    output: &mut got_u8,
                                    stride,
                                },
                            )
                            .unwrap();
                            let want_u8: Vec<u8> = want_u16.iter().map(|&v| v as u8).collect();
                            assert_eq!(got_u8, want_u8);
                        }
                    }
                }
            }
        }
    }
    let mut bad = default_params(0, 0, 16, 16);
    bad.subsampling_x = 2;
    assert!(PreparedWarpPrediction::new(&bad).is_err());
    let mut bad_scale = default_params(0, 0, 16, 16);
    bad_scale.reference_scale_x = 0;
    assert!(PreparedWarpPrediction::new(&bad_scale).is_err());
    let mut bad_bounds = default_params(0, 0, 16, 16);
    bad_bounds.first_x = 10;
    bad_bounds.last_x = 5;
    assert!(PreparedWarpPrediction::new(&bad_bounds).is_err());
    let mut bad_shear = default_params(0, 0, 16, 16);
    bad_shear.warp_params[2] = 0;
    assert!(
        PreparedWarpPrediction::with_valid_shear(&bad_shear)
            .unwrap()
            .is_none()
    );
    let prep = PreparedWarpPrediction::new(&default_params(0, 0, 16, 16)).unwrap();
    let p = crate::Plane::from_vec(
        crate::PlaneSize::new(16, 16).unwrap(),
        16,
        crate::PlaneRect::new(0, 0, 16, 16).unwrap(),
        vec![0u8; 256],
    )
    .unwrap();
    let mut o = [0u8; 64];
    assert!(
        prep.predict_clipped_into_with(backend, &p.as_plane_ref(), [0, 0, 8, 8], &mut o, 4)
            .is_err()
    );
    assert!(
        prep.predict_clipped_into_with(backend, &p.as_plane_ref(), [0, 0, 8, 8], &mut o[..63], 8)
            .is_err()
    );
    let partial_buf: Vec<u8> = (0..24 * 16).map(|i| ((i * 7 + 3) % 251) as u8).collect();
    let partial = crate::PlaneSlice::from_published_strided(&partial_buf, 24, 24, 32, 16).unwrap();
    let mut partial_params = default_params(8, 8, 24, 32);
    partial_params.bit_depth = BitDepth::Eight;
    let mut out = [0i32; 64];
    warp_predict_block_into_with(backend, &partial, &partial_params, false, &mut out).unwrap();
    let mut clamped = partial_params;
    clamped.last_y = 15;
    let mut want = [0i32; 64];
    warp_predict_block_into_with(backend, &partial, &clamped, false, &mut want).unwrap();
    assert_eq!(out, want);

    let mut clipped = [0u8; 32];
    assert!(matches!(
        ext_warp_predict_block_with(
            backend,
            &partial,
            &partial_params,
            [6, 4],
            |_, _| [0, 0, 31, 31],
            ExtWarpOutput::Compound(&mut [0i32; 24]),
        ),
        Err(ReconError::InvalidParameter { .. })
    ));
    assert!(matches!(
        ext_warp_predict_block_with(
            backend,
            &partial,
            &partial_params,
            [4, 4],
            |_, _| [8, 0, 7, 15],
            ExtWarpOutput::Clipped {
                output: &mut clipped,
                stride: 4,
            },
        ),
        Err(ReconError::InvalidBounds { .. })
    ));
    assert!(matches!(
        ext_warp_predict_block_with(
            backend,
            &partial,
            &partial_params,
            [8, 4],
            |_, _| [0, 0, 31, 31],
            ExtWarpOutput::Clipped {
                output: &mut clipped,
                stride: 4,
            },
        ),
        Err(ReconError::StrideTooSmall { .. })
    ));
    assert!(matches!(
        ext_warp_predict_block_with(
            backend,
            &partial,
            &partial_params,
            [4, 4],
            |_, _| [0, 0, 31, 31],
            ExtWarpOutput::Clipped {
                output: &mut clipped[..16],
                stride: usize::MAX,
            },
        ),
        Err(ReconError::ArithmeticOverflow { .. })
    ));
}
