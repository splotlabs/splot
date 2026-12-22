// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compound type costs from the two single-reference predictions `p0`, `p1`
//! of a block and its source `s`. With `d = s - p1` and `e = p0 - p1`, a
//! blend that gives `p0` the weight `m / 64` leaves the residual
//! `d - m·e / 64`, so its squared error is
//! `Σd² - 2·Σm·d·e / 64 + Σm²·e² / 4096`: every weight, wedge and difference
//! mask is scored from the per-sample terms `d·e` and `e²` without blending.

use fearless_simd::{
    Bytes as _, Simd, SimdBase, SimdCombine as _, SimdIntWiden as _, SimdNarrow as _,
    SimdSplit as _, SimdWiden as _, i32x8, i64x4, u8x16, u16x8, u16x16,
};

#[cfg(target_arch = "x86_64")]
use super::pack_top_u8_8;
use super::{
    WideProducts, fresh_lanes, load_last_i32x8, load_last_u8x16, load_last_u16_as_i32,
    load_u16_as_i32, store_last,
};
#[cfg(target_arch = "x86_64")]
use fearless_simd::{Avx2, SimdInto as _};

const LANES: usize = 8;
/// `38` of the § 7.13.3.28 difference weight.
const DIFF_BASE: u16 = 38;
/// The full weight of a mask sample.
pub(crate) const MASK_ONE: u16 = 64;

/// `[Σd², Σd·e, Σe²]` over the shorter of `s`, `p0`, `p1`, with `d·e` and
/// `e²` of each sample into `de` and `ee`.
#[cfg(test)]
pub(crate) fn terms_scalar(
    s: &[u16],
    (p0, p1): (&[u16], &[u16]),
    de: &mut [i32],
    ee: &mut [i32],
) -> [i64; 3] {
    let mut sums = [0i64; 3];
    let samples = s
        .iter()
        .zip(p0)
        .zip(p1)
        .zip(de.iter_mut().zip(ee.iter_mut()));
    for (((&s, &a), &b), (de, ee)) in samples {
        let d = i32::from(s) - i32::from(b);
        let e = i32::from(a) - i32::from(b);
        (*de, *ee) = (d * e, e * e);
        sums[0] += i64::from(d * d);
        sums[1] += i64::from(d * e);
        sums[2] += i64::from(e * e);
    }
    sums
}

/// [`terms_scalar`] in eight lanes.
pub(crate) fn terms_simd(
    s: &[u16],
    (p0, p1): (&[u16], &[u16]),
    de: &mut [i32],
    ee: &mut [i32],
) -> [i64; 3] {
    super::encode_simd!(simd => terms_kernel(simd, s, (p0, p1), de, ee))
}

#[inline]
fn terms_kernel<S: Simd>(
    simd: S,
    s: &[u16],
    (p0, p1): (&[u16], &[u16]),
    de: &mut [i32],
    ee: &mut [i32],
) -> [i64; 3] {
    let len = s
        .len()
        .min(p0.len())
        .min(p1.len())
        .min(de.len())
        .min(ee.len());
    let (s, p0, p1) = (&s[..len], &p0[..len], &p1[..len]);
    let (de, ee) = (&mut de[..len], &mut ee[..len]);
    let mut acc = [i64x4::splat(simd, 0); 3];
    let terms = |s: i32x8<S>, p0: i32x8<S>, p1: i32x8<S>| {
        let diff = s - p1;
        let gap = p0 - p1;
        [diff * diff, diff * gap, gap * gap]
    };
    let add = |acc: &mut [i64x4<S>; 3], terms: [i32x8<S>; 3]| {
        for (acc, term) in acc.iter_mut().zip(terms) {
            *acc += term.pairwise_widening_add();
        }
    };
    let samples = s.as_chunks::<LANES>().0.iter();
    let preds = p0
        .as_chunks::<LANES>()
        .0
        .iter()
        .zip(p1.as_chunks::<LANES>().0);
    let outs = de.as_chunks_mut::<LANES>().0.iter_mut();
    let outs = outs.zip(ee.as_chunks_mut::<LANES>().0);
    for ((s, (p0, p1)), (de, ee)) in samples.zip(preds).zip(outs) {
        let [dd, dev, eev] = terms(
            load_u16_as_i32(simd, s),
            load_u16_as_i32(simd, p0),
            load_u16_as_i32(simd, p1),
        );
        dev.store_slice(de);
        eev.store_slice(ee);
        add(&mut acc, [dd, dev, eev]);
    }
    let fresh = len % LANES;
    if fresh != 0 {
        let [dd, dev, eev] = terms(
            load_last_u16_as_i32(simd, s),
            load_last_u16_as_i32(simd, p0),
            load_last_u16_as_i32(simd, p1),
        );
        store_last(de, &dev.into());
        store_last(ee, &eev.into());
        let mask = i32x8::load_array(simd, fresh_lanes(fresh));
        add(&mut acc, [dd & mask, dev & mask, eev & mask]);
    }
    acc.map(SimdBase::reduce_sum)
}

/// `[Σm·de, Σm·ee, Σm²·ee]` of the mask `mask` over the terms of
/// [`terms_scalar`].
#[cfg(test)]
pub(crate) fn mask_moments_scalar(mask: &[u8], de: &[i32], ee: &[i32]) -> [i64; 3] {
    mask.iter()
        .zip(de)
        .zip(ee)
        .fold([0; 3], |[a, b, c], ((&m, &de), &ee)| {
            let m = i64::from(m);
            let (de, ee) = (i64::from(de), i64::from(ee));
            [a + m * de, b + m * ee, c + m * m * ee]
        })
}

/// [`mask_moments_scalar`] in eight lanes, sixteen mask samples per load. Every product is of two values
/// that fit `i32` (`m·m` is below `2^16`), so it is one widening multiply.
pub(crate) fn mask_moments_simd(mask: &[u8], de: &[i32], ee: &[i32]) -> [i64; 3] {
    super::encode_simd!(simd => mask_moments_kernel(simd, WideProducts::for_level(simd.level()), mask, de, ee))
}

#[inline]
fn mask_moments_kernel<S: Simd>(
    simd: S,
    products: WideProducts,
    mask: &[u8],
    de: &[i32],
    ee: &[i32],
) -> [i64; 3] {
    let len = mask.len().min(de.len()).min(ee.len());
    let (mask, de, ee) = (&mask[..len], &de[..len], &ee[..len]);
    match products {
        WideProducts::Generic => mask_moments_generic(simd, mask, de, ee),
        #[cfg(target_arch = "x86_64")]
        WideProducts::Avx2(avx2) => mask_moments_avx2(avx2, mask, de, ee),
    }
}

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel!(
    #[inline(always)]
    fn accumulate_moment(t: Neon, sum: [i64; 4], a: [i32; 8], b: [i32; 8]) -> [i64; 4] {
        use core::arch::aarch64::{vget_low_s32, vmlal_high_s32, vmlal_s32};
        use fearless_simd::{Neon, SimdFrom as _, i32x4, i64x2};

        let add = |z: i64x2<Neon>, x: i32x4<Neon>, y: i32x4<Neon>| {
            let (x, y) = (x.into(), y.into());
            let lo = vmlal_s32(z.into(), vget_low_s32(x), vget_low_s32(y));
            i64x2::simd_from(t, vmlal_high_s32(lo, x, y))
        };
        let (s0, s1) = i64x4::load_array(t, sum).split();
        let (a0, a1) = i32x8::load_array(t, a).split();
        let (b0, b1) = i32x8::load_array(t, b).split();
        add(s0, a0, b0).combine(add(s1, a1, b1)).to_array()
    }
);

#[inline]
pub(super) fn mask_moments_generic<S: Simd>(
    simd: S,
    mask: &[u8],
    de: &[i32],
    ee: &[i32],
) -> [i64; 3] {
    let len = mask.len();
    let mut acc = [i64x4::splat(simd, 0); 3];
    let mut add = |m: u16x8<S>, d: i32x8<S>, e: i32x8<S>, keep: i32x8<S>| {
        let (low, high) = m.widen();
        let m = low.combine(high).bitcast::<i32x8<S>>() & keep;
        for (acc, (a, b)) in acc.iter_mut().zip([(m, d), (m, e), (m * m, e)]) {
            #[cfg(target_arch = "aarch64")]
            if let Some(neon) = simd.level().as_neon() {
                let lanes = accumulate_moment(neon, acc.to_array(), a.to_array(), b.to_array());
                *acc = i64x4::load_array(simd, lanes);
                continue;
            }
            let (lo, hi) = a.widening_mul(b);
            *acc += lo + hi;
        }
    };
    let all = i32x8::splat(simd, -1);
    let mut i = 0;
    while i + 2 * LANES <= len {
        let (lo, hi) = u8x16::from_slice(simd, &mask[i..i + 2 * LANES]).widen();
        for (at, m) in [(i, lo), (i + LANES, hi)] {
            let d = i32x8::from_slice(simd, &de[at..at + LANES]);
            let e = i32x8::from_slice(simd, &ee[at..at + LANES]);
            add(m, d, e, all);
        }
        i += 2 * LANES;
    }
    let fresh = len - i;
    if fresh != 0 {
        let (lo, hi) = load_last_u8x16(simd, mask).widen();
        if fresh > LANES {
            add(
                lo,
                load_last_i32x8(simd, &de[..len - LANES]),
                load_last_i32x8(simd, &ee[..len - LANES]),
                i32x8::load_array(simd, fresh_lanes(fresh - LANES)),
            );
            add(
                hi,
                i32x8::from_slice(simd, &de[len - LANES..]),
                i32x8::from_slice(simd, &ee[len - LANES..]),
                all,
            );
        } else {
            add(
                hi,
                load_last_i32x8(simd, de),
                load_last_i32x8(simd, ee),
                i32x8::load_array(simd, fresh_lanes(fresh)),
            );
        }
    }
    acc.map(SimdBase::reduce_sum)
}

#[cfg(all(test, target_arch = "x86_64"))]
pub(super) fn mask_moments_native(avx2: Avx2, mask: &[u8], de: &[i32], ee: &[i32]) -> [i64; 3] {
    mask_moments_avx2(avx2, mask, de, ee)
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    /// [`mask_moments_kernel`] in eight-sample groups, each sum from the
    /// products of the even and of the odd lanes. A final group clears the
    /// mask of the lanes an earlier group took.
    #[inline]
    fn mask_moments_avx2(t: Avx2, mask: &[u8], de: &[i32], ee: &[i32]) -> [i64; 3] {
        use core::arch::x86_64::{
            __m256i, _mm_cvtsi64_si128, _mm256_add_epi64, _mm256_and_si256, _mm256_cvtepu8_epi32,
            _mm256_mullo_epi32, _mm256_setzero_si256,
        };
        let mut sums = [_mm256_setzero_si256(); 3];
        let mut add = |m: i64, d: __m256i, e: __m256i, keep: Option<__m256i>| {
            let m = _mm256_cvtepu8_epi32(_mm_cvtsi64_si128(m));
            let m = keep.map_or(m, |keep| _mm256_and_si256(m, keep));
            let terms = [(m, d), (m, e), (_mm256_mullo_epi32(m, m), e)];
            for (sum, (x, y)) in sums.iter_mut().zip(terms) {
                *sum = _mm256_add_epi64(*sum, super::lane_products(t, x, y));
            }
        };
        let groups = mask
            .as_chunks::<LANES>()
            .0
            .iter()
            .zip(de.as_chunks::<LANES>().0)
            .zip(ee.as_chunks::<LANES>().0);
        let load = |lanes: &[i32; LANES]| -> __m256i { i32x8::load_array_ref(t, lanes).into() };
        for ((m, d), e) in groups {
            add(i64::from_le_bytes(*m), load(d), load(e), None);
        }
        let fresh = mask.len() % LANES;
        if fresh != 0 {
            let keep = i32x8::load_array(t, fresh_lanes(fresh)).into();
            let d = load_last_i32x8(t, de).into();
            let e = load_last_i32x8(t, ee).into();
            let m = mask
                .last_chunk::<LANES>()
                .map_or_else(|| pack_top_u8_8(mask), |chunk| u64::from_le_bytes(*chunk));
            add(m as i64, d, e, Some(keep));
        }
        sums.map(|sum| {
            let lanes: i64x4<Avx2> = sum.simd_into(t);
            lanes.reduce_sum()
        })
    }
);

/// The § 7.13.3.28 difference weight of `p0` over `p1` at sample precision:
/// `min(38 + (|p0 - p1| >> shift) / 16, 64)`, where `shift` is the bit
/// depth above 8.
#[cfg(test)]
pub(crate) fn diff_mask_scalar(p0: &[u16], p1: &[u16], shift: u32, out: &mut [u8]) {
    for ((o, &a), &b) in out.iter_mut().zip(p0).zip(p1) {
        *o = (DIFF_BASE + ((a.abs_diff(b) >> shift) >> 4)).min(MASK_ONE) as u8;
    }
}

/// [`diff_mask_scalar`] over sixteen samples at a time.
pub(crate) fn diff_mask_simd(p0: &[u16], p1: &[u16], shift: u32, out: &mut [u8]) {
    if splot_recon::encode_v4::misc::compound_diff_mask_v4(
        crate::kernel_selection(),
        p0,
        p1,
        shift,
        out,
    ) {
        return;
    }
    super::encode_simd!(simd => diff_mask_kernel(simd, p0, p1, shift, out));
}

#[inline]
fn diff_mask_kernel<S: Simd>(simd: S, p0: &[u16], p1: &[u16], shift: u32, out: &mut [u8]) {
    const WIDE: usize = 16;
    let len = p0.len().min(p1.len()).min(out.len());
    let (a, b, out) = (&p0[..len], &p1[..len], &mut out[..len]);
    let shift = shift + 4;
    let weights = |a: &[u16; WIDE], b: &[u16; WIDE]| {
        let a = u16x16::load_array_ref(simd, a);
        let b = u16x16::load_array_ref(simd, b);
        let diff = a.max(b) - a.min(b);
        let (lo, hi) = ((diff >> shift) + DIFF_BASE).min(MASK_ONE).split();
        *lo.narrow(hi)
    };
    if len < WIDE {
        match len {
            8..=15 => short_diff_mask::<8>(a, b, out, weights),
            4..=7 => short_diff_mask::<4>(a, b, out, weights),
            2..=3 => short_diff_mask::<2>(a, b, out, weights),
            1 => short_diff_mask::<1>(a, b, out, weights),
            _ => {}
        }
        return;
    }
    for ((a, b), dst) in a
        .as_chunks::<WIDE>()
        .0
        .iter()
        .zip(b.as_chunks::<WIDE>().0)
        .zip(out.as_chunks_mut::<WIDE>().0)
    {
        *dst = weights(a, b);
    }
    if !len.is_multiple_of(WIDE)
        && let (Some(a), Some(b), Some(dst)) =
            (a.last_chunk(), b.last_chunk(), out.last_chunk_mut())
    {
        *dst = weights(a, b);
    }
}

#[inline]
fn short_diff_mask<const N: usize>(
    a: &[u16],
    b: &[u16],
    out: &mut [u8],
    weights: impl FnOnce(&[u16; 16], &[u16; 16]) -> [u8; 16],
) {
    let last = out.len() - N;
    let load = |src: &[u16]| {
        let mut lanes = [0; 16];
        lanes[..N].copy_from_slice(&src[..N]);
        lanes[N..2 * N].copy_from_slice(&src[last..]);
        lanes
    };
    let result = weights(&load(a), &load(b));
    out[..N].copy_from_slice(&result[..N]);
    out[last..].copy_from_slice(&result[N..2 * N]);
}

#[cfg(test)]
mod tests {
    use crate::kernels::{GUARDS, tail_lengths, test_samples};
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn diff_mask_writes_only_the_common_prefix() {
        for shift in [0, 2] {
            let max = (256u16 << shift) - 1;
            let mut a: [u16; 1024] = core::array::from_fn(|i| (i * 73) as u16 & max);
            let mut b: [u16; 1024] = core::array::from_fn(|i| max - ((i * 31) as u16 & max));
            a[..4].copy_from_slice(&[0, max, max, 0]);
            b[..4].copy_from_slice(&[max, 0, max, 0]);
            for n in (0..=96).chain([256, 1024]) {
                for (p0, p1, out_len) in [
                    (&a[..n], &b[..], a.len()),
                    (&a[..], &b[..n], b.len()),
                    (&a[..], &b[..], n),
                ] {
                    let mut expected = [0xff; 1025];
                    let mut actual = expected;
                    diff_mask_scalar(p0, p1, shift, &mut expected[..out_len]);
                    diff_mask_simd(p0, p1, shift, &mut actual[..out_len]);
                    assert_eq!(actual, expected);
                }
            }
        }
    }

    proptest! {
        /// Source and predictions of different 10-bit ranges, masks of every
        /// weight, odd lengths and both bit-depth shifts.
        #[test]
        fn simd_matches_scalar(
            s in prop::collection::vec(0u16..1024, 0..80),
            p0 in prop::collection::vec(100u16..1024, 80),
            p1 in prop::collection::vec(0u16..700, 80),
            mask in prop::collection::vec(0u8..=64, 80),
            shift in 0u32..3,
        ) {
            let len = s.len();
            let (mut de, mut ee) = (vec![0; len], vec![0; len]);
            let (mut de2, mut ee2) = (vec![0; len], vec![0; len]);
            let scalar = terms_scalar(&s, (&p0, &p1), &mut de, &mut ee);
            let simd = terms_simd(&s, (&p0, &p1), &mut de2, &mut ee2);
            prop_assert_eq!(scalar, simd);
            prop_assert_eq!((&de, &ee), (&de2, &ee2));
            prop_assert_eq!(
                mask_moments_scalar(&mask[..len], &de, &ee),
                mask_moments_simd(&mask[..len], &de, &ee)
            );
            let (mut a, mut b) = (vec![0u8; len], vec![0u8; len]);
            diff_mask_scalar(&p0[..len], &p1[..len], shift, &mut a);
            diff_mask_simd(&p0[..len], &p1[..len], shift, &mut b);
            prop_assert_eq!(a, b);
        }

        /// Mask moments of any `u8` mask over any `i32` terms, of different
        /// lengths, need the full widening products.
        #[test]
        fn mask_moments_simd_matches_scalar_over_every_value(
            mask in prop::collection::vec(any::<u8>(), 0..80),
            de in prop::collection::vec(any::<i32>(), 0..80),
            ee in prop::collection::vec(any::<i32>(), 0..80),
        ) {
            prop_assert_eq!(mask_moments_scalar(&mask, &de, &ee), mask_moments_simd(&mask, &de, &ee));
        }

        /// The squared error of an explicit `m / 64` blend equals the moment
        /// form of the module docs, scaled by 4096.
        #[test]
        fn moments_score_the_blend(
            s in prop::collection::vec(0u16..256, 1..40),
            p0 in prop::collection::vec(30u16..256, 40),
            p1 in prop::collection::vec(0u16..200, 40),
            mask in prop::collection::vec(0u8..=64, 40),
        ) {
            let len = s.len();
            let (mut de, mut ee) = (vec![0; len], vec![0; len]);
            let [dd, _, _] = terms_simd(&s, (&p0, &p1), &mut de, &mut ee);
            let [mde, _, mmee] = mask_moments_simd(&mask[..len], &de, &ee);
            let explicit: i64 = (0..len)
                .map(|i| {
                    let (m, a, b) = (i64::from(mask[i]), i64::from(p0[i]), i64::from(p1[i]));
                    let r = 64 * i64::from(s[i]) - (m * a + (64 - m) * b);
                    r * r
                })
                .sum();
            prop_assert_eq!(explicit, 4096 * dd - 128 * mde + mmee);
        }
    }

    #[test]
    fn terms_and_moments_match_scalar_at_every_tail_length() {
        for bits in [8, 10] {
            for len in tail_lengths(2 * LANES) {
                let s = test_samples(len, bits, 5);
                let (p0, p1) = (
                    test_samples(len + 2, bits, 6),
                    test_samples(len + 1, bits, 7),
                );
                let (mut de, mut ee) = (vec![-9; len + GUARDS], vec![-9; len + GUARDS]);
                let (mut de2, mut ee2) = (de.clone(), ee.clone());
                let scalar = terms_scalar(&s, (&p0, &p1), &mut de, &mut ee);
                let simd = terms_simd(&s, (&p0, &p1), &mut de2, &mut ee2);
                assert_eq!(simd, scalar, "{bits}-bit, {len}");
                assert_eq!((&de2, &ee2), (&de, &ee));
                assert!(
                    de2[len..]
                        .iter()
                        .chain(&ee2[len..])
                        .all(|&guard| guard == -9)
                );
                let mask: Vec<u8> = test_samples(len, 8, 8).iter().map(|&m| m as u8).collect();
                let wide: Vec<i32> = test_samples(len, 16, 9)
                    .iter()
                    .map(|&x| (i32::from(x) - 32_768).wrapping_mul(65_537))
                    .collect();
                let moments = |de: &[i32], ee: &[i32]| {
                    assert_eq!(
                        mask_moments_simd(&mask, de, ee),
                        mask_moments_scalar(&mask, de, ee),
                        "{bits}-bit, {len}"
                    );
                };
                moments(&de, &ee);
                moments(&wide, &wide[..].iter().rev().copied().collect::<Vec<_>>());
            }
        }
    }
}
