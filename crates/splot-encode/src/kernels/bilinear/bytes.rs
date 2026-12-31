// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Bilinear prediction of bytes, 32 at a time, for blocks at least 16 wide.
//! With AVX2, `vpmaddubsw` weighs two neighbours into one 16-bit lane, so the
//! samples are never widened.

use fearless_simd::{
    Simd, SimdBase, SimdIntWiden as _, SimdNarrow as _, SimdWiden as _, u8x32, u16x16, u32x8,
};

use super::super::BlockDims;
use super::super::distortion::{byte_sad, bytes16x2, row_groups};
use super::each;

/// `(a + b + 1) >> 1`.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn average<S: Simd>(a: u8x32<S>, b: u8x32<S>) -> u8x32<S> {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = a.simd.level().as_avx2() {
        use core::arch::x86_64::{__m256i, _mm256_avg_epu8};
        use fearless_simd::SimdInto as _;
        fearless_simd::kernel!(
            #[inline]
            fn avg_epu8(_t: Avx2, a: __m256i, b: __m256i) -> __m256i {
                _mm256_avg_epu8(a, b)
            }
        );
        return avg_epu8(t, a.into(), b.into()).simd_into(a.simd);
    }
    let (lo, hi) = a.widening_add(b);
    ((lo + 1) >> 1).relaxed_narrow((hi + 1) >> 1)
}

/// `(a + b + c + d + 2) >> 2`: the average of the averages of two pairs, less
/// one where both steps have rounded up. NEON widens and narrows in the
/// instructions that add and shift, so there the 16-bit sum is shorter.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn average_square<S: Simd>([a, b, c, d]: [u8x32<S>; 4]) -> u8x32<S> {
    if cfg!(target_arch = "aarch64") {
        let ((al, ah), (cl, ch)) = (a.widening_add(b), c.widening_add(d));
        return ((al + cl + 2) >> 2).narrow((ah + ch + 2) >> 2);
    }
    let (upper, lower) = (average(a, b), average(c, d));
    let excess = ((a ^ b) | (c ^ d)) & (upper ^ lower) & 1;
    average(upper, lower) - excess
}

/// The sum of `taps` by `weights`, which add up to `1 << SHIFT`, at most 64,
/// shifted back with rounding. The number of taps is even.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn blend<S: Simd, const TAPS: usize, const SHIFT: i32>(
    simd: S,
    taps: [u8x32<S>; TAPS],
    weights: [u32; TAPS],
) -> u8x32<S> {
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = simd.level().as_neon() {
        use core::arch::aarch64::{
            uint8x16_t, vdupq_n_u8, vget_low_u8, vmlal_high_u8, vmlal_u8, vmull_high_u8, vmull_u8,
            vrshrn_high_n_u16, vrshrn_n_u16,
        };
        use fearless_simd::{SimdCombine as _, SimdInto as _, SimdSplit as _, u8x16};
        fearless_simd::kernel!(
            #[inline]
            fn blend_u8<const N: usize, const S_BITS: i32>(
                _t: Neon,
                lo_taps: [uint8x16_t; N],
                hi_taps: [uint8x16_t; N],
                weights: [u8; N],
            ) -> [uint8x16_t; 2] {
                let w0 = vdupq_n_u8(weights[0]);
                let w0_lo = vget_low_u8(w0);
                let mut acc0_lo = vmull_u8(vget_low_u8(lo_taps[0]), w0_lo);
                let mut acc0_hi = vmull_high_u8(lo_taps[0], w0);
                let mut acc1_lo = vmull_u8(vget_low_u8(hi_taps[0]), w0_lo);
                let mut acc1_hi = vmull_high_u8(hi_taps[0], w0);
                for i in 1..N {
                    let wi = vdupq_n_u8(weights[i]);
                    let wi_lo = vget_low_u8(wi);
                    acc0_lo = vmlal_u8(acc0_lo, vget_low_u8(lo_taps[i]), wi_lo);
                    acc0_hi = vmlal_high_u8(acc0_hi, lo_taps[i], wi);
                    acc1_lo = vmlal_u8(acc1_lo, vget_low_u8(hi_taps[i]), wi_lo);
                    acc1_hi = vmlal_high_u8(acc1_hi, hi_taps[i], wi);
                }
                [
                    vrshrn_high_n_u16::<S_BITS>(vrshrn_n_u16::<S_BITS>(acc0_lo), acc0_hi),
                    vrshrn_high_n_u16::<S_BITS>(vrshrn_n_u16::<S_BITS>(acc1_lo), acc1_hi),
                ]
            }
        );
        let lo_taps = taps.map(|v| v.split().0.into());
        let hi_taps = taps.map(|v| v.split().1.into());
        let [lo, hi] = blend_u8::<TAPS, SHIFT>(t, lo_taps, hi_taps, weights.map(|w| w as u8));
        let lo: u8x16<S> = lo.simd_into(simd);
        let hi: u8x16<S> = hi.simd_into(simd);
        return lo.combine(hi);
    }
    let shift = SHIFT as u32;
    let (mut lo, mut hi) = (u16x16::splat(simd, 0), u16x16::splat(simd, 0));
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = simd.level().as_avx2() {
        use core::arch::x86_64::{
            __m256i, _mm256_maddubs_epi16, _mm256_mulhrs_epi16, _mm256_packus_epi16,
            _mm256_unpackhi_epi8, _mm256_unpacklo_epi8,
        };
        use fearless_simd::SimdInto as _;
        fearless_simd::kernel!(
            #[inline]
            fn weigh(_t: Avx2, a: __m256i, b: __m256i, weights: __m256i) -> [__m256i; 2] {
                [
                    _mm256_maddubs_epi16(_mm256_unpacklo_epi8(a, b), weights),
                    _mm256_maddubs_epi16(_mm256_unpackhi_epi8(a, b), weights),
                ]
            }
        );
        fearless_simd::kernel!(
            #[inline]
            fn round(_t: Avx2, lo: __m256i, hi: __m256i, scale: __m256i) -> __m256i {
                _mm256_packus_epi16(
                    _mm256_mulhrs_epi16(lo, scale),
                    _mm256_mulhrs_epi16(hi, scale),
                )
            }
        );
        let pairs = taps
            .as_chunks::<2>()
            .0
            .iter()
            .zip(weights.as_chunks::<2>().0);
        for (&[a, b], [wa, wb]) in pairs {
            let weights = u16x16::splat(simd, (wa | wb << 8) as u16);
            let sums = weigh(t, a.into(), b.into(), weights.into());
            let [l, h]: [u16x16<S>; 2] = sums.map(|sum| sum.simd_into(simd));
            lo += l;
            hi += h;
        }
        let scale = u16x16::splat(simd, 1 << (15 - shift));
        return round(t, lo.into(), hi.into(), scale.into()).simd_into(simd);
    }
    for (tap, weight) in taps.into_iter().zip(weights) {
        let (l, h) = tap.widen();
        lo += l * weight as u16;
        hi += h * weight as u16;
    }
    let half = 1 << (shift - 1);
    ((lo + half) >> shift).relaxed_narrow((hi + half) >> shift)
}

/// Calls `visit` with the source bytes and the `blend` of the prediction
/// bytes at the ascending offsets `taps` in raster order: two groups of 32
/// bytes at a time.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn tap_packs<S: Simd, P: Copy, const TAPS: usize>(
    simd: S,
    (src, sa): (&[u8], usize),
    (pred, sb): (&[u8], usize),
    dims: BlockDims,
    taps: [usize; TAPS],
    blend: impl Fn([u8x32<S>; TAPS]) -> P,
    mut visit: impl FnMut([(u8x32<S>, P); 2]),
) {
    debug_assert!(dims.width() <= 64);
    let (height, last) = (dims.height(), taps[TAPS - 1]);
    let pack = {
        #[inline(always)]
        |a: &[u8], b: &[u8]| {
            let load = {
                #[inline(always)]
                |bytes: &[u8]| u8x32::load_array_ref(simd, &bytes.as_chunks().0[0])
            };
            let b = each(
                taps,
                #[inline(always)]
                |tap| load(&b[tap..]),
            );
            (load(a), blend(b))
        }
    };
    match dims.width() {
        16 => row_groups::<_, 4>(
            (src, sa),
            (pred, sb),
            (16, height, last),
            #[inline(always)]
            |a, b| {
                let rows = {
                    #[inline(always)]
                    |y: usize| {
                        let (a, b) = (&a[y * sa..], &b[y * sb..]);
                        let b = each(
                            taps,
                            #[inline(always)]
                            |tap| bytes16x2(simd, &b[tap..], sb),
                        );
                        (bytes16x2(simd, a, sa), blend(b))
                    }
                };
                visit([rows(0), rows(2)]);
            },
        ),
        32 => row_groups::<_, 2>(
            (src, sa),
            (pred, sb),
            (32, height, last),
            #[inline(always)]
            |a, b| visit([pack(a, b), pack(&a[sa..], &b[sb..])]),
        ),
        _ => row_groups::<_, 1>(
            (src, sa),
            (pred, sb),
            (64, height, last),
            #[inline(always)]
            |a, b| visit([pack(a, b), pack(&a[32..], &b[32..])]),
        ),
    }
}

/// [`super::interpolate`] of bytes, 32 at a time, for blocks at least 16 wide.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn interpolate<S: Simd, const SPECIALIZE_HALF: bool>(
    simd: S,
    src: (&[u8], usize),
    pred: (&[u8], usize),
    below: usize,
    dims: BlockDims,
    (xf, yf): (u32, u32),
    visit: impl FnMut([(u8x32<S>, u8x32<S>); 2]),
) {
    let bounded = |len: usize| len <= 1 << 24;
    assert!(bounded(src.1) && bounded(pred.1) && bounded(below) && bounded(dims.width()));
    let pair = [0, if yf == 0 { 1 } else { below }];
    let square = [0, 1, below, below + 1];
    match (xf, yf) {
        (4, 0) | (0, 4) if SPECIALIZE_HALF => {
            let blend = {
                #[inline(always)]
                |[a, b]: [_; 2]| average(a, b)
            };
            tap_packs(simd, src, pred, dims, pair, blend, visit);
        }
        (_, 0) | (0, _) => {
            let weights = [8 - xf - yf, xf + yf];
            let blend = {
                #[inline(always)]
                |taps: [_; 2]| blend::<_, 2, 3>(simd, taps, weights)
            };
            tap_packs(simd, src, pred, dims, pair, blend, visit);
        }
        (4, 4) if SPECIALIZE_HALF => {
            let blend = {
                #[inline(always)]
                |taps: [_; 4]| average_square(taps)
            };
            tap_packs(simd, src, pred, dims, square, blend, visit);
        }
        _ => {
            let weights = [(8 - xf) * (8 - yf), xf * (8 - yf), (8 - xf) * yf, xf * yf];
            let blend = {
                #[inline(always)]
                |taps: [_; 4]| blend::<_, 4, 6>(simd, taps, weights)
            };
            tap_packs(simd, src, pred, dims, square, blend, visit);
        }
    }
}

/// [`super::fast_bilinear_predict`] of bytes.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn predict<S: Simd>(
    simd: S,
    pred: (&[u8], usize),
    below: usize,
    dst: &mut [u8],
    dims: BlockDims,
    frac: (u32, u32),
) {
    let mut out = dst.as_chunks_mut().0.iter_mut();
    interpolate::<_, false>(
        simd,
        pred,
        pred,
        below,
        dims,
        frac,
        #[inline(always)]
        |pairs| {
            for ((_, predicted), out) in pairs.iter().zip(&mut out) {
                predicted.store_array(out);
            }
        },
    );
}

/// [`super::fast_bilinear_sad`] of bytes.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn sad<S: Simd>(
    simd: S,
    (src, src_stride): (&[u8], usize),
    (pred, pred_stride): (&[u8], usize),
    dims: BlockDims,
    frac: (u32, u32),
    row_step: usize,
) -> u64 {
    let mut acc = u32x8::splat(simd, 0);
    interpolate::<_, true>(
        simd,
        (src, src_stride * row_step),
        (pred, pred_stride * row_step),
        pred_stride,
        dims,
        frac,
        #[inline(always)]
        |[(a, b), (c, d)]| acc += byte_sad(simd, &[[a, b], [c, d]]),
    );
    u64::from(acc.reduce_sum()) * row_step as u64
}

/// [`super::half_sample_sads_simd`] of bytes.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn half_sample_sads<S: Simd>(
    simd: S,
    (src, src_stride): (&[u8], usize),
    (pred, pred_stride): (&[u8], usize),
    dims: BlockDims,
    beside: usize,
    row_step: usize,
) -> [u32; 2] {
    let bounded = |len: usize| len <= 1 << 24;
    assert!(bounded(src_stride) && bounded(pred_stride) && bounded(beside));
    let mut sums = [u32x8::splat(simd, 0); 2];
    tap_packs(
        simd,
        (src, src_stride * row_step),
        (pred, pred_stride * row_step),
        dims,
        [0, beside, 2 * beside],
        #[inline(always)]
        |[a, b, c]| [average(a, b), average(b, c)],
        #[inline(always)]
        |[(s, p), (t, q)]| {
            sums[0] += byte_sad(simd, &[[s, p[0]], [t, q[0]]]);
            sums[1] += byte_sad(simd, &[[s, p[1]], [t, q[1]]]);
        },
    );
    sums.map(SimdBase::reduce_sum)
}
