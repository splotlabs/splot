// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Temporal filter kernels: the weights of the sixteen 16x16 quadrants of a
//! motion-compensated neighbour in one 64x64 block, the weighted sum of its
//! samples, and the normalized result.

use fearless_simd::{
    Simd, SimdBase as _, SimdCvtFloat as _, SimdCvtTruncate as _, SimdIntWiden as _,
    SimdNarrow as _, SimdSplit as _, SimdWiden as _, f64x4, u16x8, u32x8, u32x16, u64x4,
};
use splot_recon::ReconSample;

use super::{load_as_u32, load_last_as_u32, load_last_u32x8, store_last, store8};

/// The 16x16 quadrants of a 64x64 block.
pub(crate) const QUADRANTS: usize = 16;
/// The weight of a prediction equal to the centre frame.
pub(crate) const MAX_WEIGHT: u32 = 1024;
/// Exponent steps of 1/8 in [`WEIGHTS`]; a larger index takes the last.
pub(crate) const STEPS: u64 = 64;
/// `MAX_WEIGHT * exp(-i / 8)`, rounded.
const WEIGHTS: [u32; STEPS as usize + 1] = weights_table();
const LANES: usize = 8;

const fn weights_table() -> [u32; STEPS as usize + 1] {
    /// `exp(-1/8)` in Q30.
    const STEP_Q30: u64 = 947_581_580;
    let mut out = [0; STEPS as usize + 1];
    let mut value: u64 = 1 << 30;
    let mut i = 0;
    while i < out.len() {
        out[i] = ((value * MAX_WEIGHT as u64 + (1 << 29)) >> 30) as u32;
        value = (value * STEP_Q30 + (1 << 29)) >> 30;
        i += 1;
    }
    out
}

/// `out[q] = WEIGHTS[min(errors[q] * distances[q] / max(decay, 1), STEPS)]`.
#[cfg(test)]
pub(crate) fn weights_scalar(
    errors: &[u32; QUADRANTS],
    distances: &[u32; QUADRANTS],
    decay: u32,
    out: &mut [u32; QUADRANTS],
) {
    for ((out, &error), &distance) in out.iter_mut().zip(errors).zip(distances) {
        let index = (u64::from(error) * u64::from(distance) / u64::from(decay.max(1))).min(STEPS);
        *out = WEIGHTS[index as usize];
    }
}

/// [`weights_scalar`] with the products in sixteen `u64` lanes; the
/// quotients and the table lookups go one lane at a time.
pub(crate) fn weights_simd(
    errors: &[u32; QUADRANTS],
    distances: &[u32; QUADRANTS],
    decay: u32,
    out: &mut [u32; QUADRANTS],
) {
    let decay = u64::from(decay.max(1));
    let last = STEPS * decay;
    super::encode_simd!(simd => {
        let e = u32x16::load_array_ref(simd, errors);
        let d = u32x16::load_array_ref(simd, distances);
        let (lo, hi) = e.widening_mul(d);
        let products = [*lo, *hi];
        for (q, out) in out.iter_mut().enumerate() {
            let product = products[q / LANES][q % LANES];
            let at = if product >= last {
                STEPS
            } else {
                product / decay
            };
            *out = WEIGHTS[at as usize];
        }
    });
}

/// `accum[i] += weight * pred[i]`, wrapping, over the shorter slice.
#[cfg(test)]
pub(crate) fn accumulate_scalar<T: ReconSample>(pred: &[T], weight: u32, accum: &mut [u32]) {
    for (accum, sample) in accum.iter_mut().zip(pred) {
        *accum = accum.wrapping_add(weight.wrapping_mul(u32::from(sample.to_u16())));
    }
}

/// [`accumulate_scalar`] in eight `u32` lanes. The final group
/// ([`last_group`]) is computed from the original sums before the loop and
/// stored after it, so no load follows an overlapping store; its lanes that
/// the whole groups take hold the sums the loop stores there.
pub(crate) fn accumulate_simd<T: ReconSample>(pred: &[T], weight: u32, accum: &mut [u32]) {
    let len = pred.len().min(accum.len());
    let (pred, accum) = (&pred[..len], &mut accum[..len]);
    super::encode_simd!(simd => {
        let last = (!len.is_multiple_of(LANES)).then(|| {
            let samples = load_last_as_u32(simd, pred);
            let acc = load_last_u32x8(simd, accum);
            <[u32; LANES]>::from(acc + samples * weight)
        });
        let mut chunks = accum.chunks_exact_mut(LANES);
        for (acc, samples) in (&mut chunks).zip(pred.chunks_exact(LANES)) {
            let sum = u32x8::from_slice(simd, acc) + load_as_u32(simd, samples) * weight;
            sum.store_slice(acc);
        }
        if let Some(last) = last {
            store_last(accum, &last);
        }
    });
}

/// `out[i] = (accum[i] + count / 2) / count`, with `count` at least 1,
/// saturated to the sample type, over the shorter slice.
#[cfg(test)]
pub(crate) fn normalize_scalar<T: ReconSample>(accum: &[u32], count: u32, out: &mut [T]) {
    let count = count.max(1);
    for (out, &sum) in out.iter_mut().zip(accum) {
        let value = (u64::from(sum) + u64::from(count / 2)) / u64::from(count);
        let value = value.min(u64::from(T::MAX_VALUE)) as u16;
        *out = T::try_from_u16(value).unwrap();
    }
}

/// [`normalize_scalar`] with the rounded sums in eight `u64` lanes and
/// their quotients in `f64` lanes.
///
/// A rounded sum is below `2^33`, so it and `count` convert exactly. The
/// correctly rounded quotient truncates to the integer quotient whenever that
/// is below `2^16`: the quotient is at least `2^-32` below the next integer,
/// more than the half unit of `f64` below `2^16`. A larger quotient stays at
/// or above `2^16` and saturates.
pub(crate) fn normalize_simd<T: ReconSample>(accum: &[u32], count: u32, out: &mut [T]) {
    let len = accum.len().min(out.len());
    let (accum, out) = (&accum[..len], &mut out[..len]);
    let count = count.max(1);
    let (half, divisor) = (u64::from(count / 2), f64::from(count));
    let max = f64::from(T::MAX_VALUE);
    super::encode_simd!(simd => {
        for (out, sums) in (&mut out.chunks_exact_mut(LANES)).zip(accum.chunks_exact(LANES)) {
            store8(quotients(u32x8::from_slice(simd, sums), half, divisor, max), out);
        }
        if !len.is_multiple_of(LANES) {
            let sums = load_last_u32x8(simd, accum);
            let mut lanes = [T::default(); LANES];
            store8(quotients(sums, half, divisor, max), &mut lanes);
            store_last(out, &lanes);
        }
    });
}

/// `(sums + half) / divisor` of eight lanes, at most `max`, which fits `u16`.
#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn quotients<S: Simd>(sums: u32x8<S>, half: u64, divisor: f64, max: f64) -> u16x8<S> {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = sums.simd.level().as_avx2() {
        use core::arch::x86_64::*;
        use fearless_simd::SimdInto;
        fearless_simd::kernel!(
            /// A sign-bit flip subtracts 2^31 from each unsigned input. Add it back with the rounding term.
            #[inline]
            fn normalize8(_t: Avx2, x: __m256i, half: u64, divisor: f64, max: f64) -> __m128i {
                let bias = _mm256_set1_pd(f64::from(1u32 << 31) + half as f64);
                let convert = |s| {
                    let signed = _mm_xor_si128(s, _mm_set1_epi32(i32::MIN));
                    let num = _mm256_add_pd(_mm256_cvtepi32_pd(signed), bias);
                    let q = _mm256_div_pd(num, _mm256_set1_pd(divisor));
                    let clipped = _mm256_min_pd(q, _mm256_set1_pd(max));
                    _mm256_cvttpd_epi32(clipped)
                };
                _mm_packus_epi32(
                    convert(_mm256_castsi256_si128(x)),
                    convert(_mm256_extracti128_si256::<1>(x)),
                )
            }
        );
        return normalize8(t, sums.into(), half, divisor, max).simd_into(sums.simd);
    }
    let quotient = |sums: u64x4<S>| {
        let quotient = (f64x4::float_from(sums + half) / divisor).min(max);
        u64x4::truncate_from(quotient)
    };
    let (lo, hi) = sums.widen();
    let (lo, hi) = quotient(lo).narrow(quotient(hi)).split();
    lo.narrow(hi)
}

#[cfg(test)]
mod tests {
    use crate::kernels::{GUARDS, bytes, tail_lengths, test_samples};
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn weights_fall_from_the_maximum_to_zero() {
        assert_eq!(WEIGHTS[0], MAX_WEIGHT);
        assert_eq!(WEIGHTS[8], 377, "exp(-1) * 1024");
        assert!(WEIGHTS.windows(2).all(|pair| pair[1] <= pair[0]));
        assert_eq!(WEIGHTS[STEPS as usize], 0);
    }

    #[test]
    fn weights_match_at_the_last_table_index() {
        let decay = 13;
        let errors = core::array::from_fn(|i| match i % 4 {
            0 => STEPS as u32 * decay - 1,
            1 => STEPS as u32 * decay,
            2 => STEPS as u32 * decay + 1,
            _ => i as u32 * decay,
        });
        let distances = [1; QUADRANTS];
        let mut actual = [0; QUADRANTS];
        let mut expected = [0; QUADRANTS];
        weights_scalar(&errors, &distances, decay, &mut expected);
        weights_simd(&errors, &distances, decay, &mut actual);
        assert_eq!(actual, expected);
    }

    proptest! {
        /// Errors, distances and decays of every size, zero decays and
        /// products beyond `u32`.
        #[test]
        fn weights_match_scalar(
            errors in prop::array::uniform16(prop_oneof![3 => 0u32..5_000, 1 => any::<u32>()]),
            distances in prop::array::uniform16(prop_oneof![3 => 16u32..200, 1 => any::<u32>()]),
            decay in prop_oneof![Just(0u32), 1u32..100_000, Just(u32::MAX)],
        ) {
            let (mut scalar, mut simd) = ([0; QUADRANTS], [7; QUADRANTS]);
            weights_scalar(&errors, &distances, decay, &mut scalar);
            weights_simd(&errors, &distances, decay, &mut simd);
            prop_assert_eq!(scalar, simd);
        }

        /// Odd lengths, a longer prediction than accumulator and sums that wrap.
        #[test]
        fn accumulate_matches_scalar(
            pred in prop::collection::vec(0u16..=1023, 0..41),
            start in prop::collection::vec(prop_oneof![3 => 0u32..1 << 20, 1 => any::<u32>()], 0..37),
            weight in prop_oneof![Just(0u32), 0..=MAX_WEIGHT, Just(u32::MAX)],
        ) {
            let (mut scalar, mut simd) = (start.clone(), start);
            accumulate_scalar(&pred, weight, &mut scalar);
            accumulate_simd(&pred, weight, &mut simd);
            prop_assert_eq!(&scalar, &simd);
            accumulate_scalar(&bytes(&pred), weight, &mut scalar);
            accumulate_simd(&bytes(&pred), weight, &mut simd);
            prop_assert_eq!(scalar, simd);
        }

        /// Zero and one counts, sums that round both ways and quotients
        /// beyond `u16`.
        #[test]
        fn normalize_matches_scalar(
            accum in prop::collection::vec(prop_oneof![3 => 0u32..1 << 24, 1 => any::<u32>()], 0..43),
            count in prop_oneof![Just(0u32), Just(1u32), 1u32..20_000, Just(u32::MAX)],
            len in 0usize..45,
        ) {
            let (mut scalar, mut simd) = (vec![1u16; len], vec![2u16; len]);
            normalize_scalar(&accum, count, &mut scalar);
            normalize_simd(&accum, count, &mut simd);
            let shared = len.min(accum.len());
            prop_assert_eq!(&scalar[..shared], &simd[..shared]);
            let mut narrow = vec![2u8; len];
            normalize_simd(&accum, count, &mut narrow);
            let clamped = scalar.iter().map(|&v| v.min(255)).collect::<Vec<_>>();
            prop_assert_eq!(&narrow[..shared], &bytes(&clamped[..shared]));
        }
    }

    #[test]
    fn rows_match_scalar_at_every_tail_length() {
        for bits in [8, 10] {
            for len in tail_lengths(LANES) {
                let pred = test_samples(len, bits, 3);
                let start: Vec<u32> = test_samples(len + GUARDS, 16, 4)
                    .iter()
                    .map(|&x| u32::from(x) * 65_537)
                    .collect();
                for weight in [0, 231, MAX_WEIGHT, u32::MAX] {
                    let (mut scalar, mut simd) = (start.clone(), start.clone());
                    accumulate_scalar(&pred, weight, &mut scalar);
                    accumulate_simd(&pred, weight, &mut simd);
                    assert_eq!(simd, scalar, "{bits}-bit, {len}, weight {weight}");
                    assert_eq!(simd[len..], start[len..]);
                    if bits == 8 {
                        let mut narrow = start.clone();
                        accumulate_simd(&bytes(&pred), weight, &mut narrow);
                        assert_eq!(narrow, scalar, "{len}, weight {weight}");
                    }
                }
                for count in [0, 1, 2, 2281, u32::MAX] {
                    let (mut scalar, mut simd) =
                        (vec![7u16; len + GUARDS], vec![7u16; len + GUARDS]);
                    normalize_scalar(&start[..len], count, &mut scalar);
                    normalize_simd(&start[..len], count, &mut simd);
                    assert_eq!(simd, scalar, "{bits}-bit, {len}, count {count}");
                    assert!(simd[len..].iter().all(|&guard| guard == 7));
                    let (mut scalar, mut simd) = (vec![7u8; len + GUARDS], vec![7u8; len + GUARDS]);
                    normalize_scalar(&start[..len], count, &mut scalar);
                    normalize_simd(&start[..len], count, &mut simd);
                    assert_eq!(simd, scalar, "{len}, count {count}");
                }
            }
        }
    }

    #[test]
    fn weights_match_scalar_at_extreme_products() {
        for decay in [0, 1, 13, 240, u32::MAX] {
            let errors =
                core::array::from_fn(|i| [u32::MAX, 0, 1 << 26, decay.wrapping_mul(64)][i % 4]);
            let distances = core::array::from_fn(|i| [u32::MAX, 1, 1 << 27, 1][i / 4]);
            let (mut scalar, mut simd) = ([0; QUADRANTS], [7; QUADRANTS]);
            weights_scalar(&errors, &distances, decay, &mut scalar);
            weights_simd(&errors, &distances, decay, &mut simd);
            assert_eq!(simd, scalar, "decay {decay}");
        }
    }
}
