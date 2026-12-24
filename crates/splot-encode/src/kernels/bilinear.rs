// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Bilinear prediction and SAD at eighth-sample phases, and the rounded
//! average of two predictions.
//!
//! One kernel serves both sample types: a load widens `u8` in the register.
//! Bytes of blocks at least 16 wide have their own, in [`bytes`].
//! Samples have at most 10 bits and the weights of a phase add up to at most
//! 64, so a weighted sum and its rounding fit a `u16` lane.

use fearless_simd::{
    Simd, SimdBase, SimdInt as _, SimdIntWiden as _, SimdNarrow as _, SimdSplit as _, i32x8, u8x32,
    u16x16,
};
#[cfg(target_arch = "aarch64")]
use fearless_simd::{SimdInto as _, u16x8};
use splot_recon::ReconSample;

use super::BlockDims;
use super::distortion::{load4x4, load8x2, rows4x4};

mod bytes;

/// Rounded element-wise average `((a + b + 1) >> 1)` of two contiguous
/// `dims` blocks into `dst`.
#[inline]
pub(crate) fn rounded_average<T: ReconSample>(a: &[T], b: &[T], dst: &mut [T], dims: BlockDims) {
    let n = dims.width() * dims.height();
    super::encode_simd!(simd => rounded_average_simd(simd, &a[..n], &b[..n], &mut dst[..n]));
}

#[inline]
fn rounded_average_simd<S: Simd, T: ReconSample>(simd: S, a: &[T], b: &[T], dst: &mut [T]) {
    #[cfg(target_arch = "aarch64")]
    if let (Some(a), Some(b), Some(dst)) = (T::u16_slice(a), T::u16_slice(b), T::u16_slice_mut(dst))
        && let Some(t) = simd.level().as_neon()
    {
        use core::arch::aarch64::*;
        fearless_simd::kernel!(
            fn neon_rounded_average(t: Neon, a: &[u16], b: &[u16], dst: &mut [u16]) -> () {
                let mut x = 0;
                while x + 8 <= dst.len() {
                    let av: uint16x8_t = u16x8::from_slice(t, &a[x..x + 8]).into();
                    let bv: uint16x8_t = u16x8::from_slice(t, &b[x..x + 8]).into();
                    let v: u16x8<_> = vrhaddq_u16(av, bv).simd_into(t);
                    v.store_slice(&mut dst[x..x + 8]);
                    x += 8;
                }
            }
        );
        neon_rounded_average(t, a, b, dst);
        return;
    }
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
            bytes::average(simd, a, b).store_array(out);
        }
        return;
    }
    let pairs = a.as_chunks().0.iter().zip(b.as_chunks().0);
    for ((a, b), out) in pairs.zip(dst.as_chunks_mut().0) {
        store16((T::lanes(simd, a) + T::lanes(simd, b) + 1) >> 1, out);
    }
}

/// Stores `values`, which fit `T`.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn store16<S: Simd, T: ReconSample>(values: u16x16<S>, out: &mut [T; 16]) {
    if let Some(words) = T::u16_slice_mut(out) {
        values.store_slice(words);
    } else if let Some(bytes) = T::u8_slice_mut(out) {
        values.narrow(values).split().0.store_slice(bytes);
    }
}

/// Calls `visit` with the source samples and the `blend` of the prediction
/// samples at the ascending offsets `taps`, sixteen at a time in raster order.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn tap_packs<S: Simd, A: ReconSample, B: ReconSample, const TAPS: usize>(
    simd: S,
    (src, sa): (&[A], usize),
    (pred, sb): (&[B], usize),
    dims: BlockDims,
    taps: [usize; TAPS],
    blend: impl Fn([u16x16<S>; TAPS]) -> u16x16<S>,
    mut visit: impl FnMut(u16x16<S>, u16x16<S>),
) {
    let (width, height) = (dims.width(), dims.height());
    let rows = |y: usize, count: usize| {
        let a = &src[y * sa..][..(count - 1) * sa + width];
        let b = &pred[y * sb..][..(count - 1) * sb + taps[TAPS - 1] + width];
        (a, b)
    };
    match width {
        4 => {
            for y in (0..height).step_by(4) {
                let (a, b) = rows(y, 4);
                let b = taps.map(|tap| load4x4(simd, rows4x4(&b[tap..], sb)));
                visit(load4x4(simd, rows4x4(a, sa)), blend(b));
            }
        }
        8 => {
            for y in (0..height).step_by(2) {
                let (a, b) = rows(y, 2);
                let b = taps.map(|tap| load8x2(simd, &b[tap..], sb));
                visit(load8x2(simd, a, sa), blend(b));
            }
        }
        16 => {
            for y in 0..height {
                let (a, b) = rows(y, 1);
                let b = taps.map(|tap| B::lanes(simd, &b[tap..].as_chunks().0[0]));
                visit(A::lanes(simd, &a.as_chunks().0[0]), blend(b));
            }
        }
        _ => {
            for y in 0..height {
                let (a, b) = rows(y, 1);
                let b = taps.map(|tap| b[tap..][..width].as_chunks().0);
                for (i, a) in a.as_chunks().0.iter().enumerate() {
                    visit(A::lanes(simd, a), blend(b.map(|b| B::lanes(simd, &b[i]))));
                }
            }
        }
    }
}

/// [`tap_packs`] for the phase `(xf, yf)` in eighths, not both zero. `below`
/// is the offset of the sample below a prediction sample. With bounded strides
/// the length of a window cannot overflow, so one check of it covers all its
/// rows and taps.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn interpolate<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    src: (&[A], usize),
    pred: (&[B], usize),
    below: usize,
    dims: BlockDims,
    (xf, yf): (u32, u32),
    visit: impl FnMut(u16x16<S>, u16x16<S>),
) {
    let bounded = |len: usize| len <= 1 << 24;
    assert!(bounded(src.1) && bounded(pred.1) && bounded(below) && bounded(dims.width()));
    let splat = |weight: u32| u16x16::splat(simd, weight as u16);
    let pair = [0, if yf == 0 { 1 } else { below }];
    let square = [0, 1, below, below + 1];
    match (xf, yf) {
        (4, 0) | (0, 4) => {
            let blend = {
                #[inline(always)]
                |[a, b]: [_; 2]| (a + b + 1) >> 1
            };
            tap_packs(simd, src, pred, dims, pair, blend, visit);
        }
        (_, 0) | (0, _) => {
            let (wa, wb) = (splat(8 - xf - yf), splat(xf + yf));
            let blend = {
                #[inline(always)]
                |[a, b]: [_; 2]| (a * wa + b * wb + 4) >> 3
            };
            tap_packs(simd, src, pred, dims, pair, blend, visit);
        }
        (4, 4) => {
            let blend = {
                #[inline(always)]
                |[a, b, c, d]: [_; 4]| (a + b + c + d + 2) >> 2
            };
            tap_packs(simd, src, pred, dims, square, blend, visit);
        }
        _ => {
            let weights = [(8 - xf) * (8 - yf), xf * (8 - yf), (8 - xf) * yf, xf * yf];
            let [wa, wb, wc, wd] = weights.map(splat);
            let blend = {
                #[inline(always)]
                |[a, b, c, d]: [_; 4]| (a * wa + b * wb + c * wc + d * wd + 32) >> 6
            };
            tap_packs(simd, src, pred, dims, square, blend, visit);
        }
    }
}

/// Predicts a contiguous `dims` block into `dst` from the reference samples
/// at `pred`, `frac` eighths of a sample to the right and below, not both
/// zero.
#[inline]
pub(crate) fn fast_bilinear_predict<T: ReconSample>(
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
            crate::simd_backend(),
            pred,
            pred_stride,
            dst,
            (width, height),
            frac,
        )
    {
        return;
    }
    if width >= 16
        && let (Some(pred), Some(dst)) = (T::u8_slice(pred), T::u8_slice_mut(dst))
    {
        return super::encode_simd!(simd => {
            bytes::predict(simd, (pred, pred_stride), dst, dims, frac);
        });
    }
    super::encode_simd!(simd => {
        fast_bilinear_predict_simd(simd, (pred, pred_stride), dst, dims, frac);
    });
}

#[inline]
fn fast_bilinear_predict_simd<S: Simd, T: ReconSample>(
    simd: S,
    pred: (&[T], usize),
    dst: &mut [T],
    dims: BlockDims,
    frac: (u32, u32),
) {
    #[cfg(target_arch = "aarch64")]
    if let (Some(samples), Some(dst)) = (T::u16_slice(pred.0), T::u16_slice_mut(dst))
        && let ((width, height), (xf, yf)) = ((dims.width(), dims.height()), frac)
        && width >= 8
        && pred.1 >= width + usize::from(xf != 0)
        && let Some(t) = simd.level().as_neon()
        && let Some(samples) =
            samples.get(..(height - usize::from(yf == 0)) * pred.1 + width + usize::from(xf != 0))
    {
        use core::arch::aarch64::*;
        fearless_simd::kernel!(
            fn neon_fast_bilinear_predict(
                t: Neon,
                pred: &[u16],
                pred_stride: usize,
                dst: &mut [u16],
                dims: (usize, usize),
                frac: (u32, u32),
            ) -> () {
                let (width, height) = dims;
                let (xf, yf) = frac;
                if yf == 0 {
                    let ix = 8 - xf;
                    for y in 0..height {
                        let p = &pred[y * pred_stride..];
                        let out = &mut dst[y * width..(y + 1) * width];
                        let mut x = 0;
                        if xf == 4 {
                            while x + 8 <= width {
                                let p0: uint16x8_t = u16x8::from_slice(t, &p[x..x + 8]).into();
                                let p1: uint16x8_t = u16x8::from_slice(t, &p[x + 1..x + 9]).into();
                                let v: u16x8<_> = vrhaddq_u16(p0, p1).simd_into(t);
                                v.store_slice(&mut out[x..x + 8]);
                                x += 8;
                            }
                        } else {
                            let (ix16, xf16) = (ix as u16, xf as u16);
                            while x + 8 <= width {
                                let p0: uint16x8_t = u16x8::from_slice(t, &p[x..x + 8]).into();
                                let p1: uint16x8_t = u16x8::from_slice(t, &p[x + 1..x + 9]).into();
                                let lo = vrshrn_n_u32::<3>(vmlal_n_u16(
                                    vmull_n_u16(vget_low_u16(p0), ix16),
                                    vget_low_u16(p1),
                                    xf16,
                                ));
                                let hi = vrshrn_n_u32::<3>(vmlal_n_u16(
                                    vmull_n_u16(vget_high_u16(p0), ix16),
                                    vget_high_u16(p1),
                                    xf16,
                                ));
                                let v: u16x8<_> = vcombine_u16(lo, hi).simd_into(t);
                                v.store_slice(&mut out[x..x + 8]);
                                x += 8;
                            }
                        }
                    }
                } else if xf == 0 {
                    let iy = 8 - yf;
                    for y in 0..height {
                        let p0 = &pred[y * pred_stride..];
                        let p1 = &pred[(y + 1) * pred_stride..];
                        let out = &mut dst[y * width..(y + 1) * width];
                        let mut x = 0;
                        if yf == 4 {
                            while x + 8 <= width {
                                let v0: uint16x8_t = u16x8::from_slice(t, &p0[x..x + 8]).into();
                                let v1: uint16x8_t = u16x8::from_slice(t, &p1[x..x + 8]).into();
                                let v: u16x8<_> = vrhaddq_u16(v0, v1).simd_into(t);
                                v.store_slice(&mut out[x..x + 8]);
                                x += 8;
                            }
                        } else {
                            let (iy16, yf16) = (iy as u16, yf as u16);
                            while x + 8 <= width {
                                let v0: uint16x8_t = u16x8::from_slice(t, &p0[x..x + 8]).into();
                                let v1: uint16x8_t = u16x8::from_slice(t, &p1[x..x + 8]).into();
                                let lo = vrshrn_n_u32::<3>(vmlal_n_u16(
                                    vmull_n_u16(vget_low_u16(v0), iy16),
                                    vget_low_u16(v1),
                                    yf16,
                                ));
                                let hi = vrshrn_n_u32::<3>(vmlal_n_u16(
                                    vmull_n_u16(vget_high_u16(v0), iy16),
                                    vget_high_u16(v1),
                                    yf16,
                                ));
                                let v: u16x8<_> = vcombine_u16(lo, hi).simd_into(t);
                                v.store_slice(&mut out[x..x + 8]);
                                x += 8;
                            }
                        }
                    }
                } else {
                    let (ix, iy) = (8 - xf, 8 - yf);
                    let (w00, w01, w10, w11) = (
                        (ix * iy) as u16,
                        (xf * iy) as u16,
                        (ix * yf) as u16,
                        (xf * yf) as u16,
                    );
                    for y in 0..height {
                        let p0 = &pred[y * pred_stride..];
                        let p1 = &pred[(y + 1) * pred_stride..];
                        let out = &mut dst[y * width..(y + 1) * width];
                        let mut x = 0;
                        while x + 8 <= width {
                            let a: uint16x8_t = u16x8::from_slice(t, &p0[x..x + 8]).into();
                            let b: uint16x8_t = u16x8::from_slice(t, &p0[x + 1..x + 9]).into();
                            let c: uint16x8_t = u16x8::from_slice(t, &p1[x..x + 8]).into();
                            let d: uint16x8_t = u16x8::from_slice(t, &p1[x + 1..x + 9]).into();
                            let s0 = vmlal_n_u16(
                                vmlal_n_u16(
                                    vmlal_n_u16(
                                        vmull_n_u16(vget_low_u16(a), w00),
                                        vget_low_u16(b),
                                        w01,
                                    ),
                                    vget_low_u16(c),
                                    w10,
                                ),
                                vget_low_u16(d),
                                w11,
                            );
                            let s1 = vmlal_n_u16(
                                vmlal_n_u16(
                                    vmlal_n_u16(
                                        vmull_n_u16(vget_high_u16(a), w00),
                                        vget_high_u16(b),
                                        w01,
                                    ),
                                    vget_high_u16(c),
                                    w10,
                                ),
                                vget_high_u16(d),
                                w11,
                            );
                            let v: u16x8<_> =
                                vcombine_u16(vrshrn_n_u32::<6>(s0), vrshrn_n_u32::<6>(s1))
                                    .simd_into(t);
                            v.store_slice(&mut out[x..x + 8]);
                            x += 8;
                        }
                    }
                }
            }
        );
        neon_fast_bilinear_predict(t, samples, pred.1, dst, (width, height), frac);
        return;
    }
    let out = dst.as_chunks_mut().0;
    let mut at = 0;
    interpolate(
        simd,
        pred,
        pred,
        pred.1,
        dims,
        frac,
        #[inline(always)]
        |_, predicted| {
            store16(predicted, &mut out[at]);
            at += 1;
        },
    );
}

/// The SAD of every `row_step`-th row of a block against its
/// [`fast_bilinear_predict`] prediction, times `row_step`. `dims` counts the
/// compared rows only.
#[inline]
pub(crate) fn fast_bilinear_sad<A: ReconSample, B: ReconSample>(
    src: (&[A], usize),
    pred: (&[B], usize),
    dims: BlockDims,
    frac: (u32, u32),
    row_step: usize,
) -> u64 {
    if let (Some(src_samples), Some(pred_samples)) = (A::u16_slice(src.0), B::u16_slice(pred.0))
        && let Some(sum) = splot_recon::encode_v4::motion::fast_bilinear_sad_v4(
            crate::simd_backend(),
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
        && let (Some(src_samples), Some(pred_samples)) = (A::u8_slice(src.0), B::u8_slice(pred.0))
    {
        let (src, pred) = ((src_samples, src.1), (pred_samples, pred.1));
        return super::encode_simd!(simd => bytes::sad(simd, src, pred, dims, frac, row_step));
    }
    super::encode_simd!(simd => fast_bilinear_sad_simd(simd, src, pred, dims, frac, row_step))
}

#[inline]
fn fast_bilinear_sad_simd<S: Simd, A: ReconSample, B: ReconSample>(
    simd: S,
    (src, src_stride): (&[A], usize),
    (pred, pred_stride): (&[B], usize),
    dims: BlockDims,
    frac: (u32, u32),
    row_step: usize,
) -> u64 {
    #[cfg(target_arch = "aarch64")]
    if let (Some(src), Some(pred)) = (A::u16_slice(src), B::u16_slice(pred))
        && let ((width, height), (xf, yf)) = ((dims.width(), dims.height() * row_step), frac)
        && width >= 8
        && src_stride >= width
        && pred_stride >= width + usize::from(xf != 0)
        && let Some(t) = simd.level().as_neon()
        && let last_y = height - row_step
        && let (Some(src), Some(pred)) = (
            src.get(..last_y * src_stride + width),
            pred.get(
                ..(last_y + usize::from(yf != 0)) * pred_stride + width + usize::from(xf != 0),
            ),
        )
    {
        use core::arch::aarch64::*;
        fearless_simd::kernel!(
            fn neon_fast_bilinear_sad(
                t: Neon,
                src: (&[u16], usize),
                pred: (&[u16], usize),
                dims: (usize, usize),
                frac: (u32, u32),
                row_step: usize,
            ) -> u64 {
                let ((src, src_stride), (pred, pred_stride)) = (src, pred);
                let (width, height) = dims;
                let (xf, yf) = frac;
                let mut acc = vdupq_n_u32(0);
                if yf == 0 {
                    if xf == 4 {
                        for y in (0..height).step_by(row_step) {
                            let s = &src[y * src_stride..];
                            let p = &pred[y * pred_stride..];
                            let mut x = 0;
                            while x + 8 <= width {
                                let sv: uint16x8_t = u16x8::from_slice(t, &s[x..x + 8]).into();
                                let p0: uint16x8_t = u16x8::from_slice(t, &p[x..x + 8]).into();
                                let p1: uint16x8_t = u16x8::from_slice(t, &p[x + 1..x + 9]).into();
                                acc = vpadalq_u16(acc, vabdq_u16(sv, vrhaddq_u16(p0, p1)));
                                x += 8;
                            }
                        }
                    } else {
                        let (ix16, xf16) = ((8 - xf) as u16, xf as u16);
                        for y in (0..height).step_by(row_step) {
                            let s = &src[y * src_stride..];
                            let p = &pred[y * pred_stride..];
                            let mut x = 0;
                            while x + 8 <= width {
                                let sv: uint16x8_t = u16x8::from_slice(t, &s[x..x + 8]).into();
                                let p0: uint16x8_t = u16x8::from_slice(t, &p[x..x + 8]).into();
                                let p1: uint16x8_t = u16x8::from_slice(t, &p[x + 1..x + 9]).into();
                                let lo = vrshrn_n_u32::<3>(vmlal_n_u16(
                                    vmull_n_u16(vget_low_u16(p0), ix16),
                                    vget_low_u16(p1),
                                    xf16,
                                ));
                                let hi = vrshrn_n_u32::<3>(vmlal_n_u16(
                                    vmull_n_u16(vget_high_u16(p0), ix16),
                                    vget_high_u16(p1),
                                    xf16,
                                ));
                                acc = vpadalq_u16(acc, vabdq_u16(sv, vcombine_u16(lo, hi)));
                                x += 8;
                            }
                        }
                    }
                } else if xf == 0 {
                    if yf == 4 {
                        for y in (0..height).step_by(row_step) {
                            let s = &src[y * src_stride..];
                            let p0 = &pred[y * pred_stride..];
                            let p1 = &pred[(y + 1) * pred_stride..];
                            let mut x = 0;
                            while x + 8 <= width {
                                let sv: uint16x8_t = u16x8::from_slice(t, &s[x..x + 8]).into();
                                let v0: uint16x8_t = u16x8::from_slice(t, &p0[x..x + 8]).into();
                                let v1: uint16x8_t = u16x8::from_slice(t, &p1[x..x + 8]).into();
                                acc = vpadalq_u16(acc, vabdq_u16(sv, vrhaddq_u16(v0, v1)));
                                x += 8;
                            }
                        }
                    } else {
                        let (iy16, yf16) = ((8 - yf) as u16, yf as u16);
                        for y in (0..height).step_by(row_step) {
                            let s = &src[y * src_stride..];
                            let p0 = &pred[y * pred_stride..];
                            let p1 = &pred[(y + 1) * pred_stride..];
                            let mut x = 0;
                            while x + 8 <= width {
                                let sv: uint16x8_t = u16x8::from_slice(t, &s[x..x + 8]).into();
                                let v0: uint16x8_t = u16x8::from_slice(t, &p0[x..x + 8]).into();
                                let v1: uint16x8_t = u16x8::from_slice(t, &p1[x..x + 8]).into();
                                let lo = vrshrn_n_u32::<3>(vmlal_n_u16(
                                    vmull_n_u16(vget_low_u16(v0), iy16),
                                    vget_low_u16(v1),
                                    yf16,
                                ));
                                let hi = vrshrn_n_u32::<3>(vmlal_n_u16(
                                    vmull_n_u16(vget_high_u16(v0), iy16),
                                    vget_high_u16(v1),
                                    yf16,
                                ));
                                acc = vpadalq_u16(acc, vabdq_u16(sv, vcombine_u16(lo, hi)));
                                x += 8;
                            }
                        }
                    }
                } else {
                    let (ix, iy) = (8 - xf, 8 - yf);
                    let (w00, w01, w10, w11) = (
                        (ix * iy) as u16,
                        (xf * iy) as u16,
                        (ix * yf) as u16,
                        (xf * yf) as u16,
                    );
                    for y in (0..height).step_by(row_step) {
                        let s = &src[y * src_stride..];
                        let p0 = &pred[y * pred_stride..];
                        let p1 = &pred[(y + 1) * pred_stride..];
                        let mut x = 0;
                        while x + 8 <= width {
                            let sv: uint16x8_t = u16x8::from_slice(t, &s[x..x + 8]).into();
                            let a: uint16x8_t = u16x8::from_slice(t, &p0[x..x + 8]).into();
                            let b: uint16x8_t = u16x8::from_slice(t, &p0[x + 1..x + 9]).into();
                            let c: uint16x8_t = u16x8::from_slice(t, &p1[x..x + 8]).into();
                            let d: uint16x8_t = u16x8::from_slice(t, &p1[x + 1..x + 9]).into();
                            let s0 = vmlal_n_u16(
                                vmlal_n_u16(
                                    vmlal_n_u16(
                                        vmull_n_u16(vget_low_u16(a), w00),
                                        vget_low_u16(b),
                                        w01,
                                    ),
                                    vget_low_u16(c),
                                    w10,
                                ),
                                vget_low_u16(d),
                                w11,
                            );
                            let s1 = vmlal_n_u16(
                                vmlal_n_u16(
                                    vmlal_n_u16(
                                        vmull_n_u16(vget_high_u16(a), w00),
                                        vget_high_u16(b),
                                        w01,
                                    ),
                                    vget_high_u16(c),
                                    w10,
                                ),
                                vget_high_u16(d),
                                w11,
                            );
                            let interp = vcombine_u16(vrshrn_n_u32::<6>(s0), vrshrn_n_u32::<6>(s1));
                            acc = vpadalq_u16(acc, vabdq_u16(sv, interp));
                            x += 8;
                        }
                    }
                }
                u64::from(vaddvq_u32(acc)) * row_step as u64
            }
        );
        return neon_fast_bilinear_sad(
            t,
            (src, src_stride),
            (pred, pred_stride),
            (width, height),
            frac,
            row_step,
        );
    }
    let (src, visited) = ((src, src_stride * row_step), (pred, pred_stride * row_step));
    let mut acc = i32x8::splat(simd, 0);
    interpolate(
        simd,
        src,
        visited,
        pred_stride,
        dims,
        frac,
        #[inline(always)]
        |a, b| {
            acc += (a - b).cast_signed().abs().pairwise_widening_add();
        },
    );
    acc.reduce_sum() as u64 * row_step as u64
}

#[cfg(test)]
mod tests;
