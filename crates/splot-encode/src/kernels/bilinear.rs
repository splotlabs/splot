// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fast row-wise integer bilinear prediction, SAD, and rounded averaging kernels.

use fearless_simd::{Simd, SimdBase, SimdCombine, SimdWiden, u16x8, u16x16, u32x8};

/// Rounded element-wise average `((a + b + 1) >> 1)` into `dst`.
#[inline]
pub(crate) fn rounded_average(a: &[u16], b: &[u16], dst: &mut [u16]) {
    super::encode_simd!(simd => rounded_average_simd(simd, a, b, dst));
}

#[inline]
fn rounded_average_simd<S: Simd>(simd: S, a: &[u16], b: &[u16], dst: &mut [u16]) {
    let n = a.len().min(b.len()).min(dst.len());
    #[cfg(target_arch = "aarch64")]
    if n >= 8
        && let Some(t) = simd.level().as_neon()
    {
        use core::arch::aarch64::*;
        use fearless_simd::SimdInto;
        fearless_simd::kernel!(
            fn neon_rounded_average(
                t: Neon,
                a: &[u16],
                b: &[u16],
                dst: &mut [u16],
                n: usize,
            ) -> () {
                let mut x = 0;
                while x + 8 <= n {
                    let av: uint16x8_t = u16x8::from_slice(t, &a[x..x + 8]).into();
                    let bv: uint16x8_t = u16x8::from_slice(t, &b[x..x + 8]).into();
                    let v: u16x8<_> = vrhaddq_u16(av, bv).simd_into(t);
                    v.store_slice(&mut dst[x..x + 8]);
                    x += 8;
                }
                while x < n {
                    dst[x] = ((u32::from(a[x]) + u32::from(b[x]) + 1) >> 1) as u16;
                    x += 1;
                }
            }
        );
        neon_rounded_average(t, a, b, dst, n);
        return;
    }
    let sw = n & !7;
    for ((ac, bc), dc) in a[..sw]
        .chunks_exact(8)
        .zip(b[..sw].chunks_exact(8))
        .zip(dst[..sw].chunks_exact_mut(8))
    {
        ((u16x8::from_slice(simd, ac) + u16x8::from_slice(simd, bc) + 1) >> 1).store_slice(dc);
    }
    for x in sw..n {
        dst[x] = ((u32::from(a[x]) + u32::from(b[x]) + 1) >> 1) as u16;
    }
}

/// Fast row-wise integer bilinear prediction into `dst` (stride = `width`).
#[inline]
pub(crate) fn fast_bilinear_predict(
    pred: &[u16],
    pred_stride: usize,
    dst: &mut [u16],
    dims: (usize, usize),
    frac: (u32, u32),
) {
    if splot_recon::encode_v4::motion::fast_bilinear_predict_v4(
        crate::kernel_selection(),
        pred,
        pred_stride,
        dst,
        dims,
        frac,
    ) {
        return;
    }
    super::encode_simd!(simd => {
        fast_bilinear_predict_simd(simd, pred, pred_stride, dst, dims, frac);
    });
}

#[inline]
fn fast_bilinear_predict_simd<S: Simd>(
    simd: S,
    pred: &[u16],
    pred_stride: usize,
    dst: &mut [u16],
    (width, height): (usize, usize),
    (xf, yf): (u32, u32),
) {
    #[cfg(target_arch = "aarch64")]
    if width.is_multiple_of(8)
        && pred_stride >= width + usize::from(xf != 0)
        && dst.len() >= width * height
        && let Some(t) = simd.level().as_neon()
        && let Some(pred) =
            pred.get(..(height - usize::from(yf == 0)) * pred_stride + width + usize::from(xf != 0))
    {
        use core::arch::aarch64::*;
        use fearless_simd::SimdInto;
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
        neon_fast_bilinear_predict(t, pred, pred_stride, dst, (width, height), (xf, yf));
        return;
    }
    let blend_row = |a: &[u16], b: &[u16], out: &mut [u16], w0: u32, w1: u32| {
        let mut x = 0;
        if w0 == 4 {
            while x + 16 <= width {
                let c0 = u16x16::from_slice(simd, &a[x..x + 16]);
                let c1 = u16x16::from_slice(simd, &b[x..x + 16]);
                ((c0 + c1 + 1) >> 1).store_slice(&mut out[x..x + 16]);
                x += 16;
            }
            while x + 8 <= width {
                let c0 = u16x8::from_slice(simd, &a[x..x + 8]);
                let c1 = u16x8::from_slice(simd, &b[x..x + 8]);
                ((c0 + c1 + 1) >> 1).store_slice(&mut out[x..x + 8]);
                x += 8;
            }
            while x < width {
                out[x] = ((u32::from(a[x]) + u32::from(b[x]) + 1) >> 1) as u16;
                x += 1;
            }
        } else {
            let (w0v16, w1v16) = (
                u16x16::splat(simd, w0 as u16),
                u16x16::splat(simd, w1 as u16),
            );
            let (w0v, w1v) = (u16x8::splat(simd, w0 as u16), u16x8::splat(simd, w1 as u16));
            while x + 16 <= width {
                let c0 = u16x16::from_slice(simd, &a[x..x + 16]);
                let c1 = u16x16::from_slice(simd, &b[x..x + 16]);
                ((c0 * w0v16 + c1 * w1v16 + 4) >> 3).store_slice(&mut out[x..x + 16]);
                x += 16;
            }
            while x + 8 <= width {
                let c0 = u16x8::from_slice(simd, &a[x..x + 8]);
                let c1 = u16x8::from_slice(simd, &b[x..x + 8]);
                ((c0 * w0v + c1 * w1v + 4) >> 3).store_slice(&mut out[x..x + 8]);
                x += 8;
            }
            while x < width {
                out[x] = ((u32::from(a[x]) * w0 + u32::from(b[x]) * w1 + 4) >> 3) as u16;
                x += 1;
            }
        }
    };
    if yf == 0 {
        for y in 0..height {
            let p = &pred[y * pred_stride..=y * pred_stride + width];
            let out = &mut dst[y * width..(y + 1) * width];
            blend_row(&p[..width], &p[1..], out, 8 - xf, xf);
        }
    } else if xf == 0 {
        for y in 0..height {
            let p0 = &pred[y * pred_stride..y * pred_stride + width];
            let p1 = &pred[(y + 1) * pred_stride..(y + 1) * pred_stride + width];
            let out = &mut dst[y * width..(y + 1) * width];
            blend_row(p0, p1, out, 8 - yf, yf);
        }
    } else if xf == 4 && yf == 4 {
        for y in 0..height {
            let p0 = &pred[y * pred_stride..=y * pred_stride + width];
            let p1 = &pred[(y + 1) * pred_stride..=(y + 1) * pred_stride + width];
            let out = &mut dst[y * width..(y + 1) * width];
            let mut x = 0;
            while x + 16 <= width {
                let v00 = u16x16::from_slice(simd, &p0[x..x + 16]);
                let v01 = u16x16::from_slice(simd, &p0[x + 1..x + 17]);
                let v10 = u16x16::from_slice(simd, &p1[x..x + 16]);
                let v11 = u16x16::from_slice(simd, &p1[x + 1..x + 17]);
                ((v00 + v01 + v10 + v11 + 2) >> 2).store_slice(&mut out[x..x + 16]);
                x += 16;
            }
            while x + 8 <= width {
                let v00 = u16x8::from_slice(simd, &p0[x..x + 8]);
                let v01 = u16x8::from_slice(simd, &p0[x + 1..x + 9]);
                let v10 = u16x8::from_slice(simd, &p1[x..x + 8]);
                let v11 = u16x8::from_slice(simd, &p1[x + 1..x + 9]);
                ((v00 + v01 + v10 + v11 + 2) >> 2).store_slice(&mut out[x..x + 8]);
                x += 8;
            }
            while x < width {
                out[x] = ((u32::from(p0[x])
                    + u32::from(p0[x + 1])
                    + u32::from(p1[x])
                    + u32::from(p1[x + 1])
                    + 2)
                    >> 2) as u16;
                x += 1;
            }
        }
    } else {
        let (ix, iy) = (8 - xf, 8 - yf);
        let (w00, w01, w10, w11) = (ix * iy, xf * iy, ix * yf, xf * yf);
        let (k00, k01, k10, k11) = (
            u16x16::splat(simd, w00 as u16),
            u16x16::splat(simd, w01 as u16),
            u16x16::splat(simd, w10 as u16),
            u16x16::splat(simd, w11 as u16),
        );
        let (j00, j01, j10, j11) = (
            u16x8::splat(simd, w00 as u16),
            u16x8::splat(simd, w01 as u16),
            u16x8::splat(simd, w10 as u16),
            u16x8::splat(simd, w11 as u16),
        );
        for y in 0..height {
            let p0 = &pred[y * pred_stride..=y * pred_stride + width];
            let p1 = &pred[(y + 1) * pred_stride..=(y + 1) * pred_stride + width];
            let out = &mut dst[y * width..(y + 1) * width];
            let mut x = 0;
            while x + 16 <= width {
                let s00 = u16x16::from_slice(simd, &p0[x..x + 16]);
                let s01 = u16x16::from_slice(simd, &p0[x + 1..x + 17]);
                let s10 = u16x16::from_slice(simd, &p1[x..x + 16]);
                let s11 = u16x16::from_slice(simd, &p1[x + 1..x + 17]);
                ((s00 * k00 + s01 * k01 + s10 * k10 + s11 * k11 + 32) >> 6)
                    .store_slice(&mut out[x..x + 16]);
                x += 16;
            }
            while x + 8 <= width {
                let s00 = u16x8::from_slice(simd, &p0[x..x + 8]);
                let s01 = u16x8::from_slice(simd, &p0[x + 1..x + 9]);
                let s10 = u16x8::from_slice(simd, &p1[x..x + 8]);
                let s11 = u16x8::from_slice(simd, &p1[x + 1..x + 9]);
                ((s00 * j00 + s01 * j01 + s10 * j10 + s11 * j11 + 32) >> 6)
                    .store_slice(&mut out[x..x + 8]);
                x += 8;
            }
            while x < width {
                out[x] = ((u32::from(p0[x]) * w00
                    + u32::from(p0[x + 1]) * w01
                    + u32::from(p1[x]) * w10
                    + u32::from(p1[x + 1]) * w11
                    + 32)
                    >> 6) as u16;
                x += 1;
            }
        }
    }
}

/// Fast row-wise integer bilinear SAD directly on padded `u16` planes.
#[inline]
pub(crate) fn fast_bilinear_sad(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: (usize, usize),
    frac: (u32, u32),
    row_step: usize,
) -> u64 {
    if let Some(sum) = splot_recon::encode_v4::motion::fast_bilinear_sad_v4(
        crate::kernel_selection(),
        (src, src_stride),
        (pred, pred_stride),
        dims,
        frac,
        row_step,
    ) {
        return sum;
    }
    super::encode_simd!(simd => {
        fast_bilinear_sad_simd(simd, src, src_stride, pred, pred_stride, dims, frac, row_step)
    })
}

#[inline]
#[expect(clippy::too_many_arguments, reason = "two planes, a size and a phase")]
fn fast_bilinear_sad_simd<S: Simd>(
    simd: S,
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    (width, height): (usize, usize),
    (xf, yf): (u32, u32),
    row_step: usize,
) -> u64 {
    #[cfg(target_arch = "aarch64")]
    if height > 0
        && width.is_multiple_of(8)
        && src_stride >= width
        && pred_stride >= width + usize::from(xf != 0)
        && let Some(t) = simd.level().as_neon()
        && let last_y = ((height - 1) / row_step) * row_step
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
                src: &[u16],
                src_stride: usize,
                pred: &[u16],
                pred_stride: usize,
                dims: (usize, usize),
                frac: (u32, u32),
                row_step: usize,
            ) -> u64 {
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
            src,
            src_stride,
            pred,
            pred_stride,
            (width, height),
            (xf, yf),
            row_step,
        );
    }
    let acc_diff16 = |acc: &mut u32x8<S>, a: u16x16<S>, b: u16x16<S>| {
        #[cfg(target_arch = "x86_64")]
        if let Some(t) = simd.level().as_avx2() {
            use core::arch::x86_64::*;
            use fearless_simd::SimdInto;
            fearless_simd::kernel!(
                /// Pairwise absolute difference accumulation for 10-bit samples.
                #[inline]
                fn sad16_avx2(_t: Avx2, a: __m256i, b: __m256i) -> __m256i {
                    let diff = _mm256_abs_epi16(_mm256_sub_epi16(a, b));
                    _mm256_madd_epi16(diff, _mm256_set1_epi16(1))
                }
            );
            let pairs: u32x8<S> = sad16_avx2(t, a.into(), b.into()).simd_into(simd);
            *acc += pairs;
            return;
        }
        let (lo, hi) = (a.max(b) - a.min(b)).widen();
        *acc += lo + hi;
    };
    let acc_diff8 = |acc: &mut u32x8<S>, a: u16x8<S>, b: u16x8<S>| {
        let (lo, hi) = (a.max(b) - a.min(b)).widen();
        *acc += lo.combine(hi);
    };
    let mut acc = u32x8::splat(simd, 0);
    let mut scalar_sum = 0u64;
    if yf == 0 {
        if xf == 4 {
            for y in (0..height).step_by(row_step) {
                let s = &src[y * src_stride..y * src_stride + width];
                let p = &pred[y * pred_stride..=y * pred_stride + width];
                let mut x = 0;
                while x + 16 <= width {
                    let sv = u16x16::from_slice(simd, &s[x..x + 16]);
                    let p0 = u16x16::from_slice(simd, &p[x..x + 16]);
                    let p1 = u16x16::from_slice(simd, &p[x + 1..x + 17]);
                    acc_diff16(&mut acc, sv, (p0 + p1 + 1) >> 1);
                    x += 16;
                }
                while x + 8 <= width {
                    let sv = u16x8::from_slice(simd, &s[x..x + 8]);
                    let p0 = u16x8::from_slice(simd, &p[x..x + 8]);
                    let p1 = u16x8::from_slice(simd, &p[x + 1..x + 9]);
                    acc_diff8(&mut acc, sv, (p0 + p1 + 1) >> 1);
                    x += 8;
                }
                while x < width {
                    let interp = (u32::from(p[x]) + u32::from(p[x + 1]) + 1) >> 1;
                    scalar_sum += u64::from(u32::from(s[x]).abs_diff(interp));
                    x += 1;
                }
            }
        } else {
            let ix = 8 - xf;
            let (xf16, ix16) = (
                u16x16::splat(simd, xf as u16),
                u16x16::splat(simd, ix as u16),
            );
            let (xf8, ix8) = (u16x8::splat(simd, xf as u16), u16x8::splat(simd, ix as u16));
            for y in (0..height).step_by(row_step) {
                let s = &src[y * src_stride..y * src_stride + width];
                let p = &pred[y * pred_stride..=y * pred_stride + width];
                let mut x = 0;
                while x + 16 <= width {
                    let sv = u16x16::from_slice(simd, &s[x..x + 16]);
                    let p0 = u16x16::from_slice(simd, &p[x..x + 16]);
                    let p1 = u16x16::from_slice(simd, &p[x + 1..x + 17]);
                    acc_diff16(&mut acc, sv, (p0 * ix16 + p1 * xf16 + 4) >> 3);
                    x += 16;
                }
                while x + 8 <= width {
                    let sv = u16x8::from_slice(simd, &s[x..x + 8]);
                    let p0 = u16x8::from_slice(simd, &p[x..x + 8]);
                    let p1 = u16x8::from_slice(simd, &p[x + 1..x + 9]);
                    acc_diff8(&mut acc, sv, (p0 * ix8 + p1 * xf8 + 4) >> 3);
                    x += 8;
                }
                while x < width {
                    let interp = (u32::from(p[x]) * ix + u32::from(p[x + 1]) * xf + 4) >> 3;
                    scalar_sum += u64::from(u32::from(s[x]).abs_diff(interp));
                    x += 1;
                }
            }
        }
    } else if xf == 0 {
        if yf == 4 {
            for y in (0..height).step_by(row_step) {
                let s = &src[y * src_stride..y * src_stride + width];
                let p0 = &pred[y * pred_stride..y * pred_stride + width];
                let p1 = &pred[(y + 1) * pred_stride..(y + 1) * pred_stride + width];
                let mut x = 0;
                while x + 16 <= width {
                    let sv = u16x16::from_slice(simd, &s[x..x + 16]);
                    let v0 = u16x16::from_slice(simd, &p0[x..x + 16]);
                    let v1 = u16x16::from_slice(simd, &p1[x..x + 16]);
                    acc_diff16(&mut acc, sv, (v0 + v1 + 1) >> 1);
                    x += 16;
                }
                while x + 8 <= width {
                    let sv = u16x8::from_slice(simd, &s[x..x + 8]);
                    let v0 = u16x8::from_slice(simd, &p0[x..x + 8]);
                    let v1 = u16x8::from_slice(simd, &p1[x..x + 8]);
                    acc_diff8(&mut acc, sv, (v0 + v1 + 1) >> 1);
                    x += 8;
                }
                while x < width {
                    let interp = (u32::from(p0[x]) + u32::from(p1[x]) + 1) >> 1;
                    scalar_sum += u64::from(u32::from(s[x]).abs_diff(interp));
                    x += 1;
                }
            }
        } else {
            let iy = 8 - yf;
            let (yf16, iy16) = (
                u16x16::splat(simd, yf as u16),
                u16x16::splat(simd, iy as u16),
            );
            let (yf8, iy8) = (u16x8::splat(simd, yf as u16), u16x8::splat(simd, iy as u16));
            for y in (0..height).step_by(row_step) {
                let s = &src[y * src_stride..y * src_stride + width];
                let p0 = &pred[y * pred_stride..y * pred_stride + width];
                let p1 = &pred[(y + 1) * pred_stride..(y + 1) * pred_stride + width];
                let mut x = 0;
                while x + 16 <= width {
                    let sv = u16x16::from_slice(simd, &s[x..x + 16]);
                    let v0 = u16x16::from_slice(simd, &p0[x..x + 16]);
                    let v1 = u16x16::from_slice(simd, &p1[x..x + 16]);
                    acc_diff16(&mut acc, sv, (v0 * iy16 + v1 * yf16 + 4) >> 3);
                    x += 16;
                }
                while x + 8 <= width {
                    let sv = u16x8::from_slice(simd, &s[x..x + 8]);
                    let v0 = u16x8::from_slice(simd, &p0[x..x + 8]);
                    let v1 = u16x8::from_slice(simd, &p1[x..x + 8]);
                    acc_diff8(&mut acc, sv, (v0 * iy8 + v1 * yf8 + 4) >> 3);
                    x += 8;
                }
                while x < width {
                    let interp = (u32::from(p0[x]) * iy + u32::from(p1[x]) * yf + 4) >> 3;
                    scalar_sum += u64::from(u32::from(s[x]).abs_diff(interp));
                    x += 1;
                }
            }
        }
    } else if xf == 4 && yf == 4 {
        for y in (0..height).step_by(row_step) {
            let s = &src[y * src_stride..y * src_stride + width];
            let p0 = &pred[y * pred_stride..=y * pred_stride + width];
            let p1 = &pred[(y + 1) * pred_stride..=(y + 1) * pred_stride + width];
            let mut x = 0;
            while x + 16 <= width {
                let sv = u16x16::from_slice(simd, &s[x..x + 16]);
                let v00 = u16x16::from_slice(simd, &p0[x..x + 16]);
                let v01 = u16x16::from_slice(simd, &p0[x + 1..x + 17]);
                let v10 = u16x16::from_slice(simd, &p1[x..x + 16]);
                let v11 = u16x16::from_slice(simd, &p1[x + 1..x + 17]);
                acc_diff16(&mut acc, sv, (v00 + v01 + v10 + v11 + 2) >> 2);
                x += 16;
            }
            while x + 8 <= width {
                let sv = u16x8::from_slice(simd, &s[x..x + 8]);
                let v00 = u16x8::from_slice(simd, &p0[x..x + 8]);
                let v01 = u16x8::from_slice(simd, &p0[x + 1..x + 9]);
                let v10 = u16x8::from_slice(simd, &p1[x..x + 8]);
                let v11 = u16x8::from_slice(simd, &p1[x + 1..x + 9]);
                acc_diff8(&mut acc, sv, (v00 + v01 + v10 + v11 + 2) >> 2);
                x += 8;
            }
            while x < width {
                let interp = (u32::from(p0[x])
                    + u32::from(p0[x + 1])
                    + u32::from(p1[x])
                    + u32::from(p1[x + 1])
                    + 2)
                    >> 2;
                scalar_sum += u64::from(u32::from(s[x]).abs_diff(interp));
                x += 1;
            }
        }
    } else {
        let (ix, iy) = (8 - xf, 8 - yf);
        let (w00, w01, w10, w11) = (ix * iy, xf * iy, ix * yf, xf * yf);
        let (k00, k01, k10, k11) = (
            u16x16::splat(simd, w00 as u16),
            u16x16::splat(simd, w01 as u16),
            u16x16::splat(simd, w10 as u16),
            u16x16::splat(simd, w11 as u16),
        );
        let (j00, j01, j10, j11) = (
            u16x8::splat(simd, w00 as u16),
            u16x8::splat(simd, w01 as u16),
            u16x8::splat(simd, w10 as u16),
            u16x8::splat(simd, w11 as u16),
        );
        for y in (0..height).step_by(row_step) {
            let s = &src[y * src_stride..y * src_stride + width];
            let p0 = &pred[y * pred_stride..=y * pred_stride + width];
            let p1 = &pred[(y + 1) * pred_stride..=(y + 1) * pred_stride + width];
            let mut x = 0;
            while x + 16 <= width {
                let sv = u16x16::from_slice(simd, &s[x..x + 16]);
                let s00 = u16x16::from_slice(simd, &p0[x..x + 16]);
                let s01 = u16x16::from_slice(simd, &p0[x + 1..x + 17]);
                let s10 = u16x16::from_slice(simd, &p1[x..x + 16]);
                let s11 = u16x16::from_slice(simd, &p1[x + 1..x + 17]);
                let interp = (s00 * k00 + s01 * k01 + s10 * k10 + s11 * k11 + 32) >> 6;
                acc_diff16(&mut acc, sv, interp);
                x += 16;
            }
            while x + 8 <= width {
                let sv = u16x8::from_slice(simd, &s[x..x + 8]);
                let s00 = u16x8::from_slice(simd, &p0[x..x + 8]);
                let s01 = u16x8::from_slice(simd, &p0[x + 1..x + 9]);
                let s10 = u16x8::from_slice(simd, &p1[x..x + 8]);
                let s11 = u16x8::from_slice(simd, &p1[x + 1..x + 9]);
                let interp = (s00 * j00 + s01 * j01 + s10 * j10 + s11 * j11 + 32) >> 6;
                acc_diff8(&mut acc, sv, interp);
                x += 8;
            }
            while x < width {
                let interp = (u32::from(p0[x]) * w00
                    + u32::from(p0[x + 1]) * w01
                    + u32::from(p1[x]) * w10
                    + u32::from(p1[x + 1]) * w11
                    + 32)
                    >> 6;
                scalar_sum += u64::from(u32::from(s[x]).abs_diff(interp));
                x += 1;
            }
        }
    }
    (scalar_sum + u64::from(acc.reduce_sum())) * row_step as u64
}
