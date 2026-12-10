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
    let pri_taps = cdef_primary_taps(pri_str, coeff_shift);
    let sec_taps = [2, 1];
    let pri_adj = constrain_damping_adj(pri_str, damping);
    let sec_adj = constrain_damping_adj(sec_str, damping);
    let mut sum = 0i32;
    let (mut min, mut max) = (taps.center, taps.center);
    for k in 0..2 {
        for s_idx in 0..2 {
            let p = taps.primary[k][s_idx];
            if p.available {
                sum += pri_taps[k] * constrain_with_adj(p.value - taps.center, pri_str, pri_adj);
                max = max.max(p.value);
                min = min.min(p.value);
            }
            for dir_off in 0..2 {
                let s = taps.secondary[k][s_idx][dir_off];
                if s.available {
                    sum +=
                        sec_taps[k] * constrain_with_adj(s.value - taps.center, sec_str, sec_adj);
                    max = max.max(s.value);
                    min = min.min(s.value);
                }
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
    for (i, row) in block.iter().enumerate() {
        for (j, &x) in row.iter().enumerate() {
            partial[0][i + j] += x;
            partial[1][i + j / 2] += x;
            partial[2][i] += x;
            partial[3][3 + i - j / 2] += x;
            partial[4][7 + i - j] += x;
            partial[5][3 - i / 2 + j] += x;
            partial[6][j] += x;
            partial[7][i / 2 + j] += x;
        }
    }
    let sq = |v: i32| v * v;
    let mut cost = [0i32; 8];
    for i in 0..8 {
        cost[2] += sq(partial[2][i]);
        cost[6] += sq(partial[6][i]);
    }
    cost[2] *= DIV_TABLE[8];
    cost[6] *= DIV_TABLE[8];
    for d in [0, 4] {
        for i in 0..7 {
            cost[d] += (sq(partial[d][i]) + sq(partial[d][14 - i])) * DIV_TABLE[i + 1];
        }
        cost[d] += sq(partial[d][7]) * DIV_TABLE[8];
    }
    for i in (1..8).step_by(2) {
        for j in 0..5 {
            cost[i] += sq(partial[i][3 + j]);
        }
        cost[i] *= DIV_TABLE[8];
        for j in 0..3 {
            cost[i] += (sq(partial[i][j]) + sq(partial[i][10 - j])) * DIV_TABLE[2 * j + 2];
        }
    }
    let (mut best_cost, mut y_dir) = (0, 0);
    for (i, &c) in cost.iter().enumerate() {
        if c > best_cost {
            (best_cost, y_dir) = (c, i);
        }
    }
    (y_dir, (best_cost - cost[(y_dir + 4) & 7]) >> 10)
}

#[cfg(test)]
pub(super) fn reference_sample(
    filter: &CdefBlockFilter,
    at: impl Fn(isize, isize) -> CdefTap,
) -> i32 {
    let center = at(0, 0);
    let mut taps = CdefSampleTaps {
        center: center.value,
        primary: [[center; 2]; 2],
        secondary: [[[center; 2]; 2]; 2],
    };
    let fetch = |dir: usize, k: usize, sign: isize| {
        let [dy, dx] = CDEF_DIRECTIONS[dir & 7][k];
        at(sign * dy as isize, sign * dx as isize)
    };
    for k in 0..2 {
        for (i, sign) in [-1, 1].into_iter().enumerate() {
            taps.primary[k][i] = fetch(filter.dir, k, sign);
            taps.secondary[k][i] = [
                fetch(filter.dir + 6, k, sign),
                fetch(filter.dir + 2, k, sign),
            ];
        }
    }
    cdef_filter_sample(
        &taps,
        filter.pri_str,
        filter.sec_str,
        filter.damping,
        filter.coeff_shift,
    )
}
