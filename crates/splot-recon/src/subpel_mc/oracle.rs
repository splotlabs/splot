// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Scalar reference calculations for interpolation fixtures.

use super::*;
use crate::math::round2_i32;

/// Combines two compound samples with the specified forward weight.
pub fn blend_compound_average_weighted_sample(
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
    // Select the specification table independently of production dispatch.
    let filter = |dimension: usize| match (p.interp, dimension <= 4) {
        (InterpolationFilter::EightTap, false) => 0,
        (InterpolationFilter::EightTapSmooth, false) => 1,
        (InterpolationFilter::EightTapSharp, false) => 2,
        (InterpolationFilter::Bilinear, _) => 3,
        (InterpolationFilter::EightTap | InterpolationFilter::EightTapSharp, true) => 4,
        (InterpolationFilter::EightTapSmooth, true) => 5,
    };
    let (hf, vf) = (filter(p.w), filter(p.h));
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

/// Computes clipped samples with the scalar specification equations.
pub fn reference_subpel(s: &[u16], rw: usize, rh: usize, p: &SubpelPredictParams) -> Vec<u16> {
    let max = i64::from(p.bit_depth.max_sample());
    reference_subpel_values(s, rw, rh, p, INTER_ROUND1_NON_COMPOUND)
        .into_iter()
        .map(|v| v.clamp(0, max) as u16)
        .collect()
}

/// Computes unrounded compound intermediates with the scalar specification equations.
pub fn reference_subpel_compound(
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
