// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unit tests for the AV2 § 7.13.3.18 sub-pel motion-compensation kernel,
//! anchored to spec-derived worked examples plus an independent in-test re-trace
//! of the § 7.13.3.18 pseudocode.

use super::*;
use crate::error::ReconError;
use crate::math::round2_i32;

mod byte_lanes;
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

/// Default single-reference 8-bit params for a `w x h` block sampled from
/// reference origin `(rx, ry)` in whole samples (full-pel) with the given filter.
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

fn reference_subpel(s: &[u16], rw: usize, rh: usize, p: &SubpelPredictParams) -> Vec<u16> {
    let max = i64::from(p.bit_depth.max_sample());
    reference_subpel_values(s, rw, rh, p, INTER_ROUND1_NON_COMPOUND)
        .into_iter()
        .map(|v| v.clamp(0, max) as u16)
        .collect()
}

fn reference_subpel_compound(s: &[u16], rw: usize, rh: usize, p: &SubpelPredictParams) -> Vec<i32> {
    reference_subpel_values(s, rw, rh, p, INTER_ROUND1_COMPOUND)
        .into_iter()
        .map(|v| v as i32)
        .collect()
}

#[test]
fn subpel_filters_table_shape_sums_and_halfpel_rows() {
    assert_eq!(SUBPEL_FILTERS.len(), 6);
    for filter in &SUBPEL_FILTERS {
        assert_eq!(filter[0], [0, 0, 0, 128, 0, 0, 0, 0]);
        for phase in filter {
            assert_eq!(phase.iter().sum::<i32>(), 128);
            assert!(phase.iter().all(|&t| t % 2 == 0));
        }
    }
    assert_eq!(SUBPEL_FILTERS[0][8], [0, 2, -14, 76, 76, -14, 2, 0]);
    assert_eq!(SUBPEL_FILTERS[1][8], [0, -2, 14, 52, 52, 14, -2, 0]);
    assert_eq!(SUBPEL_FILTERS[2][8], [-4, 12, -24, 80, 80, -24, 12, -4]);
    assert_eq!(SUBPEL_FILTERS[3][8], [0, 0, 0, 64, 64, 0, 0, 0]);
    assert_eq!(SUBPEL_FILTERS[4][8], [0, 0, -12, 76, 76, -12, 0, 0]);
    assert_eq!(SUBPEL_FILTERS[5][8], [0, 0, 12, 52, 52, 12, 0, 0]);
}

#[test]
fn single_ref_filters_edges_and_random_cases_match_scalar_oracle() {
    // Clamping past bit depth + worked flat/half-pel/border cases.
    let big = vec![1200u16; 16 * 8];
    let vbig = PlaneSlice::from_contiguous(&big, 16, 8).unwrap();
    let mut out = [u16::MAX; 32];
    let p_clamp = SubpelPredictParams {
        bit_depth: BitDepth::Ten,
        ..full_pel_params(InterpolationFilter::EightTap, 10, 3, 2, 1, 16, 8)
    };
    subpel_predict_block_into(&vbig, &p_clamp, &mut out).unwrap();
    assert_eq!(
        (&out[..30], &out[30..]),
        (&[1023; 30][..], &[u16::MAX; 2][..])
    );
    let flat = vec![100u16; 144];
    let vflat = PlaneSlice::from_contiguous(&flat, 12, 12).unwrap();
    let p_flat = SubpelPredictParams {
        start_x: (3 << 10) + (8 << 6),
        start_y: (3 << 10) + (8 << 6),
        ..full_pel_params(InterpolationFilter::EightTapSharp, 4, 4, 3, 3, 12, 12)
    };
    assert!(
        subpel_predict_block(&vflat, &p_flat)
            .unwrap()
            .iter()
            .all(|&s| s == 100)
    );

    // Bilinear 16x16 fixed window clipping at physical plane borders.
    let (bw, bh) = (32usize, 32usize);
    let bsamples: Vec<u16> = (0..bw * bh)
        .map(|i| ((i * 37 + i / bw * 19) % 1024) as u16)
        .collect();
    let bview = PlaneSlice::from_contiguous(&bsamples, bw, bh).unwrap();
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
            assert_eq!(got, reference_subpel(&bsamples, bw, bh, &p));
        }
    }

    // Seeded random interior + edge sweep across all filters, shapes, and phases.
    let (ref_w, ref_h) = (24usize, 24usize);
    let mut state: u64 = 0x1234_5678_9abc_def0;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as u32
    };
    let filters = [
        InterpolationFilter::EightTap,
        InterpolationFilter::EightTapSmooth,
        InterpolationFilter::EightTapSharp,
        InterpolationFilter::Bilinear,
    ];
    let dims = [2usize, 4, 8, 16];
    for case in 0..2000 {
        let samples: Vec<u16> = (0..ref_w * ref_h).map(|_| (next() % 256) as u16).collect();
        let view = PlaneSlice::from_contiguous(&samples, ref_w, ref_h).unwrap();
        let (w, h) = (dims[(next() % 4) as usize], dims[(next() % 4) as usize]);
        let interp = filters[(next() % 4) as usize];
        let (bx, by) = if case % 2 == 0 {
            (
                4 + (next() as i32 % ((ref_w - w - 4) as i32 - 3)),
                4 + (next() as i32 % ((ref_h - h - 4) as i32 - 3)),
            )
        } else {
            (
                (next() as i32 % (ref_w as i32 + 12)) - 6,
                (next() as i32 % (ref_h as i32 + 12)) - 6,
            )
        };
        let params = SubpelPredictParams {
            interp,
            w,
            h,
            start_x: (bx << 10) + (((next() % 16) as i32) << 6),
            start_y: (by << 10) + (((next() % 16) as i32) << 6),
            step_x: 1024,
            step_y: 1024,
            first_x: 0,
            first_y: 0,
            last_x: ref_w as i32 - 1,
            last_y: ref_h as i32 - 1,
            bit_depth: BitDepth::Eight,
        };
        assert_eq!(
            subpel_predict_block(&view, &params).unwrap(),
            reference_subpel(&samples, ref_w, ref_h, &params)
        );
    }
}

/// The § 7.13.3.16 horizontal-pass value range is what makes the 16-bit
/// `intermediate` storage exact, so the kernel has to stay reference-exact at
/// both ends of it. Aligning 10-bit extremes with the sign pattern of the
/// widest § 7.13.3.18 filter row (`EIGHTTAP_SHARP` phase 8, positive taps at
/// `t` in 1/3/4/6) makes some window reach `Round2(184 * 1023, 3) == 23529`
/// and another reach `Round2(-56 * 1023, 3) == -7161`; gating whole rows the
/// same way carries those extremes into the vertical accumulator.
#[test]
fn extreme_ten_bit_contrast_matches_independent_reference() {
    let ref_w = 24usize;
    let ref_h = 24usize;
    let widest = SUBPEL_FILTERS[EIGHTTAP_SHARP as usize][8];
    let extreme = |index: usize| u16::from(widest[index % NUM_TAPS] > 0) * 1023;

    for (label, samples) in [
        (
            "columns",
            (0..(ref_w * ref_h))
                .map(|index| extreme(index % ref_w))
                .collect::<Vec<u16>>(),
        ),
        (
            "rows and columns",
            (0..(ref_w * ref_h))
                .map(|index| extreme(index % ref_w).min(extreme(index / ref_w)))
                .collect::<Vec<u16>>(),
        ),
    ] {
        let view = PlaneSlice::from_contiguous(&samples, ref_w, ref_h).unwrap();
        for phase_x in 0..16i32 {
            for phase_y in 0..16i32 {
                let params = SubpelPredictParams {
                    start_x: (4 << SCALE_SUBPEL_BITS) + (phase_x << 6),
                    start_y: (4 << SCALE_SUBPEL_BITS) + (phase_y << 6),
                    bit_depth: BitDepth::Ten,
                    ..full_pel_params(
                        InterpolationFilter::EightTapSharp,
                        16,
                        16,
                        4,
                        4,
                        ref_w as i32,
                        ref_h as i32,
                    )
                };
                assert_eq!(
                    subpel_predict_block(&view, &params).unwrap(),
                    reference_subpel(&samples, ref_w, ref_h, &params),
                    "{label} px={phase_x} py={phase_y}"
                );
                assert_eq!(
                    subpel_predict_block_compound_intermediate(&view, &params).unwrap(),
                    reference_subpel_compound(&samples, ref_w, ref_h, &params),
                    "{label} compound px={phase_x} py={phase_y}"
                );
            }
        }
    }
}

/// Scaled steps (`stepX`/`stepY != 1 << SCALE_SUBPEL_BITS`) make the vertical
/// pass skip intermediate rows between output rows, so the restricted horizontal
/// pass must still match the full-range reference for every phase — including the
/// integer-vertical (`phase == 0`) rows whose bases jump past unread rows.
#[test]
fn scaled_steps_match_independent_reference() {
    let ref_w = 32usize;
    let ref_h = 32usize;
    let mut state: u64 = 0x2b7e_1516_28ae_d2a6;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as u32
    };

    let filters = [
        InterpolationFilter::EightTap,
        InterpolationFilter::EightTapSmooth,
        InterpolationFilter::EightTapSharp,
        InterpolationFilter::Bilinear,
    ];
    let dims = [4usize, 8, 16, 32, 64];
    let steps = [64i32, 512, 896, 1024, 1280, 1536, 2048];

    for case in 0..3000 {
        let bit_depth = if case % 2 == 0 {
            BitDepth::Ten
        } else {
            BitDepth::Eight
        };
        let samples: Vec<u16> = (0..(ref_w * ref_h))
            .map(|_| (next() % (u32::from(bit_depth.max_sample()) + 1)) as u16)
            .collect();
        let bytes: Vec<u8> = samples.iter().map(|&sample| sample as u8).collect();

        let w = dims[(next() % dims.len() as u32) as usize];
        let h = dims[(next() % dims.len() as u32) as usize];
        let interp = filters[(next() % filters.len() as u32) as usize];
        let step_x = steps[(next() % steps.len() as u32) as usize];
        let step_y = steps[(next() % steps.len() as u32) as usize];

        let base_x = (next() as i32 % (ref_w as i32 + 8)) - 4;
        let base_y = (next() as i32 % (ref_h as i32 + 8)) - 4;
        let phase_x = (next() % 16) as i32;
        let phase_y = (next() % 16) as i32;

        let params = SubpelPredictParams {
            interp,
            w,
            h,
            start_x: (base_x << SCALE_SUBPEL_BITS) + (phase_x << 6),
            start_y: (base_y << SCALE_SUBPEL_BITS) + (phase_y << 6),
            step_x,
            step_y,
            first_x: 0,
            first_y: 0,
            last_x: ref_w as i32 - 1,
            last_y: ref_h as i32 - 1,
            bit_depth,
        };
        let out = if bit_depth == BitDepth::Eight {
            let view = PlaneSlice::from_contiguous(&bytes, ref_w, ref_h).unwrap();
            subpel_predict_block(&view, &params).unwrap()
        } else {
            let view = PlaneSlice::from_contiguous(&samples, ref_w, ref_h).unwrap();
            subpel_predict_block(&view, &params).unwrap()
        };
        let want = reference_subpel(&samples, ref_w, ref_h, &params);
        assert_eq!(
            out, want,
            "case {case} {bit_depth:?} w={w} h={h} sx={step_x} sy={step_y} bx={base_x} by={base_y} px={phase_x} py={phase_y}"
        );
    }
}

#[test]
fn zero_phase_strided_published_and_ten_bit_views_match_reference() {
    let mut state: u64 = 0x1357_9bdf_2468_ace0;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as u32
    };
    let s24: Vec<u16> = (0..24 * 24).map(|_| (next() % 1024) as u16).collect();
    let v24 = PlaneSlice::from_contiguous(&s24, 24, 24).unwrap();
    for (bx, by, w, h) in [
        (-5i32, -5i32, 8usize, 8usize),
        (0, 0, 4, 16),
        (9, 7, 16, 8),
        (20, 21, 8, 8),
    ] {
        let p = SubpelPredictParams {
            bit_depth: BitDepth::Ten,
            ..full_pel_params(InterpolationFilter::EightTap, w, h, bx, by, 24, 24)
        };
        assert_eq!(
            subpel_predict_block(&v24, &p).unwrap(),
            reference_subpel(&s24, 24, 24, &p)
        );
    }

    let (rw, rh, stride) = (16usize, 12usize, 23usize);
    let flat_s: Vec<u16> = (0..rw * rh).map(|_| (next() % 1024) as u16).collect();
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

    let pub_s = [1u16, 2, 3, 4, 5, 6];
    let pv = PlaneSlice::from_published_strided(&pub_s, 3, 3, 4, 2).unwrap();
    assert_eq!((pv.sample(3, 2), pv.row(3)), (6, &[4, 5, 6][..]));
    let p511 = vec![511u16; 32];
    let pv2 = PlaneSlice::from_published_strided(&p511, 16, 16, 16, 2).unwrap();
    let pp = SubpelPredictParams {
        start_x: (-1 << 10) + (8 << 6),
        start_y: (-1 << 10) + (8 << 6),
        last_x: 14,
        last_y: 14,
        bit_depth: BitDepth::Ten,
        ..full_pel_params(InterpolationFilter::Bilinear, 16, 16, 0, 0, 16, 16)
    };
    assert!(
        subpel_predict_block(&pv2, &pp)
            .unwrap()
            .iter()
            .all(|&s| s == 511)
    );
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

    let s1200 = vec![1200u16; 144];
    let v1200 = PlaneSlice::from_contiguous(&s1200, 12, 12).unwrap();
    let p10 = SubpelPredictParams {
        bit_depth: BitDepth::Ten,
        start_x: (3 << 10) + (8 << 6),
        start_y: (3 << 10) + (8 << 6),
        ..full_pel_params(InterpolationFilter::EightTap, 4, 4, 3, 3, 12, 12)
    };
    let out = subpel_predict_block(&v1200, &p10).unwrap();
    assert!(out.iter().all(|&s| s == 1023));
    let mut into = vec![u16::MAX; 18];
    subpel_predict_block_into(&v1200, &p10, &mut into).unwrap();
    assert_eq!(
        (&into[..16], &into[16..]),
        (out.as_slice(), &[u16::MAX; 2][..])
    );

    let sb: Vec<u16> = (0..17 * 13)
        .map(|i| ((i * 73 + i / 17 * 211) % 1200) as u16)
        .collect();
    let vb = PlaneSlice::from_contiguous(&sb, 17, 13).unwrap();
    for (bx, by, w, h, px, py) in [
        (3, 2, 6, 5, 1, 15),
        (1, 1, 12, 9, 5, 9),
        (-2, -1, 6, 5, 8, 8),
        (14, 11, 6, 5, 15, 1),
    ] {
        let p = SubpelPredictParams {
            start_x: (bx << 10) + (px << 6),
            start_y: (by << 10) + (py << 6),
            bit_depth: BitDepth::Ten,
            ..full_pel_params(InterpolationFilter::Bilinear, w, h, 0, 0, 17, 13)
        };
        let mut out = vec![u16::MAX; w * h + 2];
        subpel_predict_block_into(&vb, &p, &mut out).unwrap();
        assert_eq!(
            (&out[..w * h], &out[w * h..]),
            (
                reference_subpel(&sb, 17, 13, &p).as_slice(),
                &[u16::MAX; 2][..]
            )
        );
    }

    let ss: Vec<u16> = (0..24 * 20)
        .map(|i| ((i * 73 + 19) & 1023) as u16)
        .collect();
    let vs = PlaneSlice::from_contiguous(&ss, 24, 20).unwrap();
    let base = full_pel_params(InterpolationFilter::EightTap, 8, 8, 5, 4, 24, 20);
    for p in [
        base,
        SubpelPredictParams {
            interp: InterpolationFilter::Bilinear,
            start_x: base.start_x + (5 << 6),
            ..base
        },
        SubpelPredictParams {
            start_x: base.start_x + (7 << 6),
            start_y: base.start_y + (11 << 6),
            ..base
        },
    ] {
        let mut exp = vec![0; 64];
        subpel_predict_block_into(&vs, &p, &mut exp).unwrap();
        let mut act = vec![u16::MAX; 13 * 8];
        subpel_predict_block_strided_into(&vs, &p, &mut act, 13).unwrap();
        for r in 0..8 {
            assert_eq!(&act[r * 13..r * 13 + 8], &exp[r * 8..r * 8 + 8]);
            assert!(act[r * 13 + 8..(r + 1) * 13].iter().all(|&s| s == u16::MAX));
        }
    }
}

#[test]
fn single_prediction_u8_matches_packed_u16_across_filters_phases_shapes_and_edges() {
    let (rw, rh) = (80usize, 72usize);
    let samples: Vec<u8> = (0..rw * rh)
        .map(|i| {
            if (i / rw * 5 + i % rw * 3).is_multiple_of(7) {
                255
            } else {
                ((i / rw * 41 + i % rw * 73 + i * 11) & 255) as u8
            }
        })
        .collect();
    let wide: Vec<u16> = samples.iter().map(|&s| u16::from(s)).collect();
    let view = PlaneSlice::from_contiguous(&samples, rw, rh).unwrap();
    let filters = [
        InterpolationFilter::EightTap,
        InterpolationFilter::EightTapSmooth,
        InterpolationFilter::EightTapSharp,
        InterpolationFilter::Bilinear,
    ];
    let (widths, heights) = (
        [1usize, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 32, 33],
        [1usize, 3, 5, 7, 9],
    );
    let mut saw_clip_ends = [false; 2];
    for (fi, interp) in filters.into_iter().enumerate() {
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
                        (
                            [-3, 7, rw as i32 - 2][case % 3],
                            [-2, 9, rh as i32 - 2][(case / 3) % 3],
                        )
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
                    let params = SubpelPredictParams {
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
                    let (stride, oracle) = (w + 5, reference_subpel(&wide, rw, rh, &params));
                    let (mut exp, mut comp) = (vec![u16::MAX; stride * h + 3], vec![0i32; w * h]);
                    subpel_predict_block_strided_into(&view, &params, &mut exp, stride).unwrap();
                    subpel_predict_block_compound_intermediate_into(
                        &view, &params, None, &mut comp, w,
                    )
                    .unwrap();
                    assert_eq!(comp, reference_subpel_compound(&wide, rw, rh, &params));
                    let mut act: Vec<u8> = (0..exp.len())
                        .map(|i| (i as u8).wrapping_mul(37).wrapping_add(0x5a))
                        .collect();
                    let before = act.clone();
                    subpel_predict_block_strided_into(&view, &params, &mut act, stride).unwrap();
                    for r in 0..h {
                        let er = &exp[r * stride..r * stride + w];
                        assert_eq!(er, &oracle[r * w..(r + 1) * w]);
                        saw_clip_ends[0] |= er.contains(&0);
                        saw_clip_ends[1] |= er.contains(&255);
                        assert!(
                            act[r * stride..r * stride + w]
                                .iter()
                                .zip(er)
                                .all(|(&a, &e)| u16::from(a) == e)
                        );
                        assert_eq!(
                            &act[r * stride + w..(r + 1) * stride],
                            &before[r * stride + w..(r + 1) * stride]
                        );
                    }
                    assert_eq!(&act[stride * h..], &before[stride * h..]);
                }
            }
        }
    }
    assert_eq!(saw_clip_ends, [true; 2]);
}

#[test]
fn subpel_validation_rejects_invalid_params_and_destinations_without_writes() {
    let u8_samples = vec![91u8; 32 * 32];
    let u8_view = PlaneSlice::from_contiguous(&u8_samples, 32, 32).unwrap();
    let u16_samples = vec![80u16; 16 * 16];
    let u16_view = PlaneSlice::from_contiguous(&u16_samples, 16, 16).unwrap();
    let valid = full_pel_params(InterpolationFilter::EightTap, 17, 3, 2, 2, 32, 32);
    let mut u8_out = vec![0xa5u8; 128];
    assert!(matches!(
        subpel_predict_block_strided_into(
            &u8_view,
            &SubpelPredictParams { w: 0, ..valid },
            &mut u8_out,
            0
        ),
        Err(ReconError::ZeroDimension { .. })
    ));
    assert!(matches!(
        subpel_predict_block_strided_into(&u8_view, &valid, &mut u8_out, valid.w - 1),
        Err(ReconError::StrideTooSmall { .. })
    ));
    let mut short_u8 = vec![0xa5u8; (valid.h - 1) * (valid.w + 5) + valid.w - 1];
    assert!(matches!(
        subpel_predict_block_strided_into(&u8_view, &valid, &mut short_u8, valid.w + 5),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
    assert!(u8_out.iter().chain(&short_u8).all(|&s| s == 0xa5));

    let p4 = full_pel_params(InterpolationFilter::EightTap, 4, 4, 2, 2, 16, 16);
    let mut short_u16 = vec![u16::MAX; 15];
    assert!(matches!(
        subpel_predict_block_into(&u16_view, &p4, &mut short_u16),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
    assert!(short_u16.iter().all(|&s| s == u16::MAX));

    let mut short_i32 = vec![-12345i32; 64];
    assert!(matches!(
        subpel_predict_block_compound_intermediate_into(&u16_view, &p4, None, &mut short_i32, 3),
        Err(ReconError::StrideTooSmall { .. })
    ));
    let req = 3 * 7 + 4;
    let mut short_i32_len = vec![-12345i32; req - 1];
    assert!(matches!(
        subpel_predict_block_compound_intermediate_into(
            &u16_view,
            &p4,
            None,
            &mut short_i32_len,
            7
        ),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
    assert!(short_i32.iter().chain(&short_i32_len).all(|&s| s == -12345));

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
        assert!(subpel_predict_block(&u16_view, &bad).is_err());
    }
    assert!(matches!(
        PlaneSlice::from_contiguous(&u16_samples[..15], 4, 4),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
    assert!(matches!(
        PlaneSlice::from_contiguous(&u16_samples[..0], 0, 4),
        Err(ReconError::ZeroDimension { .. })
    ));
    assert!(matches!(
        blend_compound_average_equal(&[0], &[0, 1], BitDepth::Eight),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
    let flat_256: Vec<u16> = (0..256 * 256).map(|i| (i % 251) as u16).collect();
    let v256 = PlaneSlice::from_contiguous(&flat_256, 256, 256).unwrap();
    assert_eq!(
        subpel_predict_block(
            &v256,
            &full_pel_params(InterpolationFilter::EightTap, 256, 256, 0, 0, 256, 256)
        )
        .unwrap(),
        flat_256
    );
    assert_ne!(SUBPEL_FILTERS[0][5], SUBPEL_FILTERS[4][5]);
}

#[test]
fn compound_intermediate_and_sink_match_scalar_oracle_across_shapes_phases_and_clamps() {
    let (ref_w, ref_h) = (48usize, 24usize);
    let samples: Vec<u16> = (0..ref_w * ref_h)
        .map(|i| ((i * 73 + (i / ref_w) * 29) % 1024) as u16)
        .collect();
    let samples_u8: Vec<u8> = samples.iter().map(|&s| (s & 255) as u8).collect();
    let view16 = PlaneSlice::from_contiguous(&samples, ref_w, ref_h).unwrap();
    let view8 = PlaneSlice::from_contiguous(&samples_u8, ref_w, ref_h).unwrap();

    let flat = vec![255u16; 64];
    let vflat = PlaneSlice::from_contiguous(&flat, 8, 8).unwrap();
    let pflat = full_pel_params(InterpolationFilter::EightTap, 4, 4, 2, 2, 8, 8);
    let inter = subpel_predict_block_compound_intermediate(&vflat, &pflat).unwrap();
    assert!(inter.iter().all(|&s| s == 255 * 16));
    assert!(
        blend_compound_average_equal(&inter, &inter, BitDepth::Eight)
            .unwrap()
            .iter()
            .all(|&s| s == 255)
    );
    for (scratch_len, phase) in [(4096usize, (0, 0)), (1, (5, 11))] {
        let p = SubpelPredictParams {
            start_x: (3 << 10) + (phase.0 << 6),
            start_y: (4 << 10) + (phase.1 << 6),
            ..full_pel_params(
                InterpolationFilter::EightTap,
                4,
                4,
                3,
                4,
                ref_w as i32,
                ref_h as i32,
            )
        };
        let want = reference_subpel_compound(&samples, ref_w, ref_h, &p);
        let mut scratch = vec![0i16; scratch_len];
        let mut out = vec![i32::MIN; 7 * 4 + 2];
        subpel_predict_block_compound_intermediate_into(
            &view16,
            &p,
            Some(&mut scratch),
            &mut out,
            7,
        )
        .unwrap();
        for row in 0..4 {
            assert_eq!(&out[row * 7..row * 7 + 4], &want[row * 4..row * 4 + 4]);
            assert!(
                out[row * 7 + 4..(row + 1) * 7]
                    .iter()
                    .all(|&s| s == i32::MIN)
            );
        }
    }

    let shapes = [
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
    ];
    for (w, h) in shapes {
        let pred0: Vec<i32> = (0..w * h)
            .map(|i| ((i * 97) % 4001) as i32 * 48 - 96_000)
            .collect();
        let stride = w + 5;
        for &(px, py, sx, step_x, step_y) in &[
            (0i32, 0i32, 2i32, 1024i32, 1024i32),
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
                step_x,
                step_y,
                first_x: 0,
                first_y: 0,
                last_x: ref_w as i32 - 1,
                last_y: ref_h as i32 - 1,
                bit_depth: BitDepth::Ten,
            };
            let pred1 = reference_subpel_compound(&samples, ref_w, ref_h, &p);
            for weight in [0i16, 7, 8, 12, 16] {
                for depth in [BitDepth::Eight, BitDepth::Ten] {
                    let pd = SubpelPredictParams {
                        bit_depth: depth,
                        ..p
                    };
                    let want =
                        blend_compound_average_weighted(&pred0, &pred1, depth, weight).unwrap();
                    let mut out = vec![u16::MAX; stride * h + 2];
                    subpel_predict_block_compound_average_strided_into_with(
                        crate::test_backend(),
                        &view16,
                        &pd,
                        &pred0,
                        weight,
                        None,
                        &mut out,
                        stride,
                    )
                    .unwrap();
                    for row in 0..h {
                        assert_eq!(
                            &out[row * stride..row * stride + w],
                            &want[row * w..(row + 1) * w]
                        );
                        assert!(
                            out[row * stride + w..(row + 1) * stride]
                                .iter()
                                .all(|&s| s == u16::MAX)
                        );
                    }
                    if depth == BitDepth::Eight {
                        let pred0_8: Vec<i32> =
                            (0..w * h).map(|i| (i as i32 * 397) % 8200 - 1100).collect();
                        let pred0_n: Vec<i16> = pred0_8.iter().map(|&v| v as i16).collect();
                        let pred1_8 =
                            subpel_predict_block_compound_intermediate(&view8, &pd).unwrap();
                        let mut narrow_inter = vec![i16::MIN; stride * h];
                        subpel_predict_block_compound_intermediate_into(
                            &view8,
                            &pd,
                            None,
                            &mut narrow_inter,
                            stride,
                        )
                        .unwrap();
                        let want8 =
                            blend_compound_average_weighted(&pred0_8, &pred1_8, depth, weight)
                                .unwrap();
                        let (mut out8, mut out8_n) =
                            (vec![u8::MAX; stride * h], vec![u8::MAX; stride * h]);
                        subpel_predict_block_compound_average_strided_into_with(
                            crate::test_backend(),
                            &view8,
                            &pd,
                            &pred0_8,
                            weight,
                            None,
                            &mut out8,
                            stride,
                        )
                        .unwrap();
                        subpel_predict_block_compound_average_strided_into_with(
                            crate::test_backend(),
                            &view8,
                            &pd,
                            &pred0_n,
                            weight,
                            None,
                            &mut out8_n,
                            stride,
                        )
                        .unwrap();
                        for row in 0..h {
                            assert!(
                                narrow_inter[row * stride..row * stride + w]
                                    .iter()
                                    .map(|&v| i32::from(v))
                                    .eq(pred1_8[row * w..(row + 1) * w].iter().copied())
                            );
                            assert_eq!(
                                out8[row * stride..row * stride + w],
                                out8_n[row * stride..row * stride + w]
                            );
                            assert!(
                                out8[row * stride..row * stride + w]
                                    .iter()
                                    .zip(&want8[row * w..])
                                    .all(|(&a, &b)| u16::from(a) == b)
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn fast_validated_compound_average_matches_oracle_for_u8_and_u16() {
    fn check<T: ReconSample>(s0: &[T], s1: &[T], depth: BitDepth) {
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
            for ((px0, py0), (px1, py1)) in [((0, 0), (0, 0)), ((5, 0), (0, 9)), ((5, 11), (13, 3))]
            {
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
                        bit_depth: depth,
                    };
                    let p1 = SubpelPredictParams {
                        interp: InterpolationFilter::EightTapSmooth,
                        start_x: ((sx + 2) << 10) + (px1 << 6),
                        start_y: (7 << 10) + (py1 << 6),
                        ..p0
                    };
                    let stride = w + 3;
                    for weight in [8i16, 12] {
                        let pred0 = subpel_predict_block_compound_intermediate(&v0, &p0).unwrap();
                        let pred1 = subpel_predict_block_compound_intermediate(&v1, &p1).unwrap();
                        let want =
                            blend_compound_average_weighted(&pred0, &pred1, depth, weight).unwrap();
                        let sentinel = T::try_from_u16(depth.max_sample()).unwrap();
                        let mut out = vec![sentinel; stride * h];
                        assert!(
                            subpel_predict_block_compound_average_fast_validated_strided_into(
                                &v0, &p0, &v1, &p1, weight, &mut out, stride
                            )
                            .unwrap()
                        );
                        for row in 0..h {
                            assert!(
                                out[row * stride..row * stride + w]
                                    .iter()
                                    .map(|s| s.to_u16())
                                    .eq(want[row * w..(row + 1) * w].iter().copied())
                            );
                            assert!(
                                out[row * stride + w..(row + 1) * stride]
                                    .iter()
                                    .all(|s| s.to_u16() == sentinel.to_u16())
                            );
                        }
                    }
                }
            }
        }
    }
    let s16_0: Vec<u16> = (0..32 * 24).map(|i| ((i * 17 + 3) % 1024) as u16).collect();
    let s16_1: Vec<u16> = (0..32 * 24)
        .map(|i| ((i * 29 + 11) % 1024) as u16)
        .collect();
    let s8_0: Vec<u8> = s16_0.iter().map(|&v| (v & 255) as u8).collect();
    let s8_1: Vec<u8> = s16_1.iter().map(|&v| (v & 255) as u8).collect();
    check(&s16_0, &s16_1, BitDepth::Ten);
    check(&s8_0, &s8_1, BitDepth::Eight);

    let big = [40_000u16; 9];
    let vbig = PlaneSlice::from_contiguous(&big, 9, 1).unwrap();
    let pbig = SubpelPredictParams {
        bit_depth: BitDepth::Ten,
        ..full_pel_params(InterpolationFilter::EightTapSharp, 9, 1, 0, 0, 9, 1)
    };
    let mut out = [0u16; 9];
    assert!(
        subpel_predict_block_compound_average_fast_validated_strided_into(
            &vbig, &pbig, &vbig, &pbig, 8, &mut out, 9
        )
        .unwrap()
    );
    assert!(out.iter().all(|&s| s <= 1023));

    let (v16_0, v16_1) = (
        PlaneSlice::from_contiguous(&s16_0, 32, 24).unwrap(),
        PlaneSlice::from_contiguous(&s16_1, 32, 24).unwrap(),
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
                &v16_0, &base, &v16_1, &other, 8, &mut out, 16
            ),
            Ok(false)
        );
        assert!(out.iter().all(|&s| s == u16::MAX));
    }
}

#[test]
fn vertical_only_matches_independent_reference_across_shapes() {
    let (ref_w, ref_h) = (160usize, 96usize);
    let mut state: u64 = 0x5150_c0de_1357_9bdf;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as u32
    };
    let eight: Vec<u16> = (0..ref_w * ref_h).map(|_| (next() % 256) as u16).collect();
    let ten: Vec<u16> = (0..ref_w * ref_h).map(|_| (next() % 1024) as u16).collect();
    let filters = [
        InterpolationFilter::EightTap,
        InterpolationFilter::EightTapSmooth,
        InterpolationFilter::EightTapSharp,
        InterpolationFilter::Bilinear,
    ];
    let mut case = 0usize;
    for &w in &[2usize, 3, 4, 5, 8, 9, 16, 17, 32, 64, 128] {
        for &h in &[2usize, 4, 5, 8, 16, 32, 64] {
            let bottom = (ref_h - h) as i32;
            for &base_y in &[-2, 0, 3, bottom / 2, bottom - 4, bottom] {
                for pad in [0i32, 4, 3] {
                    case += 1;
                    let phase_y = 1 + (case % 15) as i32;
                    let (bit_depth, samples) = if case.is_multiple_of(2) {
                        (BitDepth::Eight, &eight)
                    } else {
                        (BitDepth::Ten, &ten)
                    };
                    let (first_y, last_y) = if pad == 0 {
                        (0, ref_h as i32 - 1)
                    } else {
                        (
                            (base_y - pad + 1).clamp(0, ref_h as i32 - 1),
                            (base_y + h as i32 + pad - 1).clamp(0, ref_h as i32 - 1),
                        )
                    };
                    let params = SubpelPredictParams {
                        interp: filters[case % 4],
                        w,
                        h,
                        start_x: 8 << 10,
                        start_y: (base_y << 10) + (phase_y << 6),
                        step_x: 1024,
                        step_y: 1024,
                        first_x: 0,
                        first_y,
                        last_x: ref_w as i32 - 1,
                        last_y,
                        bit_depth,
                    };
                    let view = PlaneSlice::from_contiguous(samples, ref_w, ref_h).unwrap();
                    assert_eq!(
                        subpel_predict_block(&view, &params).unwrap(),
                        reference_subpel(samples, ref_w, ref_h, &params)
                    );
                }
            }
        }
    }
}
