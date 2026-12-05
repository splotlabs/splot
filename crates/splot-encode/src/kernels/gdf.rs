// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Squared error of a GDF row at every `GdfPixScale` (§ 7.20.5).
//!
//! A GDF sample is `Clip1(lr + Round2Signed(err * scale, shift))`, and `err`
//! does not depend on the scale, so one `err` row gives all four. Every sum
//! is exact: `|err * 4| < 2^15`, and a squared `u16` difference fits `u32`
//! before it widens into `u64` lanes.

use fearless_simd::{
    Level, Simd, SimdBase as _, SimdCombine as _, SimdInt as _, SimdWiden as _, dispatch, i16x8,
    i32x8, u64x4,
};

use super::distortion::add_squares;
use super::{fresh_lanes, last_group, load_u16_as_i32};

const LANES: usize = 8;

/// `Round2Signed(err * scale, shift)` (§ 4.7).
#[cfg(test)]
fn residual(err: i32, scale: i32, shift: u32) -> i32 {
    let value = err * scale;
    if shift == 0 {
        value
    } else if value >= 0 {
        (value + (1 << (shift - 1))) >> shift
    } else {
        -((-value + (1 << (shift - 1))) >> shift)
    }
}

/// Adds `(sample - src)^2` of `lr` (index 0) and of GDF at scales 1 to 4
/// (indices 1 to 4) over `range`.
#[cfg(test)]
fn accumulate_samples(
    (lr, err, src): (&[u16], &[i16], &[u16]),
    range: core::ops::Range<usize>,
    (shift, max): (u32, u16),
    sums: &mut [u64; 5],
) {
    for x in range {
        let (base, target) = (i32::from(lr[x]), i64::from(src[x]));
        let square = |sample: i32| (i64::from(sample) - target).pow(2) as u64;
        sums[0] += square(base);
        for scale in 1..=4 {
            let sample =
                (base + residual(i32::from(err[x]), scale, shift)).clamp(0, i32::from(max));
            sums[scale as usize] += square(sample);
        }
    }
}

/// The scalar reference of [`scale_sse_simd`].
#[cfg(test)]
pub(crate) fn scale_sse_scalar(
    rows: (&[u16], &[i16], &[u16]),
    (shift, max): (u32, u16),
    sums: &mut [u64; 5],
) {
    let len = rows.0.len().min(rows.1.len()).min(rows.2.len());
    accumulate_samples(rows, 0..len, (shift, max), sums);
}

/// Adds to `sums` the squared error against `src` of the samples `lr` and of
/// `lr` with GDF `err` at `GdfPixScale` 1 to 4, over the shortest row;
/// `shift` is `12 - BitDepth` and `max` the largest sample. Every scale is
/// positive, so a negative error lane rounds ties away from zero with one
/// less than half.
pub(crate) fn scale_sse_simd(
    (lr, err, src): (&[u16], &[i16], &[u16]),
    (shift, max): (u32, u16),
    sums: &mut [u64; 5],
) {
    let len = lr.len().min(err.len()).min(src.len());
    let rows = (&lr[..len], &err[..len], &src[..len]);
    dispatch!(Level::baseline(), simd => scale_sse_kernel(simd, rows, (shift, max), sums));
    if !len.is_multiple_of(LANES) {
        dispatch!(Level::baseline(), simd => scale_sse_last(simd, rows, (shift, max), sums));
    }
}

/// The whole groups of [`scale_sse_simd`].
#[inline]
fn scale_sse_kernel<S: Simd>(
    simd: S,
    (lr, err, src): (&[u16], &[i16], &[u16]),
    (shift, max): (u32, u16),
    sums: &mut [u64; 5],
) {
    let mut acc = [u64x4::splat(simd, 0); 5];
    let mut x = 0;
    while x + LANES <= lr.len() {
        let base = load_u16_as_i32(simd, &lr[x..]);
        let target = load_u16_as_i32(simd, &src[x..]);
        let e = widen(i16x8::from_slice(simd, &err[x..x + LANES]));
        add_scales(&mut acc, (base, e, target), (shift, max));
        x += LANES;
    }
    for (sum, acc) in sums.iter_mut().zip(acc) {
        *sum += acc.reduce_sum();
    }
}

/// The final group of [`scale_sse_simd`], with the lanes an earlier group
/// took cleared: zero samples, targets and errors add nothing.
#[inline]
fn scale_sse_last<S: Simd>(
    simd: S,
    (lr, err, src): (&[u16], &[i16], &[u16]),
    (shift, max): (u32, u16),
    sums: &mut [u64; 5],
) {
    let mut acc = [u64x4::splat(simd, 0); 5];
    let keep = i32x8::load_array(simd, fresh_lanes(lr.len() % LANES));
    let group = |row: &[u16]| load_u16_as_i32(simd, last_group(row, &mut [0; LANES]));
    let e = i16x8::load_array_ref(simd, last_group(err, &mut [0; LANES]));
    let lanes = (group(lr) & keep, widen(e) & keep, group(src) & keep);
    add_scales(&mut acc, lanes, (shift, max));
    for (sum, acc) in sums.iter_mut().zip(acc) {
        *sum += acc.reduce_sum();
    }
}

/// The `i16` lanes of `e` in `i32` lanes.
#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn widen<S: Simd>(e: i16x8<S>) -> i32x8<S> {
    let (lo, hi) = e.widen();
    lo.combine(hi)
}

/// Adds the squared errors of eight lanes of `lr` (`base`) and of GDF at the
/// four scales to `acc`.
#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn add_scales<S: Simd>(
    acc: &mut [u64x4<S>; 5],
    (base, e, target): (i32x8<S>, i32x8<S>, i32x8<S>),
    (shift, max): (u32, u16),
) {
    let half = if shift == 0 { 0 } else { 1 << (shift - 1) };
    let bias = (e >> 31) + half;
    add_squares(&mut acc[0], (base - target).unsigned_abs());
    for scale in 1..=4 {
        let value = e * scale;
        let rounded = if shift == 0 {
            value
        } else {
            (value + bias) >> shift
        };
        let sample = (base + rounded).clamp(0, i32::from(max));
        add_squares(&mut acc[scale as usize], (sample - target).unsigned_abs());
    }
}

#[cfg(test)]
mod tests {
    use crate::kernels::{tail_lengths, test_samples};
    use proptest::prelude::*;

    use super::*;

    /// Rows of different lengths below `2^bits` and `err` in the table range.
    fn rows() -> impl Strategy<Value = (Vec<u16>, Vec<i16>, Vec<u16>, u32, u16)> {
        prop_oneof![Just(8u32), Just(10), Just(12)].prop_flat_map(|bits| {
            let max = ((1u32 << bits) - 1) as u16;
            (
                proptest::collection::vec(0..=max, 0..40),
                proptest::collection::vec(-60i16..=60, 0..40),
                proptest::collection::vec(0..=max, 0..40),
                Just(12 - bits),
                Just(max),
            )
        })
    }

    proptest! {
        #[test]
        fn simd_matches_scalar((lr, err, src, shift, max) in rows()) {
            let (mut simd, mut scalar) = ([3u64; 5], [3u64; 5]);
            scale_sse_simd((&lr, &err, &src), (shift, max), &mut simd);
            scale_sse_scalar((&lr, &err, &src), (shift, max), &mut scalar);
            prop_assert_eq!(simd, scalar);
        }
    }

    #[test]
    fn signed_ties_and_i16_extremes_match_scalar() {
        for (shift, max) in [(4, 255), (2, 1023), (0, 4095)] {
            for error in [i16::MIN, i16::MAX, -8, -4, -2, -1, 1, 2, 4, 8] {
                let rows = (&[max / 2; LANES][..], &[error; LANES][..], &[0; LANES][..]);
                let (mut simd, mut scalar) = ([0; 5], [0; 5]);
                scale_sse_simd(rows, (shift, max), &mut simd);
                scale_sse_scalar(rows, (shift, max), &mut scalar);
                assert_eq!(simd, scalar, "shift={shift}, error={error}");
            }
        }
    }

    /// `Round2Signed` rounds half away from zero; the GDF samples clip.
    #[test]
    fn scales_round_and_clip_like_the_decoder() {
        assert_eq!(residual(3, 4, 4), 1);
        assert_eq!(residual(-3, 4, 4), -1);
        assert_eq!(residual(2, 4, 4), 1);
        assert_eq!(residual(-2, 4, 4), -1);
        assert_eq!(residual(1, 4, 4), 0);
        let mut sums = [0; 5];
        scale_sse_simd((&[250; 9], &[40; 9], &[255; 9]), (4, 255), &mut sums);
        assert_eq!(sums, [9 * 25, 9 * 4, 0, 0, 0]);
    }

    #[test]
    fn simd_matches_scalar_at_every_tail_length() {
        for bits in [8u32, 10, 12] {
            let max = ((1u32 << bits) - 1) as u16;
            for len in tail_lengths(LANES) {
                let lr = test_samples(len, bits, 1);
                let err: Vec<i16> = test_samples(len + 1, 7, 2)
                    .iter()
                    .map(|&e| e as i16 - 60)
                    .collect();
                let src = test_samples(len + 2, bits, 3);
                let (mut simd, mut scalar) = ([3u64; 5], [3u64; 5]);
                scale_sse_simd((&lr, &err, &src), (12 - bits, max), &mut simd);
                scale_sse_scalar((&lr, &err, &src), (12 - bits, max), &mut scalar);
                assert_eq!(simd, scalar, "{bits}-bit, {len}");
            }
        }
    }
}
