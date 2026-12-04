// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! One chroma row of luma down-sampled by a § 7.13.5 CfL filter.

use fearless_simd::{
    Bytes as _, Level, Simd, SimdBase as _, SimdCombine as _, SimdWiden as _, dispatch, i32x8,
    u16x8,
};

use super::{copy_short, store_last};

const LANES: usize = 8;
/// The columns `2i − 1 .. 2i + 16` that the eight outputs from `i` read.
const WINDOW: usize = 2 * LANES + 1;

/// `Σ weights[r][k] · rows[r][2i + k − 1]` with each column clamped into its row.
#[cfg(test)]
fn tap(weights: &[[i32; 3]; 3], rows: [&[u16]; 3], i: usize) -> i32 {
    let mut sum = 0;
    for (row, taps) in rows.iter().zip(weights) {
        let last = row.len().saturating_sub(1);
        for (k, &weight) in taps.iter().enumerate() {
            let x = (2 * i + k).saturating_sub(1).min(last);
            sum += weight * i32::from(row.get(x).copied().unwrap_or(0));
        }
    }
    sum
}

/// Each `out[i]` is [`tap`] `i`: rows `0..3` are the luma rows above, at and
/// below the chroma row, and `weights[r][k]` weighs column `2i + k − 1`.
#[cfg(test)]
pub(crate) fn downsample_scalar(weights: &[[i32; 3]; 3], rows: [&[u16]; 3], out: &mut [i32]) {
    for (i, sample) in out.iter_mut().enumerate() {
        *sample = tap(weights, rows, i);
    }
}

/// [`downsample_scalar`] in eight lanes. The groups whose columns lie inside
/// every row run in one dispatch; the first group, any group whose columns
/// leave a row (read clamped from a copy) and a final group that overlaps the
/// one before it run in a second.
pub(crate) fn downsample_simd(weights: &[[i32; 3]; 3], rows: [&[u16]; 3], out: &mut [i32]) {
    let len = rows.iter().map(|row| row.len()).min().unwrap_or(0);
    let n = out.len();
    let mut i = LANES;
    dispatch!(Level::baseline(), simd => {
        while i + LANES <= n && 2 * i + WINDOW - 1 <= len {
            group(simd, weights, rows, 2 * i - 1).store_slice(&mut out[i..i + LANES]);
            i += LANES;
        }
    });
    dispatch!(Level::baseline(), simd => downsample_edges(simd, weights, rows, out, i));
}

/// The outputs of [`downsample_simd`] outside the groups before `from`
/// that its first dispatch took.
#[inline]
fn downsample_edges<S: Simd>(
    simd: S,
    weights: &[[i32; 3]; 3],
    rows: [&[u16]; 3],
    out: &mut [i32],
    mut from: usize,
) {
    let len = rows.iter().map(|row| row.len()).min().unwrap_or(0);
    let n = out.len();
    if n < LANES {
        let lanes: [i32; LANES] = group_at(simd, weights, rows, len, 0).into();
        copy_short(out, &lanes[..n]);
        return;
    }
    group_at(simd, weights, rows, len, 0).store_slice(&mut out[..LANES]);
    while from + LANES <= n {
        group_at(simd, weights, rows, len, from).store_slice(&mut out[from..from + LANES]);
        from += LANES;
    }
    if !n.is_multiple_of(LANES) {
        store_last(out, &group_at(simd, weights, rows, len, n - LANES).into());
    }
}

/// The eight outputs from `i`: read from the rows where their columns lie
/// inside every row (`len` is the shortest), else from clamped copies.
#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn group_at<S: Simd>(
    simd: S,
    weights: &[[i32; 3]; 3],
    rows: [&[u16]; 3],
    len: usize,
    i: usize,
) -> i32x8<S> {
    if i > 0 && 2 * i + WINDOW - 1 <= len {
        return group(simd, weights, rows, 2 * i - 1);
    }
    let [a, b, c] = rows.map(|row| clamped_window(row, i));
    group(simd, weights, [&a, &b, &c], 0)
}

/// The eight outputs whose columns `2i − 1 ..` start at `at` in each of
/// `rows`.
#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn group<S: Simd>(simd: S, weights: &[[i32; 3]; 3], rows: [&[u16]; 3], at: usize) -> i32x8<S> {
    let mut sum = i32x8::splat(simd, 0);
    for (row, &[left, centre, right]) in rows.iter().zip(weights) {
        let load = |at: usize| {
            let lo = u16x8::from_slice(simd, &row[at..at + LANES]);
            let hi = u16x8::from_slice(simd, &row[at + LANES..at + 2 * LANES]);
            let wide = |v: u16x8<S>| {
                let (lo, hi) = v.widen();
                lo.combine(hi).bitcast::<i32x8<S>>()
            };
            let (even, odd) = lo.deinterleave(hi);
            (wide(even), wide(odd))
        };
        let (prev, _) = load(at);
        let (even, odd) = load(at + 1);
        sum += prev * left + even * centre + odd * right;
    }
    sum
}

/// The [`WINDOW`] columns of `row` from `2i − 1`, each clamped into the row;
/// zero for an empty row.
#[inline]
fn clamped_window(row: &[u16], i: usize) -> [u16; WINDOW] {
    let mut window = [row.last().copied().unwrap_or(0); WINDOW];
    let start = (2 * i).saturating_sub(1).min(row.len());
    let end = (2 * i + WINDOW - 1).min(row.len()).max(start);
    let at = usize::from(i == 0);
    let samples = &row[start..end];
    copy_short(&mut window[at..at + samples.len()], samples);
    if let (0, Some(&first)) = (i, row.first()) {
        window[0] = first;
    }
    window
}

#[cfg(test)]
mod tests {
    use crate::kernels::{GUARDS, tail_lengths, test_samples};
    use proptest::prelude::*;
    use splot_decode::encoder_syntax::{CFL_FILTERS_420, CFL_FILTERS_422};

    use super::*;

    proptest! {
        /// Rows of different asymmetric ranges and lengths, odd and short too,
        /// and every 4:2:0 and 4:2:2 filter.
        #[test]
        fn simd_matches_scalar(
            above in prop::collection::vec(0u16..1024, 0..80),
            at in prop::collection::vec(200u16..900, 0..80),
            below in prop::collection::vec(0u16..300, 0..80),
            filter in 0..6usize,
            width in 0..40usize,
        ) {
            let weights = match filter {
                0..3 => CFL_FILTERS_420[filter],
                _ => [[0; 3], CFL_FILTERS_422[filter - 3], [0; 3]],
            };
            let rows = [above.as_slice(), at.as_slice(), below.as_slice()];
            let (mut scalar, mut simd) = (vec![0; width], vec![0; width]);
            downsample_scalar(&weights, rows, &mut scalar);
            downsample_simd(&weights, rows, &mut simd);
            prop_assert_eq!(scalar, simd);
        }
    }

    /// The 4:2:0 filter `1` weighs `1 2 1` around each even column of the
    /// two rows at and below, clamped at the left edge.
    #[test]
    fn taps_columns_around_the_even_sample() {
        let at = [10u16, 20, 30, 40];
        let below = [1u16, 2, 3, 4];
        let mut out = [0; 2];
        downsample_simd(&CFL_FILTERS_420[1], [&[], &at, &below], &mut out);
        assert_eq!(out, [10 + 20 + 20 + 1 + 2 + 2, 20 + 60 + 40 + 2 + 6 + 4]);
    }

    /// Rows as wide as the chroma row needs, and shorter ones of unequal
    /// lengths whose right columns clamp.
    #[test]
    fn simd_matches_scalar_at_every_tail_length() {
        let filters = [
            CFL_FILTERS_420[0],
            CFL_FILTERS_420[1],
            CFL_FILTERS_420[2],
            [[0; 3], CFL_FILTERS_422[1], [0; 3]],
        ];
        for bits in [8, 10] {
            for width in tail_lengths(LANES) {
                for short in [0, 1, 3, 2 * width] {
                    let luma = (2 * width).saturating_sub(short);
                    let (above, at) =
                        (test_samples(luma, bits, 1), test_samples(luma + 1, bits, 2));
                    let below = test_samples(luma.saturating_sub(1), bits, 3);
                    let rows = [above.as_slice(), at.as_slice(), below.as_slice()];
                    for weights in &filters {
                        let (mut scalar, mut simd) =
                            (vec![5; width + GUARDS], vec![5; width + GUARDS]);
                        downsample_scalar(weights, rows, &mut scalar[..width]);
                        downsample_simd(weights, rows, &mut simd[..width]);
                        assert_eq!(simd, scalar, "{bits}-bit, {width}, short {short}");
                        assert!(simd[width..].iter().all(|&guard| guard == 5));
                    }
                }
            }
        }
    }
}
