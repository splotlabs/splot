// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The x86_64 form of the § 7.13.3.9 sums of an 8x8 optical-flow unit: rows in pairs, row `2k` in the low 128-bit block of pair `k` and row `2k + 1` in the high block, so that one 256-bit operation and one `pmaddwd` serve two rows and the sums need no recombination.

use fearless_simd::{i16x8, i16x16, i32x8, prelude::*, u8x32};

use super::{edge_round, gradient_16};

const REVERSE: [u8; 32] = {
    let mut out = [0; 32];
    let mut byte = 0;
    while byte < 32 {
        out[byte] = ((byte / 16) * 16 + 14 - (byte % 16) / 2 * 2 + byte % 2) as u8;
        byte += 1;
    }
    out
};

#[expect(clippy::inline_always, reason = "per-unit optical-flow hot path")]
#[inline(always)]
pub(super) fn sums<S: Simd>(
    simd: S,
    weighted: [i16x16<S>; 4],
    difference: [i16x16<S>; 4],
) -> [[i32x8<S>; 5]; 2] {
    let blocks = weighted.map(SimdSplit::split);
    let join = |low: i16x8<S>, high: i16x8<S>| low.combine(high);
    let first = join(blocks[0].0, blocks[0].0);
    let shifted = [
        join(blocks[0].1, blocks[1].0),
        join(blocks[1].1, blocks[2].0),
        join(blocks[2].1, blocks[3].0),
        join(blocks[3].1, blocks[3].1),
    ];
    let near = [
        [shifted[0], first],
        [shifted[1], shifted[0]],
        [shifted[2], shifted[1]],
        [shifted[3], shifted[2]],
    ];
    let far = [
        [weighted[1], first],
        [weighted[2], weighted[0]],
        [weighted[3], weighted[1]],
        [shifted[3], weighted[2]],
    ];
    let reverse = u8x32::load_array(simd, REVERSE);
    let mut halves = [[i32x8::splat(simd, 0); 5]; 2];
    for pair in 0..4 {
        let rows = weighted[pair];
        let reversed = rows.swizzle_dyn_within_blocks(reverse);
        let next = rows.slide_within_blocks::<1>(reversed);
        let prev = reversed.slide_within_blocks::<7>(rows);
        let u = gradient_16(
            [next, prev],
            [
                next.slide_within_blocks::<1>(reversed),
                reversed.slide_within_blocks::<7>(prev),
            ],
            |magnitude| edge_round(magnitude, 0x8181),
        );
        let v = match pair {
            0 => gradient_16(near[0], far[0], |magnitude| edge_round(magnitude, 0x00ff)),
            3 => gradient_16(near[3], far[3], |magnitude| edge_round(magnitude, 0xff00)),
            _ => gradient_16(near[pair], far[pair], |magnitude| (magnitude + 64) >> 7),
        };
        let w = difference[pair];
        let sums = &mut halves[pair / 2];
        sums[0] += u.pairwise_dot_product(u);
        sums[1] += v.pairwise_dot_product(v);
        sums[2] += u.pairwise_dot_product(v);
        sums[3] += u.pairwise_dot_product(w);
        sums[4] += v.pairwise_dot_product(w);
    }
    halves
}
