// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compound type costs from the two single-reference predictions `p0`, `p1`
//! of a block and its source `s`. With `d = s - p1` and `e = p0 - p1`, a
//! blend that gives `p0` the weight `m / 64` leaves the residual
//! `d - m·e / 64`, so its squared error is
//! `Σd² - 2·Σm·d·e / 64 + Σm²·e² / 4096`: every weight, wedge and difference
//! mask is scored from the per-sample terms `d·e` and `e²` without blending.

use fearless_simd::{
    Bytes as _, Simd, SimdBase, SimdCombine as _, SimdInt as _, SimdIntWiden as _, SimdNarrow as _,
    SimdSplit as _, SimdWiden as _, i32x8, i64x4, u8x16, u8x32, u16x8,
};
use splot_recon::ReconSample;

use super::distortion::{packs, products};
#[cfg(target_arch = "x86_64")]
use super::pack_top_u8_8;
use super::{
    BlockDims, WideProducts, fresh_lanes, lanes32, last_group, load_last_i32x8, load_last_u8x16,
    store_last,
};
#[cfg(target_arch = "x86_64")]
use fearless_simd::{Avx2, SimdInto as _};

const LANES: usize = 8;
/// `38` of the § 7.13.3.28 difference weight.
const DIFF_BASE: u8 = 38;

/// Samples whose products fit the `i32` lanes of one sum.
const BATCH: usize = 1 << 14;

/// `[Σd², Σd·e, Σe², Σr²]` over the block of `dims` with the strided source
/// `s` and the row-major predictions `p0` and `p1`, with `d·e` and `e²` of
/// each sample into `de` and `ee`. `r` is the distance of the source from the
/// interval between the two predictions, so `Σr²` is at most the squared error
/// of any mask.
#[cfg(test)]
pub(crate) fn terms_scalar<T: ReconSample>(
    (s, stride): (&[T], usize),
    (p0, p1): (&[T], &[T]),
    dims: BlockDims,
    de: &mut [i32],
    ee: &mut [i32],
) -> [i64; 4] {
    let mut sums = [0; 4];
    for i in 0..dims.width() * dims.height() {
        let s = s[i / dims.width() * stride + i % dims.width()];
        let [source, first, second] = [s, p0[i], p1[i]].map(|sample| i32::from(sample.to_u16()));
        let (d, e) = (source - second, first - second);
        (de[i], ee[i]) = (d * e, e * e);
        let nearest = source.clamp(first.min(second), first.max(second));
        let terms = [d * d, d * e, e * e, (source - nearest).pow(2)];
        for (sum, term) in sums.iter_mut().zip(terms) {
            *sum += i64::from(term);
        }
    }
    sums
}

/// [`terms_scalar`] in 16 lanes.
pub(crate) fn terms_simd<T: ReconSample>(
    (s, stride): (&[T], usize),
    (p0, p1): (&[T], &[T]),
    dims: BlockDims,
    de: &mut [i32],
    ee: &mut [i32],
) -> [i64; 4] {
    let len = dims.width() * dims.height();
    if len > BATCH {
        let height = dims.height() / 2;
        let dims = BlockDims { height, ..dims };
        let ((p0, p0_rest), (p1, p1_rest)) = (p0.split_at(len / 2), p1.split_at(len / 2));
        let (de, de_rest) = de.split_at_mut(len / 2);
        let (ee, ee_rest) = ee.split_at_mut(len / 2);
        let sums = terms_simd((s, stride), (p0, p1), dims, de, ee);
        let rest = (&s[height * stride..], stride);
        let rest = terms_simd(rest, (p0_rest, p1_rest), dims, de_rest, ee_rest);
        return core::array::from_fn(|i| sums[i] + rest[i]);
    }
    super::encode_simd!(simd => terms_kernel(simd, (s, stride), (p0, p1), dims, de, ee))
}

#[inline]
fn terms_kernel<S: Simd, T: ReconSample>(
    simd: S,
    s: (&[T], usize),
    (p0, p1): (&[T], &[T]),
    dims: BlockDims,
    de: &mut [i32],
    ee: &mut [i32],
) -> [i64; 4] {
    let len = dims.width() * dims.height();
    let outs = de[..len].as_chunks_mut().0.iter_mut();
    let outs = outs.zip(ee[..len].as_chunks_mut().0);
    let mut rest = p1[..len].as_chunks().0.iter().zip(outs);
    let mut sums = [i32x8::splat(simd, 0); 4];
    packs(
        simd,
        s,
        (p0, dims.width()),
        dims,
        #[inline(always)]
        |pairs| {
            for (&[s, p0], (p1, (de_out, ee_out))) in pairs.iter().zip(&mut rest) {
                let p1 = T::lanes(simd, p1);
                let (d, e) = ((s - p1).cast_signed(), (p0 - p1).cast_signed());
                let r = (s - s.max(p0.min(p1)).min(p0.max(p1))).cast_signed();
                let (de, ee) = (d.widening_mul(e), e.widening_mul(e));
                sums[0] += products(d, d);
                sums[1] += de.0 + de.1;
                sums[2] += ee.0 + ee.1;
                sums[3] += products(r, r);
                de.0.combine(de.1).store_array(de_out);
                ee.0.combine(ee.1).store_array(ee_out);
            }
        },
    );
    sums.map(|sum| {
        let (lo, hi) = sum.widen();
        (lo + hi).reduce_sum()
    })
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
pub(crate) fn diff_mask_scalar<T: ReconSample>(p0: &[T], p1: &[T], shift: u32, out: &mut [u8]) {
    let (p0, p1) = (&p0[..out.len()], &p1[..out.len()]);
    for ((o, &a), &b) in out.iter_mut().zip(p0).zip(p1) {
        let diff = a.to_u16().abs_diff(b.to_u16()) >> shift;
        *o = (38 + diff / 16).min(64) as u8;
    }
}

/// [`diff_mask_scalar`] over 32 samples at a time. A sample of `8 + shift`
/// bits adds at most 15, so no weight reaches the limit.
pub(crate) fn diff_mask_simd<T: ReconSample>(p0: &[T], p1: &[T], shift: u32, out: &mut [u8]) {
    let (p0, p1) = (&p0[..out.len()], &p1[..out.len()]);
    if let (Some(p0), Some(p1)) = (T::u16_slice(p0), T::u16_slice(p1))
        && splot_recon::encode_v4::misc::compound_diff_mask_v4(
            crate::simd_backend(),
            p0,
            p1,
            shift,
            out,
        )
    {
        return;
    }
    super::encode_simd!(simd => diff_mask_kernel(simd, p0, p1, shift, out));
}

#[inline]
fn diff_mask_kernel<S: Simd, T: ReconSample>(
    simd: S,
    p0: &[T],
    p1: &[T],
    shift: u32,
    out: &mut [u8],
) {
    let weights = {
        #[inline(always)]
        |a: &[T; 32], b: &[T; 32]| {
            let steps = if let (Some(a), Some(b)) = (T::u8_slice(a), T::u8_slice(b)) {
                let (a, b) = (u8x32::from_slice(simd, a), u8x32::from_slice(simd, b));
                (a.saturating_sub(b) | b.saturating_sub(a)) >> (4 + shift)
            } else {
                let diff = (lanes32(simd, a) - lanes32(simd, b)).cast_signed();
                let (lo, hi) = (diff.unsigned_abs() >> (4 + shift)).split();
                lo.relaxed_narrow(hi)
            };
            steps + DIFF_BASE
        }
    };
    let groups = p0.as_chunks().0.iter().zip(p1.as_chunks().0);
    for ((a, b), out) in groups.zip(out.as_chunks_mut().0) {
        weights(a, b).store_array(out);
    }
    if !out.len().is_multiple_of(32) {
        let [pad0, pad1] = &mut [[T::default(); 32]; 2];
        let last = weights(last_group(p0, pad0), last_group(p1, pad1));
        store_last(out, &last.into());
    }
}

#[cfg(test)]
mod tests {
    use crate::kernels::{GUARDS, bytes, tail_lengths, test_rows, test_samples};
    use proptest::prelude::*;

    use super::*;

    fn check_terms<T: ReconSample>((w, h): (usize, usize)) {
        let (dims, len, stride) = (BlockDims::new(w, h).unwrap(), w * h, w + 3);
        for [s, p0, p1] in test_rows::<T, 3>(stride * h) {
            let mut terms = [(); 2].map(|()| [(); 2].map(|()| vec![-9; len + GUARDS]));
            let [[de, ee], [scalar_de, scalar_ee]] = &mut terms;
            let (s, preds) = ((&s[..], stride), (&p0[..len], &p1[..len]));
            let sums = terms_simd(s, preds, dims, de, ee);
            let scalar = terms_scalar(s, preds, dims, scalar_de, scalar_ee);
            assert_eq!(sums, scalar, "{dims:?} {}", T::TYPE_NAME);
            assert!(terms[0] == terms[1], "{dims:?} {}", T::TYPE_NAME);
        }
    }

    /// Up to a 256x256 block, whose sums of extreme samples exceed `i32`.
    #[test]
    fn terms_match_scalar() {
        for size in [
            (4, 4),
            (4, 16),
            (8, 8),
            (16, 4),
            (32, 8),
            (64, 64),
            (256, 256),
        ] {
            check_terms::<u8>(size);
            check_terms::<u16>(size);
        }
    }

    fn check_diff_mask<T: ReconSample>(p0: &[T], p1: &[T], shift: u32) -> Vec<u8> {
        let mut masks = [(); 2].map(|()| vec![0xff; p0.len() + GUARDS]);
        diff_mask_simd(p0, p1, shift, &mut masks[0][..p0.len()]);
        diff_mask_scalar(p0, p1, shift, &mut masks[1][..p0.len()]);
        let [simd, scalar] = masks;
        assert_eq!(simd, scalar, "{} {}", p0.len(), T::TYPE_NAME);
        simd
    }

    #[test]
    fn diff_masks_match_scalar() {
        for len in tail_lengths(32).chain([256, 4096]) {
            for [p0, p1] in test_rows::<u16, 2>(len) {
                check_diff_mask(&p0, &p1, 2);
            }
            for [p0, p1] in test_rows::<u8, 2>(len) {
                let [wide0, wide1] =
                    [&p0, &p1].map(|p| p.iter().map(|&x| x.into()).collect::<Vec<u16>>());
                let mask = check_diff_mask(&p0, &p1, 0);
                assert_eq!(mask, check_diff_mask(&wide0, &wide1, 0));
            }
        }
    }

    proptest! {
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
        /// form of the module docs, scaled by 4096, and is at least the floor.
        #[test]
        fn moments_score_the_blend(
            s in prop::collection::vec(0u16..256, 32),
            p0 in prop::collection::vec(30u16..256, 32),
            p1 in prop::collection::vec(0u16..200, 32),
            mask in prop::collection::vec(0u8..=64, 32),
        ) {
            let len = s.len();
            let (mut de, mut ee) = (vec![0; len], vec![0; len]);
            let dims = BlockDims::new(8, 4).unwrap();
            let [dd, _, _, floor] = terms_simd((&s, 8), (&p0, &p1), dims, &mut de, &mut ee);
            let [mde, _, mmee] = mask_moments_simd(&mask, &de, &ee);
            let explicit: i64 = (0..len)
                .map(|i| {
                    let (m, a, b) = (i64::from(mask[i]), i64::from(p0[i]), i64::from(p1[i]));
                    let r = 64 * i64::from(s[i]) - (m * a + (64 - m) * b);
                    r * r
                })
                .sum();
            prop_assert_eq!(explicit, 4096 * dd - 128 * mde + mmee);
            prop_assert!(4096 * floor <= explicit);
        }
    }

    #[test]
    fn moments_match_scalar_at_every_tail_length() {
        for len in tail_lengths(2 * LANES) {
            let mask = bytes(&test_samples(len, 8, 8));
            let [de, ee] = [9, 10].map(|seed| -> Vec<i32> {
                let words = test_samples(len, 16, seed).into_iter();
                words
                    .map(|x| (i32::from(x) - 32_768).wrapping_mul(65_537))
                    .collect()
            });
            assert_eq!(
                mask_moments_simd(&mask, &de, &ee),
                mask_moments_scalar(&mask, &de, &ee),
                "{len}"
            );
        }
    }
}
