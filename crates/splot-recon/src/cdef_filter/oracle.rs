// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Scalar AV2 § 7.18 CDEF reference oracles for tests.

#[cfg(test)]
use super::{CDEF_DIRECTIONS, CdefBlockFilter};
use super::{DIV_TABLE, cdef_primary_taps, constrain_damping_adj};

/// One CDEF directional neighbour fetched by the caller's `cdef_get_at`.
#[derive(Clone, Copy, Debug)]
pub struct CdefTap {
    /// Sample value (ignored when `!available`).
    pub value: i32,
    /// Whether the candidate position was inside the filter region.
    pub available: bool,
}

/// AV2 § 7.18.3 per-sample primary/secondary tap inputs for one output sample.
#[derive(Clone, Copy, Debug)]
pub struct CdefSampleTaps {
    /// Center sample value (`x`).
    pub center: i32,
    /// Primary taps `[k][sign_index]`.
    pub primary: [[CdefTap; 2]; 2],
    /// Secondary taps `[k][sign_index][dir_off_index]`.
    pub secondary: [[[CdefTap; 2]; 2]; 2],
}

/// AV2 § 7.18.3 per-sample CDEF filter oracle.
pub fn cdef_filter_sample(
    taps: &CdefSampleTaps,
    pri_str: i32,
    sec_str: i32,
    damping: i32,
    coeff_shift: u32,
) -> i32 {
    let (pri_taps, sec_taps) = (cdef_primary_taps(pri_str, coeff_shift), [2, 1]);
    let (pri_adj, sec_adj) = (
        constrain_damping_adj(pri_str, damping),
        constrain_damping_adj(sec_str, damping),
    );
    let (mut sum, mut min, mut max) = (0i32, taps.center, taps.center);
    let mut accum = |tap: CdefTap, weight: i32, str_: i32, adj: i32| {
        if tap.available {
            sum += weight * constrain_with_adj(tap.value - taps.center, str_, adj);
            min = min.min(tap.value);
            max = max.max(tap.value);
        }
    };
    for tap_idx in 0..2 {
        for sign_idx in 0..2 {
            accum(
                taps.primary[tap_idx][sign_idx],
                pri_taps[tap_idx],
                pri_str,
                pri_adj,
            );
            for dir_off in 0..2 {
                accum(
                    taps.secondary[tap_idx][sign_idx][dir_off],
                    sec_taps[tap_idx],
                    sec_str,
                    sec_adj,
                );
            }
        }
    }
    (taps.center + ((8 + sum - i32::from(sum < 0)) >> 4)).clamp(min, max)
}

pub(super) const fn constrain_with_adj(diff: i32, threshold: i32, damping_adj: i32) -> i32 {
    if threshold == 0 {
        return 0;
    }
    let abs = diff.abs();
    let reduced = threshold - (abs >> damping_adj);
    let mag = if reduced < 0 {
        0
    } else if reduced > abs {
        abs
    } else {
        reduced
    };
    if diff < 0 { -mag } else { mag }
}

/// AV2 § 7.18.2 CDEF direction search over an 8x8 pre-shifted block.
pub fn cdef_direction(block: &[[i32; 8]; 8]) -> (usize, i32) {
    debug_assert!(block.iter().flatten().all(|&x| (-128..=127).contains(&x)));
    let mut partial = [[0i32; 15]; 8];
    for (row_idx, row) in block.iter().enumerate() {
        for (col_idx, &val) in row.iter().enumerate() {
            for (dir, slot) in [
                row_idx + col_idx,
                row_idx + col_idx / 2,
                row_idx,
                3 + row_idx - col_idx / 2,
                7 + row_idx - col_idx,
                3 - row_idx / 2 + col_idx,
                col_idx,
                row_idx / 2 + col_idx,
            ]
            .into_iter()
            .enumerate()
            {
                partial[dir][slot] += val;
            }
        }
    }
    let sq = |v: i32| v * v;
    let mut cost = [0i32; 8];
    for dir in [2, 6] {
        cost[dir] = (0..8).map(|i| sq(partial[dir][i])).sum::<i32>() * DIV_TABLE[8];
    }
    for dir in [0, 4] {
        cost[dir] = (0..7)
            .map(|i| (sq(partial[dir][i]) + sq(partial[dir][14 - i])) * DIV_TABLE[i + 1])
            .sum::<i32>()
            + sq(partial[dir][7]) * DIV_TABLE[8];
    }
    for dir in [1, 3, 5, 7] {
        cost[dir] = (0..5).map(|j| sq(partial[dir][3 + j])).sum::<i32>() * DIV_TABLE[8]
            + (0..3)
                .map(|j| (sq(partial[dir][j]) + sq(partial[dir][10 - j])) * DIV_TABLE[2 * j + 2])
                .sum::<i32>();
    }
    let (mut best_cost, mut y_dir) = (0, 0);
    for (dir, &val) in cost.iter().enumerate() {
        if val > best_cost {
            (best_cost, y_dir) = (val, dir);
        }
    }
    (y_dir, (best_cost - cost[(y_dir + 4) & 7]) >> 10)
}

#[cfg(test)]
pub(super) fn reference_sample(
    filter: &CdefBlockFilter,
    at: impl Fn(isize, isize) -> CdefTap,
) -> i32 {
    let fetch = |dir: usize, k: usize, sign: isize| {
        let [dy, dx] = CDEF_DIRECTIONS[dir & 7][k];
        at(sign * dy as isize, sign * dx as isize)
    };
    let taps = CdefSampleTaps {
        center: at(0, 0).value,
        primary: core::array::from_fn(|k| [-1, 1].map(|s| fetch(filter.dir, k, s))),
        secondary: core::array::from_fn(|k| {
            [-1, 1].map(|s| [fetch(filter.dir + 6, k, s), fetch(filter.dir + 2, k, s)])
        }),
    };
    cdef_filter_sample(
        &taps,
        filter.pri_str,
        filter.sec_str,
        filter.damping,
        filter.coeff_shift,
    )
}
