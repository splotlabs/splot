// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Forward cross-chroma transform: the transpose of the decoder's § 7.14.6
//! rotation of the U and V coefficients, and the U/V energy sums that choose
//! the rotation.

#[cfg(target_arch = "x86_64")]
use fearless_simd::{Avx2, SimdInto as _};
use fearless_simd::{Level, Simd, SimdBase as _, SimdIntWiden as _, i32x8, i64x4};
use splot_core::simd::SimdBackend;

#[cfg(test)]
use splot_recon::math::round2_signed_i32;

use super::{WideProducts, fresh_lanes, load_last_i32x8, store_last};

const LANES: usize = 8;
/// `CCTX_PREC_BITS` (§ 3).
const PREC_BITS: u32 = 8;
/// Inputs are clipped here, so a rotation of two inputs fits in `i32`.
const INPUT_BOUND: i32 = 1 << 22;

/// `[Σ u², Σ v², Σ u·v]` over the shorter of `u` and `v`.
#[cfg(test)]
pub(crate) fn stats_scalar(_: SimdBackend, u: &[i32], v: &[i32]) -> [i64; 3] {
    u.iter().zip(v).fold([0; 3], |[uu, vv, uv], (&a, &b)| {
        let (a, b) = (i64::from(a), i64::from(b));
        [uu + a * a, vv + b * b, uv + a * b]
    })
}

/// [`stats_scalar`] in four `i64` lanes.
pub(crate) fn stats_simd(backend: SimdBackend, u: &[i32], v: &[i32]) -> [i64; 3] {
    let len = u.len().min(v.len());
    super::encode_simd!(Some(backend), simd => match stats_products(simd.level(), len) {
        WideProducts::Generic => stats_generic(simd, u, v),
        #[cfg(target_arch = "x86_64")]
        WideProducts::Avx2(avx2) => stats_native_with_tail(simd, avx2, u, v),
    })
}

#[inline]
pub(super) fn stats_products(level: Level, len: usize) -> WideProducts {
    if len >= LANES {
        WideProducts::for_level(level)
    } else {
        WideProducts::Generic
    }
}

#[inline]
pub(super) fn stats_generic<S: Simd>(simd: S, u: &[i32], v: &[i32]) -> [i64; 3] {
    stats_with_chunks(simd, u, v, |a, b| chunk_stats(simd, a, b))
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn stats_native_with_tail<S: Simd>(simd: S, avx2: Avx2, u: &[i32], v: &[i32]) -> [i64; 3] {
    stats_with_chunks(simd, u, v, |a, b| chunk_stats_avx2(avx2, a, b))
}

#[cfg(all(test, target_arch = "x86_64"))]
fearless_simd::kernel!(
    #[inline]
    pub(super) fn stats_native(avx2: Avx2, u: &[i32], v: &[i32]) -> [i64; 3] {
        stats_native_with_tail(avx2, avx2, u, v)
    }
);

#[inline]
fn stats_with_chunks<S: Simd>(
    simd: S,
    u: &[i32],
    v: &[i32],
    full: impl FnOnce(&[[i32; LANES]], &[[i32; LANES]]) -> [i64; 3],
) -> [i64; 3] {
    let len = u.len().min(v.len());
    let (u, v) = (&u[..len], &v[..len]);
    let sums = full(u.as_chunks::<LANES>().0, v.as_chunks::<LANES>().0);
    let fresh = len % LANES;
    if fresh == 0 {
        return sums;
    }
    let keep = i32x8::load_array(simd, fresh_lanes(fresh));
    let (a, b) = (
        load_last_i32x8(simd, u) & keep,
        load_last_i32x8(simd, v) & keep,
    );
    let products = [a.widening_mul(a), b.widening_mul(b), a.widening_mul(b)];
    let mut sums = sums;
    for (sum, (lo, hi)) in sums.iter_mut().zip(products) {
        *sum += (lo + hi).reduce_sum();
    }
    sums
}

/// [`stats_scalar`] of whole eight-lane chunks.
#[inline]
fn chunk_stats<S: Simd>(simd: S, u: &[[i32; 8]], v: &[[i32; 8]]) -> [i64; 3] {
    let zero = i64x4::splat(simd, 0);
    let (mut uu, mut vv, mut uv) = (zero, zero, zero);
    for (a, b) in u.iter().zip(v) {
        let a = i32x8::load_array_ref(simd, a);
        let b = i32x8::load_array_ref(simd, b);
        let (al, ah) = a.widening_mul(a);
        let (bl, bh) = b.widening_mul(b);
        let (cl, ch) = a.widening_mul(b);
        uu += al + ah;
        vv += bl + bh;
        uv += cl + ch;
    }
    [uu.reduce_sum(), vv.reduce_sum(), uv.reduce_sum()]
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    /// [`chunk_stats`] from the signed products of the even and of the odd
    /// `i32` lanes: a sum takes its eight products in any order, so no lane
    /// moves back into place.
    #[inline]
    fn chunk_stats_avx2(t: Avx2, u: &[[i32; 8]], v: &[[i32; 8]]) -> [i64; 3] {
        use core::arch::x86_64::{_mm256_add_epi64, _mm256_setzero_si256};
        let mut sums = [_mm256_setzero_si256(); 3];
        for (a, b) in u.iter().zip(v) {
            let (a, b) = (
                i32x8::load_array_ref(t, a).into(),
                i32x8::load_array_ref(t, b).into(),
            );
            for (sum, (x, y)) in sums.iter_mut().zip([(a, a), (b, b), (a, b)]) {
                *sum = _mm256_add_epi64(*sum, super::lane_products(t, x, y));
            }
        }
        sums.map(|sum| {
            let lanes: i64x4<Avx2> = sum.simd_into(t);
            lanes.reduce_sum()
        })
    }
);

/// One rotated pair: `(cos·u + sin·v, cos·v − sin·u) >> CCTX_PREC_BITS`.
#[cfg(test)]
fn rotate_pair(u: i32, v: i32, [cos, sin]: [i32; 2]) -> (i32, i32) {
    let (u, v) = (
        u.clamp(-INPUT_BOUND, INPUT_BOUND),
        v.clamp(-INPUT_BOUND, INPUT_BOUND),
    );
    (
        round2_signed_i32(cos * u + sin * v, PREC_BITS),
        round2_signed_i32(cos * v - sin * u, PREC_BITS),
    )
}

/// Rotates each `(u, v)` by [`rotate_pair`]: the coefficients whose
/// § 7.14.6 inverse with `[cos, sin]` returns `(u, v)`.
#[cfg(test)]
pub(crate) fn rotate_scalar(_: SimdBackend, u: &mut [i32], v: &mut [i32], rotation: [i32; 2]) {
    for (cu, cv) in u.iter_mut().zip(v.iter_mut()) {
        (*cu, *cv) = rotate_pair(*cu, *cv, rotation);
    }
}

/// [`rotate_scalar`] in eight lanes.
pub(crate) fn rotate_simd(backend: SimdBackend, u: &mut [i32], v: &mut [i32], rotation: [i32; 2]) {
    super::encode_simd!(Some(backend), simd => rotate_kernel(simd, u, v, rotation));
}

/// The final group ([`last_group`]) is rotated from the original
/// coefficients before the loop and stored after it, so no load follows an
/// overlapping store; its lanes that the whole groups take hold what the
/// loop stores there.
#[inline]
fn rotate_kernel<S: Simd>(simd: S, u: &mut [i32], v: &mut [i32], rotation: [i32; 2]) {
    let len = u.len().min(v.len());
    let (u, v) = (&mut u[..len], &mut v[..len]);
    let last = (!len.is_multiple_of(LANES)).then(|| {
        let (ru, rv) = rotate(load_last_i32x8(simd, u), load_last_i32x8(simd, v), rotation);
        (<[i32; LANES]>::from(ru), <[i32; LANES]>::from(rv))
    });
    let (mut u_chunks, mut v_chunks) = (u.chunks_exact_mut(LANES), v.chunks_exact_mut(LANES));
    for (cu, cv) in (&mut u_chunks).zip(&mut v_chunks) {
        let (ru, rv) = rotate(
            i32x8::from_slice(simd, cu),
            i32x8::from_slice(simd, cv),
            rotation,
        );
        ru.store_slice(cu);
        rv.store_slice(cv);
    }
    if let Some((ru, rv)) = last {
        store_last(u, &ru);
        store_last(v, &rv);
    }
}

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel!(
    #[inline(always)]
    fn round_rotation(t: Neon, input: [i32; LANES]) -> [i32; LANES] {
        use core::arch::aarch64::{vrshrq_n_s32, vsraq_n_s32};
        use fearless_simd::{Neon, SimdCombine as _, SimdFrom as _, SimdSplit as _, i32x4};

        let round = |v: i32x4<Neon>| {
            let v = v.into();
            let biased_for_signed_ties = vsraq_n_s32::<31>(v, v);
            i32x4::simd_from(
                t,
                vrshrq_n_s32::<{ PREC_BITS as i32 }>(biased_for_signed_ties),
            )
        };
        let (lo, hi) = i32x8::load_array(t, input).split();
        round(lo).combine(round(hi)).to_array()
    }
);

/// The forward rotation of eight lanes, `(cos·u + sin·v, cos·v − sin·u) >>
/// CCTX_PREC_BITS` of inputs clamped to `INPUT_BOUND`.
#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn rotate<S: Simd>(u: i32x8<S>, v: i32x8<S>, [cos, sin]: [i32; 2]) -> (i32x8<S>, i32x8<S>) {
    let round = |sum: i32x8<S>| {
        #[cfg(target_arch = "aarch64")]
        {
            let simd = fearless_simd::ExtractToken::token(&sum);
            if let Some(t) = simd.level().as_neon() {
                return i32x8::load_array(simd, round_rotation(t, sum.to_array()));
            }
        }
        (sum + (1 << (PREC_BITS - 1)) + (sum >> 31)) >> PREC_BITS
    };
    let (u, v) = (
        u.clamp(-INPUT_BOUND, INPUT_BOUND),
        v.clamp(-INPUT_BOUND, INPUT_BOUND),
    );
    (round(u * cos + v * sin), round(v * cos - u * sin))
}

#[cfg(test)]
mod tests {
    use crate::kernels::{GUARDS, tail_lengths, test_samples};
    use proptest::prelude::*;
    use splot_recon::CCTX_MTX;

    use super::*;

    #[test]
    fn stats_widens_signed_products_in_every_lane() {
        let backend = crate::test_simd_backend();
        for lane in 0..16 {
            let (mut u, mut v) = ([1; 16], [-1; 16]);
            u[lane] = i32::MIN;
            v[lane] = i32::MAX;
            assert_eq!(stats_simd(backend, &u, &v), stats_scalar(backend, &u, &v));
        }
    }

    #[test]
    fn rotation_rounds_halfway_values_away_from_zero() {
        let backend = crate::test_simd_backend();
        let u = [127, 128, 129, -127, -128, -129, 384, -384];
        let (mut actual, mut expected) = ((u, [0; 8]), (u, [0; 8]));
        rotate_scalar(backend, &mut expected.0, &mut expected.1, [181, 181]);
        rotate_simd(backend, &mut actual.0, &mut actual.1, [181, 181]);
        assert_eq!(actual, expected);
    }

    proptest! {
        /// U and V of asymmetric ranges, past the input bound too, and odd lengths.
        #[test]
        fn simd_matches_scalar(
            u in prop::collection::vec(-6_000_000i32..900_000, 0..70),
            v in prop::collection::vec(-40_000i32..5_000_000, 0..70),
            rotation in 0..6usize,
        ) {
            let backend = crate::test_simd_backend();
            prop_assert_eq!(stats_scalar(backend, &u, &v), stats_simd(backend, &u, &v));
            let len = u.len().min(v.len());
            let (mut su, mut sv) = (u[..len].to_vec(), v[..len].to_vec());
            let (mut vu, mut vv) = (su.clone(), sv.clone());
            rotate_scalar(backend, &mut su, &mut sv, CCTX_MTX[rotation]);
            rotate_simd(backend, &mut vu, &mut vv, CCTX_MTX[rotation]);
            prop_assert_eq!((su, sv), (vu, vv));
        }

        /// The decoder's inverse of a rotation returns `(u, v)` within the
        /// rounding of two steps and the 0.2% gain of `Cctx_Mtx`.
        #[test]
        fn inverse_undoes_rotation(
            u in -70_000i32..90_000,
            v in -90_000i32..60_000,
            rotation in 0..6usize,
        ) {
            let backend = crate::test_simd_backend();
            let [c, s] = CCTX_MTX[rotation];
            let (mut p, mut q) = ([u], [v]);
            rotate_simd(backend, &mut p, &mut q, [c, s]);
            let back_u = round2_signed_i32(p[0] * c - q[0] * s, PREC_BITS);
            let back_v = round2_signed_i32(p[0] * s + q[0] * c, PREC_BITS);
            let slack = 2 + (u.abs() + v.abs()) / 256;
            prop_assert!((back_u - u).abs() <= slack && (back_v - v).abs() <= slack);
        }
    }

    #[test]
    fn simd_matches_scalar_at_every_tail_length() {
        let backend = crate::test_simd_backend();
        for len in tail_lengths(LANES) {
            let values = |seed| -> Vec<i32> {
                test_samples(len + GUARDS, 16, seed)
                    .iter()
                    .map(|&x| (i32::from(x) - 32_768) * 191)
                    .collect()
            };
            let (u, v) = (values(1), values(2));
            assert_eq!(
                stats_simd(backend, &u[..len], &v),
                stats_scalar(backend, &u[..len], &v),
                "{len}"
            );
            for rotation in [[181, 181], [256, 0], [-128, 222]] {
                let (mut su, mut sv) = (u[..len].to_vec(), v.clone());
                let (mut vu, mut vv) = (su.clone(), sv.clone());
                rotate_scalar(backend, &mut su, &mut sv, rotation);
                rotate_simd(backend, &mut vu, &mut vv, rotation);
                assert_eq!((&vu, &vv), (&su, &sv), "{len}");
                assert_eq!(vv[len..], v[len..]);
            }
        }
    }
}
