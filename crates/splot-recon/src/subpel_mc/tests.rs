// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::error::ReconError;
use crate::wide_kernels::test_support::host_backends;
use subpel_predict_block_compound_average_fast_validated_strided_into_with as fast_avg;
use subpel_predict_block_compound_average_strided_into_with as avg_into;
use subpel_predict_block_compound_intermediate_into_with as comp_into;
use subpel_predict_block_strided_into_with as strided_into;

mod byte_lanes;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod byte_put;
mod refinemv_windows;

#[path = "../../tests/support/subpel_oracle.rs"]
mod oracle;
pub(crate) use oracle::blend_compound_average_weighted_sample;
pub(super) use oracle::{reference_subpel, reference_subpel_compound};

const FILTERS: [InterpolationFilter; 4] = [
    InterpolationFilter::EightTap,
    InterpolationFilter::EightTapSmooth,
    InterpolationFilter::EightTapSharp,
    InterpolationFilter::Bilinear,
];

pub(crate) fn blend_compound_average_weighted(
    pred0: &[i32],
    pred1: &[i32],
    bd: BitDepth,
    weight: i16,
) -> Result<Vec<u16>> {
    if pred0.len() != pred1.len() {
        return Err(ReconError::BufferLengthMismatch {
            expected: pred0.len(),
            actual: pred1.len(),
        });
    }
    Ok(pred0
        .iter()
        .zip(pred1)
        .map(|(&p0, &p1)| blend_compound_average_weighted_sample(p0, p1, bd, weight))
        .collect())
}

pub(crate) fn blend_compound_average_equal(
    pred0: &[i32],
    pred1: &[i32],
    bd: BitDepth,
) -> Result<Vec<u16>> {
    blend_compound_average_weighted(pred0, pred1, bd, 8)
}

pub(super) fn full_pel_params(
    interp: InterpolationFilter,
    bw: usize,
    bh: usize,
    rx: i32,
    ry: i32,
    rw: i32,
    rh: i32,
) -> SubpelPredictParams {
    SubpelPredictParams {
        interp,
        w: bw,
        h: bh,
        start_x: rx << SCALE_SUBPEL_BITS,
        start_y: ry << SCALE_SUBPEL_BITS,
        step_x: 1 << SCALE_SUBPEL_BITS,
        step_y: 1 << SCALE_SUBPEL_BITS,
        first_x: 0,
        first_y: 0,
        last_x: rw - 1,
        last_y: rh - 1,
        bit_depth: BitDepth::Eight,
    }
}

fn pred_block<T: ReconSample>(
    backend: SimdBackend,
    view: &PlaneSlice<'_, T>,
    prm: &SubpelPredictParams,
) -> Result<Vec<u16>> {
    validate_subpel_params(prm)?;
    let mut out = vec![0; prm.w * prm.h];
    strided_into(backend, view, prm, &mut out, prm.w)?;
    Ok(out)
}

fn pred_comp<T: ReconSample>(
    backend: SimdBackend,
    view: &PlaneSlice<'_, T>,
    prm: &SubpelPredictParams,
) -> Result<Vec<i32>> {
    validate_subpel_params(prm)?;
    let mut out = vec![0; prm.w * prm.h];
    comp_into(backend, view, prm, None, &mut out, prm.w)?;
    Ok(out)
}

fn lcg(state: &mut u64) -> u32 {
    crate::lcg_next(state) as u32
}

#[test]
fn subpel_tables_single_ref_and_scaled_match_scalar_oracle() {
    host_backends().for_each(check_tables_single_ref_and_scaled);
}

fn check_tables_single_ref_and_scaled(be: SimdBackend) {
    let half = [
        [0, 2, -14, 76, 76, -14, 2, 0],
        [0, -2, 14, 52, 52, 14, -2, 0],
        [-4, 12, -24, 80, 80, -24, 12, -4],
        [0, 0, 0, 64, 64, 0, 0, 0],
        [0, 0, -12, 76, 76, -12, 0, 0],
        [0, 0, 12, 52, 52, 12, 0, 0],
    ];
    for (idx, taps) in half.into_iter().enumerate() {
        assert_eq!(
            (SUBPEL_FILTERS[idx][0], SUBPEL_FILTERS[idx][8]),
            ([0, 0, 0, 128, 0, 0, 0, 0], taps)
        );
        assert!(
            SUBPEL_FILTERS[idx]
                .iter()
                .all(|ph| ph.iter().sum::<i32>() == 128 && ph.iter().all(|&tv| tv % 2 == 0))
        );
    }
    let widest = SUBPEL_FILTERS[EIGHTTAP_SHARP as usize][8];
    let ext = |idx: usize| u16::from(widest[idx % NUM_TAPS] > 0) * 1023;
    let (mut state, dims, steps) = (
        0x2b7e_1516_28ae_d2a6u64,
        [2usize, 4, 8, 16, 32, 64],
        [64i32, 512, 896, 1024, 1536, 2048],
    );
    let base = full_pel_params(FILTERS[0], 1, 1, 0, 0, 32, 32);
    let mut negative = false;
    for pat in 0..5usize {
        let s16: Vec<u16> = match pat {
            0 => vec![0; 1024],
            1 => vec![1023; 1024],
            2 => (0..1024).map(|i| ext(i % 32).min(ext(i / 32))).collect(),
            3 => (0..1024).map(|_| (lcg(&mut state) % 1024) as u16).collect(),
            _ => [0, 1023].into_iter().cycle().take(1024).collect(),
        };
        let s8: Vec<u8> = s16.iter().map(|&sv| (sv & 255) as u8).collect();
        let w8: Vec<u16> = s8.iter().map(|&sv| u16::from(sv)).collect();
        let (v16, v8) = (
            PlaneSlice::from_contiguous(&s16, 32, 32).unwrap(),
            PlaneSlice::from_contiguous(&s8, 32, 32).unwrap(),
        );
        for case in 0..72 {
            let bd = if case % 2 == 0 {
                BitDepth::Ten
            } else {
                BitDepth::Eight
            };
            let (sx, sy) = if case < 18 {
                (1024, 1024)
            } else {
                (steps[case % 6], steps[(case + 2) % 6])
            };
            let prm = SubpelPredictParams {
                interp: FILTERS[case % 4],
                w: if case < 36 {
                    dims[case % 6]
                } else {
                    [1, 3, 7, 15, 17, 65, 129][case % 7]
                },
                h: dims[(case / 3) % 6],
                start_x: (((lcg(&mut state) as i32 % 40) - 4) << 10)
                    + (((lcg(&mut state) % 16) as i32) << 6),
                start_y: (((lcg(&mut state) as i32 % 40) - 4) << 10)
                    + (((lcg(&mut state) % 16) as i32) << 6),
                step_x: sx,
                step_y: sy,
                bit_depth: bd,
                ..base
            };
            if bd == BitDepth::Eight {
                assert_eq!(
                    pred_block(be, &v8, &prm).unwrap(),
                    reference_subpel(&w8, 32, 32, &prm)
                );
                assert_eq!(
                    pred_comp(be, &v8, &prm).unwrap(),
                    reference_subpel_compound(&w8, 32, 32, &prm)
                );
            } else {
                assert_eq!(
                    pred_block(be, &v16, &prm).unwrap(),
                    reference_subpel(&s16, 32, 32, &prm)
                );
                assert_eq!(
                    pred_comp(be, &v16, &prm).unwrap(),
                    reference_subpel_compound(&s16, 32, 32, &prm)
                );
            }
        }
        for stride in [65, 96] {
            for (xy, rows) in [([512, 0], 3), ([0, 512], 4)] {
                let samples = &s8[..(rows - 1) * stride + 65];
                let view = PlaneSlice::from_strided(samples, stride, 65, rows).unwrap();
                let mut prm =
                    full_pel_params(InterpolationFilter::Bilinear, 64, 3, 0, 0, 65, rows as i32);
                [prm.start_x, prm.start_y] = xy;
                let mut out = [0u8; 64 * 3];
                strided_into(be, &view, &prm, &mut out, 64).unwrap();
                assert_eq!(
                    out.map(u16::from).as_slice(),
                    reference_subpel(&w8, stride, rows, &prm)
                );
            }
        }
        for (w, xy) in [
            (65, [512, 0]),
            (65, [0, 512]),
            (24, [256, 768]),
            (31, [512, 0]),
            (31, [0, 512]),
        ] {
            let mut prm = full_pel_params(InterpolationFilter::Bilinear, w, 3, 0, 0, 32, 32);
            [prm.start_x, prm.start_y] = xy;
            let mut out = vec![0u8; w * 3];
            strided_into(be, &v8, &prm, &mut out, w).unwrap();
            let expected = reference_subpel(&w8, 32, 32, &prm);
            assert!(out.into_iter().map(u16::from).eq(expected));
            prm.bit_depth = BitDepth::Ten;
            assert_eq!(
                pred_block(be, &v16, &prm).unwrap(),
                reference_subpel(&s16, 32, 32, &prm)
            );
        }
        let narrow = [2, 4].map(|w| [2, 4, 6, 8, 16, 34].map(|h| (w, h)));
        for (case, &(w, h)) in narrow.iter().flatten().enumerate() {
            let mut prm = full_pel_params(FILTERS[case % 4], w, h, 0, 0, 32, 32);
            [prm.start_x, prm.start_y] = [0; 2].map(|_| ((lcg(&mut state) % 640) as i32 - 64) << 6);
            for (pw, start_x) in [(32, prm.start_x), (4, 0)] {
                (prm.start_x, prm.bit_depth) = (start_x, BitDepth::Eight);
                let view = PlaneSlice::from_contiguous(&s8, pw, 1024 / pw).unwrap();
                let mut put = vec![0u8; (w + 1) * h];
                strided_into(be, &view, &prm, &mut put, w + 1).unwrap();
                let want = reference_subpel(&w8, pw, 1024 / pw, &prm);
                for (row, want) in put.chunks(w + 1).zip(want.chunks(w)) {
                    assert!(
                        row.iter().zip(want).all(|(&a, &b)| u16::from(a) == b),
                        "{w}x{h} pw{pw} {prm:?} {row:?} {want:?}"
                    );
                }
                prm.bit_depth = BitDepth::Ten;
                let view = PlaneSlice::from_contiguous(&s16, pw, 1024 / pw).unwrap();
                let want = reference_subpel(&s16, pw, 1024 / pw, &prm);
                assert_eq!(pred_block(be, &view, &prm).unwrap(), want);
                let want = reference_subpel_compound(&s16, pw, 1024 / pw, &prm);
                assert_eq!(pred_comp(be, &view, &prm).unwrap(), want, "{w}x{h} pw{pw}");
            }
        }
        for x in [-32, 64] {
            let mut prm = SubpelPredictParams {
                start_x: x << 10,
                start_y: 31 << 10,
                step_x: 512,
                w: 3,
                h: 2,
                ..base
            };
            assert_eq!(
                pred_block(be, &v8, &prm).unwrap(),
                reference_subpel(&w8, 32, 32, &prm)
            );
            prm.bit_depth = BitDepth::Ten;
            assert_eq!(
                pred_comp(be, &v16, &prm).unwrap(),
                reference_subpel_compound(&s16, 32, 32, &prm)
            );
        }
        for (w, h) in [(9, 1), (20, 3), (21, 5)] {
            let prm = SubpelPredictParams {
                interp: InterpolationFilter::EightTapSharp,
                w,
                h,
                start_x: (5 << 10) + 512,
                start_y: (6 << 10) + 512,
                ..base
            };
            let preds = reference_subpel_compound(&w8, 32, 32, &prm);
            assert_eq!(pred_comp(be, &v8, &prm).unwrap(), preds);
            negative |= preds.iter().any(|&pred| pred < 0);
        }
    }
    assert!(negative);
}

#[test]
fn strided_published_vertical_only_and_u8_paths_match_oracle() {
    host_backends().for_each(check_strided_published_and_u8_paths);
}

fn check_strided_published_and_u8_paths(be: SimdBackend) {
    let flat_s: Vec<u16> = (0..192).map(|i| (i * 73 % 1024) as u16).collect();
    let strided: Vec<u16> = (0..276)
        .map(|i| {
            if i % 23 < 16 {
                flat_s[(i / 23) * 16 + i % 23]
            } else {
                1023
            }
        })
        .collect();
    let sp = SubpelPredictParams {
        start_x: (-4 << 10) + 320,
        start_y: (10 << 10) + 960,
        bit_depth: BitDepth::Ten,
        ..full_pel_params(InterpolationFilter::EightTapSharp, 8, 8, 0, 0, 16, 12)
    };
    assert_eq!(
        pred_block(
            be,
            &PlaneSlice::from_strided(&strided, 23, 16, 12).unwrap(),
            &sp
        )
        .unwrap(),
        pred_block(
            be,
            &PlaneSlice::from_contiguous(&flat_s, 16, 12).unwrap(),
            &sp
        )
        .unwrap()
    );
    let pv = PlaneSlice::from_published_strided(&[1u16, 2, 3, 4, 5, 6], 3, 3, 4, 2).unwrap();
    assert_eq!(pv.row(3), &[4, 5, 6][..]);
    let p12: Vec<u16> = (0..32).map(|i| if i < 16 { 1 } else { 2 }).collect();
    let p12v = PlaneSlice::from_published_strided(&p12, 16, 16, 16, 2).unwrap();
    let p12p = full_pel_params(InterpolationFilter::Bilinear, 8, 4, 0, 8, 16, 16);
    assert_eq!(pred_block(be, &p12v, &p12p).unwrap(), vec![2; 32]);
    let u8s: Vec<u8> = (0usize..5760)
        .map(|i| {
            if (i / 80 * 5 + i % 80 * 3).is_multiple_of(7) {
                255
            } else {
                ((i * 73 + 11) & 255) as u8
            }
        })
        .collect();
    let wide: Vec<u16> = u8s.iter().map(|&sv| u16::from(sv)).collect();
    let uview = PlaneSlice::from_contiguous(&u8s, 80, 72).unwrap();
    let (ws, hs, mut clip) = (
        [1usize, 3, 4, 7, 8, 15, 16, 17, 32, 33],
        [1usize, 3, 5, 8],
        [false; 2],
    );
    let base = full_pel_params(FILTERS[0], 1, 1, 0, 0, 80, 72);
    for case in 0..48usize {
        let (bw, bh, sc) = (ws[case % ws.len()], hs[case % hs.len()], case % 2 == 1);
        let (bx, by) = ([-3, 7, 78][case % 3], [-2, 9, 70][(case / 3) % 3]);
        let (hp, vp) = if case % 4 == 0 {
            (0, (1 + case % 15) as i32)
        } else {
            ((case * 5 % 16) as i32, (case * 7 % 16) as i32)
        };
        let prm = SubpelPredictParams {
            interp: FILTERS[case % 4],
            w: bw,
            h: bh,
            start_x: (bx << 10) + (hp << 6),
            start_y: (by << 10) + (vp << 6),
            step_x: if sc { 896 } else { 1024 },
            step_y: if sc { 1152 } else { 1024 },
            ..base
        };
        let (st, oracle) = (bw + 5, reference_subpel(&wide, 80, 72, &prm));
        let (mut exp, mut act, mut comp) = (
            vec![u16::MAX; st * bh + 3],
            vec![0x5au8; st * bh + 3],
            vec![0i32; bw * bh],
        );
        strided_into(be, &uview, &prm, &mut exp, st).unwrap();
        strided_into(be, &uview, &prm, &mut act, st).unwrap();
        comp_into(be, &uview, &prm, None, &mut comp, bw).unwrap();
        assert_eq!(comp, reference_subpel_compound(&wide, 80, 72, &prm));
        for row in 0..bh {
            let er = &exp[row * st..row * st + bw];
            assert_eq!(er, &oracle[row * bw..(row + 1) * bw]);
            (clip[0], clip[1]) = (clip[0] || er.contains(&0), clip[1] || er.contains(&255));
            assert!(
                act[row * st..row * st + bw]
                    .iter()
                    .zip(er)
                    .all(|(&av, &ev)| u16::from(av) == ev)
            );
            assert!(
                act[row * st + bw..(row + 1) * st]
                    .iter()
                    .all(|&vv| vv == 0x5a)
            );
        }
    }
    assert_eq!(clip, [true; 2]);
}

#[test]
fn compound_and_validation_match_oracle() {
    host_backends().for_each(check_compound_and_validation);
}

fn check_compound_and_validation(be: SimdBackend) {
    let s16: Vec<u16> = (0..1152)
        .map(|i| ((i * 73 + (i / 48) * 29) % 1024) as u16)
        .collect();
    let s8: Vec<u8> = s16.iter().map(|&sv| (sv & 255) as u8).collect();
    let (v16, v8) = (
        PlaneSlice::from_contiguous(&s16, 48, 24).unwrap(),
        PlaneSlice::from_contiguous(&s8, 48, 24).unwrap(),
    );
    let p4 = full_pel_params(InterpolationFilter::EightTap, 4, 4, 2, 2, 48, 24);
    for bad in [
        SubpelPredictParams { w: 0, ..p4 },
        SubpelPredictParams { w: 257, ..p4 },
        SubpelPredictParams { step_y: -1, ..p4 },
        SubpelPredictParams {
            step_x: i32::MAX,
            ..p4
        },
    ] {
        assert!(pred_block(be, &v16, &bad).is_err());
    }
    assert!(strided_into(be, &v8, &p4, &mut [0u8; 32], 3).is_err());
    assert!(strided_into(be, &v8, &p4, &mut [0u8; 15], 4).is_err());
    assert!(subpel_predict_block_into_with(be, &v16, &p4, &mut [0u16; 15]).is_err());
    assert!(comp_into(be, &v16, &p4, None, &mut [0i32; 64], 3).is_err());
    assert!(
        PlaneSlice::from_contiguous(&s16[..15], 4, 4).is_err()
            && PlaneSlice::from_contiguous(&s16[..0], 0, 4).is_err()
    );
    assert!(blend_compound_average_equal(&[0], &[0, 1], BitDepth::Eight).is_err());
    for (bw, bh) in [
        (1, 1),
        (4, 4),
        (4, 2),
        (4, 6),
        (4, 16),
        (5, 7),
        (8, 8),
        (15, 2),
        (16, 4),
        (32, 3),
        (33, 1),
    ] {
        let (pred0, st): (Vec<i32>, usize) = (
            (0..bw * bh)
                .map(|i| (i as i32 * 397) % 8200 - 1100)
                .collect(),
            bw + 5,
        );
        let pred0_n: Vec<i16> = pred0.iter().map(|&pv| pv as i16).collect();
        let pred10_n: Vec<i16> = pred0
            .iter()
            .map(|&pv| (pv - COMPOUND_BIAS_10BIT) as i16)
            .collect();
        for (px, py, sx, stx, sty) in [
            (0, 0, 2, 1024, 1024),
            (5, 13, 2, 1024, 1024),
            (9, 5, -1, 896, 1152),
        ] {
            let prm = SubpelPredictParams {
                w: bw,
                h: bh,
                start_x: (sx << 10) + (px << 6),
                start_y: (2 << 10) + (py << 6),
                step_x: stx,
                step_y: sty,
                bit_depth: BitDepth::Ten,
                ..p4
            };
            let pred1 = reference_subpel_compound(&s16, 48, 24, &prm);
            let mut c10_n = vec![0i16; bw * bh];
            comp_into(be, &v16, &prm, None, &mut c10_n, bw).unwrap();
            assert!(
                c10_n
                    .iter()
                    .zip(&pred1)
                    .all(|(&n, &w)| i32::from(n) == w - COMPOUND_BIAS_10BIT)
            );
            let p8_bad = SubpelPredictParams {
                bit_depth: BitDepth::Eight,
                ..prm
            };
            assert!(comp_into(be, &v16, &p8_bad, None, &mut c10_n, bw).is_err());
            let p8 = SubpelPredictParams {
                bit_depth: BitDepth::Eight,
                ..prm
            };
            let pred1_8 = pred_comp(be, &v8, &p8).unwrap();
            for wt in [0i16, 8, 12, 16] {
                let want =
                    blend_compound_average_weighted(&pred0, &pred1, BitDepth::Ten, wt).unwrap();
                let want8 =
                    blend_compound_average_weighted(&pred0, &pred1_8, BitDepth::Eight, wt).unwrap();
                let (mut o16, mut o16n, mut o8a, mut o8n) = (
                    vec![u16::MAX; st * bh + 2],
                    vec![u16::MAX; st * bh + 2],
                    vec![u8::MAX; st * bh],
                    vec![u8::MAX; st * bh],
                );
                avg_into(be, &v16, &prm, &pred0, wt, None, &mut o16, st).unwrap();
                avg_into(be, &v16, &prm, &pred10_n, wt, None, &mut o16n, st).unwrap();
                avg_into(be, &v8, &p8, &pred0, wt, None, &mut o8a, st).unwrap();
                avg_into(be, &v8, &p8, &pred0_n, wt, None, &mut o8n, st).unwrap();
                for row in 0..bh {
                    assert_eq!(
                        &o16[row * st..row * st + bw],
                        &want[row * bw..(row + 1) * bw]
                    );
                    assert_eq!(
                        &o16n[row * st..row * st + bw],
                        &o16[row * st..row * st + bw]
                    );
                    assert!(
                        o16[row * st + bw..(row + 1) * st]
                            .iter()
                            .all(|&sv| sv == u16::MAX)
                    );
                    assert_eq!(o8a[row * st..row * st + bw], o8n[row * st..row * st + bw]);
                    assert!(
                        o8a[row * st..row * st + bw]
                            .iter()
                            .zip(&want8[row * bw..])
                            .all(|(&av, &bv)| u16::from(av) == bv)
                    );
                }
            }
        }
    }
    let p0 = SubpelPredictParams {
        bit_depth: BitDepth::Ten,
        start_x: (4 << 10) + 320,
        start_y: (4 << 10) + 704,
        ..full_pel_params(InterpolationFilter::EightTapSharp, 16, 8, 4, 4, 48, 24)
    };
    let p1 = SubpelPredictParams {
        interp: InterpolationFilter::EightTapSmooth,
        start_x: (6 << 10) + 832,
        start_y: (7 << 10) + 192,
        ..p0
    };
    let (p0b, p1b) = (
        SubpelPredictParams {
            bit_depth: BitDepth::Eight,
            ..p0
        },
        SubpelPredictParams {
            bit_depth: BitDepth::Eight,
            ..p1
        },
    );
    let (mut o16, mut o8) = (vec![1023u16; 152], vec![255u8; 152]);
    let w16 = blend_compound_average_weighted(
        &pred_comp(be, &v16, &p0).unwrap(),
        &pred_comp(be, &v16, &p1).unwrap(),
        BitDepth::Ten,
        12,
    )
    .unwrap();
    let w8 = blend_compound_average_weighted(
        &pred_comp(be, &v8, &p0b).unwrap(),
        &pred_comp(be, &v8, &p1b).unwrap(),
        BitDepth::Eight,
        12,
    )
    .unwrap();
    assert!(fast_avg(be, &v16, &p0, &v16, &p1, 12, &mut o16, 19).unwrap());
    assert!(fast_avg(be, &v8, &p0b, &v8, &p1b, 12, &mut o8, 19).unwrap());
    for row in 0..8 {
        assert_eq!(&o16[row * 19..row * 19 + 16], &w16[row * 16..row * 16 + 16]);
        assert!(
            o8[row * 19..row * 19 + 16]
                .iter()
                .map(|&vv| u16::from(vv))
                .eq(w8[row * 16..row * 16 + 16].iter().copied())
        );
    }
    let bad = SubpelPredictParams { step_x: 1100, ..p0 };
    assert_eq!(
        fast_avg(be, &v16, &p0, &v16, &bad, 8, &mut o16, 19),
        Ok(false)
    );
}
