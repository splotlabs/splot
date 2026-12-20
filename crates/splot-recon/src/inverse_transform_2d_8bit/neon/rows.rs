// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The row pass: each row's outputs in lanes, one `smlal` by lane per product, `DCT` rows split into even and odd inputs at every length.

use core::arch::aarch64::*;

use fearless_simd::Neon;

use super::{DCT_TABLES, DctTables, Half, Pass, get16, lanes, reverse, tables};

macro_rules! mac4 {
    ($t:ident, $acc:ident, $k:expr, $x:expr; $($j:literal $l:literal),*) => {
        $(
            $acc = vmlal_laneq_s16::<$l>($acc, vget_low_s16(lanes($t, &$k[$j][0])), $x);
        )*
    };
}

macro_rules! mac8 {
    ($t:ident, $lo:ident, $hi:ident, $k:expr, $j0:literal, $g:literal, $x:expr) => {
        mac8!(@ $t, $lo, $hi, $k, $j0, $g, $x; 0 1 2 3 4 5 6 7)
    };
    (@ $t:ident, $lo:ident, $hi:ident, $k:expr, $j0:literal, $g:literal, $x:expr; $($l:literal)*) => {
        $(
            let kv = lanes($t, &$k[$j0 + $l][$g]);
            $lo = vmlal_laneq_s16::<$l>($lo, vget_low_s16(kv), $x);
            $hi = vmlal_high_laneq_s16::<$l>($hi, kv, $x);
        )*
    };
}

macro_rules! four {
    ($t:ident, $k:expr, $x:expr) => {{
        let (mut a, mut b, k, x) = (vdupq_n_s32(0), vdupq_n_s32(0), $k, $x);
        mac4!($t, a, k, x; 0 0, 1 1, 2 2, 3 3);
        mac4!($t, b, k, x; 0 4, 1 5, 2 6, 3 7);
        [a, b]
    }};
}

macro_rules! eight {
    ($t:ident, $k:expr, $x:expr) => {{
        let (mut lo, mut hi, k, x) = (vdupq_n_s32(0), vdupq_n_s32(0), $k, $x);
        mac8!($t, lo, hi, k, 0, 0, x);
        [lo, hi]
    }};
    ($t:ident, $k:expr, $x:expr; $($l:literal)*) => {{
        let (mut lo, mut hi, k, x) = (vdupq_n_s32(0), vdupq_n_s32(0), $k, $x);
        mac8!(@ $t, lo, hi, k, 0, 0, x; $($l)*);
        [lo, hi]
    }};
}

macro_rules! sixteen {
    ($t:ident, $k:expr, $x:expr) => {{
        let ([mut a, mut b, mut c, mut d], k, [x0, x1]) = ([vdupq_n_s32(0); 4], $k, $x);
        mac8!($t, a, b, k, 0, 0, x0);
        mac8!($t, c, d, k, 0, 1, x0);
        mac8!($t, a, b, k, 8, 0, x1);
        mac8!($t, c, d, k, 8, 1, x1);
        [a, b, c, d]
    }};
    ($t:ident, $k:expr, $x0:expr; $($l:literal)*) => {{
        let ([mut a, mut b, mut c, mut d], k, x0) = ([vdupq_n_s32(0); 4], $k, $x0);
        mac8!(@ $t, a, b, k, 0, 0, x0; $($l)*);
        mac8!(@ $t, c, d, k, 0, 1, x0; $($l)*);
        [a, b, c, d]
    }};
}

macro_rules! dct8_from {
    ($even:expr, $odd:expr) => {{
        let (even, odd) = ($even, $odd);
        [vaddq_s32(even, odd), reverse(vsubq_s32(even, odd))]
    }};
}

macro_rules! dct8 {
    ($t:ident, $k:expr, $x:expr) => {{
        let (mut even, mut odd, [x]) = (vdupq_n_s32(0), vdupq_n_s32(0), $x);
        let k: &DctTables = $k;
        mac4!($t, even, k.0, x; 0 0, 1 2, 2 4, 3 6);
        mac4!($t, odd, k.1, x; 0 1, 1 3, 2 5, 3 7);
        dct8_from!(even, odd)
    }};
    ($t:ident, $k:expr, $x:expr; half) => {{
        let (mut even, mut odd, x) = (vdupq_n_s32(0), vdupq_n_s32(0), $x);
        let k: &DctTables = $k;
        mac4!($t, even, k.0, x; 0 0, 1 2);
        mac4!($t, odd, k.1, x; 0 1, 1 3);
        dct8_from!(even, odd)
    }};
    ($t:ident, $k:expr, $x:expr; qtr) => {{
        let (mut even, mut odd, x) = (vdupq_n_s32(0), vdupq_n_s32(0), $x);
        let k: &DctTables = $k;
        mac4!($t, even, k.0, x; 0 0);
        mac4!($t, odd, k.1, x; 0 1);
        dct8_from!(even, odd)
    }};
}

macro_rules! dct16_from {
    ($even:expr, $odd:expr) => {{
        let ([e0, e1], [o0, o1]) = ($even, $odd);
        [
            vaddq_s32(e0, o0),
            vaddq_s32(e1, o1),
            reverse(vsubq_s32(e1, o1)),
            reverse(vsubq_s32(e0, o0)),
        ]
    }};
}

macro_rules! dct16 {
    ($t:ident, $k:expr, $x:expr) => {{
        let ([x0, x1], k): ([int16x8_t; 2], &DctTables) = ($x, $k);
        dct16_from!(
            dct8!($t, k, [vuzp1q_s16(x0, x1)]),
            eight!($t, k.2, vuzp2q_s16(x0, x1))
        )
    }};
    ($t:ident, $k:expr, $x0:expr; half) => {{
        let (x0, k, z): (int16x8_t, &DctTables, _) = ($x0, $k, vdupq_n_s16(0));
        dct16_from!(
            dct8!($t, k, vuzp1q_s16(x0, z); half),
            eight!($t, k.2, vuzp2q_s16(x0, z); 0 1 2 3)
        )
    }};
    ($t:ident, $k:expr, $x0:expr; qtr) => {{
        let (x0, k, z): (int16x8_t, &DctTables, _) = ($x0, $k, vdupq_n_s16(0));
        let u0 = vuzp1q_s16(x0, z);
        dct16_from!(
            dct8!($t, k, vuzp1q_s16(u0, z); qtr),
            eight!($t, k.2, vuzp2q_s16(u0, z); 0 1)
        )
    }};
}

macro_rules! dct32_from {
    ($even:expr, $odd:expr) => {{
        let (even, odd) = ($even, $odd);
        let mut out = [vdupq_n_s32(0); 8];
        for i in 0..4 {
            out[i] = vaddq_s32(even[i], odd[i]);
            out[7 - i] = reverse(vsubq_s32(even[i], odd[i]));
        }
        out
    }};
}

macro_rules! dct32 {
    ($t:ident, $k:expr, $x:expr) => {{
        let ([x0, x1, x2, x3], k): ([int16x8_t; 4], &DctTables) = ($x, $k);
        dct32_from!(
            dct16!($t, k, [vuzp1q_s16(x0, x1), vuzp1q_s16(x2, x3)]),
            sixteen!($t, k.3, [vuzp2q_s16(x0, x1), vuzp2q_s16(x2, x3)])
        )
    }};
    ($t:ident, $k:expr, [$x0:expr, $x1:expr]; half) => {{
        let ([x0, x1], k): ([int16x8_t; 2], &DctTables) = ([$x0, $x1], $k);
        dct32_from!(
            dct16!($t, k, vuzp1q_s16(x0, x1); half),
            sixteen!($t, k.3, vuzp2q_s16(x0, x1); 0 1 2 3 4 5 6 7)
        )
    }};
    ($t:ident, $k:expr, $x0:expr; qtr) => {{
        let (x0, k, z): (int16x8_t, &DctTables, _) = ($x0, $k, vdupq_n_s16(0));
        dct32_from!(
            dct16!($t, k, x0; qtr),
            sixteen!($t, k.3, vuzp2q_s16(x0, z); 0 1 2 3)
        )
    }};
}

#[inline]
#[target_feature(enable = "neon")]
pub(super) fn scaled<const N: usize, const M: usize>(x: [int16x8_t; N], s: i16) -> [int32x4_t; M] {
    let mut sums = [vdupq_n_s32(0); M];
    for (k, x) in x.into_iter().enumerate() {
        sums[2 * k] = vmull_n_s16(vget_low_s16(x), s);
        sums[2 * k + 1] = vmull_high_n_s16(x, s);
    }
    sums
}

#[inline]
#[target_feature(enable = "neon")]
fn nonzero_from<const N: usize>(x: &[int16x8_t; N], from: usize) -> bool {
    let any = x
        .iter()
        .skip(from)
        .fold(vdupq_n_s16(0), |a, &v| vorrq_s16(a, v));
    from < N && vmaxvq_u16(vreinterpretq_u16_s16(any)) != 0
}

macro_rules! row_loop {
    ($t:ident, $geometry:expr, $rows:expr, $put:expr, |$x:ident: $n:literal| $full:expr, $half:expr, $qtr:expr) => {{
        let (coded, w): (usize, usize) = $geometry;
        let rows: &Half = $rows;
        let step = if w == 4 { 2 } else { 1 };
        for r in (0..coded).step_by(step) {
            let $x: [int16x8_t; $n] = core::array::from_fn(|k| get16($t, rows, r * w + 8 * k));
            let sums: [int32x4_t; 2 * $n] = if nonzero_from(&$x, 2) {
                $full
            } else if nonzero_from(&$x, 1) {
                $half
            } else {
                $qtr
            };
            for k in 0..$n {
                $put(r, k, [sums[2 * k], sums[2 * k + 1]]);
            }
        }
    }};
    ($t:ident, $geometry:expr, $rows:expr, $put:expr, |$x:ident: $n:literal| $kernel:expr) => {
        row_loop!(
            $t,
            $geometry,
            $rows,
            $put,
            |$x: $n| $kernel,
            $kernel,
            $kernel
        )
    };
}

#[inline]
#[target_feature(enable = "neon")]
pub(super) fn row_pass(
    t: Neon,
    pass: Pass,
    geometry: (usize, usize),
    rows: &Half,
    mut put: impl FnMut(usize, usize, [int32x4_t; 2]),
) {
    match (pass, geometry.1) {
        (Pass::Identity(s), 4 | 8) => row_loop!(t, geometry, rows, put, |x: 1| scaled(x, s)),
        (Pass::Identity(s), 16) => row_loop!(t, geometry, rows, put, |x: 2| scaled(x, s)),
        (Pass::Identity(s), _) => row_loop!(t, geometry, rows, put, |x: 4| scaled(x, s)),
        (Pass::Four(k), _) => row_loop!(t, geometry, rows, put, |x: 1| four!(t, k, x[0])),
        (Pass::Eight(k), _) => row_loop!(t, geometry, rows, put, |x: 1| eight!(t, k, x[0])),
        (Pass::Sixteen(k), _) => {
            row_loop!(t, geometry, rows, put, |x: 2| sixteen!(t, k, x), sixteen!(t, k, x), sixteen!(t, k, x[0]; 0 1 2 3 4 5 6 7));
        }
        (Pass::Dct(8), _) => row_loop!(t, geometry, rows, put, |x: 1| dct8!(t, &DCT_TABLES, x)),
        (Pass::Dct(16), _) => {
            row_loop!(t, geometry, rows, put, |x: 2| dct16!(t, &DCT_TABLES, x), dct16!(t, &DCT_TABLES, x), dct16!(t, &DCT_TABLES, x[0]; half));
        }
        (Pass::Dct(_), _) => {
            row_loop!(t, geometry, rows, put, |x: 4| dct32!(t, tables(), x), dct32!(t, tables(), [x[0], x[1]]; half), dct32!(t, tables(), x[0]; qtr));
        }
    }
}
