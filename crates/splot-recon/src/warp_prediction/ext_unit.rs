// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The two passes of an unscaled § 7.13.3.20 extended-warp 4x4 unit as `i16` multiply-adds.

use super::{EXT_WARP_TAPS, INTER_ROUND0};
use fearless_simd::{Simd, i16x8, i16x16, i32x8, prelude::*};
use splot_core::tables::warp_filter::EXT_WARPED_FILTERS;

const PHASES: usize = EXT_WARPED_FILTERS.len();

const PAIRS: [[[i16; 16]; EXT_WARP_TAPS / 2]; PHASES] = {
    let mut pairs = [[[0; 16]; EXT_WARP_TAPS / 2]; PHASES];
    let mut phase = 0;
    while phase < PHASES {
        let mut lane = 0;
        while lane < 16 * (EXT_WARP_TAPS / 2) {
            pairs[phase][lane / 16][lane % 16] =
                EXT_WARPED_FILTERS[phase][2 * (lane / 16) + lane % 2] as i16;
            lane += 1;
        }
        phase += 1;
    }
    pairs
};

#[cfg(target_arch = "aarch64")]
fn phase_taps(phase: usize) -> [i16; 8] {
    let p = &PAIRS[phase % PHASES];
    [p[0][0], p[0][1], p[1][0], p[1][1], p[2][0], p[2][1], 0, 0]
}

#[cfg(target_arch = "aarch64")]
mod neon_ext {
    use super::INTER_ROUND0;
    use core::arch::aarch64::*;
    use fearless_simd::{Neon, SimdBase, SimdCombine, SimdFrom, SimdInto, i16x8, i32x4};

    macro_rules! dot6 {
        ($sum:ident, $taps:ident, $f:expr) => {{
            $sum = vmlal_laneq_s16::<0>($sum, $f(0), $taps);
            $sum = vmlal_laneq_s16::<1>($sum, $f(1), $taps);
            $sum = vmlal_laneq_s16::<2>($sum, $f(2), $taps);
            $sum = vmlal_laneq_s16::<3>($sum, $f(3), $taps);
            $sum = vmlal_laneq_s16::<4>($sum, $f(4), $taps);
            $sum = vmlal_laneq_s16::<5>($sum, $f(5), $taps);
        }};
    }

    fearless_simd::kernel! {
        #[inline(always)]
        pub(super) fn horizontal_pair(t: Neon, top: [[i16; 8]; 2], bottom: [[i16; 8]; 2], taps: &[i16; 8]) -> [i16; 8] {
            let taps: int16x8_t = i16x8::load_array_ref(t, taps).into();
            let row_sum = |pair: [[i16; 8]; 2]| -> int16x4_t {
                let [a, b]: [int16x8_t; 2] = pair.map(|r| i16x8::load_array(t, r).into());
                let (w0, w4, w1, w5) = (vget_low_s16(a), vget_high_s16(a), vget_low_s16(b), vget_high_s16(b));
                let w = [w0, w1, vext_s16::<2>(w0, w4), vext_s16::<2>(w1, w5), w4, w5];
                let mut sum = vdupq_n_s32(1 << (INTER_ROUND0 - 1));
                dot6!(sum, taps, |k: usize| w[k]);
                vqshrn_n_s32::<{ INTER_ROUND0 as i32 }>(sum)
            };
            i16x8::<Neon>::simd_from(t, vcombine_s16(row_sum(top), row_sum(bottom))).to_array()
        }
    }

    fearless_simd::kernel! {
        #[inline(always)]
        pub(super) fn vertical(t: Neon, intermediate: [[i16; 8]; 5], taps: &[i16; 8], round1: u32) -> [[i32; 8]; 2] {
            let taps: int16x8_t = i16x8::load_array_ref(t, taps).into();
            let rows = intermediate.map(|r| { let v: int16x8_t = i16x8::load_array(t, r).into(); [vget_low_s16(v), vget_high_s16(v)] });
            let (bias, shift) = (vdupq_n_s32(1 << (round1 - 1)), vdupq_n_s32(-(round1 as i32)));
            let out: [i32x4<Neon>; 4] = core::array::from_fn(|r| {
                let mut sum = bias;
                dot6!(sum, taps, |k: usize| rows[(r + k) / 2][(r + k) & 1]);
                vshlq_s32(sum, shift).simd_into(t)
            });
            [out[0].combine(out[1]).to_array(), out[2].combine(out[3]).to_array()]
        }
    }
}

/// The first pass over nine rows, two rows per vector; `load` gives a row from its first and from its second column.
#[expect(clippy::inline_always)]
#[inline(always)]
pub(super) fn horizontal<S: Simd>(
    simd: S,
    phase: usize,
    load: impl Fn(usize) -> [i16x8<S>; 2],
) -> [i16x8<S>; 5] {
    #[cfg(target_arch = "aarch64")]
    if let Some(neon) = simd.level().as_neon() {
        let taps = &phase_taps(phase);
        return core::array::from_fn(|pair| {
            let top = load(2 * pair).map(SimdBase::to_array);
            let bottom = if pair < 4 {
                load(2 * pair + 1).map(SimdBase::to_array)
            } else {
                top
            };
            i16x8::load_array(simd, neon_ext::horizontal_pair(neon, top, bottom, taps))
        });
    }
    let pairs = &PAIRS[phase % PHASES];
    let mut rows = [i16x8::splat(simd, 0); 5];
    for (pair, rows) in rows.iter_mut().enumerate() {
        let ([top0, top1], [bottom0, bottom1]) = (load(2 * pair), load((2 * pair + 1).min(8)));
        let (top, bottom) = (top0.interleave(top1), bottom0.interleave(bottom1));
        let (near, far) = (top.0.combine(bottom.0), top.1.combine(bottom.1));
        let mid = near.slide_within_blocks::<4>(far);
        let mut sum = i32x8::splat(simd, 1 << (INTER_ROUND0 - 1));
        for (lanes, weights) in [near, mid, far].into_iter().zip(pairs) {
            sum += lanes.pairwise_dot_product(i16x16::load_array_ref(simd, weights));
        }
        let (low, high) = (sum >> INTER_ROUND0).split();
        *rows = low.saturating_narrow(high);
    }
    rows
}

#[expect(clippy::inline_always)]
#[inline(always)]
pub(super) fn vertical<S: Simd>(
    simd: S,
    intermediate: &[i16x8<S>; 5],
    phase: usize,
    round1: u32,
) -> [i32x8<S>; 2] {
    #[cfg(target_arch = "aarch64")]
    if let Some(neon) = simd.level().as_neon() {
        let out = neon_ext::vertical(
            neon,
            intermediate.map(SimdBase::to_array),
            &phase_taps(phase),
            round1,
        );
        return out.map(|row| i32x8::load_array(simd, row));
    }
    let pairs = &PAIRS[phase % PHASES];
    let bias = i32x8::splat(simd, 1 << (round1 - 1));
    let (mut low, mut high) = (bias, bias);
    for (pair, weights) in pairs.iter().enumerate() {
        let (a0, a1) = (intermediate[pair], intermediate[pair + 1]);
        let b0 = a0.slide::<4>(a1);
        let b1 = a1.slide::<4>(intermediate[pair + 2]);
        let weights = i16x16::load_array_ref(simd, weights);
        let (near, far) = (a0.interleave(b0), a1.interleave(b1));
        low += near.0.combine(far.0).pairwise_dot_product(weights);
        high += near.1.combine(far.1).pairwise_dot_product(weights);
    }
    let ((row0, row2), (row1, row3)) = ((low >> round1).split(), (high >> round1).split());
    [row0.combine(row1), row2.combine(row3)]
}
