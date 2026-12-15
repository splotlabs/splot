// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use core::num::NonZeroUsize;

use super::oracle::DF_SHIFT;
use super::*;
use crate::ReconError;
use crate::math::round2;
use splot_core::tables::conversion::Q_FIRST;

fn sample_params(
    boundary: usize,
    q_thr: i32,
    (max_width_neg, max_width_pos): (usize, usize),
    (q_thresh_mult, w_mult_neg, w_mult_pos): (i32, i32, i32),
    (prev_lossless, curr_lossless): (bool, bool),
    bit_depth: BitDepth,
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
        bit_depth,
    }
}

fn reference_sample(line: &mut [u8], params: &DeblockSampleFilter) {
    let at = |off: isize| i64::from(line[(params.boundary as isize + off) as usize]);
    let bound = (i64::from(params.q_thr) * i64::from(params.q_thresh_mult)).max(0);
    let delta = ((at(-2) - at(1) + 3 * (at(0) - at(-1))) * 4).clamp(-bound, bound);
    for idx in 0..params.max_width_neg.max(params.max_width_pos) {
        if !params.curr_lossless {
            let diff = round2(
                delta * i64::from(params.w_mult_pos) * (params.max_width_pos - idx) as i64,
                3 + DF_SHIFT,
            );
            line[params.boundary + idx] =
                (i64::from(line[params.boundary + idx]) - diff).clamp(0, 255) as u8;
        }
        if idx < params.max_width_neg && !params.prev_lossless {
            let diff = round2(
                delta * i64::from(params.w_mult_neg) * (params.max_width_neg - idx) as i64,
                3 + DF_SHIFT,
            );
            let pos = params.boundary - 1 - idx;
            line[pos] = (i64::from(line[pos]) + diff).clamp(0, 255) as u8;
        }
    }
}

fn choice(
    boundary: usize,
    q_thr: i32,
    side_thr: i32,
    neg: usize,
    pos: usize,
) -> DeblockFilterChoice {
    DeblockFilterChoice {
        boundary,
        q_thr,
        side_thr,
        max_width_pos: pos,
        max_width_neg: neg,
        q_first: Q_FIRST,
    }
}

fn reference_choice(line_a: &[u16], line_b: &[u16], params: &DeblockFilterChoice) -> usize {
    let (q_thr, side_thr) = (i64::from(params.q_thr), i64::from(params.side_thr));
    if q_thr == 0 || side_thr == 0 {
        return 0;
    }
    let at = |line: &[u16], off: i64| i64::from(line[(params.boundary as i64 + off) as usize]);
    let avg = |lhs: i64, rhs: i64| (lhs + rhs + 1) >> 1;
    let sd: [i64; 4] = core::array::from_fn(|idx| {
        let off = idx as i64 - 2;
        avg(
            (at(line_a, off - 1) - 2 * at(line_a, off) + at(line_a, off + 1)).abs(),
            (at(line_b, off - 1) - 2 * at(line_b, off) + at(line_b, off + 1)).abs(),
        )
    });
    let end_diff = |neg: bool, dist: i64| {
        let (p0, p1, p2) = if neg {
            (-1, -dist - 1, -2)
        } else {
            (0, dist, 1)
        };
        avg(
            (at(line_a, p0) - at(line_a, p1) - dist * (at(line_a, p0) - at(line_a, p2))).abs(),
            (at(line_b, p0) - at(line_b, p1) - dist * (at(line_b, p0) - at(line_b, p2))).abs(),
        )
    };
    if sd[0] > side_thr || sd[3] > side_thr {
        return 0;
    }
    if params.max_width_pos == 1
        || sd[0] > (side_thr >> 2)
        || sd[3] > (side_thr >> 2)
        || sd[1] + sd[2] > q_thr * 4
    {
        return 1;
    }
    let end3 = (side_thr * 3) >> 4;
    if sd[0] > (side_thr >> 3)
        || sd[3] > (side_thr >> 3)
        || sd[1] + sd[2] > q_thr * 3
        || (params.max_width_neg > 2 && end_diff(true, 3) > end3)
        || end_diff(false, 3) > end3
    {
        return 2;
    }
    let (transition, mut prev) = ((sd[1] + sd[2]) << 4, 3usize);
    for dist in [4usize, 6, 8] {
        if dist > params.max_width_pos {
            break;
        }
        let (q4, e4, d2) = (
            q_thr * i64::from(params.q_first[dist - 4]),
            (side_thr * dist as i64) >> 4,
            dist.min(7) as i64,
        );
        if transition > q4
            || (params.max_width_neg >= d2 as usize && end_diff(true, d2) > e4)
            || end_diff(false, d2) > e4
        {
            return prev;
        }
        prev = dist;
    }
    params.max_width_pos
}

#[test]
fn sample_filter_strided_four_lane_and_validation() {
    let nz = |val| NonZeroUsize::new(val).unwrap();
    let mut line = [10u8, 20, 60, 50];
    deblock_sample_filter(
        &mut line,
        &sample_params(
            2,
            100,
            (2, 2),
            (25, 51, 51),
            (false, false),
            BitDepth::Eight,
        ),
    )
    .unwrap();
    assert_eq!(line, [18, 36, 44, 42]);

    let base = [40u8, 60, 50, 70, 55, 80, 45, 90, 35, 100];
    for params in [
        sample_params(4, 80, (3, 2), (19, 37, 51), (false, false), BitDepth::Eight),
        sample_params(
            4,
            200,
            (2, 3),
            (19, 51, 37),
            (false, false),
            BitDepth::Eight,
        ),
        sample_params(5, 20, (4, 4), (19, 28, 28), (false, false), BitDepth::Eight),
        sample_params(4, 80, (2, 2), (25, 51, 51), (true, false), BitDepth::Eight),
        sample_params(4, 80, (2, 2), (25, 51, 51), (false, true), BitDepth::Eight),
        sample_params(4, 100, (2, 2), (25, 51, 51), (true, true), BitDepth::Eight),
        sample_params(
            4,
            10_000,
            (2, 2),
            (32, 85, 85),
            (false, false),
            BitDepth::Eight,
        ),
    ] {
        let (mut got, mut exp) = (base, base);
        deblock_sample_filter(&mut got, &params).unwrap();
        reference_sample(&mut exp, &params);
        assert_eq!(got, exp);
    }
    let mut wide = [10u16, 1000, 5, 1020, 0, 1023];
    deblock_sample_filter(
        &mut wide,
        &sample_params(
            3,
            10_000,
            (2, 2),
            (32, 85, 85),
            (false, false),
            BitDepth::Ten,
        ),
    )
    .unwrap();
    assert!(wide.iter().all(|&val| val <= 1023));

    let (stride, bnd) = (32usize, 8 * 32 + 4);
    let grid: Vec<u16> = (0..17 * stride)
        .map(|i| (40 + (i / stride) * 7 + (i % stride) * 3) as u16)
        .collect();
    for (params, across, along) in [
        (
            sample_params(
                bnd,
                80,
                (6, 8),
                (17, 20, 15),
                (false, false),
                BitDepth::Eight,
            ),
            stride,
            1,
        ),
        (
            sample_params(
                bnd,
                i32::MAX,
                (6, 8),
                (i32::MAX, i32::MAX, i32::MAX),
                (false, false),
                BitDepth::Eight,
            ),
            stride,
            1,
        ),
        (
            sample_params(8, 80, (8, 8), (17, 20, 15), (false, false), BitDepth::Ten),
            1,
            stride,
        ),
    ] {
        let (mut exp, mut act) = (grid.clone(), grid.clone());
        for lane in 0..4 {
            deblock_sample_filter_strided(
                &mut exp,
                nz(across),
                &DeblockSampleFilter {
                    boundary: params.boundary + lane * along,
                    ..params
                },
            )
            .unwrap();
        }
        deblock_sample_filter_strided_4(&mut act, nz(across), nz(along), &params).unwrap();
        assert_eq!(act, exp);
    }

    let mut bad = [0u8; 8];
    for (len, bnd, neg, pos, is_param) in [
        (8, 4, 0, 2, true),
        (8, 4, 2, 9, true),
        (8, 1, 2, 2, false),
        (5, 4, 2, 2, false),
    ] {
        let err = deblock_sample_filter(
            &mut bad[..len],
            &sample_params(
                bnd,
                0,
                (neg, pos),
                (19, 51, 51),
                (false, false),
                BitDepth::Eight,
            ),
        )
        .unwrap_err();
        assert_eq!(matches!(err, ReconError::InvalidParameter { .. }), is_param);
    }
}

#[test]
fn tables_and_filter_choice_match_spec_and_oracle() {
    for (sz, ch, sb, want) in [
        (4, false, false, (1, 1)),
        (2, true, false, (1, 1)),
        (8, false, false, (3, 3)),
        (8, true, true, (2, 3)),
        (16, false, false, (6, 6)),
        (16, true, false, (4, 4)),
        (32, false, false, (8, 8)),
        (32, false, true, (6, 8)),
        (64, true, true, (2, 4)),
    ] {
        assert_eq!(deblock_filter_max_width(sz, ch, sb), want);
    }
    for (q_idx, bd, want) in [
        (0, BitDepth::Eight, 0),
        (400, BitDepth::Eight, 295),
        (10, BitDepth::Ten, 0),
        (100, BitDepth::Ten, 52),
    ] {
        assert_eq!(deblock_side_threshold_index(q_idx, bd), want);
    }
    for (off, bd, want) in [
        (100, BitDepth::Eight, 3),
        (-16, BitDepth::Eight, 0),
        (1678, BitDepth::Eight, 52),
        (100, BitDepth::Ten, 13),
    ] {
        assert_eq!(deblock_adaptive_filter_strength(40, off, bd).1, want);
    }
    for (lvl, bd) in [(40u32, BitDepth::Eight), (200, BitDepth::Ten)] {
        assert_eq!(
            deblock_adaptive_filter_strength(lvl, 0, bd).0,
            (((i64::from(quantizer_value(lvl, 0, bd)) + 4) >> 3) >> 6) as i32
        );
    }

    let flat = [128u16; 17];
    assert!(matches!(
        deblock_filter_choice(&flat, &flat, &choice(8, 50, 500, 8, 9)),
        Err(ReconError::InvalidParameter { .. })
    ));
    assert!(matches!(
        deblock_filter_choice(&flat[..10], &flat[..10], &choice(8, 50, 500, 8, 8)),
        Err(ReconError::InvalidBounds { .. })
    ));
    let (mut state, widths, thrs) = (
        0x0123_4567_89ab_cdefu64,
        [1usize, 2, 3, 4, 6, 8],
        [0i32, 5, 50, 500, 5000],
    );
    for _ in 0..1000 {
        let mut next = |bound: u64| (crate::lcg_next(&mut state) % bound) as usize;
        let (line_a, line_b): ([u16; 17], [u16; 17]) = (
            core::array::from_fn(|_| next(512) as u16),
            core::array::from_fn(|_| next(512) as u16),
        );
        let pos = widths[next(6)];
        let cfg = choice(
            8,
            thrs[next(5)],
            thrs[next(5)],
            widths[next(6)].min(pos).max(1),
            pos,
        );
        assert_eq!(
            deblock_filter_choice(&line_a, &line_b, &cfg).unwrap(),
            reference_choice(&line_a, &line_b, &cfg)
        );
    }
    let (stride, bnd) = (23usize, 8 * 23 + 4);
    let mut plane = vec![0u16; 17 * stride];
    let (line_a, line_b): ([u16; 17], [u16; 17]) = (
        core::array::from_fn(|i| 40 + i as u16 * 5),
        core::array::from_fn(|i| 42 + i as u16 * 4),
    );
    for idx in 0..17 {
        (plane[idx * stride + 4], plane[idx * stride + 7]) = (line_a[idx], line_b[idx]);
    }
    let cfg = choice(8, 80, 200, 6, 8);
    assert_eq!(
        deblock_filter_choice_strided(
            &plane,
            bnd + 3,
            NonZeroUsize::new(stride).unwrap(),
            &DeblockFilterChoice {
                boundary: bnd,
                ..cfg
            }
        )
        .unwrap(),
        deblock_filter_choice(&line_a, &line_b, &cfg).unwrap()
    );
}
