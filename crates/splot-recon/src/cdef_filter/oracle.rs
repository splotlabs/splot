// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Scalar AV2 § 7.18 CDEF reference oracles for tests.

use fearless_simd::{SimdBase, i16x8};

use super::{cdef_direction_rows, cdef_primary_taps, constrain_damping_adj};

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

/// AV2 § 7.18.2 CDEF direction search over an 8x8 pre-shifted block.
pub fn cdef_direction(block: &[[i32; 8]; 8]) -> (usize, i32) {
    debug_assert!(block.iter().flatten().all(|&x| (-128..=127).contains(&x)));
    let rows = block.map(|row| row.map(|x| x as i16));
    let Some(backend) = crate::auto_backend() else {
        return (0, 0);
    };
    splot_core::with_simd!(backend, simd => cdef_direction_rows(
        simd,
        rows.map(|row| i16x8::from_slice(simd, &row)),
    ))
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
