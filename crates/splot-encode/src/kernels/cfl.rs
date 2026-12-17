// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! One chroma row of luma down-sampled by a § 7.13.5 CfL filter.

use fearless_simd::{
    Bytes as _, Level, Simd, SimdBase as _, SimdCombine as _, SimdFrom as _, SimdWiden as _,
    dispatch, i32x8, u16x8, u64x2,
};

use super::{copy_short, low_lanes, pack_low_u16_8, store_last};

const LANES: usize = 8;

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

/// [`downsample_scalar`] in eight lanes. A group whose columns leave a row
/// reads them clamped from a copy, and a final group overlaps the one before
/// it.
pub(crate) fn downsample_simd(weights: &[[i32; 3]; 3], rows: [&[u16]; 3], out: &mut [i32]) {
    dispatch!(Level::baseline(), simd => downsample_kernel(simd, weights, rows, out));
}

#[inline]
fn downsample_kernel<S: Simd>(
    simd: S,
    weights: &[[i32; 3]; 3],
    rows: [&[u16]; 3],
    out: &mut [i32],
) {
    let n = out.len();
    let mut i = 0;
    while i + LANES <= n {
        group_at(simd, weights, rows, i).store_slice(&mut out[i..i + LANES]);
        i += LANES;
    }
    if n.is_multiple_of(LANES) {
        return;
    }
    if n > LANES {
        store_last(out, &group_at(simd, weights, rows, n - LANES).into());
    } else {
        let lanes: [i32; LANES] = group_at(simd, weights, rows, 0).into();
        copy_short(out, &lanes[..n]);
    }
}

/// The eight outputs from `i`: each row loads 16 luma samples from `2i`,
/// clamps columns past the end, and shifts the odd samples by one lane
/// with column `max(2i - 1, 0)` to form the left neighbours.
#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn group_at<S: Simd>(simd: S, weights: &[[i32; 3]; 3], rows: [&[u16]; 3], i: usize) -> i32x8<S> {
    let base = 2 * i;
    let wide = |v: u16x8<S>| {
        let (lo, hi) = v.widen();
        lo.combine(hi).bitcast::<i32x8<S>>()
    };
    let mut sum = i32x8::splat(simd, 0);
    for (&row, &[left, centre, right]) in rows.iter().zip(weights) {
        if [left, centre, right] == [0, 0, 0] {
            continue;
        }
        let last_idx = row.len().saturating_sub(1);
        let left0 = row
            .get(base.saturating_sub(1).min(last_idx))
            .copied()
            .unwrap_or(0);
        let (lo, hi) = if base + 2 * LANES <= row.len() {
            (
                u16x8::from_slice(simd, &row[base..base + LANES]),
                u16x8::from_slice(simd, &row[base + LANES..base + 2 * LANES]),
            )
        } else {
            let fill = u16x8::splat(simd, row.last().copied().unwrap_or(0));
            let rem = row.len().saturating_sub(base);
            if rem >= LANES {
                let lo = u16x8::from_slice(simd, &row[base..base + LANES]);
                let hi_rem = rem - LANES;
                let hi = if hi_rem == 0 {
                    fill
                } else {
                    let keep = u16x8::load_array(simd, low_lanes(hi_rem));
                    let raw: u16x8<S> =
                        u64x2::simd_from(simd, pack_low_u16_8(&row[base + LANES..])).bitcast();
                    (raw & keep) | (fill & !keep)
                };
                (lo, hi)
            } else if rem > 0 {
                let keep = u16x8::load_array(simd, low_lanes(rem));
                let raw: u16x8<S> = u64x2::simd_from(simd, pack_low_u16_8(&row[base..])).bitcast();
                ((raw & keep) | (fill & !keep), fill)
            } else {
                (fill, fill)
            }
        };
        #[cfg(target_arch = "x86_64")]
        if let Some(t) = simd.level().as_avx2() {
            use core::arch::x86_64::*;
            use fearless_simd::SimdInto;
            fearless_simd::kernel!(
                /// A dword holds the even sample below its odd neighbour. Extract both already widened.
                #[inline]
                fn taps(
                    _t: Avx2,
                    lo: __m128i,
                    hi: __m128i,
                    first: u16,
                    weights: [i32; 3],
                ) -> __m256i {
                    let [left, centre, right] = weights;
                    let pairs = _mm256_set_m128i(hi, lo);
                    let even = _mm256_and_si256(pairs, _mm256_set1_epi32(0xffff));
                    let odd = _mm256_srli_epi32::<16>(pairs);
                    let shifted =
                        _mm256_permutevar8x32_epi32(odd, _mm256_setr_epi32(0, 0, 1, 2, 3, 4, 5, 6));
                    let prev =
                        _mm256_blend_epi32::<1>(shifted, _mm256_set1_epi32(i32::from(first)));
                    let mul = |x, w| _mm256_mullo_epi32(x, _mm256_set1_epi32(w));
                    _mm256_add_epi32(
                        mul(prev, left),
                        _mm256_add_epi32(mul(even, centre), mul(odd, right)),
                    )
                }
            );
            let value: i32x8<S> =
                taps(t, lo.into(), hi.into(), left0, [left, centre, right]).simd_into(simd);
            sum += value;
            continue;
        }
        let (even, odd) = lo.deinterleave(hi);
        let prev = simd.slide_u16x8::<7>(u16x8::splat(simd, left0), odd);
        sum += wide(prev) * left + wide(even) * centre + wide(odd) * right;
    }
    sum
}

#[cfg(test)]
mod tests {
    use crate::encoder_syntax::{CFL_FILTERS_420, CFL_FILTERS_422};
    use crate::kernels::{GUARDS, tail_lengths, test_samples};
    use proptest::prelude::*;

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
