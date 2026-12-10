// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::error::ReconError;
use crate::math::round2_i32;

mod byte_lanes;
#[cfg(target_arch = "aarch64")]
mod byte_put;
mod refinemv_windows;

pub(crate) fn blend_compound_average_weighted_sample(
    pred0: i32,
    pred1: i32,
    bit_depth: BitDepth,
    cwp_weight: i16,
) -> u16 {
    let f = i32::from(cwp_weight);
    let post_round = 14 - (INTER_ROUND0 + INTER_ROUND1_COMPOUND);
    round2_i32(f * pred0 + (16 - f) * pred1, 4 + post_round)
        .clamp(0, i32::from(bit_depth.max_sample())) as u16
}

pub(crate) fn blend_compound_average_weighted(
    pred0: &[i32],
    pred1: &[i32],
    bit_depth: BitDepth,
    cwp_weight: i16,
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
        .map(|(&l, &r)| blend_compound_average_weighted_sample(l, r, bit_depth, cwp_weight))
        .collect())
}

pub(crate) fn blend_compound_average_equal(
    pred0: &[i32],
    pred1: &[i32],
    bit_depth: BitDepth,
) -> Result<Vec<u16>> {
    blend_compound_average_weighted(pred0, pred1, bit_depth, 8)
}

pub(super) fn full_pel_params(
    interp: InterpolationFilter,
    w: usize,
    h: usize,
    rx: i32,
    ry: i32,
    ref_w: i32,
    ref_h: i32,
) -> SubpelPredictParams {
    SubpelPredictParams {
        interp,
        w,
        h,
        start_x: rx << SCALE_SUBPEL_BITS,
        start_y: ry << SCALE_SUBPEL_BITS,
        step_x: 1 << SCALE_SUBPEL_BITS,
        step_y: 1 << SCALE_SUBPEL_BITS,
        first_x: 0,
        first_y: 0,
        last_x: ref_w - 1,
        last_y: ref_h - 1,
        bit_depth: BitDepth::Eight,
    }
}

fn reference_subpel_values(
    samples: &[u16],
    ref_w: usize,
    ref_h: usize,
    p: &SubpelPredictParams,
    inter_round1: u32,
) -> Vec<i64> {
    let inter_h = ((((p.h as i64 - 1) * i64::from(p.step_y) + 1023) >> 10) + 8) as usize;
    let round2 = |v: i64, n: u32| if n == 0 { v } else { (v + (1 << (n - 1))) >> n };
    let fetch = |r: i32, c: i32| {
        i64::from(
            samples[r.clamp(0, ref_h as i32 - 1) as usize * ref_w
                + c.clamp(0, ref_w as i32 - 1) as usize],
        )
    };
    let (hf, vf) = (
        p.interp.pass_index(p.w as u32) as usize,
        p.interp.pass_index(p.h as u32) as usize,
    );
    let mut inter = vec![0i64; inter_h * p.w];
    for r in 0..inter_h {
        let rr = ((p.start_y >> 10) + r as i32 - 3).clamp(p.first_y, p.last_y);
        for c in 0..p.w {
            let pos = p.start_x + p.step_x * c as i32;
            let taps = &SUBPEL_FILTERS[hf][((pos >> 6) & 15) as usize];
            let s: i64 = (0..8)
                .map(|t| {
                    i64::from(taps[t])
                        * fetch(rr, ((pos >> 10) + t as i32 - 3).clamp(p.first_x, p.last_x))
                })
                .sum();
            inter[r * p.w + c] = round2(s, 3);
        }
    }
    let mut out = vec![0i64; p.w * p.h];
    for r in 0..p.h {
        let pos = (p.start_y & 1023) + p.step_y * r as i32;
        let taps = &SUBPEL_FILTERS[vf][((pos >> 6) & 15) as usize];
        let base_r = (pos >> 10) as usize;
        for c in 0..p.w {
            let s: i64 = (0..8)
                .map(|t| i64::from(taps[t]) * inter[(base_r + t) * p.w + c])
                .sum();
            out[r * p.w + c] = round2(s, inter_round1);
        }
    }
    out
}

pub(super) fn reference_subpel(
    s: &[u16],
    rw: usize,
    rh: usize,
    p: &SubpelPredictParams,
) -> Vec<u16> {
    let max = i64::from(p.bit_depth.max_sample());
    reference_subpel_values(s, rw, rh, p, INTER_ROUND1_NON_COMPOUND)
        .into_iter()
        .map(|v| v.clamp(0, max) as u16)
        .collect()
}

pub(super) fn reference_subpel_compound(
    s: &[u16],
    rw: usize,
    rh: usize,
    p: &SubpelPredictParams,
) -> Vec<i32> {
    reference_subpel_values(s, rw, rh, p, INTER_ROUND1_COMPOUND)
        .into_iter()
        .map(|v| v as i32)
        .collect()
}

fn lcg(state: &mut u64) -> u32 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    (*state >> 33) as u32
}

const FILTERS: [InterpolationFilter; 4] = [
    InterpolationFilter::EightTap,
    InterpolationFilter::EightTapSmooth,
    InterpolationFilter::EightTapSharp,
    InterpolationFilter::Bilinear,
];

#[test]
fn subpel_tables_single_ref_and_scaled_match_scalar_oracle() {
    assert_eq!(SUBPEL_FILTERS.len(), 6);
    for f in &SUBPEL_FILTERS {
        assert_eq!(f[0], [0, 0, 0, 128, 0, 0, 0, 0]);
        for p in f {
            assert_eq!(p.iter().sum::<i32>(), 128);
            assert!(p.iter().all(|&t| t % 2 == 0));
        }
    }
    assert_eq!(SUBPEL_FILTERS[0][8], [0, 2, -14, 76, 76, -14, 2, 0]);
    assert_eq!(SUBPEL_FILTERS[1][8], [0, -2, 14, 52, 52, 14, -2, 0]);
    assert_eq!(SUBPEL_FILTERS[2][8], [-4, 12, -24, 80, 80, -24, 12, -4]);
    assert_eq!(SUBPEL_FILTERS[3][8], [0, 0, 0, 64, 64, 0, 0, 0]);
    assert_eq!(SUBPEL_FILTERS[4][8], [0, 0, -12, 76, 76, -12, 0, 0]);
    assert_eq!(SUBPEL_FILTERS[5][8], [0, 0, 12, 52, 52, 12, 0, 0]);

    let big = vec![1200u16; 16 * 8];
    let vbig = PlaneSlice::from_contiguous(&big, 16, 8).unwrap();
    let mut out = [u16::MAX; 32];
    let pc = SubpelPredictParams {
        bit_depth: BitDepth::Ten,
        ..full_pel_params(InterpolationFilter::EightTap, 10, 3, 2, 1, 16, 8)
    };
    subpel_predict_block_into(&vbig, &pc, &mut out).unwrap();
    assert_eq!(
        (&out[..30], &out[30..]),
        (&[1023; 30][..], &[u16::MAX; 2][..])
    );

    let flat = vec![100u16; 144];
    let vflat = PlaneSlice::from_contiguous(&flat, 12, 12).unwrap();
    let pf = SubpelPredictParams {
        start_x: (3 << 10) + (8 << 6),
        start_y: (3 << 10) + (8 << 6),
        ..full_pel_params(InterpolationFilter::EightTapSharp, 4, 4, 3, 3, 12, 12)
    };
    assert!(
        subpel_predict_block(&vflat, &pf)
            .unwrap()
            .iter()
            .all(|&s| s == 100)
    );

    let bsamples: Vec<u16> = (0..1024)
        .map(|i| ((i * 37 + i / 32 * 19) % 1024) as u16)
        .collect();
    let bview = PlaneSlice::from_contiguous(&bsamples, 32, 32).unwrap();
    for (hp, vp) in [(8, 0), (0, 8), (8, 8), (3, 13), (15, 1)] {
        for (x0, y0) in [
            (-2, 4),
            (18, 4),
            (4, -2),
            (4, 18),
            (-1, -1),
            (4, 4),
            (16, 16),
        ] {
            let p = SubpelPredictParams {
                interp: InterpolationFilter::Bilinear,
                w: 16,
                h: 16,
                start_x: (x0 << 10) + (hp << 6),
                start_y: (y0 << 10) + (vp << 6),
                step_x: 1024,
                step_y: 1024,
                first_x: x0 + 1,
                first_y: y0 + 1,
                last_x: x0 + 15,
                last_y: y0 + 15,
                bit_depth: BitDepth::Ten,
            };
            let mut got = vec![0; 256];
            subpel_predict_block_into(&bview, &p, &mut got).unwrap();
            assert_eq!(got, reference_subpel(&bsamples, 32, 32, &p));
        }
    }

    let widest = SUBPEL_FILTERS[EIGHTTAP_SHARP as usize][8];
    let extreme = |i: usize| u16::from(widest[i % NUM_TAPS] > 0) * 1023;
    for samples in [
        (0..576).map(|i| extreme(i % 24)).collect::<Vec<_>>(),
        (0..576)
            .map(|i| extreme(i % 24).min(extreme(i / 24)))
            .collect(),
    ] {
        let view = PlaneSlice::from_contiguous(&samples, 24, 24).unwrap();
        for px in 0..16i32 {
            for py in 0..16i32 {
                let p = SubpelPredictParams {
                    start_x: (4 << 10) + (px << 6),
                    start_y: (4 << 10) + (py << 6),
                    bit_depth: BitDepth::Ten,
                    ..full_pel_params(InterpolationFilter::EightTapSharp, 16, 16, 4, 4, 24, 24)
                };
                assert_eq!(
                    subpel_predict_block(&view, &p).unwrap(),
                    reference_subpel(&samples, 24, 24, &p)
                );
                assert_eq!(
                    subpel_predict_block_compound_intermediate(&view, &p).unwrap(),
                    reference_subpel_compound(&samples, 24, 24, &p)
                );
            }
        }
    }

    let mut state = 0x2b7e_1516_28ae_d2a6u64;
    let (dims, steps) = (
        [2usize, 4, 8, 16, 32, 64],
        [64i32, 512, 896, 1024, 1280, 1536, 2048],
    );
    for case in 0..2400 {
        let bd = if case % 2 == 0 {
            BitDepth::Ten
        } else {
            BitDepth::Eight
        };
        let samples: Vec<u16> = (0..1024)
            .map(|_| (lcg(&mut state) % (u32::from(bd.max_sample()) + 1)) as u16)
            .collect();
        let bytes: Vec<u8> = samples.iter().map(|&s| s as u8).collect();
        let (w, h) = (
            dims[(lcg(&mut state) % 6) as usize],
            dims[(lcg(&mut state) % 6) as usize],
        );
        let interp = FILTERS[(lcg(&mut state) % 4) as usize];
        let (sx, sy) = if case < 800 {
            (1024, 1024)
        } else {
            (
                steps[(lcg(&mut state) % 7) as usize],
                steps[(lcg(&mut state) % 7) as usize],
            )
        };
        let (bx, by) = (
            (lcg(&mut state) as i32 % 40) - 4,
            (lcg(&mut state) as i32 % 40) - 4,
        );
        let p = SubpelPredictParams {
            interp,
            w,
            h,
            start_x: (bx << 10) + (((lcg(&mut state) % 16) as i32) << 6),
            start_y: (by << 10) + (((lcg(&mut state) % 16) as i32) << 6),
            step_x: sx,
            step_y: sy,
            first_x: 0,
            first_y: 0,
            last_x: 31,
            last_y: 31,
            bit_depth: bd,
        };
        let got = if bd == BitDepth::Eight {
            subpel_predict_block(&PlaneSlice::from_contiguous(&bytes, 32, 32).unwrap(), &p).unwrap()
        } else {
            subpel_predict_block(&PlaneSlice::from_contiguous(&samples, 32, 32).unwrap(), &p)
                .unwrap()
        };
        assert_eq!(got, reference_subpel(&samples, 32, 32, &p));
    }
}

#[test]
fn strided_published_vertical_only_and_u8_paths_match_oracle() {
    let mut state = 0x1357_9bdf_2468_ace0u64;
    let (rw, rh, stride) = (16usize, 12usize, 23usize);
    let flat_s: Vec<u16> = (0..rw * rh)
        .map(|_| (lcg(&mut state) % 1024) as u16)
        .collect();
    let mut strided = vec![1023u16; stride * (rh - 1) + rw];
    for r in 0..rh {
        // splot-copy-ok: test fixture construction only
        strided[r * stride..r * stride + rw].copy_from_slice(&flat_s[r * rw..(r + 1) * rw]);
    }
    let (flat, view) = (
        PlaneSlice::from_contiguous(&flat_s, rw, rh).unwrap(),
        PlaneSlice::from_strided(&strided, stride, rw, rh).unwrap(),
    );
    for (bx, by, ph) in [(-4i32, -4i32, 5i32), (3, 2, 0), (10, 6, 9), (14, 10, 15)] {
        let p = SubpelPredictParams {
            start_x: (bx << 10) + (ph << 6),
            start_y: (by << 10) + (ph << 6),
            bit_depth: BitDepth::Ten,
            ..full_pel_params(
                InterpolationFilter::EightTapSharp,
                8,
                8,
                0,
                0,
                rw as i32,
                rh as i32,
            )
        };
        assert_eq!(
            subpel_predict_block(&view, &p).unwrap(),
            subpel_predict_block(&flat, &p).unwrap()
        );
    }
    let pv = PlaneSlice::from_published_strided(&[1u16, 2, 3, 4, 5, 6], 3, 3, 4, 2).unwrap();
    assert_eq!((pv.sample(3, 2), pv.row(3)), (6, &[4, 5, 6][..]));
    let mut p12 = vec![1u16; 32];
    p12[16..].fill(2);
    assert_eq!(
        subpel_predict_block(
            &PlaneSlice::from_published_strided(&p12, 16, 16, 16, 2).unwrap(),
            &full_pel_params(InterpolationFilter::Bilinear, 8, 4, 0, 8, 16, 16)
        )
        .unwrap(),
        vec![2; 32]
    );

    let (uw, uh) = (80usize, 72usize);
    let u8s: Vec<u8> = (0..uw * uh)
        .map(|i| {
            if (i / uw * 5 + i % uw * 3).is_multiple_of(7) {
                255
            } else {
                ((i / uw * 41 + i % uw * 73 + i * 11) & 255) as u8
            }
        })
        .collect();
    let wide: Vec<u16> = u8s.iter().map(|&s| u16::from(s)).collect();
    let uview = PlaneSlice::from_contiguous(&u8s, uw, uh).unwrap();
    let (widths, heights) = (
        [1usize, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 32, 33],
        [1usize, 3, 5, 7, 9],
    );
    let mut saw_clip = [false; 2];
    for (fi, interp) in FILTERS.into_iter().enumerate() {
        for scaled in [false, true] {
            for hp in 0..16i32 {
                for vp in 0..16i32 {
                    let case =
                        fi * 512 + usize::from(scaled) * 256 + hp as usize * 16 + vp as usize;
                    let fixed = case % 5 == 4;
                    let (w, h) = if fixed {
                        (16, 16)
                    } else {
                        (
                            widths[case % widths.len()],
                            heights[(case / widths.len()) % heights.len()],
                        )
                    };
                    let (bx, by) = if fixed {
                        (7, 9)
                    } else {
                        ([-3, 7, 78][case % 3], [-2, 9, 70][(case / 3) % 3])
                    };
                    let (fx, lx, fy, ly) = if fixed {
                        (bx + 1, bx + 15, by + 1, by + 15)
                    } else if case % 5 == 3 {
                        (
                            (bx - 1).clamp(0, 79),
                            (bx + w as i32 + 1).clamp(0, 79),
                            (by - 1).clamp(0, 71),
                            (by + h as i32 + 1).clamp(0, 71),
                        )
                    } else {
                        (0, 79, 0, 71)
                    };
                    let p = SubpelPredictParams {
                        interp,
                        w,
                        h,
                        start_x: (bx << 10) + (hp << 6),
                        start_y: (by << 10) + (vp << 6),
                        step_x: if scaled { 896 } else { 1024 },
                        step_y: if scaled { 1152 } else { 1024 },
                        first_x: fx,
                        first_y: fy,
                        last_x: lx,
                        last_y: ly,
                        bit_depth: BitDepth::Eight,
                    };
                    let (st, oracle) = (w + 5, reference_subpel(&wide, uw, uh, &p));
                    let (mut exp, mut comp) = (vec![u16::MAX; st * h + 3], vec![0i32; w * h]);
                    subpel_predict_block_strided_into(&uview, &p, &mut exp, st).unwrap();
                    subpel_predict_block_compound_intermediate_into(&uview, &p, None, &mut comp, w)
                        .unwrap();
                    assert_eq!(comp, reference_subpel_compound(&wide, uw, uh, &p));
                    let mut act: Vec<u8> = (0..exp.len())
                        .map(|i| (i as u8).wrapping_mul(37).wrapping_add(0x5a))
                        .collect();
                    let before = act.clone();
                    subpel_predict_block_strided_into(&uview, &p, &mut act, st).unwrap();
                    for r in 0..h {
                        let er = &exp[r * st..r * st + w];
                        assert_eq!(er, &oracle[r * w..(r + 1) * w]);
                        saw_clip[0] |= er.contains(&0);
                        saw_clip[1] |= er.contains(&255);
                        assert!(
                            act[r * st..r * st + w]
                                .iter()
                                .zip(er)
                                .all(|(&a, &e)| u16::from(a) == e)
                        );
                        assert_eq!(
                            &act[r * st + w..(r + 1) * st],
                            &before[r * st + w..(r + 1) * st]
                        );
                    }
                    assert_eq!(&act[st * h..], &before[st * h..]);
                }
            }
        }
    }
    assert_eq!(saw_clip, [true; 2]);

    let (vw, vh) = (160usize, 96usize);
    let eight: Vec<u16> = (0..vw * vh)
        .map(|_| (lcg(&mut state) % 256) as u16)
        .collect();
    let ten: Vec<u16> = (0..vw * vh)
        .map(|_| (lcg(&mut state) % 1024) as u16)
        .collect();
    let mut case = 0usize;
    for w in [2usize, 3, 4, 5, 8, 9, 16, 17, 32, 64, 128] {
        for h in [2usize, 4, 5, 8, 16, 32, 64] {
            let bot = (vh - h) as i32;
            for by in [-2, 0, 3, bot / 2, bot - 4, bot] {
                for pad in [0i32, 4, 3] {
                    case += 1;
                    let (bd, s) = if case.is_multiple_of(2) {
                        (BitDepth::Eight, &eight)
                    } else {
                        (BitDepth::Ten, &ten)
                    };
                    let (fy, ly) = if pad == 0 {
                        (0, vh as i32 - 1)
                    } else {
                        (
                            (by - pad + 1).clamp(0, vh as i32 - 1),
                            (by + h as i32 + pad - 1).clamp(0, vh as i32 - 1),
                        )
                    };
                    let p = SubpelPredictParams {
                        interp: FILTERS[case % 4],
                        w,
                        h,
                        start_x: 8 << 10,
                        start_y: (by << 10) + ((1 + (case % 15) as i32) << 6),
                        step_x: 1024,
                        step_y: 1024,
                        first_x: 0,
                        first_y: fy,
                        last_x: vw as i32 - 1,
                        last_y: ly,
                        bit_depth: bd,
                    };
                    assert_eq!(
                        subpel_predict_block(&PlaneSlice::from_contiguous(s, vw, vh).unwrap(), &p)
                            .unwrap(),
                        reference_subpel(s, vw, vh, &p)
                    );
                }
            }
        }
    }
}

#[test]
fn compound_and_validation_match_oracle() {
    let u8v = PlaneSlice::from_contiguous(&[91u8; 1024], 32, 32).unwrap();
    let u16s = vec![80u16; 256];
    let u16v = PlaneSlice::from_contiguous(&u16s, 16, 16).unwrap();
    let valid = full_pel_params(InterpolationFilter::EightTap, 17, 3, 2, 2, 32, 32);
    let mut o8 = vec![0xa5u8; 128];
    assert!(matches!(
        subpel_predict_block_strided_into(&u8v, &SubpelPredictParams { w: 0, ..valid }, &mut o8, 0),
        Err(ReconError::ZeroDimension { .. })
    ));
    assert!(matches!(
        subpel_predict_block_strided_into(&u8v, &valid, &mut o8, valid.w - 1),
        Err(ReconError::StrideTooSmall { .. })
    ));
    assert!(matches!(
        subpel_predict_block_strided_into(&u8v, &valid, &mut o8[..49], valid.w + 5),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
    assert!(o8.iter().all(|&s| s == 0xa5));
    let p4 = full_pel_params(InterpolationFilter::EightTap, 4, 4, 2, 2, 16, 16);
    assert!(matches!(
        subpel_predict_block_into(&u16v, &p4, &mut [u16::MAX; 15]),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
    assert!(matches!(
        subpel_predict_block_compound_intermediate_into(&u16v, &p4, None, &mut [-1i32; 64], 3),
        Err(ReconError::StrideTooSmall { .. })
    ));
    assert!(matches!(
        subpel_predict_block_compound_intermediate_into(&u16v, &p4, None, &mut [-1i32; 24], 7),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
    for bad in [
        SubpelPredictParams { w: 0, ..p4 },
        SubpelPredictParams { w: 257, ..p4 },
        SubpelPredictParams { step_y: -1, ..p4 },
        SubpelPredictParams {
            step_y: i32::MAX,
            ..p4
        },
        SubpelPredictParams {
            step_x: i32::MAX,
            ..p4
        },
    ] {
        assert!(subpel_predict_block(&u16v, &bad).is_err());
    }
    assert!(matches!(
        PlaneSlice::from_contiguous(&u16s[..15], 4, 4),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
    assert!(matches!(
        PlaneSlice::from_contiguous(&u16s[..0], 0, 4),
        Err(ReconError::ZeroDimension { .. })
    ));
    assert!(matches!(
        blend_compound_average_equal(&[0], &[0, 1], BitDepth::Eight),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
    let f256: Vec<u16> = (0..65536).map(|i| (i % 251) as u16).collect();
    assert_eq!(
        subpel_predict_block(
            &PlaneSlice::from_contiguous(&f256, 256, 256).unwrap(),
            &full_pel_params(InterpolationFilter::EightTap, 256, 256, 0, 0, 256, 256)
        )
        .unwrap(),
        f256
    );

    let (rw, rh) = (48usize, 24usize);
    let s16: Vec<u16> = (0..rw * rh)
        .map(|i| ((i * 73 + (i / rw) * 29) % 1024) as u16)
        .collect();
    let s8: Vec<u8> = s16.iter().map(|&s| (s & 255) as u8).collect();
    let (v16, v8) = (
        PlaneSlice::from_contiguous(&s16, rw, rh).unwrap(),
        PlaneSlice::from_contiguous(&s8, rw, rh).unwrap(),
    );
    let flat = vec![255u16; 64];
    let inter = subpel_predict_block_compound_intermediate(
        &PlaneSlice::from_contiguous(&flat, 8, 8).unwrap(),
        &full_pel_params(InterpolationFilter::EightTap, 4, 4, 2, 2, 8, 8),
    )
    .unwrap();
    assert!(inter.iter().all(|&s| s == 255 * 16));
    assert!(
        blend_compound_average_equal(&inter, &inter, BitDepth::Eight)
            .unwrap()
            .iter()
            .all(|&s| s == 255)
    );
    for (slen, ph) in [(4096usize, (0, 0)), (1, (5, 11))] {
        let p = SubpelPredictParams {
            start_x: (3 << 10) + (ph.0 << 6),
            start_y: (4 << 10) + (ph.1 << 6),
            ..full_pel_params(
                InterpolationFilter::EightTap,
                4,
                4,
                3,
                4,
                rw as i32,
                rh as i32,
            )
        };
        let (want, mut scr, mut out) = (
            reference_subpel_compound(&s16, rw, rh, &p),
            vec![0i16; slen],
            vec![i32::MIN; 30],
        );
        subpel_predict_block_compound_intermediate_into(&v16, &p, Some(&mut scr), &mut out, 7)
            .unwrap();
        for r in 0..4 {
            assert_eq!(&out[r * 7..r * 7 + 4], &want[r * 4..r * 4 + 4]);
            assert!(out[r * 7 + 4..(r + 1) * 7].iter().all(|&s| s == i32::MIN));
        }
    }
    for (w, h) in [
        (1, 1),
        (2, 2),
        (3, 3),
        (4, 4),
        (5, 7),
        (7, 5),
        (8, 8),
        (9, 3),
        (12, 5),
        (15, 2),
        (16, 4),
        (17, 6),
        (23, 3),
        (31, 2),
        (32, 3),
        (33, 1),
    ] {
        let pred0: Vec<i32> = (0..w * h)
            .map(|i| ((i * 97) % 4001) as i32 * 48 - 96_000)
            .collect();
        let stride = w + 5;
        for (px, py, sx, stx, sty) in [
            (0, 0, 2, 1024, 1024),
            (0, 8, -2, 1024, 1024),
            (11, 0, -2, 1024, 1024),
            (5, 13, 2, 1024, 1024),
            (9, 5, -1, 896, 1152),
        ] {
            let p = SubpelPredictParams {
                interp: InterpolationFilter::EightTap,
                w,
                h,
                start_x: (sx << 10) + (px << 6),
                start_y: (2 << 10) + (py << 6),
                step_x: stx,
                step_y: sty,
                first_x: 0,
                first_y: 0,
                last_x: rw as i32 - 1,
                last_y: rh as i32 - 1,
                bit_depth: BitDepth::Ten,
            };
            let pred1 = reference_subpel_compound(&s16, rw, rh, &p);
            for weight in [0i16, 7, 8, 12, 16] {
                for bd in [BitDepth::Eight, BitDepth::Ten] {
                    let pd = SubpelPredictParams { bit_depth: bd, ..p };
                    let want = blend_compound_average_weighted(&pred0, &pred1, bd, weight).unwrap();
                    let mut out = vec![u16::MAX; stride * h + 2];
                    subpel_predict_block_compound_average_strided_into_with(
                        crate::test_backend(),
                        &v16,
                        &pd,
                        &pred0,
                        weight,
                        None,
                        &mut out,
                        stride,
                    )
                    .unwrap();
                    for r in 0..h {
                        assert_eq!(&out[r * stride..r * stride + w], &want[r * w..(r + 1) * w]);
                        assert!(
                            out[r * stride + w..(r + 1) * stride]
                                .iter()
                                .all(|&s| s == u16::MAX)
                        );
                    }
                    if bd == BitDepth::Eight {
                        let pred0_8: Vec<i32> =
                            (0..w * h).map(|i| (i as i32 * 397) % 8200 - 1100).collect();
                        let pred0_n: Vec<i16> = pred0_8.iter().map(|&v| v as i16).collect();
                        let pred1_8 = subpel_predict_block_compound_intermediate(&v8, &pd).unwrap();
                        let (mut ni, mut o8, mut o8n) = (
                            vec![i16::MIN; stride * h],
                            vec![u8::MAX; stride * h],
                            vec![u8::MAX; stride * h],
                        );
                        subpel_predict_block_compound_intermediate_into(
                            &v8, &pd, None, &mut ni, stride,
                        )
                        .unwrap();
                        let want8 = blend_compound_average_weighted(&pred0_8, &pred1_8, bd, weight)
                            .unwrap();
                        subpel_predict_block_compound_average_strided_into_with(
                            crate::test_backend(),
                            &v8,
                            &pd,
                            &pred0_8,
                            weight,
                            None,
                            &mut o8,
                            stride,
                        )
                        .unwrap();
                        subpel_predict_block_compound_average_strided_into_with(
                            crate::test_backend(),
                            &v8,
                            &pd,
                            &pred0_n,
                            weight,
                            None,
                            &mut o8n,
                            stride,
                        )
                        .unwrap();
                        for r in 0..h {
                            assert!(
                                ni[r * stride..r * stride + w]
                                    .iter()
                                    .map(|&v| i32::from(v))
                                    .eq(pred1_8[r * w..(r + 1) * w].iter().copied())
                            );
                            assert_eq!(
                                o8[r * stride..r * stride + w],
                                o8n[r * stride..r * stride + w]
                            );
                            assert!(
                                o8[r * stride..r * stride + w]
                                    .iter()
                                    .zip(&want8[r * w..])
                                    .all(|(&a, &b)| u16::from(a) == b)
                            );
                        }
                    }
                }
            }
        }
    }

    let f0: Vec<u16> = (0..768).map(|i| ((i * 17 + 3) % 1024) as u16).collect();
    let f1: Vec<u16> = (0..768).map(|i| ((i * 29 + 11) % 1024) as u16).collect();
    let (b0, b1): (Vec<u8>, Vec<u8>) = (
        f0.iter().map(|&v| (v & 255) as u8).collect(),
        f1.iter().map(|&v| (v & 255) as u8).collect(),
    );
    check_fast(&f0, &f1, BitDepth::Ten);
    check_fast(&b0, &b1, BitDepth::Eight);
    let mut big_out = [0u16; 9];
    let pbig = SubpelPredictParams {
        bit_depth: BitDepth::Ten,
        ..full_pel_params(InterpolationFilter::EightTapSharp, 9, 1, 0, 0, 9, 1)
    };
    let vbig = PlaneSlice::from_contiguous(&[40_000u16; 9], 9, 1).unwrap();
    assert!(
        subpel_predict_block_compound_average_fast_validated_strided_into(
            &vbig,
            &pbig,
            &vbig,
            &pbig,
            8,
            &mut big_out,
            9
        )
        .unwrap()
    );
    assert!(big_out.iter().all(|&s| s <= 1023));
    let (vf0, vf1) = (
        PlaneSlice::from_contiguous(&f0, 32, 24).unwrap(),
        PlaneSlice::from_contiguous(&f1, 32, 24).unwrap(),
    );
    let base = SubpelPredictParams {
        bit_depth: BitDepth::Ten,
        ..full_pel_params(InterpolationFilter::EightTapSharp, 16, 8, 6, 5, 32, 24)
    };
    for other in [
        SubpelPredictParams {
            step_x: 1100,
            ..base
        },
        SubpelPredictParams { w: 8, ..base },
    ] {
        let mut out = vec![u16::MAX; 128];
        assert_eq!(
            subpel_predict_block_compound_average_fast_validated_strided_into(
                &vf0, &base, &vf1, &other, 8, &mut out, 16
            ),
            Ok(false)
        );
        assert!(out.iter().all(|&s| s == u16::MAX));
    }
}

fn check_fast<T: ReconSample>(s0: &[T], s1: &[T], bd: BitDepth) {
    let (v0, v1) = (
        PlaneSlice::from_contiguous(s0, 32, 24).unwrap(),
        PlaneSlice::from_contiguous(s1, 32, 24).unwrap(),
    );
    for (w, h) in [
        (4, 4),
        (8, 8),
        (4, 8),
        (8, 4),
        (16, 4),
        (4, 16),
        (16, 2),
        (8, 2),
        (12, 4),
        (16, 8),
    ] {
        for ((px0, py0), (px1, py1)) in [((0, 0), (0, 0)), ((5, 0), (0, 9)), ((5, 11), (13, 3))] {
            for (sx, clip) in [
                (4i32, [0, 0, 31, 23]),
                (-6, [5, 3, 11, 10]),
                (24, [-4, -4, 30, 30]),
            ] {
                let p0 = SubpelPredictParams {
                    interp: InterpolationFilter::EightTapSharp,
                    w,
                    h,
                    start_x: (sx << 10) + (px0 << 6),
                    start_y: (4 << 10) + (py0 << 6),
                    step_x: 1024,
                    step_y: 1024,
                    first_x: clip[0],
                    first_y: clip[1],
                    last_x: clip[2],
                    last_y: clip[3],
                    bit_depth: bd,
                };
                let p1 = SubpelPredictParams {
                    interp: InterpolationFilter::EightTapSmooth,
                    start_x: ((sx + 2) << 10) + (px1 << 6),
                    start_y: (7 << 10) + (py1 << 6),
                    ..p0
                };
                let stride = w + 3;
                for weight in [8i16, 12] {
                    let (pr0, pr1) = (
                        subpel_predict_block_compound_intermediate(&v0, &p0).unwrap(),
                        subpel_predict_block_compound_intermediate(&v1, &p1).unwrap(),
                    );
                    let want = blend_compound_average_weighted(&pr0, &pr1, bd, weight).unwrap();
                    let sent = T::try_from_u16(bd.max_sample()).unwrap();
                    let mut out = vec![sent; stride * h];
                    assert!(
                        subpel_predict_block_compound_average_fast_validated_strided_into(
                            &v0, &p0, &v1, &p1, weight, &mut out, stride
                        )
                        .unwrap()
                    );
                    for r in 0..h {
                        assert!(
                            out[r * stride..r * stride + w]
                                .iter()
                                .map(|s| s.to_u16())
                                .eq(want[r * w..(r + 1) * w].iter().copied())
                        );
                        assert!(
                            out[r * stride + w..(r + 1) * stride]
                                .iter()
                                .all(|s| s.to_u16() == sent.to_u16())
                        );
                    }
                }
            }
        }
    }
}
