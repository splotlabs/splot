// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use core::num::NonZeroUsize;

use super::oracle::{DBL_REG_DECIS_LEN, DF_SHIFT};
use super::*;
use crate::ReconError;
use crate::math::round2;
use splot_core::tables::conversion::Q_FIRST;

#[expect(clippy::too_many_arguments)]
fn params(
    boundary: usize,
    q_thr: i32,
    max_width_neg: usize,
    max_width_pos: usize,
    q_thresh_mult: i32,
    w_mult_neg: i32,
    w_mult_pos: i32,
    prev_lossless: bool,
    curr_lossless: bool,
) -> DeblockSampleFilter {
    DeblockSampleFilter {
        boundary,
        q_thr,
        max_width_neg,
        max_width_pos,
        q_thresh_mult,
        w_mult_neg,
        w_mult_pos,
        prev_lossless,
        curr_lossless,
        bit_depth: BitDepth::Eight,
    }
}

fn reference(line: &mut [u8], p: &DeblockSampleFilter) {
    let (q0, q1, p0, p1) = (
        i64::from(line[p.boundary]),
        i64::from(line[p.boundary + 1]),
        i64::from(line[p.boundary - 1]),
        i64::from(line[p.boundary - 2]),
    );
    let bound = (i64::from(p.q_thr) * i64::from(p.q_thresh_mult)).max(0);
    let delta = ((p1 - q1 + 3 * (q0 - p0)) * 4).clamp(-bound, bound);
    let (dn, dp, max) = (
        delta * i64::from(p.w_mult_neg),
        delta * i64::from(p.w_mult_pos),
        255i64,
    );
    for i in 0..p.max_width_neg.max(p.max_width_pos) {
        if !p.curr_lossless {
            let d = round2(dp * (p.max_width_pos as i64 - i as i64), 3 + DF_SHIFT);
            line[p.boundary + i] = (i64::from(line[p.boundary + i]) - d).clamp(0, max) as u8;
        }
        if i < p.max_width_neg && !p.prev_lossless {
            let d = round2(dn * (p.max_width_neg as i64 - i as i64), 3 + DF_SHIFT);
            let idx = p.boundary - 1 - i;
            line[idx] = (i64::from(line[idx]) + d).clamp(0, max) as u8;
        }
    }
}

fn choice(
    boundary: usize,
    q_thr: i32,
    side_thr: i32,
    max_width_neg: usize,
    max_width_pos: usize,
) -> DeblockFilterChoice {
    DeblockFilterChoice {
        boundary,
        q_thr,
        side_thr,
        max_width_pos,
        max_width_neg,
        q_first: Q_FIRST,
    }
}

#[expect(clippy::too_many_arguments, clippy::many_single_char_names)]
fn reference_choice(
    s: &[u16],
    t: &[u16],
    boundary: usize,
    q_thr: i64,
    side_thr: i64,
    max_width_neg: usize,
    max_width_pos: usize,
    q_first: &[i32; DBL_REG_DECIS_LEN],
) -> usize {
    if q_thr == 0 || side_thr == 0 {
        return 0;
    }
    let g = |a: &[u16], k: i64| i64::from(a[(boundary as i64 + k) as usize]);
    let avg = |a: i64, b: i64| (a + b + 1) >> 1;
    let sd: [i64; 4] = core::array::from_fn(|i| {
        let d = i as i64 - 2;
        avg(
            (g(s, d - 1) - 2 * g(s, d) + g(s, d + 1)).abs(),
            (g(t, d - 1) - 2 * g(t, d) + g(t, d + 1)).abs(),
        )
    });
    let end_diff = |neg: bool, k: i64| {
        let (a, b, c) = if neg { (-1, -k - 1, -2) } else { (0, k, 1) };
        avg(
            (g(s, a) - g(s, b) - k * (g(s, a) - g(s, c))).abs(),
            (g(t, a) - g(t, b) - k * (g(t, a) - g(t, c))).abs(),
        )
    };
    if sd[0] > side_thr || sd[3] > side_thr {
        return 0;
    }
    if max_width_pos == 1
        || sd[0] > (side_thr >> 2)
        || sd[3] > (side_thr >> 2)
        || sd[1] + sd[2] > q_thr * 4
    {
        return 1;
    }
    let end_thr = (side_thr * 3) >> 4;
    if sd[0] > (side_thr >> 3)
        || sd[3] > (side_thr >> 3)
        || sd[1] + sd[2] > q_thr * 3
        || (max_width_neg > 2 && end_diff(true, 3) > end_thr)
        || end_diff(false, 3) > end_thr
    {
        return 2;
    }
    if max_width_pos == 3 {
        return 3;
    }
    let (transition, mut prev, mut dist) = ((sd[1] + sd[2]) << 4, 3usize, 4usize);
    while dist <= max_width_pos {
        let (q4, e4, d2) = (
            q_thr * i64::from(q_first[dist - 4]),
            (side_thr * dist as i64) >> 4,
            dist.min(7) as i64,
        );
        if transition > q4
            || (max_width_neg >= d2 as usize && end_diff(true, d2) > e4)
            || end_diff(false, d2) > e4
        {
            return prev;
        }
        (prev, dist) = (dist, dist + 2);
    }
    max_width_pos
}

#[test]
fn sample_filter_strided_four_lane_and_validation() {
    let mut line = [10u8, 20, 60, 50];
    deblock_sample_filter(&mut line, &params(2, 100, 2, 2, 25, 51, 51, false, false)).unwrap();
    assert_eq!(line, [18, 36, 44, 42]);

    let base = [40u8, 60, 50, 70, 55, 80, 45, 90, 35, 100];
    for p in [
        params(4, 80, 3, 2, 19, 37, 51, false, false),
        params(4, 200, 2, 3, 19, 51, 37, false, false),
        params(5, 20, 4, 4, 19, 28, 28, false, false),
        params(4, 80, 2, 2, 25, 51, 51, true, false),
        params(4, 80, 2, 2, 25, 51, 51, false, true),
        params(4, 100, 2, 2, 25, 51, 51, true, true),
        params(4, 10_000, 2, 2, 32, 85, 85, false, false),
    ] {
        let (mut got, mut exp) = (base, base);
        deblock_sample_filter(&mut got, &p).unwrap();
        reference(&mut exp, &p);
        assert_eq!(got, exp);
    }
    for (neg, pos) in [(1, 8), (8, 1), (8, 8)] {
        let mut alt: [u8; 24] = core::array::from_fn(|i| 255 * u8::from(i % 2 == 1));
        deblock_sample_filter(
            &mut alt,
            &params(10, i32::MAX, neg, pos, 32, 85, 85, false, false),
        )
        .unwrap();
    }
    let mut wide = [10u16, 1000, 5, 1020, 0, 1023];
    deblock_sample_filter(
        &mut wide,
        &DeblockSampleFilter {
            bit_depth: BitDepth::Ten,
            ..params(3, 10_000, 2, 2, 32, 85, 85, false, false)
        },
    )
    .unwrap();
    assert!(wide.iter().all(|&v| v <= 1023));

    let src = [
        40u16, 60, 50, 70, 55, 80, 45, 90, 35, 100, 30, 110, 25, 120, 20, 130, 15,
    ];
    let sp = DeblockSampleFilter {
        bit_depth: BitDepth::Ten,
        ..params(8, 80, 6, 8, 17, 20, 15, false, false)
    };
    let mut exp = src;
    deblock_sample_filter(&mut exp, &sp).unwrap();
    let (stride, bnd) = (23usize, 8 * 23 + 4);
    let mut plane = vec![0u16; 17 * stride];
    for (i, s) in src.into_iter().enumerate() {
        plane[bnd + i * stride - 8 * stride] = s;
    }
    deblock_sample_filter_strided(
        &mut plane,
        NonZeroUsize::new(stride).unwrap(),
        &DeblockSampleFilter {
            boundary: bnd,
            ..sp
        },
    )
    .unwrap();
    for (i, e) in exp.into_iter().enumerate() {
        assert_eq!(plane[bnd + i * stride - 8 * stride], e);
    }

    let (st, b4) = (32usize, 8 * 32 + 4);
    let mut grid = vec![0u16; 17 * st];
    for r in 0..17 {
        for l in 0..4 {
            grid[r * st + 4 + l] = (40 + r * 7 + l * 3) as u16;
        }
    }
    for p in [
        params(b4, 80, 6, 8, 17, 20, 15, false, false),
        params(b4, i32::MAX, 6, 8, i32::MAX, 0, 0, false, false),
        params(
            b4,
            i32::MAX,
            6,
            8,
            i32::MAX,
            i32::MAX,
            i32::MAX,
            false,
            false,
        ),
    ] {
        let (mut exp, mut act) = (grid.clone(), grid.clone());
        for l in 0..4 {
            deblock_sample_filter_strided(
                &mut exp,
                NonZeroUsize::new(st).unwrap(),
                &DeblockSampleFilter {
                    boundary: b4 + l,
                    ..p
                },
            )
            .unwrap();
        }
        deblock_sample_filter_strided_4(
            &mut act,
            NonZeroUsize::new(st).unwrap(),
            NonZeroUsize::new(1).unwrap(),
            &p,
        )
        .unwrap();
        assert_eq!(act, exp);
    }
    let mut rows4 = vec![0u16; 4 * st];
    for r in 0..4 {
        for c in 0..16 {
            rows4[r * st + c] = (40 + r * 17 + c * 7) as u16;
        }
    }
    for w in [4, 8] {
        let p = DeblockSampleFilter {
            bit_depth: BitDepth::Ten,
            ..params(8, 80, w, w, 17, 20, 15, false, false)
        };
        let (mut exp, mut act) = (rows4.clone(), rows4.clone());
        for r in 0..4 {
            deblock_sample_filter(
                &mut exp,
                &DeblockSampleFilter {
                    boundary: 8 + r * st,
                    ..p
                },
            )
            .unwrap();
        }
        deblock_sample_filter_strided_4(
            &mut act,
            NonZeroUsize::new(1).unwrap(),
            NonZeroUsize::new(st).unwrap(),
            &p,
        )
        .unwrap();
        assert_eq!(act, exp);
    }

    let mut bad = [0u8; 8];
    assert!(matches!(
        deblock_sample_filter(&mut bad, &params(4, 0, 0, 2, 19, 51, 51, false, false)),
        Err(ReconError::InvalidParameter { .. })
    ));
    assert!(matches!(
        deblock_sample_filter(&mut bad, &params(4, 0, 2, 9, 19, 51, 51, false, false)),
        Err(ReconError::InvalidParameter { .. })
    ));
    assert!(matches!(
        deblock_sample_filter(&mut bad, &params(1, 0, 2, 2, 19, 51, 51, false, false)),
        Err(ReconError::InvalidBounds { .. })
    ));
    assert!(matches!(
        deblock_sample_filter(&mut bad[..5], &params(4, 0, 2, 2, 19, 51, 51, false, false)),
        Err(ReconError::InvalidBounds { .. })
    ));
}

#[test]
fn tables_and_filter_choice_match_spec_and_oracle() {
    for (sz, ch, sb, want) in [
        (4, false, false, (1, 1)),
        (2, true, false, (1, 1)),
        (8, false, false, (3, 3)),
        (8, true, false, (3, 3)),
        (16, false, false, (6, 6)),
        (16, true, false, (4, 4)),
        (32, false, false, (8, 8)),
        (64, true, false, (4, 4)),
        (32, false, true, (6, 8)),
        (64, true, true, (2, 4)),
        (8, true, true, (2, 3)),
        (4, false, true, (1, 1)),
    ] {
        assert_eq!(deblock_filter_max_width(sz, ch, sb), want);
    }
    for (q, bd, want) in [
        (10, BitDepth::Eight, 10),
        (0, BitDepth::Eight, 0),
        (400, BitDepth::Eight, 295),
        (10, BitDepth::Ten, 0),
        (100, BitDepth::Ten, 52),
    ] {
        assert_eq!(deblock_side_threshold_index(q, bd), want);
    }
    for (off, bd, want) in [
        (100, BitDepth::Eight, 3),
        (-16, BitDepth::Eight, 0),
        (1678, BitDepth::Eight, 52),
        (100, BitDepth::Ten, 13),
    ] {
        assert_eq!(deblock_adaptive_filter_strength(40, off, bd).1, want);
    }
    for (lvl, bd) in [
        (40u32, BitDepth::Eight),
        (128, BitDepth::Eight),
        (200, BitDepth::Ten),
    ] {
        assert_eq!(
            deblock_adaptive_filter_strength(lvl, 0, bd).0,
            (((i64::from(quantizer_value(lvl, 0, bd)) + 4) >> 3) >> 6) as i32
        );
    }

    let flat = [128u16; 17];
    assert_eq!(
        deblock_filter_choice(&flat, &flat, &choice(8, 0, 500, 8, 8)).unwrap(),
        0
    );
    assert_eq!(
        deblock_filter_choice(&flat, &flat, &choice(8, 50, 0, 8, 8)).unwrap(),
        0
    );
    for pos in [1usize, 3, 4, 6, 8] {
        assert_eq!(
            deblock_filter_choice(&flat, &flat, &choice(8, 10, 2000, pos.min(6), pos)).unwrap(),
            pos
        );
    }
    let mut curved = flat;
    curved[6] = 320;
    assert_eq!(
        deblock_filter_choice(&curved, &curved, &choice(8, 50, 100, 8, 8)).unwrap(),
        0
    );
    assert!(matches!(
        deblock_filter_choice(&flat, &flat, &choice(8, 50, 500, 8, 9)),
        Err(ReconError::InvalidParameter { .. })
    ));
    assert!(matches!(
        deblock_filter_choice(&flat[..10], &flat[..10], &choice(8, 50, 500, 8, 8)),
        Err(ReconError::InvalidBounds { .. })
    ));

    let mut state = 0x0123_4567_89ab_cdefu64;
    let mut next = |bound: u32| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((state >> 33) as u32) % bound
    };
    let (widths, thrs) = ([1usize, 2, 3, 4, 6, 8], [0i32, 5, 50, 500, 5000]);
    for _ in 0..4000 {
        let (s, t): (Vec<u16>, Vec<u16>) = (
            (0..17).map(|_| next(512) as u16).collect(),
            (0..17).map(|_| next(512) as u16).collect(),
        );
        let (pos, neg, q, side) = (
            widths[next(6) as usize],
            widths[next(6) as usize],
            thrs[next(5) as usize],
            thrs[next(5) as usize],
        );
        let neg = neg.min(pos).max(1);
        assert_eq!(
            deblock_filter_choice(&s, &t, &choice(8, q, side, neg, pos)).unwrap(),
            reference_choice(&s, &t, 8, i64::from(q), i64::from(side), neg, pos, &Q_FIRST)
        );
    }

    let s = [
        40u16, 60, 50, 70, 55, 80, 45, 90, 35, 100, 30, 110, 25, 120, 20, 130, 15,
    ];
    let t = [
        42u16, 58, 53, 68, 57, 77, 49, 86, 39, 96, 34, 106, 29, 116, 24, 126, 19,
    ];
    let p = choice(8, 80, 200, 6, 8);
    let (stride, bnd) = (23usize, 8 * 23 + 4);
    let mut plane = vec![0u16; 17 * stride];
    for i in 0..17 {
        let row = bnd + i * stride - 8 * stride;
        (plane[row], plane[row + 3]) = (s[i], t[i]);
    }
    assert_eq!(
        deblock_filter_choice_strided(
            &plane,
            bnd + 3,
            NonZeroUsize::new(stride).unwrap(),
            &DeblockFilterChoice { boundary: bnd, ..p }
        )
        .unwrap(),
        deblock_filter_choice(&s, &t, &p).unwrap()
    );
}
