// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

#[cfg(test)]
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

/// Scalar reference for the samples of one prepared warp section.
///
/// # Errors
/// Returns an error on invalid shear or projection.
pub fn reference_warp_rounded(
    samples: &[u16],
    ref_w: usize,
    ref_h: usize,
    params: &WarpPredictBlockParams,
    round1: u32,
) -> Result<Vec<i64>> {
    let round = |v: i64, shift: u32| {
        if shift == 0 {
            v
        } else {
            (v + (1 << (shift - 1))) >> shift
        }
    };
    let fetch = |r: i32, c: i32| {
        i64::from(
            samples[r.clamp(0, ref_h as i32 - 1) as usize * ref_w
                + c.clamp(0, ref_w as i32 - 1) as usize],
        )
    };
    let shear = setup_shear(params.warp_params)?;
    let proj = project_section_center(params)?;
    let mut inter = [0i64; WARP_INTERMEDIATE_ROWS * WARPED_BLOCK_SIZE];
    for i1 in -7i32..8 {
        for i2 in -4i32..4 {
            let sx = proj.sx4 + shear.alpha * i2 + shear.beta * i1;
            let taps = &WARPED_FILTERS[(round(i64::from(sx), WARPEDDIFF_PREC_BITS)
                + i64::from(WARP_FILTER_CENTER)) as usize];
            let sum: i64 = taps
                .iter()
                .enumerate()
                .map(|(i3, &t)| {
                    let rr = (proj.y4_int + i1).clamp(params.first_y, params.last_y);
                    let cc =
                        (proj.x4_int + i2 - 3 + i3 as i32).clamp(params.first_x, params.last_x);
                    i64::from(t) * fetch(rr, cc)
                })
                .sum();
            inter[(i1 + 7) as usize * WARPED_BLOCK_SIZE + (i2 + 4) as usize] =
                round(sum, INTER_ROUND0);
        }
    }
    let mut out = vec![0i64; WARPED_BLOCK_SIZE * WARPED_BLOCK_SIZE];
    for i1 in -4i32..4 {
        for i2 in -4i32..4 {
            let sy = proj.sy4 + shear.gamma * i2 + shear.delta * i1;
            let taps = &WARPED_FILTERS[(round(i64::from(sy), WARPEDDIFF_PREC_BITS)
                + i64::from(WARP_FILTER_CENTER)) as usize];
            let sum: i64 = taps
                .iter()
                .enumerate()
                .map(|(i3, &t)| {
                    i64::from(t)
                        * inter
                            [(i1 + i3 as i32 + 4) as usize * WARPED_BLOCK_SIZE + (i2 + 4) as usize]
                })
                .sum();
            out[(i1 + 4) as usize * WARPED_BLOCK_SIZE + (i2 + 4) as usize] = round2(sum, round1);
        }
    }
    Ok(out)
}

#[cfg(test)]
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

/// Scalar reference for one extended warp unit.
pub fn scalar_ext_warp<T: ReconSample>(
    reference: &PlaneSlice<'_, T>,
    params: &WarpPredictBlockParams,
    i4: usize,
    j4: usize,
    is_compound: bool,
) -> [i32; 16] {
    let round1 = if is_compound {
        INTER_ROUND1_COMPOUND
    } else {
        INTER_ROUND1_NON_COMPOUND
    };
    let (sx, sy) = (
        u32::from(params.subsampling_x),
        u32::from(params.subsampling_y),
    );
    let src_x = (params.block_x + (j4 as i32) * 4 + 2) * (1 << sx);
    let src_y = (params.block_y + (i4 as i32) * 4 + 2) * (1 << sy);
    let dst_x = i64::from(params.warp_params[2]) * i64::from(src_x)
        + i64::from(params.warp_params[3]) * i64::from(src_y)
        + i64::from(params.warp_params[0]);
    let dst_y = i64::from(params.warp_params[4]) * i64::from(src_x)
        + i64::from(params.warp_params[5]) * i64::from(src_y)
        + i64::from(params.warp_params[1]);
    let (mut x4, mut y4) = (dst_x >> sx, dst_y >> sy);
    let scaled = params.reference_scale_x != 1 << REF_SCALE_SHIFT
        || params.reference_scale_y != 1 << REF_SCALE_SHIFT;
    let (step_x, step_y) = if scaled {
        x4 = round2_signed(
            (x4 - (2 << WARPEDMODEL_PREC_BITS)) * i64::from(params.reference_scale_x),
            REF_SCALE_SHIFT,
        );
        y4 = round2_signed(
            (y4 - (2 << WARPEDMODEL_PREC_BITS)) * i64::from(params.reference_scale_y),
            REF_SCALE_SHIFT,
        );
        (
            i64::from(round2_signed_i32(
                params.reference_scale_x,
                REF_SCALE_SHIFT - SCALE_SUBPEL_BITS,
            )) << (WARPEDMODEL_PREC_BITS - SCALE_SUBPEL_BITS),
            i64::from(round2_signed_i32(
                params.reference_scale_y,
                REF_SCALE_SHIFT - SCALE_SUBPEL_BITS,
            )) << (WARPEDMODEL_PREC_BITS - SCALE_SUBPEL_BITS),
        )
    } else {
        (1i64 << WARPEDMODEL_PREC_BITS, 1i64 << WARPEDMODEL_PREC_BITS)
    };
    let (ix4, iy4) = (x4 >> WARPEDMODEL_PREC_BITS, y4 >> WARPEDMODEL_PREC_BITS);
    let (ox, oy) = if scaled { (2i64, 2i64) } else { (4i64, 4i64) };
    let mut out = [0i32; 16];
    let inter_h = if scaled {
        (((y4 + step_y * 3) >> WARPEDMODEL_PREC_BITS) - iy4 + 6) as usize
    } else {
        9
    };
    let mut inter = vec![[0i32; 4]; inter_h];
    for (k, row_out) in inter.iter_mut().enumerate() {
        let rr = (iy4 + k as i64 - oy).clamp(i64::from(params.first_y), i64::from(params.last_y))
            as usize;
        let row = reference.row(rr);
        for l in 0..4 {
            let cur_x = if scaled {
                x4 + step_x * l as i64
            } else {
                x4 + ((l as i64 - 2) << WARPEDMODEL_PREC_BITS)
            };
            let px = round2(cur_x & 0xffff, EXT_WARP_ROUND_BITS) as usize;
            let base = if scaled {
                (cur_x >> WARPEDMODEL_PREC_BITS) - 2
            } else {
                ix4 - ox + l as i64
            };
            let sum: i32 = EXT_WARPED_FILTERS[px]
                .iter()
                .enumerate()
                .map(|(m, &t)| {
                    let cc = (base + m as i64)
                        .clamp(i64::from(params.first_x), i64::from(params.last_x))
                        as usize;
                    t * i32::from(row[cc].to_u16())
                })
                .sum();
            row_out[l] = (sum + (1 << (INTER_ROUND0 - 1))) >> INTER_ROUND0;
        }
    }
    for k in 0..4 {
        let cur_y = if scaled { y4 + step_y * k as i64 } else { y4 };
        let py = round2(cur_y & 0xffff, EXT_WARP_ROUND_BITS) as usize;
        let base = if scaled {
            ((cur_y >> WARPEDMODEL_PREC_BITS) - iy4) as usize
        } else {
            k
        };
        for l in 0..4 {
            let sum: i32 = EXT_WARPED_FILTERS[py]
                .iter()
                .enumerate()
                .map(|(m, &t)| t * inter[base + m][l])
                .sum();
            out[k * 4 + l] = (sum + (1 << (round1 - 1))) >> round1;
        }
    }
    out
}

#[test]
fn warp_sections_clipped_blocks_and_models_match_oracle() {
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
            let plane16 = crate::Plane::from_vec(
                crate::PlaneSize::new(rw, rh).unwrap(),
                rw,
                crate::PlaneRect::new(0, 0, rw, rh).unwrap(),
                samples.clone(), // splot-copy-ok: test sample vector copy
            )
            .unwrap();
            let view16 = plane16.as_plane_ref();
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
            for (mi, &model) in models.iter().enumerate() {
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
                    let want: Vec<i32> = reference_warp_rounded(&samples, rw, rh, &params, round1)
                        .unwrap()
                        .into_iter()
                        .map(|v| v as i32)
                        .collect();
                    let got = warp_predict_block(&view16, &params, is_compound).unwrap();
                    assert_eq!(got, want, "{bd:?} kind={kind} m={mi} ({bx},{by})");
                    if let Some(p8) = &plane8 {
                        let got8 =
                            warp_predict_block(&p8.as_plane_ref(), &params, is_compound).unwrap();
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
                    prep.predict_clipped_into(&view16, [4, 4, bw, bh], &mut out, stride)
                        .unwrap();
                    for sy in (0..bh).step_by(8) {
                        for sx in (0..bw).step_by(8) {
                            let sp = WarpPredictBlockParams {
                                block_x: (4 + sx) as i32,
                                block_y: (4 + sy) as i32,
                                ..params
                            };
                            let want = reference_warp_rounded(
                                &samples,
                                rw,
                                rh,
                                &sp,
                                INTER_ROUND1_NON_COMPOUND,
                            )
                            .unwrap();
                            for r in 0..(bh - sy).min(8) {
                                for c in 0..(bw - sx).min(8) {
                                    let exp = want[r * 8 + c].clamp(0, i64::from(max)) as u16;
                                    assert_eq!(out[(sy + r) * stride + sx + c], exp);
                                }
                            }
                        }
                    }
                    if let Some(p8) = &plane8 {
                        let mut o8 = vec![0u8; stride * bh];
                        prep.predict_clipped_into(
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
    let mut seed = 0x55aa_99ccu32;
    let (rw, rh) = (32usize, 32usize);
    for bd in [BitDepth::Eight, BitDepth::Ten] {
        let samples = fill_plane(rw * rh, bd.max_sample(), 3, &mut seed);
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
                params.warp_params = [12_345, -23_456, (1 << 16) + 900, -700, 500, (1 << 16) - 800];
                params.reference_scale_x = sx;
                params.reference_scale_y = sy;
                params.bit_depth = bd;
                for compound in [false, true] {
                    let got = ext_warp_predict_unit(&view, &params, 1, 1, compound).unwrap();
                    let want = scalar_ext_warp(&view, &params, 1, 1, compound);
                    assert_eq!(got, want);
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
        prep.predict_clipped_into(&p.as_plane_ref(), [0, 0, 8, 8], &mut o, 4)
            .is_err()
    );
    assert!(
        prep.predict_clipped_into(&p.as_plane_ref(), [0, 0, 8, 8], &mut o[..63], 8)
            .is_err()
    );
    let partial_buf: Vec<u8> = (0..24 * 16).map(|i| ((i * 7 + 3) % 251) as u8).collect();
    let partial = crate::PlaneSlice::from_published_strided(&partial_buf, 24, 24, 32, 16).unwrap();
    let mut partial_params = default_params(8, 8, 24, 32);
    partial_params.bit_depth = BitDepth::Eight;
    let mut out = [0i32; 64];
    warp_predict_block_into_with(
        crate::test_backend(),
        &partial,
        &partial_params,
        false,
        &mut out,
    )
    .unwrap();
    let mut clamped = partial_params;
    clamped.last_y = 15;
    let mut want = [0i32; 64];
    warp_predict_block_into_with(crate::test_backend(), &partial, &clamped, false, &mut want)
        .unwrap();
    assert_eq!(out, want);

    let mut clipped = [0u8; 32];
    assert!(matches!(
        ext_warp_predict_block_with(
            crate::test_backend(),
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
            crate::test_backend(),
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
            crate::test_backend(),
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
            crate::test_backend(),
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

#[cfg(feature = "test-oracle")]
/// Returns the routes observed in the prepared warp fixture in section order.
///
/// # Errors
/// Returns an error on invalid fixture model, geometry, or storage.
pub fn prepared_warp_fixture_path<T: ReconSample>(
    backend: SimdBackend,
    view: &PlaneSlice<'_, T>,
    params: &WarpPredictBlockParams,
    [width, height]: [usize; 2],
    clipped: bool,
) -> Result<String> {
    let prepared = PreparedWarpPrediction::new(params)?;
    let block = [
        params.block_x as usize,
        params.block_y as usize,
        width,
        height,
    ];
    let mut routes = Vec::new();
    let mut observe = |route| routes.push(route);
    if clipped {
        let mut output = vec![T::default(); width * height];
        prepared.predict_clipped_observed(
            backend,
            view,
            block,
            &mut output,
            width,
            &mut observe,
        )?;
    } else if [width, height] == [8, 8] {
        let mut output = [0; 64];
        prepared.predict_section_observed(
            backend,
            view,
            params.block_x,
            params.block_y,
            true,
            &mut output,
            &mut observe,
        )?;
    } else {
        let mut output = vec![0; width * height];
        prepared.predict_compound_observed(backend, view, block, &mut output, &mut observe)?;
    }
    Ok(routes.join("+"))
}

#[cfg(feature = "test-oracle")]
/// Returns the extended warp lane body selected by the scale factors.
#[must_use]
pub fn extended_warp_fixture_path(params: &WarpPredictBlockParams) -> &'static str {
    if ext_warp_scaled(params) {
        "warp.extended.fearless-scaled"
    } else {
        "warp.extended.fearless-unscaled"
    }
}
