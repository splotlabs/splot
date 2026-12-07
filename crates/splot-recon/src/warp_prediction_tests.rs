// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

fn build_ref(width: usize, height: usize) -> Vec<u16> {
    (0..height)
        .flat_map(|r| (0..width).map(move |c| ((r * 17 + c * 11 + (r ^ c) * 3) % 251) as u16))
        .collect()
}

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

fn reference_warp_8x8(
    samples: &[u16],
    ref_w: usize,
    ref_h: usize,
    params: &WarpPredictBlockParams,
) -> Vec<u16> {
    let max_sample = i64::from(params.bit_depth.max_sample());
    reference_warp_rounded(samples, ref_w, ref_h, params, INTER_ROUND1_NON_COMPOUND)
        .into_iter()
        .map(|pred| pred.clamp(0, max_sample) as u16)
        .collect()
}

fn reference_warp_rounded(
    samples: &[u16],
    ref_w: usize,
    ref_h: usize,
    params: &WarpPredictBlockParams,
    round1: u32,
) -> Vec<i64> {
    let round = |v: i64, shift: u32| {
        if shift == 0 {
            v
        } else {
            (v + (1 << (shift - 1))) >> shift
        }
    };
    let fetch = |row: i32, col: i32| {
        i64::from(
            samples[row.clamp(0, ref_h as i32 - 1) as usize * ref_w
                + col.clamp(0, ref_w as i32 - 1) as usize],
        )
    };
    let shear = setup_shear(params.warp_params).unwrap();
    let projected = project_section_center(params).unwrap();
    let mut intermediate = [0i64; WARP_INTERMEDIATE_ROWS * WARPED_BLOCK_SIZE];
    for i1 in -7i32..8 {
        for i2 in -4i32..4 {
            let sx = projected.sx4 + shear.alpha * i2 + shear.beta * i1;
            let taps = &WARPED_FILTERS[(round(i64::from(sx), WARPEDDIFF_PREC_BITS)
                + i64::from(WARP_FILTER_CENTER)) as usize];
            let sum: i64 = taps
                .iter()
                .enumerate()
                .map(|(i3, &tap)| {
                    let rr = (projected.y4_int + i1).clamp(params.first_y, params.last_y);
                    let cc = (projected.x4_int + i2 - 3 + i3 as i32)
                        .clamp(params.first_x, params.last_x);
                    i64::from(tap) * fetch(rr, cc)
                })
                .sum();
            intermediate[(i1 + 7) as usize * WARPED_BLOCK_SIZE + (i2 + 4) as usize] =
                round(sum, INTER_ROUND0);
        }
    }
    let mut out = vec![0i64; WARPED_BLOCK_SIZE * WARPED_BLOCK_SIZE];
    for i1 in -4i32..4 {
        for i2 in -4i32..4 {
            let sy = projected.sy4 + shear.gamma * i2 + shear.delta * i1;
            let taps = &WARPED_FILTERS[(round(i64::from(sy), WARPEDDIFF_PREC_BITS)
                + i64::from(WARP_FILTER_CENTER)) as usize];
            let sum: i64 = taps
                .iter()
                .enumerate()
                .map(|(i3, &tap)| {
                    i64::from(tap)
                        * intermediate
                            [(i1 + i3 as i32 + 4) as usize * WARPED_BLOCK_SIZE + (i2 + 4) as usize]
                })
                .sum();
            out[(i1 + 4) as usize * WARPED_BLOCK_SIZE + (i2 + 4) as usize] = round2(sum, round1);
        }
    }
    out
}

fn noise_samples(len: usize, max: u16, seed: u32) -> Vec<u16> {
    let mut state = seed;
    (0..len)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            match state >> 29 {
                0 => max,
                1 => 0,
                _ => ((state >> 8) % (u32::from(max) + 1)) as u16,
            }
        })
        .collect()
}

fn translation(integer: i32, frac: i32, sub: u8) -> i32 {
    (((integer << WARPEDMODEL_PREC_BITS) + frac) << sub) | i32::from(sub)
}

#[test]
fn warped_tables_projection_and_two_tap_phases() {
    assert_eq!(WARPED_FILTERS.len(), 449);
    for (i, row) in WARPED_FILTERS.iter().enumerate() {
        assert_eq!(row.len(), WARP_FILTER_TAPS);
        assert_eq!(
            row.iter().map(|&t| i32::from(t)).sum::<i32>(),
            128,
            "row {i}"
        );
        assert!(row.iter().map(|&t| i32::from(t).abs()).sum::<i32>() <= 222);
    }
    let values = [i32::MIN, i32::MIN + 1, -65_536, -1, 0, 1, 70_000, i32::MAX];
    for cx in values {
        for cy in values {
            for (sx, sy) in [(i32::MIN, i32::MIN), (i32::MAX, -7), (12, 40)] {
                for t in [i32::MIN, -1, 0, i32::MAX] {
                    let wide = i128::from(cx) * i128::from(sx)
                        + i128::from(cy) * i128::from(sy)
                        + i128::from(t);
                    assert_eq!(
                        project_coordinate(cx, cy, t, sx, sy, "test").ok(),
                        i64::try_from(wide).ok()
                    );
                }
            }
        }
    }
    let first = -(WARP_FILTER_CENTER << WARPEDDIFF_PREC_BITS) - 512;
    let last = ((WARPED_FILTERS.len() as i32 - WARP_FILTER_CENTER) << WARPEDDIFF_PREC_BITS) - 513;
    for phase in first..=last {
        assert_eq!(
            WARPED_TAPS[filter_index(phase)],
            warped_filter_row(phase).map(i16::from)
        );
    }
    let mut found = [0usize; 2];
    for phase in 0..1 << WARPEDMODEL_PREC_BITS {
        let taps = warped_filter_row(phase);
        let nonzero = taps.iter().filter(|&&t| t != 0).count();
        match two_tap_phase(phase) {
            Some(high) => {
                assert_eq!(
                    (
                        nonzero,
                        taps[TWO_TAP_FIRST + high],
                        taps[TWO_TAP_FIRST + 1 - high]
                    ),
                    (2, 127, 1)
                );
                found[high] += 1;
            }
            None => assert!(nonzero > 2),
        }
    }
    assert_eq!(found, [512, 512]);
}

#[test]
fn clipped_block_matches_sections_and_rejects_invalid_params() {
    let (ref_w, ref_h) = (64usize, 64usize);
    let samples: Vec<u8> = (0..ref_w * ref_h).map(|i| ((i * 37) % 256) as u8).collect();
    let view = PlaneSlice::from_contiguous(&samples, ref_w, ref_h).unwrap();
    let mut params = default_params(16, 24, ref_w as i32, ref_h as i32);
    params.warp_params = [0, 0, 1 << WARPEDMODEL_PREC_BITS, 384, -256, 70_000];
    let prepared = PreparedWarpPrediction::new(&params).unwrap();
    let stride = 20;
    let mut output = vec![7u8; stride * 16];
    prepared
        .predict_clipped_into(&view, [16, 24, 16, 16], &mut output, stride)
        .unwrap();
    for (x, y) in [(0, 0), (8, 0), (0, 8), (8, 8)] {
        let mut section = [0i32; 64];
        prepared
            .predict_block_into_with(
                crate::test_backend(),
                &view,
                16 + x as i32,
                24 + y as i32,
                false,
                &mut section,
            )
            .unwrap();
        for (row, vals) in section.chunks_exact(8).enumerate() {
            let start = (y + row) * stride + x;
            assert!(
                output[start..start + 8]
                    .iter()
                    .copied()
                    .eq(vals.iter().map(|&v| v.clamp(0, 255) as u8))
            );
            assert_eq!(output[(y + row) * stride + 16], 7);
        }
    }
    assert!(matches!(
        prepared.predict_clipped_into(&view, [16, 24, 16, 16], &mut output, 15),
        Err(ReconError::StrideTooSmall { .. })
    ));
    for at in [[1 << 31, 24, 16, 16], [16, (1 << 31) - 8, 16, 16]] {
        assert!(matches!(
            prepared.predict_clipped_into(&view, at, &mut output, stride),
            Err(ReconError::ArithmeticOverflow { .. })
        ));
    }
    params.bit_depth = BitDepth::Ten;
    let ten_bit = PreparedWarpPrediction::new(&params).unwrap();
    assert!(matches!(
        ten_bit.predict_clipped_into(&view, [16, 24, 16, 16], &mut output, stride),
        Err(ReconError::SampleTypeUnsupportedBitDepth { .. })
    ));

    let z = vec![0u16; 64];
    let zv = PlaneSlice::from_contiguous(&z, 8, 8).unwrap();
    let mut bad = default_params(0, 0, 8, 8);
    (bad.first_x, bad.last_x) = (4, 3);
    assert!(matches!(
        warp_predict_block(&zv, &bad, false),
        Err(ReconError::InvalidBounds { .. })
    ));
    let mut bad = default_params(0, 0, 8, 8);
    bad.subsampling_x = 2;
    assert!(matches!(
        warp_predict_block(&zv, &bad, false),
        Err(ReconError::InvalidParameter { .. })
    ));
    let mut bad = default_params(0, 0, 8, 8);
    bad.warp_params[3] = 1 << WARPEDMODEL_PREC_BITS;
    assert!(matches!(
        warp_predict_block(&zv, &bad, false),
        Err(ReconError::InvalidParameter { .. })
    ));
    assert!(matches!(
        PreparedWarpPrediction::with_valid_shear(&bad).map(|p| p.is_some()),
        Ok(false)
    ));
    bad.subsampling_x = 2;
    assert!(matches!(
        PreparedWarpPrediction::with_valid_shear(&bad).map(|p| p.is_some()),
        Ok(false)
    ));
    bad.warp_params = IDENTITY_WARP_PARAMS;
    assert!(PreparedWarpPrediction::with_valid_shear(&bad).is_err());
    bad.subsampling_x = 0;
    assert!(matches!(
        PreparedWarpPrediction::with_valid_shear(&bad).map(|p| p.is_some()),
        Ok(true)
    ));
}

#[test]
fn warp_basic_compound_and_border_cases_match_spec_trace() {
    let flat = vec![77u16; 16 * 16];
    let fv = PlaneSlice::from_contiguous(&flat, 16, 16).unwrap();
    let fp = default_params(4, 4, 16, 16);
    assert_eq!(
        crate::math::clip1_predicted_samples(warp_predict_block(&fv, &fp, false).unwrap(), 255),
        vec![77u16; 64]
    );
    assert_eq!(
        warp_predict_block(&fv, &fp, true).unwrap(),
        vec![16 * 77i32; 64]
    );

    let samples = build_ref(32, 32);
    let view = PlaneSlice::from_contiguous(&samples, 32, 32).unwrap();
    let mut params = default_params(10, 9, 32, 32);
    params.warp_params = [
        1 << 16,
        -(2 << 16),
        (1 << 16) + 256,
        -128,
        192,
        (1 << 16) - 320,
    ];
    for (is_compound, round1) in [
        (false, INTER_ROUND1_NON_COMPOUND),
        (true, INTER_ROUND1_COMPOUND),
    ] {
        let got = warp_predict_block(&view, &params, is_compound).unwrap();
        let want: Vec<i32> = reference_warp_rounded(&samples, 32, 32, &params, round1)
            .into_iter()
            .map(|v| v as i32)
            .collect();
        assert_eq!(got, want);
        let mut out = [i32::MIN; 64];
        warp_predict_block_into_with(crate::test_backend(), &view, &params, is_compound, &mut out)
            .unwrap();
        assert_eq!(out.as_slice(), got);
    }
    assert_eq!(
        &crate::math::clip1_predicted_samples(
            warp_predict_block(&view, &params, false).unwrap(),
            255
        )[..8],
        &[25, 33, 41, 49, 58, 115, 121, 129]
    );
    let mut tr = default_params(6, 5, 32, 32);
    (tr.warp_params[0], tr.warp_params[1]) = (2 << 16, 3 << 16);
    assert_eq!(
        crate::math::clip1_predicted_samples(warp_predict_block(&view, &tr, false).unwrap(), 255),
        reference_warp_8x8(&samples, 32, 32, &tr)
    );

    let (stride, ref_h) = (64usize, 64usize);
    let roomy_s = vec![512u16; stride * ref_h];
    let p24 = default_params(24, 24, stride as i32, ref_h as i32);
    let proj = project_section_center(&p24).unwrap();
    let last_col = usize::try_from(proj.x4_int + 7).unwrap();
    assert_eq!(
        interior_warp_source_origin(
            &PlaneSlice::from_strided(&roomy_s, stride, last_col + 1, ref_h).unwrap(),
            &p24,
            &proj
        ),
        None
    );
    let roomy = PlaneSlice::from_strided(&roomy_s, stride, last_col + 2, ref_h).unwrap();
    let (fc, fr) = interior_warp_source_origin(&roomy, &p24, &proj).unwrap();
    assert!(fc + 2 * WARPED_BLOCK_SIZE <= roomy.row(fr).len());

    let s12 = build_ref(12, 12);
    let s12_u8: Vec<u8> = s12.iter().map(|&s| s as u8).collect();
    let (v12, v12_8) = (
        PlaneSlice::from_contiguous(&s12, 12, 12).unwrap(),
        PlaneSlice::from_contiguous(&s12_u8, 12, 12).unwrap(),
    );
    let unit = 1 << WARPEDMODEL_PREC_BITS;
    for ([p2, p3, p4, p5], (tx, ty)) in [[unit, 0, 0, unit], [unit + 256, -128, 192, unit - 320]]
        .into_iter()
        .flat_map(|lin| [(-2, -1), (-20, -20), (6, 5), (20, 20)].map(|t| (lin, t)))
    {
        let mut p = default_params(0, 0, 12, 12);
        p.warp_params = [tx << 16, ty << 16, p2, p3, p4, p5];
        assert_eq!(
            interior_warp_source_origin(&v12, &p, &project_section_center(&p).unwrap()),
            None
        );
        let want = reference_warp_8x8(&s12, 12, 12, &p);
        assert_eq!(
            crate::math::clip1_predicted_samples(warp_predict_block(&v12, &p, false).unwrap(), 255),
            want
        );
        assert_eq!(
            crate::math::clip1_predicted_samples(
                warp_predict_block(&v12_8, &p, false).unwrap(),
                255
            ),
            want
        );
    }
}

#[test]
fn interior_intermediate_and_wide_border_match_spec_trace() {
    let (ref_w, ref_h) = (64usize, 64usize);
    let samples: Vec<u16> = (0..ref_w * ref_h)
        .map(|i| match i % 7 {
            0 => 1023,
            1 => 1022,
            2 => 0,
            _ => ((i * 149) % 1024) as u16,
        })
        .collect();
    let samples8: Vec<u8> = samples.iter().map(|&s| (s >> 2) as u8).collect();
    let samples8_u16: Vec<u16> = samples8.iter().map(|&s| u16::from(s)).collect();
    let (view, view8) = (
        PlaneSlice::from_contiguous(&samples, ref_w, ref_h).unwrap(),
        PlaneSlice::from_contiguous(&samples8, ref_w, ref_h).unwrap(),
    );
    let unit = 1 << WARPEDMODEL_PREC_BITS;
    let mut covered = (false, false);
    for warp_params in [
        IDENTITY_WARP_PARAMS,
        [0, 0, unit, 384, -256, unit],
        [unit, -(2 << 16), unit + 256, -128, 192, unit - 320],
    ] {
        for (bx, by) in [(24, 24), (32, 24), (24, 32)] {
            let mut params = default_params(bx, by, ref_w as i32, ref_h as i32);
            params.warp_params = warp_params;
            params.bit_depth = BitDepth::Ten;
            let projected = project_section_center(&params).unwrap();
            assert!(interior_warp_source_origin(&view, &params, &projected).is_some());
            if setup_shear(warp_params).unwrap().alpha == 0 {
                covered.0 = true;
            } else {
                covered.1 = true;
            }
            let want: Vec<i32> =
                reference_warp_rounded(&samples, ref_w, ref_h, &params, INTER_ROUND1_NON_COMPOUND)
                    .into_iter()
                    .map(|v| v as i32)
                    .collect();
            assert_eq!(warp_predict_block(&view, &params, false).unwrap(), want);
            let want8: Vec<i32> = reference_warp_rounded(
                &samples8_u16,
                ref_w,
                ref_h,
                &params,
                INTER_ROUND1_NON_COMPOUND,
            )
            .into_iter()
            .map(|v| v as i32)
            .collect();
            assert_eq!(warp_predict_block(&view8, &params, false).unwrap(), want8);
        }
    }
    assert_eq!(covered, (true, true));

    use splot_core::simd::{SimdPolicy, resolve_backend};
    fn check_wide<T: ReconSample>(samples: &[T], depth: BitDepth) {
        let (w, h, unit) = (38_400, 16, 1 << WARPEDMODEL_PREC_BITS);
        let view = PlaneSlice::from_contiguous(samples, w, h).unwrap();
        let words: Vec<_> = samples.iter().map(|s| s.to_u16()).collect();
        let params = WarpPredictBlockParams {
            bit_depth: depth,
            warp_params: [20_480, 12_288, unit + 700, -900, 1100, unit - 600],
            ..default_params(0, 0, w as i32, h as i32)
        };
        let expected = reference_warp_8x8(&words, w, h, &params);
        let prepared = PreparedWarpPrediction::new(&params).unwrap();
        for policy in [SimdPolicy::Auto, SimdPolicy::Sse2] {
            let Ok(resolved) = resolve_backend(policy) else {
                continue;
            };
            let mut out = [T::default(); 64];
            prepared
                .predict_clipped_into_with(resolved.backend(), &view, [0, 0, 8, 8], &mut out, 8)
                .unwrap();
            assert_eq!(out.map(ReconSample::to_u16).as_slice(), expected);
        }
    }
    let words = noise_samples(38_400 * 16, 1023, 0x794b_ca35);
    let bytes: Vec<_> = words.iter().map(|s| (s >> 2) as u8).collect();
    check_wide(&bytes, BitDepth::Eight);
    check_wide(&words, BitDepth::Ten);
}

#[test]
fn ext_warp_basic_scaled_and_edge_cases() {
    let flat = vec![77u16; 32 * 32];
    let fv = PlaneSlice::from_contiguous(&flat, 32, 32).unwrap();
    assert_eq!(
        ext_warp_predict_unit(&fv, &default_params(8, 12, 32, 32), 0, 0, true).unwrap(),
        [16 * 77i32; 16]
    );

    let ramp: Vec<u16> = (0..256).collect();
    let rv = PlaneSlice::from_contiguous(&ramp, 16, 16).unwrap();
    let mut sp = default_params(0, 0, 16, 16);
    (sp.reference_scale_x, sp.reference_scale_y) = (2 << REF_SCALE_SHIFT, 2 << REF_SCALE_SHIFT);
    assert_eq!(
        ext_warp_predict_unit(&rv, &sp, 0, 0, false).unwrap(),
        [0, 2, 4, 6, 32, 34, 36, 38, 64, 66, 68, 70, 96, 98, 100, 102]
    );

    let samples = build_ref(32, 32);
    let view = PlaneSlice::from_contiguous(&samples, 32, 32).unwrap();
    let mut p = default_params(8, 12, 32, 32);
    for (i4, j4) in [(0, 0), (1, 1)] {
        let out = crate::math::clip1_predicted_samples(
            ext_warp_predict_unit(&view, &p, i4, j4, false)
                .unwrap()
                .into(),
            255,
        );
        for r in 0..4 {
            for c in 0..4 {
                assert_eq!(
                    out[r * 4 + c],
                    samples[(12 + i4 * 4 + r) * 32 + 8 + j4 * 4 + c]
                );
            }
        }
    }
    (p.warp_params[0], p.warp_params[1]) = (3 << 16, 2 << 16);
    let out = crate::math::clip1_predicted_samples(
        ext_warp_predict_unit(&view, &p, 0, 1, false)
            .unwrap()
            .into(),
        255,
    );
    for r in 0..4 {
        for c in 0..4 {
            assert_eq!(out[r * 4 + c], samples[(14 + r) * 32 + 15 + c]);
        }
    }
    let mut p_scale = default_params(0, 0, 32, 32);
    p_scale.reference_scale_x = MAX_REFERENCE_SCALE + 1;
    assert!(ext_warp_predict_unit(&view, &p_scale, 0, 0, false).is_err());
    p_scale.reference_scale_x = MAX_REFERENCE_SCALE;
    assert!(ext_warp_predict_unit(&view, &p_scale, 0, 0, false).is_ok());

    let (ref_w, ref_h) = (24usize, 20usize);
    let mut cases = vec![
        (0, 0, -150_000, -90_000, 0usize, 0usize),
        (16, 12, 170_000, 140_000, 1, 1),
        (8, 4, 12_345, 54_321, 0, 1),
        (4, 8, -7_777, 33_000, 1, 0),
        (16, 0, 150_000, -90_000, 1, 0),
        (0, 12, -150_000, 140_000, 0, 1),
    ];
    for block in 0..20i32 {
        cases.push((
            block % 5 * 4,
            block / 5 * 4,
            block * 9_973 - 90_000,
            70_000 - block * 7_919,
            block as usize % 2,
            block as usize / 2 % 2,
        ));
    }
    for (ten_bit, [fx, fy, lx, ly]) in [false, true]
        .into_iter()
        .flat_map(|tb| [[0, 0, 23, 19], [3, 2, 17, 15], [5, 0, 30, 19]].map(|b| (tb, b)))
    {
        let samples = noise_samples(ref_w * ref_h, if ten_bit { 1023 } else { 255 }, 11);
        let bytes: Vec<u8> = samples.iter().map(|&s| s as u8).collect();
        let fetch = |r: i32, c: i32| {
            i32::from(samples[r.clamp(fy, ly) as usize * ref_w + c.clamp(fx, lx).min(23) as usize])
        };
        for &(bx, by, tx, ty, i4, j4) in &cases {
            let mut params = default_params(bx, by, ref_w as i32, ref_h as i32);
            [params.first_x, params.first_y, params.last_x, params.last_y] = [fx, fy, lx, ly];
            params.bit_depth = if ten_bit {
                BitDepth::Ten
            } else {
                BitDepth::Eight
            };
            (params.warp_params[0], params.warp_params[1]) = (tx, ty);
            let x4 = i64::from(bx + j4 as i32 * 4 + 2) * 65536 + i64::from(tx);
            let y4 = i64::from(by + i4 as i32 * 4 + 2) * 65536 + i64::from(ty);
            let (ix4, iy4) = ((x4 >> 16) as i32, (y4 >> 16) as i32);
            let taps = |s: i64| &EXT_WARPED_FILTERS[round2_i32((s & 0xffff) as i32, 10) as usize];
            let (tx_t, ty_t) = (taps(x4), taps(y4));
            let mut inter = [0i32; 36];
            for k in 0..9 {
                for l in 0..4 {
                    inter[k * 4 + l] = round2_i32(
                        (0..6)
                            .map(|m| tx_t[m] * fetch(iy4 + k as i32 - 4, ix4 + (l + m) as i32 - 4))
                            .sum(),
                        INTER_ROUND0,
                    );
                }
            }
            for compound in [false, true] {
                let round1 = if compound { 7 } else { 11 };
                let want: [i32; 16] = core::array::from_fn(|i| {
                    round2_i32(
                        (0..6)
                            .map(|m| ty_t[m] * inter[(i / 4 + m) * 4 + i % 4])
                            .sum(),
                        round1,
                    )
                });
                let got = if ten_bit {
                    ext_warp_predict_unit(
                        &PlaneSlice::from_contiguous(&samples, ref_w, ref_h).unwrap(),
                        &params,
                        i4,
                        j4,
                        compound,
                    )
                } else {
                    ext_warp_predict_unit(
                        &PlaneSlice::from_contiguous(&bytes, ref_w, ref_h).unwrap(),
                        &params,
                        i4,
                        j4,
                        compound,
                    )
                };
                assert_eq!(got.unwrap(), want);
            }
        }
    }
}

#[test]
fn special_and_sheared_sections_match_spec_trace_at_both_depths() {
    let (ref_w, ref_h, unit) = (64usize, 64usize, 1 << WARPEDMODEL_PREC_BITS);
    let samples = noise_samples(ref_w * ref_h, 1023, 3);
    let view = PlaneSlice::from_contiguous(&samples, ref_w, ref_h).unwrap();
    let wide8: Vec<u16> = samples.iter().map(|&s| s >> 2).collect();
    let samples8: Vec<u8> = wide8.iter().map(|&s| s as u8).collect();
    let view8 = PlaneSlice::from_contiguous(&samples8, ref_w, ref_h).unwrap();
    let models = [
        [
            translation(2, 0, 0),
            translation(-1, 65_535, 0),
            unit,
            0,
            0,
            unit,
        ],
        [
            translation(-3, 400, 0),
            translation(1, 65_100, 0),
            unit,
            0,
            0,
            unit,
        ],
        [
            -31 * 28 + 300,
            translation(0, 65_300, 0),
            unit + 31,
            0,
            0,
            unit - 31,
        ],
        [
            translation(1, 100, 0),
            translation(0, 20_000, 0),
            unit,
            0,
            4096,
            unit,
        ],
        [
            translation(0, 20_000, 0),
            translation(2, 65_400, 0),
            unit,
            2048,
            0,
            unit,
        ],
        [unit, -(2 << 16), unit + 256, 0, 192, unit],
        [
            translation(1, 300, 0),
            900,
            unit - 640,
            0,
            -1024,
            unit + 128,
        ],
        [translation(-1, 7, 0), 4000, unit, 512, 320, unit],
        [
            translation(2, 77, 0),
            translation(-1, 901, 0),
            unit + 700,
            -900,
            1100,
            unit - 600,
        ],
        [0, 0, unit + 32000, 8000, -30000, unit + 16000],
        [0, 0, unit - 32000, -8000, 30000, unit - 16000],
    ];
    for warp_params in models {
        for (bx, by) in [(24, 24), (32, 16), (0, 0), (56, 56)] {
            let mut params = default_params(bx, by, ref_w as i32, ref_h as i32);
            params.warp_params = warp_params;
            for (is_compound, round1) in [
                (false, INTER_ROUND1_NON_COMPOUND),
                (true, INTER_ROUND1_COMPOUND),
            ] {
                params.bit_depth = BitDepth::Ten;
                assert!(
                    warp_predict_block(&view, &params, is_compound)
                        .unwrap()
                        .iter()
                        .map(|&v| i64::from(v))
                        .eq(reference_warp_rounded(
                            &samples, ref_w, ref_h, &params, round1
                        ))
                );
                params.bit_depth = BitDepth::Eight;
                assert!(
                    warp_predict_block(&view8, &params, is_compound)
                        .unwrap()
                        .iter()
                        .map(|&v| i64::from(v))
                        .eq(reference_warp_rounded(
                            &wide8, ref_w, ref_h, &params, round1
                        ))
                );
            }
        }
    }
}

fn block_matches_sections<T: ReconSample + PartialEq>(
    view: &PlaneSlice<'_, T>,
    trace: &[u16],
    params: &WarpPredictBlockParams,
    [x, y, width, height]: [usize; 4],
) -> bool {
    let prepared = PreparedWarpPrediction::new(params).unwrap();
    let max_sample = i32::from(params.bit_depth.max_sample()) as i16;
    let stride = width + 3;
    let sentinel = T::try_from_u16(77).unwrap();
    let mut want = vec![sentinel; stride * height];
    for ly in (0..height).step_by(8) {
        for lx in (0..width).step_by(8) {
            let sp = WarpPredictBlockParams {
                block_x: (x + lx) as i32,
                block_y: (y + ly) as i32,
                ..*params
            };
            let section = reference_warp_8x8(trace, view.width(), view.height(), &sp);
            for r in 0..8.min(height - ly) {
                for c in 0..8.min(width - lx) {
                    want[(ly + r) * stride + lx + c] = T::try_from_u16(section[r * 8 + c]).unwrap();
                }
            }
        }
    }
    let mut got = vec![sentinel; stride * height];
    let taken = baseline_simd!(simd => prepared.translation_two_tap_into(simd, view, [x, y, width, height], &mut got, stride, max_sample)).unwrap();
    if taken {
        assert!(got == want);
    } else {
        assert!(got.iter().all(|&s| s.to_u16() == 77));
    }
    let mut clipped = vec![sentinel; stride * height];
    prepared
        .predict_clipped_into(view, [x, y, width, height], &mut clipped, stride)
        .unwrap();
    assert!(clipped == want);
    taken
}

#[test]
fn translation_two_tap_block_matches_section_path_and_declines_clipped() {
    let (ref_w, ref_h) = (176usize, 168usize);
    let samples = noise_samples(ref_w * ref_h, 1023, 7);
    let view = PlaneSlice::from_contiguous(&samples, ref_w, ref_h).unwrap();
    let wide8 = noise_samples(ref_w * ref_h, 255, 11);
    let samples8: Vec<u8> = wide8.iter().map(|&s| s as u8).collect();
    let view8 = PlaneSlice::from_contiguous(&samples8, ref_w, ref_h).unwrap();
    for sub in [0u8, 1] {
        for (fx, fy, two_tap) in [
            (0, 0, true),
            (511, 65_535, true),
            (65_024, 300, true),
            (512, 0, false),
            (0, 65_023, false),
            (32_768, 32_768, false),
        ] {
            for (ix, iy) in [(-3, 2), (5, -4)] {
                for (w, h) in [
                    (8, 4),
                    (8, 128),
                    (16, 8),
                    (24, 12),
                    (64, 32),
                    (128, 128),
                    (120, 20),
                ] {
                    let mut p = default_params(0, 0, ref_w as i32, ref_h as i32);
                    (p.subsampling_x, p.subsampling_y) = (sub, sub);
                    (p.warp_params[0], p.warp_params[1]) =
                        (translation(ix, fx, sub), translation(iy, fy, sub));
                    p.bit_depth = BitDepth::Ten;
                    assert_eq!(
                        block_matches_sections(&view, &samples, &p, [24, 16, w, h]),
                        two_tap
                    );
                    p.bit_depth = BitDepth::Eight;
                    assert_eq!(
                        block_matches_sections(&view8, &wide8, &p, [24, 16, w, h]),
                        two_tap
                    );
                }
            }
        }
    }
    let s64 = noise_samples(64 * 48, 1023, 5);
    let v64 = PlaneSlice::from_contiguous(&s64, 64, 48).unwrap();
    let mut p = default_params(0, 0, 64, 48);
    p.bit_depth = BitDepth::Ten;
    for (ix, iy, blk, taken) in [
        (0, 0, [8, 8, 32, 32], true),
        (-5, 0, [0, 8, 16, 16], false),
        (0, -9, [8, 8, 16, 16], false),
        (0, 0, [32, 8, 32, 16], false),
        (0, 0, [8, 24, 16, 24], false),
        (0, 0, [8, 8, 12, 8], false),
    ] {
        (p.warp_params[0], p.warp_params[1]) = (translation(ix, 0, 0), translation(iy, 0, 0));
        assert_eq!(block_matches_sections(&v64, &s64, &p, blk), taken);
    }
    (p.warp_params[0], p.warp_params[1], p.last_x) = (0, 0, 38);
    assert!(block_matches_sections(&v64, &s64, &p, [8, 8, 24, 8]));
    assert!(!block_matches_sections(&v64, &s64, &p, [8, 8, 32, 8]));
}

#[test]
fn random_models_match_spec_trace_at_both_depths() {
    let (ref_w, ref_h, unit) = (72usize, 56usize, 1 << WARPEDMODEL_PREC_BITS);
    let mut state = 0x2545_f491u32;
    let mut next = |span: i32| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 8) as i32 % (2 * span + 1) - span
    };
    fn check<T: ReconSample>(
        seed: u32,
        params: &WarpPredictBlockParams,
        trace: &[u16],
        samples: &[T],
        (ref_w, ref_h): (usize, usize),
    ) {
        let view = PlaneSlice::from_contiguous(samples, ref_w, ref_h).unwrap();
        let prepared = PreparedWarpPrediction::new(params).unwrap();
        let (x, y, width, height, stride) =
            (8 * (seed as usize % 6), 8 * (seed as usize % 5), 24, 16, 29);
        let mut clipped = vec![T::default(); stride * height];
        prepared
            .predict_clipped_into(&view, [x, y, width, height], &mut clipped, stride)
            .unwrap();
        for ly in (0..height).step_by(8) {
            for lx in (0..width).step_by(8) {
                let sec = WarpPredictBlockParams {
                    block_x: (x + lx) as i32,
                    block_y: (y + ly) as i32,
                    ..*params
                };
                let want = reference_warp_8x8(trace, ref_w, ref_h, &sec);
                for (r, w_row) in want.chunks_exact(8).enumerate() {
                    assert!(
                        clipped[(ly + r) * stride + lx..][..8]
                            .iter()
                            .map(|s| s.to_u16())
                            .eq(w_row.iter().copied())
                    );
                }
                for round1 in [INTER_ROUND1_NON_COMPOUND, INTER_ROUND1_COMPOUND] {
                    let want = reference_warp_rounded(trace, ref_w, ref_h, &sec, round1);
                    let mut got = [0i32; 64];
                    prepared
                        .predict_block_into_with(
                            crate::test_backend(),
                            &view,
                            sec.block_x,
                            sec.block_y,
                            round1 == INTER_ROUND1_COMPOUND,
                            &mut got,
                        )
                        .unwrap();
                    assert!(got.iter().map(|&v| i64::from(v)).eq(want));
                }
            }
        }
    }
    let mut checked = 0;
    for seed in 0..48u32 {
        let mut wp = [
            translation(next(3), next(0xffff).abs(), 0),
            translation(next(3), next(0xffff).abs(), 0),
            unit + next(7000),
            next(7000),
            next(7000),
            unit + next(7000),
        ];
        match seed % 4 {
            1 => wp[2] = unit,
            2 => wp[4] = 0,
            3 => [wp[3], wp[5]] = [0, unit],
            _ => {}
        }
        let mut params = default_params(0, 0, ref_w as i32, ref_h as i32);
        (
            params.warp_params,
            params.subsampling_x,
            params.subsampling_y,
        ) = (wp, u8::from(seed % 3 != 1), u8::from(seed % 3 == 0));
        if !warp_shear_is_valid(wp) {
            continue;
        }
        checked += 1;
        let mk = |max: u16| match seed % 4 {
            1 => vec![0u16; ref_w * ref_h],
            2 => vec![max; ref_w * ref_h],
            3 => (0..ref_w * ref_h)
                .map(|i| max * ((i + i / ref_w) % 2) as u16)
                .collect(),
            _ => noise_samples(ref_w * ref_h, max, seed),
        };
        let s8_trace = mk(255);
        let s8: Vec<u8> = s8_trace.iter().map(|&s| s as u8).collect();
        check(seed, &params, &s8_trace, &s8, (ref_w, ref_h));
        let s10 = mk(1023);
        check(
            seed,
            &WarpPredictBlockParams {
                bit_depth: BitDepth::Ten,
                ..params
            },
            &s10,
            &s10,
            (ref_w, ref_h),
        );
    }
    assert!(checked >= 24);
}

#[test]
fn clipped_windows_and_partial_rows_match_the_spec_trace_at_plane_edges() {
    let unit = 1 << WARPEDMODEL_PREC_BITS;
    let mut state = 0x6d2b_79f5u32;
    let mut next = |span: i32| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 8) as i32 % (2 * span + 1) - span
    };
    let mut checked = 0;
    for seed in 0..160u32 {
        let (ref_w, ref_h) =
            [(5, 9), (12, 12), (15, 20), (16, 16), (17, 11), (40, 33)][seed as usize % 6];
        let ten_bit = seed % 2 == 0;
        let samples = noise_samples(ref_w * ref_h, if ten_bit { 1023 } else { 255 }, seed);
        let mut params = default_params(0, 0, ref_w as i32, ref_h as i32);
        params.warp_params = [
            translation(next(24), next(0xffff).abs(), 0),
            translation(next(24), next(0xffff).abs(), 0),
            unit + next(6000),
            next(6000),
            next(6000),
            unit + next(6000),
        ];
        if seed % 5 == 1 {
            params.warp_params[2..].copy_from_slice(&[unit, 0, 0, unit]);
        }
        params.bit_depth = if ten_bit {
            BitDepth::Ten
        } else {
            BitDepth::Eight
        };
        if seed % 3 == 0 {
            params.first_x = next(3).abs();
            params.last_x = params.first_x + next(6).abs();
            params.last_y = (ref_h as i32 - 1).min(4 + next(3).abs());
        }
        if seed % 7 == 0 {
            params.last_x = ref_w as i32 + 9;
        }
        let Ok(prepared) = PreparedWarpPrediction::new(&params) else {
            continue;
        };
        checked += 1;
        let (width, height) = (
            1 + next(12).unsigned_abs() as usize,
            1 + next(12).unsigned_abs() as usize,
        );
        let (x, y, stride) = (
            next(20).unsigned_abs() as usize,
            next(20).unsigned_abs() as usize,
            width + 3,
        );
        let mut want = vec![77u16; stride * height];
        for ly in (0..height).step_by(8) {
            for lx in (0..width).step_by(8) {
                let sec = WarpPredictBlockParams {
                    block_x: (x + lx) as i32,
                    block_y: (y + ly) as i32,
                    ..params
                };
                let trace = reference_warp_8x8(&samples, ref_w, ref_h, &sec);
                for r in 0..8.min(height - ly) {
                    for c in 0..8.min(width - lx) {
                        want[(ly + r) * stride + lx + c] = trace[r * 8 + c];
                    }
                }
            }
        }
        let (block, span) = ([x, y, width, height], (height - 1) * stride + width);
        let got: Vec<u16> = if ten_bit {
            let mut got = vec![77u16; stride * height];
            prepared
                .predict_clipped_into(
                    &PlaneSlice::from_contiguous(&samples, ref_w, ref_h).unwrap(),
                    block,
                    &mut got[..span],
                    stride,
                )
                .unwrap();
            got
        } else {
            let bytes: Vec<u8> = samples.iter().map(|&s| s as u8).collect();
            let mut got = vec![77u8; stride * height];
            prepared
                .predict_clipped_into(
                    &PlaneSlice::from_contiguous(&bytes, ref_w, ref_h).unwrap(),
                    block,
                    &mut got[..span],
                    stride,
                )
                .unwrap();
            got.into_iter().map(u16::from).collect()
        };
        assert_eq!(got, want);
    }
    assert!(checked >= 100);
}

fn scalar_ext_warp_scaled<T: ReconSample>(
    reference: &PlaneSlice<'_, T>,
    params: &WarpPredictBlockParams,
    [x4, y4]: [i64; 2],
    [step_x, step_y]: [i64; 2],
    round1: u32,
) -> [i32; 16] {
    let phase = |s: i64| &EXT_WARPED_FILTERS[round2(s, EXT_WARP_ROUND_BITS) as usize];
    let fetch = |r: i64, c: i64| {
        reference.sample(
            r.clamp(i64::from(params.first_y), i64::from(params.last_y)) as usize,
            c.clamp(i64::from(params.first_x), i64::from(params.last_x)) as usize,
        )
    };
    let iy4 = y4 >> WARPEDMODEL_PREC_BITS;
    let inter_h =
        (((y4 + step_y * 3) >> WARPEDMODEL_PREC_BITS) - iy4 + EXT_WARP_TAPS as i64) as usize;
    let mut storage = [[0i32; 4]; MAX_EXT_WARP_INTERMEDIATE_ROWS];
    let horiz_cols: [i64; 4] =
        core::array::from_fn(|l| (x4 + step_x * l as i64) >> WARPEDMODEL_PREC_BITS);
    let horiz_taps: [&[i32; EXT_WARP_TAPS]; 4] =
        core::array::from_fn(|l| phase((x4 + step_x * l as i64) & 0xffff));
    for (k, row_out) in storage[..inter_h].iter_mut().enumerate() {
        for l in 0..4 {
            let sum: i32 = horiz_taps[l]
                .iter()
                .enumerate()
                .map(|(m, &t)| t * fetch(iy4 + k as i64 - 2, horiz_cols[l] - 2 + m as i64))
                .sum();
            row_out[l] = round2_i32(sum, INTER_ROUND0);
        }
    }
    let mut out = [0i32; 16];
    let round_add = 1i32 << (round1 - 1);
    for k in 0..4 {
        let sy = y4 + step_y * k as i64;
        let row = ((sy >> WARPEDMODEL_PREC_BITS) - iy4) as usize;
        let taps_y = phase(sy & 0xffff);
        let mut sums = [0i32; 4];
        for (src_row, &tap) in storage[row..row + EXT_WARP_TAPS].iter().zip(taps_y) {
            for l in 0..4 {
                sums[l] += tap * src_row[l];
            }
        }
        for l in 0..4 {
            out[k * 4 + l] = (sums[l] + round_add) >> round1;
        }
    }
    out
}

#[test]
fn scaled_extended_warp_matches_the_scalar_unit() {
    let (width, height) = (40usize, 36usize);
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as i64
    };
    let steps = [
        1i64 << 12,
        1 << 15,
        57_344,
        1 << 16,
        81_920,
        98_304,
        1 << 17,
    ];
    for case in 0..4000 {
        let depth = if case % 2 == 0 {
            BitDepth::Eight
        } else {
            BitDepth::Ten
        };
        let words: Vec<u16> = (0..width * height)
            .map(|i| {
                if case % 5 == 0 {
                    depth.max_sample()
                } else {
                    (next() as u16 ^ i as u16) & depth.max_sample()
                }
            })
            .collect();
        let bytes: Vec<u8> = words.iter().map(|&s| s as u8).collect();
        let mut params = default_params(0, 0, width as i32, height as i32);
        params.bit_depth = depth;
        if case % 7 == 0 {
            (params.first_x, params.last_x, params.first_y, params.last_y) = (5, 17, 3, 9);
        }
        let mut pos = |sz: usize| ((next() % (sz as i64 + 24) - 12) << 16) + (next() & 0xffff);
        let xy = [pos(width), pos(height)];
        let st = [
            steps[(next() % steps.len() as i64) as usize],
            steps[(next() % steps.len() as i64) as usize],
        ];
        let r1 = if case % 3 == 0 {
            INTER_ROUND1_COMPOUND
        } else {
            INTER_ROUND1_NON_COMPOUND
        };
        if depth == BitDepth::Eight {
            let v = PlaneSlice::from_contiguous(&bytes, width, height).unwrap();
            let got = splot_core::with_simd!(crate::test_backend(), simd => ext_warp_predict_scaled(simd, &v, &params, xy, st, r1)).unwrap();
            assert_eq!(got, scalar_ext_warp_scaled(&v, &params, xy, st, r1));
        } else {
            let v = PlaneSlice::from_contiguous(&words, width, height).unwrap();
            let got = splot_core::with_simd!(crate::test_backend(), simd => ext_warp_predict_scaled(simd, &v, &params, xy, st, r1)).unwrap();
            assert_eq!(got, scalar_ext_warp_scaled(&v, &params, xy, st, r1));
        }
    }
}
