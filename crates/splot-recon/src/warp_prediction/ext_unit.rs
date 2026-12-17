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

/// The first pass over nine rows, two rows per vector; `load` gives a row from its first and from its second column.
#[expect(clippy::inline_always)]
#[inline(always)]
pub(super) fn horizontal<S: Simd>(
    simd: S,
    phase: usize,
    load: impl Fn(usize) -> [i16x8<S>; 2],
) -> [i16x8<S>; 5] {
    let pairs = &PAIRS[phase % PHASES];
    splot_core::simd::lanes_from_fn(
        #[inline(always)]
        |pair| {
            let [top, bottom] = [2 * pair, (2 * pair + 1).min(8)].map(|row| {
                let [first, second] = load(row);
                first.interleave(second)
            });
            let (near, far) = (top.0.combine(bottom.0), top.1.combine(bottom.1));
            let mid = near.slide_within_blocks::<4>(far);
            let mut sum = i32x8::splat(simd, 1 << (INTER_ROUND0 - 1));
            for (lanes, weights) in [near, mid, far].into_iter().zip(pairs) {
                sum += lanes.pairwise_dot_product(i16x16::load_array_ref(simd, weights));
            }
            let (low, high) = (sum >> INTER_ROUND0).split();
            low.saturating_narrow(high)
        },
    )
}

#[expect(clippy::inline_always)]
#[inline(always)]
pub(super) fn vertical<S: Simd>(
    simd: S,
    intermediate: &[i16x8<S>; 5],
    phase: usize,
    round1: u32,
) -> [i32x8<S>; 2] {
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
