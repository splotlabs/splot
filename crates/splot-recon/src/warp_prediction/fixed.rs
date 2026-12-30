// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Two word rows per vector when the filter phases repeat down the block.

use fearless_simd::{i16x32, prelude::*, u8x64, u16x16};
use splot_core::simd::lanes_from_fn;

use super::{
    INTER_ROUND0, ProjectedCenter, WARP_FILTER_CENTER, WARPED_TAPS, WARPEDDIFF_PREC_BITS,
    WarpShear, WarpedTaps, column_weights, eight_bit::NATURAL, uniform_weights, warp_taps,
};

#[inline(always)]
fn weights<S: Simd>(
    simd: S,
    (taps, natural): (&WarpedTaps, &[u8]),
    phase: i32,
    step: i32,
) -> [i16x32<S>; 4] {
    let row = if step == 0 {
        uniform_weights(simd, taps, phase)
    } else if step.unsigned_abs() <= 1 << WARPEDDIFF_PREC_BITS {
        return adjacent_phases(simd, natural, phase, step);
    } else {
        column_weights(
            simd,
            lanes_from_fn(
                #[inline(always)]
                |i| warp_taps(simd, taps, phase + step * (i as i32 - 4)),
            ),
        )
    };
    row.map(
        #[inline(always)]
        |pair| pair.combine(pair),
    )
}

/// At most one phase per column means all eight filters fit in one
/// 64-byte load. Each tap index is duplicated in both bytes of a word
/// so the arithmetic shift sign-extends the selected byte.
#[inline(always)]
fn adjacent_phases<S: Simd>(simd: S, natural: &[u8], phase: i32, step: i32) -> [i16x32<S>; 4] {
    const BITS: u32 = WARPEDDIFF_PREC_BITS;
    let bias = phase + (1 << (BITS - 1)) + (WARP_FILTER_CENTER << BITS);
    let first = (bias + (-4 * step).min(3 * step)) >> BITS;
    let rows = u8x64::from_slice(simd, &natural[8 * first as usize..][..64]);
    let start = (bias - (first << BITS)) as i16;
    let col = i16x32::load_array(
        simd,
        lanes_from_fn(
            #[inline(always)]
            |i| (i / 2 % 8) as i16 - 4,
        ),
    );
    let local = (col * step as i16 + start) >> BITS;
    let tap = i16x32::load_array(
        simd,
        lanes_from_fn(
            #[inline(always)]
            |i| (i % 2 * 0x101) as i16,
        ),
    );
    let idx = (local * (8 * 0x101i16) + tap).bitcast::<u8x64<S>>();
    lanes_from_fn(
        #[inline(always)]
        |i| {
            let taps = simd.swizzle_dyn_u8x64(rows, idx + (i * 2) as u8);
            taps.bitcast::<i16x32<S>>() >> 8
        },
    )
}

/// In each half, take adjacent words at offsets (0,1), (1,2), ... (7,8)
/// relative to this pair of taps. The swizzle indexes bytes.
#[inline(always)]
fn adjacent<S: Simd, const PAIR: usize>(simd: S, src: i16x32<S>) -> i16x32<S> {
    let offsets = u8x64::load_array(
        simd,
        lanes_from_fn(
            #[inline(always)]
            |i| {
                let word = i / 2;
                let sample = word / 16 * 16 + word % 16 / 2 + word % 2 + 2 * PAIR;
                (2 * sample + i % 2) as u8
            },
        ),
    );
    simd.swizzle_dyn_i16x32(src, offsets)
}

#[inline]
pub(super) fn section(
    wide: fearless_simd::Avx512,
    samples: &[u16],
    stride: usize,
    center: &ProjectedCenter,
    shear: &WarpShear,
    round: u32,
) -> [[i32; 8]; 8] {
    let tables = (&**WARPED_TAPS, NATURAL.as_flattened());
    wide.vectorize(
        #[inline(always)]
        || filter(wide, samples, stride, center, shear, round, tables),
    )
}

#[inline(always)]
fn filter<S: Simd>(
    simd: S,
    samples: &[u16],
    stride: usize,
    center: &ProjectedCenter,
    shear: &WarpShear,
    round: u32,
    tables: (&WarpedTaps, &[u8]),
) -> [[i32; 8]; 8] {
    let row = {
        #[inline(always)]
        |i: usize| u16x16::from_slice(simd, &samples[i * stride..][..16]).cast_signed()
    };
    let taps = weights(simd, tables, center.sx4, shear.alpha);
    let vertical = weights(simd, tables, center.sy4, shear.gamma);
    let horizontal = {
        #[inline(always)]
        |y: usize| {
            let src = row(y).combine(row((y + 1).min(14)));
            let sum = adjacent::<_, 0>(simd, src).pairwise_dot_product(taps[0])
                + adjacent::<_, 1>(simd, src).pairwise_dot_product(taps[1])
                + adjacent::<_, 2>(simd, src).pairwise_dot_product(taps[2])
                + adjacent::<_, 3>(simd, src).pairwise_dot_product(taps[3]);
            let (lo, hi) = ((sum + (1i32 << (INTER_ROUND0 - 1))) >> INTER_ROUND0).split();
            lo.saturating_narrow(hi)
        }
    };
    let indices = u8x64::load_array(
        simd,
        lanes_from_fn(
            #[inline(always)]
            |i| {
                let word = i / 2;
                let sample = word / 16 * 8 + word % 16 / 2 + word % 2 * 8;
                (2 * sample + i % 2) as u8
            },
        ),
    );
    let mut prev = horizontal(0);
    let mut next = {
        #[inline(always)]
        |y: usize| {
            let cur = horizontal(y);
            let pair = simd.swizzle_dyn_i16x32(prev.combine(cur), indices);
            prev = cur;
            pair
        }
    };
    let pairs = [
        next(2),
        next(4),
        next(6),
        next(8),
        next(10),
        next(12),
        next(14),
    ];
    let mut out = [[0; 8]; 8];
    for r in 0..4 {
        let sum = pairs[r].pairwise_dot_product(vertical[0])
            + pairs[r + 1].pairwise_dot_product(vertical[1])
            + pairs[r + 2].pairwise_dot_product(vertical[2])
            + pairs[r + 3].pairwise_dot_product(vertical[3]);
        let (lo, hi) = ((sum + (1i32 << (round - 1))) >> round).split();
        out[2 * r] = lo.to_array();
        out[2 * r + 1] = hi.to_array();
    }
    out
}
