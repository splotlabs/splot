// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Bilinear prediction and SAD at eighth-sample phases, and the rounded
//! average of two predictions.
//!
//! One kernel serves both sample types: a load widens `u8` in the register.
//! Bytes of blocks at least 16 wide have their own, in [`bytes`].
//! Samples have at most 10 bits and the weights of a phase add up to at most
//! 64, so a weighted sum and its rounding fit a `u16` lane.

use fearless_simd::{Simd, SimdBase, SimdInt, SimdIntWiden, u8x32, u16x16, u32x8};
use splot_core::simd::SimdBackend;
use splot_recon::ReconSample;

use super::BlockDims;
use super::distortion::{load4x4, load8x2, row_groups, rows4x4, sample_sad};
use super::motion::store16;

mod bytes;

/// Rounded element-wise average `((a + b + 1) >> 1)` of two contiguous
/// `dims` blocks into `dst`.
#[inline]
pub(crate) fn rounded_average<T: ReconSample>(
    backend: Option<SimdBackend>,
    a: &[T],
    b: &[T],
    dst: &mut [T],
    dims: BlockDims,
) {
    let n = dims.width() * dims.height();
    super::encode_simd!(backend, simd => rounded_average_simd(simd, &a[..n], &b[..n], &mut dst[..n]));
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn rounded_average_simd<S: Simd, T: ReconSample>(simd: S, a: &[T], b: &[T], dst: &mut [T]) {
    if dst.len() >= 32
        && let (Some(a), Some(b), Some(dst)) =
            (T::u8_slice(a), T::u8_slice(b), T::u8_slice_mut(dst))
    {
        let pairs = a.as_chunks().0.iter().zip(b.as_chunks().0);
        for ((a, b), out) in pairs.zip(dst.as_chunks_mut().0) {
            let (a, b) = (
                u8x32::load_array_ref(simd, a),
                u8x32::load_array_ref(simd, b),
            );
            bytes::average(a, b).store_array(out);
        }
        return;
    }
    let pairs = a.as_chunks().0.iter().zip(b.as_chunks().0);
    for ((a, b), out) in pairs.zip(dst.as_chunks_mut().0) {
        store16(average(T::lanes(simd, a), T::lanes(simd, b)), out);
    }
}

/// Calls `visit` with the source samples and the `blend` of the prediction
/// samples at the ascending offsets `taps` in raster order: one or two groups
/// of sixteen samples at a time.
///
/// The narrow widths come before the `match`, because its jump table costs a
/// 4x4 block 5% to 10% more instructions.
///
/// Bytes at least 16 wide go to [`bytes`], so their loops are not compiled here.
/// A block is at most 64 wide.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn tap_packs<S: Simd, T: ReconSample, P: Copy, const TAPS: usize>(
    simd: S,
    (src, sa): (&[T], usize),
    (pred, sb): (&[T], usize),
    dims: BlockDims,
    taps: [usize; TAPS],
    blend: impl Fn([u16x16<S>; TAPS]) -> P,
    mut visit: impl FnMut(&[(u16x16<S>, P)]),
) {
    debug_assert!(dims.width() <= 64);
    let (height, last) = (dims.height(), taps[TAPS - 1]);
    let pack = {
        #[inline(always)]
        |a: &[T], b: &[T]| {
            let load = {
                #[inline(always)]
                |samples: &[T]| T::lanes(simd, &samples.as_chunks().0[0])
            };
            (
                load(a),
                blend(each(
                    taps,
                    #[inline(always)]
                    |tap| load(&b[tap..]),
                )),
            )
        }
    };
    let mut wide = {
        #[inline(always)]
        |width: usize| {
            row_groups::<_, 1>(
                (src, sa),
                (pred, sb),
                (width, height, last),
                #[inline(always)]
                |a, b| {
                    for (i, a) in a[..width].as_chunks::<32>().0.iter().enumerate() {
                        let b = &b[32 * i..][..32 + last];
                        visit(&[pack(a, b), pack(&a[16..], &b[16..])]);
                    }
                },
            );
        }
    };
    if dims.width() == 4 {
        row_groups::<_, 4>(
            (src, sa),
            (pred, sb),
            (4, height, last),
            #[inline(always)]
            |a, b| {
                let b = each(
                    taps,
                    #[inline(always)]
                    |tap| load4x4(simd, rows4x4(&b[tap..], sb)),
                );
                visit(&[(load4x4(simd, rows4x4(a, sa)), blend(b))]);
            },
        );
    } else if dims.width() <= 8 {
        row_groups::<_, 2>(
            (src, sa),
            (pred, sb),
            (8, height, last),
            #[inline(always)]
            |a, b| {
                let b = each(
                    taps,
                    #[inline(always)]
                    |tap| load8x2(simd, &b[tap..], sb),
                );
                visit(&[(load8x2(simd, a, sa), blend(b))]);
            },
        );
    } else if T::u8_slice(src).is_none() {
        match dims.width() {
            16 => row_groups::<_, 2>(
                (src, sa),
                (pred, sb),
                (16, height, last),
                #[inline(always)]
                |a, b| {
                    visit(&[pack(a, b), pack(&a[sa..], &b[sb..])]);
                },
            ),
            width => wide(width),
        }
    }
}

/// `load` of each tap. `array::map` stays a call in a caller of this size.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn each<V: Copy, const TAPS: usize>(taps: [usize; TAPS], load: impl Fn(usize) -> V) -> [V; TAPS] {
    let mut packs = [load(taps[0]); TAPS];
    for (pack, &tap) in packs[1..].iter_mut().zip(&taps[1..]) {
        *pack = load(tap);
    }
    packs
}

/// `(a + b + 1) >> 1`, in the form that becomes one instruction.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn average<S: Simd>(a: u16x16<S>, b: u16x16<S>) -> u16x16<S> {
    (a | b) - ((a ^ b) >> 1)
}

/// `(v + (1 << (SHIFT - 1))) >> SHIFT`, using NEON rounding right shift.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn round_shift<S: Simd, const SHIFT: i32>(v: u16x16<S>) -> u16x16<S> {
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = v.simd.level().as_neon() {
        use core::arch::aarch64::{uint16x8_t, vrshrq_n_u16};
        use fearless_simd::{SimdCombine as _, SimdInto as _, SimdSplit as _, u16x8};
        fearless_simd::kernel!(
            #[inline]
            fn rshr_u16<const N: i32>(_t: Neon, x: uint16x8_t) -> uint16x8_t {
                vrshrq_n_u16::<N>(x)
            }
        );
        let (v0, v1) = v.split();
        let lo: u16x8<S> = rshr_u16::<SHIFT>(t, v0.into()).simd_into(v.simd);
        let hi: u16x8<S> = rshr_u16::<SHIFT>(t, v1.into()).simd_into(v.simd);
        return lo.combine(hi);
    }
    (v + (1u16 << (SHIFT - 1))) >> (SHIFT as u32)
}

/// [`tap_packs`] for the phase `(xf, yf)` in eighths, not both zero. `below`
/// is the offset of the sample below a prediction sample. With bounded strides
/// the length of a window cannot overflow, so one check of it covers all its
/// rows and taps.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn interpolate<S: Simd, T: ReconSample, const SPECIALIZE_HALF: bool>(
    simd: S,
    src: (&[T], usize),
    pred: (&[T], usize),
    below: usize,
    dims: BlockDims,
    (xf, yf): (u32, u32),
    visit: impl FnMut(&[(u16x16<S>, u16x16<S>)]),
) {
    let bounded = |len: usize| len <= 1 << 24;
    assert!(bounded(src.1) && bounded(pred.1) && bounded(below) && bounded(dims.width()));
    let splat = |weight: u32| u16x16::splat(simd, weight as u16);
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
            let (wa, wb) = (splat(8 - xf - yf), splat(xf + yf));
            let blend = {
                #[inline(always)]
                |[a, b]: [_; 2]| round_shift::<_, 3>(a * wa + b * wb)
            };
            tap_packs(simd, src, pred, dims, pair, blend, visit);
        }
        (4, 4) if SPECIALIZE_HALF => {
            let blend = {
                #[inline(always)]
                |[a, b, c, d]: [_; 4]| round_shift::<_, 2>(a + b + c + d)
            };
            tap_packs(simd, src, pred, dims, square, blend, visit);
        }
        _ => {
            let weights = [(8 - xf) * (8 - yf), xf * (8 - yf), (8 - xf) * yf, xf * yf];
            let [wa, wb, wc, wd] = weights.map(splat);
            let blend = {
                #[inline(always)]
                |[a, b, c, d]: [_; 4]| round_shift::<_, 6>(a * wa + b * wb + c * wc + d * wd)
            };
            tap_packs(simd, src, pred, dims, square, blend, visit);
        }
    }
}

/// Predicts a contiguous `dims` block into `dst` from the reference samples
/// at `pred`, `frac` eighths of a sample to the right and below, not both
/// zero. A row wider than 64 is predicted as a block with rows of 64.
#[inline]
pub(crate) fn fast_bilinear_predict<T: ReconSample>(
    backend: Option<SimdBackend>,
    pred: &[T],
    pred_stride: usize,
    dst: &mut [T],
    dims: BlockDims,
    frac: (u32, u32),
) {
    let (width, height) = (dims.width(), dims.height());
    let dst = &mut dst[..width * height];
    if let (Some(pred), Some(dst)) = (T::u16_slice(pred), T::u16_slice_mut(dst))
        && splot_recon::encode_v4::motion::fast_bilinear_predict_v4(
            backend,
            pred,
            pred_stride,
            dst,
            (width, height),
            frac,
        )
    {
        return;
    }
    let (len, step, dims) = if width > 64 {
        let (width, height) = (64, width / 64);
        (width * height, width, BlockDims { width, height })
    } else {
        (dst.len(), pred_stride, dims)
    };
    super::encode_simd!(backend, simd => {
        for (y, dst) in dst.chunks_exact_mut(len).enumerate() {
            let pred = &pred[y * pred_stride..];
            if width >= 16
                && let (Some(pred), Some(dst)) = (T::u8_slice(pred), T::u8_slice_mut(dst))
            {
                bytes::predict(simd, (pred, step), pred_stride, dst, dims, frac);
            } else {
                fast_bilinear_predict_simd(simd, (pred, step), pred_stride, dst, dims, frac);
            }
        }
    });
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn fast_bilinear_predict_simd<S: Simd, T: ReconSample>(
    simd: S,
    pred: (&[T], usize),
    below: usize,
    dst: &mut [T],
    dims: BlockDims,
    frac: (u32, u32),
) {
    let out = dst.as_chunks_mut().0;
    let mut at = 0;
    interpolate::<_, _, false>(
        simd,
        pred,
        pred,
        below,
        dims,
        frac,
        #[inline(always)]
        |pairs| {
            for &(_, predicted) in pairs {
                store16(predicted, &mut out[at]);
                at += 1;
            }
        },
    );
}

/// The SAD of every `row_step`-th row of a block against its
/// [`fast_bilinear_predict`] prediction, times `row_step`. `dims` counts the
/// compared rows only and is at most 64 wide.
#[inline]
pub(crate) fn fast_bilinear_sad<T: ReconSample>(
    backend: Option<SimdBackend>,
    src: (&[T], usize),
    pred: (&[T], usize),
    dims: BlockDims,
    frac: (u32, u32),
    row_step: usize,
) -> u64 {
    if frac == (0, 4)
        && row_step == 1
        && dims.width() >= 32
        && let (Some(src_samples), Some(pred_samples)) = (T::u16_slice(src.0), T::u16_slice(pred.0))
        && let Some(sum) = splot_recon::encode_v4::motion::fast_bilinear_sad_v4(
            backend,
            (src_samples, src.1),
            (pred_samples, pred.1),
            (dims.width(), dims.height() * row_step),
            frac,
            row_step,
        )
    {
        return sum;
    }
    if dims.width() >= 16
        && let (Some(src_samples), Some(pred_samples)) = (T::u8_slice(src.0), T::u8_slice(pred.0))
    {
        let (src, pred) = ((src_samples, src.1), (pred_samples, pred.1));
        return super::encode_simd!(backend, simd => bytes::sad(simd, src, pred, dims, frac, row_step));
    }
    super::encode_simd!(backend, simd => fast_bilinear_sad_simd(simd, src, pred, dims, frac, row_step))
}

/// The [`fast_bilinear_sad`]s of the predictions half a sample before and after
/// a position, on the axis where the next sample is `beside` samples away.
/// `pred` starts one sample before the position. `dims` is at most 64 wide.
#[inline]
pub(crate) fn half_sample_sads<T: ReconSample>(
    backend: Option<SimdBackend>,
    src: (&[T], usize),
    pred: (&[T], usize),
    dims: BlockDims,
    beside: usize,
    row_step: usize,
) -> [u64; 2] {
    let sums = super::encode_simd!(backend, simd => {
        if dims.width() >= 16
            && let (Some(src_bytes), Some(pred_bytes)) = (T::u8_slice(src.0), T::u8_slice(pred.0))
        {
            let (src, pred) = ((src_bytes, src.1), (pred_bytes, pred.1));
            bytes::half_sample_sads(simd, src, pred, dims, beside, row_step)
        } else {
            half_sample_sads_simd(simd, src, pred, dims, beside, row_step)
        }
    });
    sums.map(|sum| u64::from(sum) * row_step as u64)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn half_sample_sads_simd<S: Simd, T: ReconSample>(
    simd: S,
    (src, src_stride): (&[T], usize),
    (pred, pred_stride): (&[T], usize),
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
        |groups| {
            for &(source, [before, after]) in groups {
                sums[0] += sample_sad(source, before);
                sums[1] += sample_sad(source, after);
            }
        },
    );
    sums.map(SimdBase::reduce_sum)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn diagonal_sad<S: Simd, T: ReconSample, const W: usize, const P: usize>(
    simd: S,
    (src, ss): (&[T], usize),
    (pred, ps): (&[T], usize),
    rows: usize,
) -> u64 {
    let line = {
        #[inline(always)]
        |r: &[T; P], x: usize| {
            T::lanes(simd, &r[x..].as_chunks().0[0]) + T::lanes(simd, &r[x + 1..].as_chunks().0[0])
        }
    };
    let src = super::distortion::window(src, ss, rows, W);
    let pred = super::distortion::window(pred, ps, rows + 1, P);
    let mut acc = [u16x16::splat(simd, 0); 4];
    let mut prev = acc;
    for (k, v) in prev[..W / 16].iter_mut().enumerate() {
        *v = line(&pred.as_chunks().0[0], k * 16);
    }
    for (s, r) in src
        .array_windows::<W>()
        .step_by(ss)
        .zip(pred[ps..].array_windows::<P>().step_by(ps))
    {
        for k in 0..W / 16 {
            let t = line(r, k * 16);
            let b = (prev[k] + t + 2) >> 2;
            prev[k] = t;
            let a = T::lanes(simd, &s[k * 16..].as_chunks().0[0]);
            acc[k] += (a - b).cast_signed().abs().cast_unsigned();
        }
    }
    let mut total = u32x8::splat(simd, 0);
    for v in acc {
        total += v.pairwise_widening_add();
    }
    u64::from(total.reduce_sum())
}

/// Keeps two sums, because one waits for each addition.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn fast_bilinear_sad_simd<S: Simd, T: ReconSample>(
    simd: S,
    (src, src_stride): (&[T], usize),
    (pred, pred_stride): (&[T], usize),
    dims: BlockDims,
    frac: (u32, u32),
    row_step: usize,
) -> u64 {
    if frac == (4, 4) && row_step == 1 && dims.height() <= 64 && src_stride != 0 && pred_stride != 0
    {
        let (a, b, h) = ((src, src_stride), (pred, pred_stride), dims.height());
        match dims.width() {
            32 => return diagonal_sad::<_, _, 32, 33>(simd, a, b, h),
            64 => return diagonal_sad::<_, _, 64, 65>(simd, a, b, h),
            _ => {}
        }
    }
    let mut sums = [u32x8::splat(simd, 0); 2];
    interpolate::<_, _, true>(
        simd,
        (src, src_stride * row_step),
        (pred, pred_stride * row_step),
        pred_stride,
        dims,
        frac,
        #[inline(always)]
        |pairs| {
            for (sum, &(a, b)) in sums.iter_mut().zip(pairs) {
                *sum += sample_sad(a, b);
            }
        },
    );
    u64::from((sums[0] + sums[1]).reduce_sum()) * row_step as u64
}

#[cfg(test)]
pub(super) mod tests;
