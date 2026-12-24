// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Bilinear prediction of bytes, 32 at a time, for blocks at least 16 wide.
//! With AVX2, `vpmaddubsw` weighs two neighbours into one 16-bit lane, so the
//! samples are never widened.

use fearless_simd::{Simd, SimdBase as _, SimdNarrow as _, SimdWiden as _, u8x32, u16x16, u32x8};

use super::super::BlockDims;
use super::super::distortion::{byte_sad, bytes16x2};

/// `(a + b + 1) >> 1`.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn average<S: Simd>(simd: S, a: u8x32<S>, b: u8x32<S>) -> u8x32<S> {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = simd.level().as_avx2() {
        use core::arch::x86_64::{__m256i, _mm256_avg_epu8};
        use fearless_simd::SimdInto as _;
        fearless_simd::kernel!(
            #[inline]
            fn avg_epu8(_t: Avx2, a: __m256i, b: __m256i) -> __m256i {
                _mm256_avg_epu8(a, b)
            }
        );
        return avg_epu8(t, a.into(), b.into()).simd_into(simd);
    }
    (a | b) - ((a ^ b) >> 1)
}

/// `(a + b + c + d + 2) >> 2`: the average of the averages of two pairs, less
/// one where both steps have rounded up.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn average_square<S: Simd>(simd: S, [a, b, c, d]: [u8x32<S>; 4]) -> u8x32<S> {
    let (upper, lower) = (average(simd, a, b), average(simd, c, d));
    let excess = ((a ^ b) | (c ^ d)) & (upper ^ lower) & 1;
    average(simd, upper, lower) - excess
}

/// The sum of `taps` by `weights`, which add up to `1 << shift`, at most 64,
/// shifted back with rounding. The number of taps is even.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn blend<S: Simd, const TAPS: usize>(
    simd: S,
    taps: [u8x32<S>; TAPS],
    weights: [u32; TAPS],
    shift: u32,
) -> u8x32<S> {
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
        let weight = u16x16::splat(simd, weight as u16);
        lo += l * weight;
        hi += h * weight;
    }
    let half = 1 << (shift - 1);
    ((lo + half) >> shift).narrow((hi + half) >> shift)
}

/// Calls `visit` with the source bytes and the `blend` of the prediction
/// bytes at the ascending offsets `taps`, 32 at a time in raster order.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn tap_packs<S: Simd, const TAPS: usize>(
    simd: S,
    (src, sa): (&[u8], usize),
    (pred, sb): (&[u8], usize),
    dims: BlockDims,
    taps: [usize; TAPS],
    blend: impl Fn([u8x32<S>; TAPS]) -> u8x32<S>,
    mut visit: impl FnMut(u8x32<S>, u8x32<S>),
) {
    let (height, last) = (dims.height(), taps[TAPS - 1]);
    let mut wide = {
        #[inline(always)]
        |width: usize| {
            row_groups::<1>(
                (src, sa),
                (pred, sb),
                (width, height, last),
                #[inline(always)]
                |a, b| {
                    for (i, a) in a.as_chunks().0.iter().enumerate() {
                        let b = each(
                            simd,
                            taps,
                            #[inline(always)]
                            |tap| u8x32::load_array_ref(simd, &b[tap + 32 * i..].as_chunks().0[0]),
                        );
                        visit(u8x32::load_array_ref(simd, a), blend(b));
                    }
                },
            );
        }
    };
    match dims.width() {
        16 => row_groups::<2>(
            (src, sa),
            (pred, sb),
            (16, height, last),
            #[inline(always)]
            |a, b| {
                let b = each(
                    simd,
                    taps,
                    #[inline(always)]
                    |tap| bytes16x2(simd, &b[tap..], sb),
                );
                visit(bytes16x2(simd, a, sa), blend(b));
            },
        ),
        32 => wide(32),
        64 => wide(64),
        width => wide(width),
    }
}

/// `load` of each tap. `array::map` stays a call in a caller of this size.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn each<S: Simd, const TAPS: usize>(
    simd: S,
    taps: [usize; TAPS],
    load: impl Fn(usize) -> u8x32<S>,
) -> [u8x32<S>; TAPS] {
    let mut packs = [u8x32::splat(simd, 0); TAPS];
    for (pack, tap) in packs.iter_mut().zip(taps) {
        *pack = load(tap);
    }
    packs
}

/// Calls `visit` with each `ROWS` rows of both blocks; those of the prediction
/// end `last` bytes after the block.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn row_groups<const ROWS: usize>(
    (mut src, sa): (&[u8], usize),
    (mut pred, sb): (&[u8], usize),
    (width, height, last): (usize, usize, usize),
    mut visit: impl FnMut(&[u8], &[u8]),
) {
    let spans = [(ROWS - 1) * sa + width, (ROWS - 1) * sb + last + width];
    for _ in 1..height / ROWS {
        visit(&src[..spans[0]], &pred[..spans[1]]);
        (src, pred) = (&src[ROWS * sa..], &pred[ROWS * sb..]);
    }
    visit(&src[..spans[0]], &pred[..spans[1]]);
}

/// [`super::interpolate`] of bytes, 32 at a time, for blocks at least 16 wide.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn interpolate<S: Simd>(
    simd: S,
    src: (&[u8], usize),
    pred: (&[u8], usize),
    below: usize,
    dims: BlockDims,
    (xf, yf): (u32, u32),
    visit: impl FnMut(u8x32<S>, u8x32<S>),
) {
    let bounded = |len: usize| len <= 1 << 24;
    assert!(bounded(src.1) && bounded(pred.1) && bounded(below) && bounded(dims.width()));
    let pair = [0, if yf == 0 { 1 } else { below }];
    let square = [0, 1, below, below + 1];
    match (xf, yf) {
        (4, 0) | (0, 4) => {
            let blend = {
                #[inline(always)]
                |[a, b]: [_; 2]| average(simd, a, b)
            };
            tap_packs(simd, src, pred, dims, pair, blend, visit);
        }
        (_, 0) | (0, _) => {
            let weights = [8 - xf - yf, xf + yf];
            let blend = {
                #[inline(always)]
                |taps: [_; 2]| blend(simd, taps, weights, 3)
            };
            tap_packs(simd, src, pred, dims, pair, blend, visit);
        }
        (4, 4) => {
            let blend = {
                #[inline(always)]
                |taps: [_; 4]| average_square(simd, taps)
            };
            tap_packs(simd, src, pred, dims, square, blend, visit);
        }
        _ => {
            let weights = [(8 - xf) * (8 - yf), xf * (8 - yf), (8 - xf) * yf, xf * yf];
            let blend = {
                #[inline(always)]
                |taps: [_; 4]| blend(simd, taps, weights, 6)
            };
            tap_packs(simd, src, pred, dims, square, blend, visit);
        }
    }
}

/// [`super::fast_bilinear_predict`] of bytes.
#[inline]
pub(super) fn predict<S: Simd>(
    simd: S,
    pred: (&[u8], usize),
    dst: &mut [u8],
    dims: BlockDims,
    frac: (u32, u32),
) {
    let mut out = dst.as_chunks_mut().0.iter_mut();
    interpolate(
        simd,
        pred,
        pred,
        pred.1,
        dims,
        frac,
        #[inline(always)]
        |_, predicted| {
            if let Some(out) = out.next() {
                predicted.store_array(out);
            }
        },
    );
}

/// [`super::fast_bilinear_sad`] of bytes.
#[inline]
pub(super) fn sad<S: Simd>(
    simd: S,
    (src, src_stride): (&[u8], usize),
    (pred, pred_stride): (&[u8], usize),
    dims: BlockDims,
    frac: (u32, u32),
    row_step: usize,
) -> u64 {
    let mut acc = u32x8::splat(simd, 0);
    interpolate(
        simd,
        (src, src_stride * row_step),
        (pred, pred_stride * row_step),
        pred_stride,
        dims,
        frac,
        #[inline(always)]
        |a, b| acc += byte_sad(simd, a, b),
    );
    u64::from(acc.reduce_sum()) * row_step as u64
}
