// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Pure-L1 `x86-64-v4` AVX-512 encoder motion search & pyramid kernels (`zmul = 0`):
//! half-pel `fast_bilinear`, `sad8x8_x4`, and `downscale_row`.

use crate::KernelSelection;

#[cfg(target_arch = "x86_64")]
#[inline]
const fn is_halfpel((xf, yf): (u32, u32)) -> bool {
    (yf == 0 && xf == 4) || (xf == 0 && yf == 4) || (xf == 4 && yf == 4)
}

/// 32-sample pure-L1 ZMM half-pel bilinear prediction (`zmul = 0`).
/// Samples must satisfy `sample <= 16383` (all AV2 8/10-bit inputs `<= 1023`).
#[inline]
pub fn fast_bilinear_predict_v4(
    kernels: KernelSelection,
    pred: &[u16],
    pred_stride: usize,
    dst: &mut [u16],
    dims: (usize, usize),
    frac: (u32, u32),
) -> bool {
    let (width, height) = dims;
    #[cfg(target_arch = "x86_64")]
    if is_halfpel(frac)
        && ((width >= 32 && width.is_multiple_of(32)) || (width == 16 && height >= 4))
        && height > 0
        && let Some(v4) = kernels.avx512_v4()
    {
        return crate::avx512_v4::encode_fast_bilinear_predict(
            v4,
            pred,
            pred_stride,
            dst,
            dims,
            frac,
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (kernels, pred, pred_stride, dst, width, height, frac);
    false
}

/// 32-sample pure-L1 ZMM half-pel bilinear SAD (`zmul = 0`, `width >= 32`).
/// Samples must satisfy `sample <= 16383` (all AV2 8/10-bit inputs `<= 1023`).
#[inline]
pub fn fast_bilinear_sad_v4(
    kernels: KernelSelection,
    src: (&[u16], usize),
    pred: (&[u16], usize),
    dims: (usize, usize),
    frac: (u32, u32),
    row_step: usize,
) -> Option<u64> {
    let (src, src_stride) = src;
    let (pred, pred_stride) = pred;
    let (width, height) = dims;
    #[cfg(target_arch = "x86_64")]
    if is_halfpel(frac)
        && row_step > 0
        && width >= 32
        && width.is_multiple_of(32)
        && height > 0
        && let Some(v4) = kernels.avx512_v4()
    {
        return crate::avx512_v4::encode_fast_bilinear_sad(
            v4,
            src,
            src_stride,
            pred,
            pred_stride,
            dims,
            frac,
            row_step,
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (
        kernels,
        src,
        src_stride,
        pred,
        pred_stride,
        width,
        height,
        frac,
        row_step,
    );
    None
}

/// 4-block / 2-block ZMM `vpsadbw` HME 8x8 x 4-offset SAD (`zmul = 0`, `cols >= 4`).
#[inline]
pub fn sad8x8_x4_v4(
    kernels: KernelSelection,
    src: &[u8],
    src_stride: usize,
    refs: &[u8],
    ref_stride: usize,
    cols: usize,
    out: &mut [[u32; 4]],
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if cols >= 4
        && !out.is_empty()
        && out.len().is_multiple_of(cols)
        && let Some(v4) = kernels.avx512_v4()
    {
        return crate::avx512_v4::encode_sad8x8_x4(
            v4,
            src,
            src_stride,
            refs,
            ref_stride,
            cols,
            out.as_flattened_mut(),
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (kernels, src, src_stride, refs, ref_stride, cols, out);
    false
}

/// Pure-L1 32-output-byte ZMM 2x2 downscale (`zmul = 0`, `len >= 256`).
#[inline]
pub fn downscale_row_v4(
    kernels: KernelSelection,
    top: &[u8],
    bottom: &[u8],
    out: &mut [u8],
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if out.len().min(top.len() / 2).min(bottom.len() / 2) >= 256
        && let Some(v4) = kernels.avx512_v4()
    {
        return crate::avx512_v4::encode_downscale_row(v4, top, bottom, out);
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (kernels, top, bottom, out);
    false
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn sad_pair_u16x32(
    a: core::arch::x86_64::__m512i,
    b: core::arch::x86_64::__m512i,
    mask16: core::arch::x86_64::__m512i,
) -> core::arch::x86_64::__m512i {
    use core::arch::x86_64::*;
    let diff = _mm512_abs_epi16(_mm512_sub_epi16(a, b));
    _mm512_add_epi32(
        _mm512_and_si512(diff, mask16),
        _mm512_srli_epi32::<16>(diff),
    )
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn avg4_u16x32(
    v00: core::arch::x86_64::__m512i,
    v01: core::arch::x86_64::__m512i,
    v10: core::arch::x86_64::__m512i,
    v11: core::arch::x86_64::__m512i,
    two: core::arch::x86_64::__m512i,
) -> core::arch::x86_64::__m512i {
    use core::arch::x86_64::*;
    let sum = _mm512_add_epi16(
        _mm512_add_epi16(_mm512_add_epi16(v00, v01), _mm512_add_epi16(v10, v11)),
        two,
    );
    _mm512_srli_epi16::<2>(sum)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn fast_bilinear_predict_v4_impl(
    pred: &[u16],
    pred_stride: usize,
    dst: &mut [u16],
    (width, height): (usize, usize),
    (xf, yf): (u32, u32),
) -> bool {
    use core::arch::x86_64::*;
    if !is_halfpel((xf, yf)) || height == 0 || width == 0 {
        return false;
    }
    let extra_x = usize::from(xf != 0);
    let extra_y = usize::from(yf != 0);
    let (Some(total), Some(req_p)) = (
        width.checked_mul(height),
        (height - 1 + extra_y)
            .checked_mul(pred_stride)
            .and_then(|v| v.checked_add(width + extra_x)),
    ) else {
        return false;
    };
    let (Some(pred), Some(dst)) = (pred.get(..req_p), dst.get_mut(..total)) else {
        return false;
    };
    if width == 32 {
        let (oc, _) = dst.as_chunks_mut::<32>();
        if yf == 0 {
            for y in 0..oc.len() {
                let Some(pr) = pred
                    .get(y * pred_stride..)
                    .and_then(<[u16]>::first_chunk::<33>)
                else {
                    return false;
                };
                let (Some(c0), Some(c1)) = (pr.first_chunk::<32>(), pr[1..].first_chunk::<32>())
                else {
                    return false;
                };
                let v00 = crate::avx512_v4::load_u16x32(c0);
                let v01 = crate::avx512_v4::load_u16x32(c1);
                crate::avx512_v4::store_u16x32(&mut oc[y], _mm512_avg_epu16(v00, v01));
            }
        } else if xf == 0 {
            for y in 0..oc.len() {
                let (Some(c0), Some(c1)) = (
                    pred.get(y * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<32>),
                    pred.get((y + 1) * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<32>),
                ) else {
                    return false;
                };
                let v00 = crate::avx512_v4::load_u16x32(c0);
                let v10 = crate::avx512_v4::load_u16x32(c1);
                crate::avx512_v4::store_u16x32(&mut oc[y], _mm512_avg_epu16(v00, v10));
            }
        } else {
            let two = _mm512_set1_epi16(2);
            for y in 0..oc.len() {
                let (Some(r0), Some(r1)) = (
                    pred.get(y * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<33>),
                    pred.get((y + 1) * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<33>),
                ) else {
                    return false;
                };
                let (Some(c00), Some(c01), Some(c10), Some(c11)) = (
                    r0.first_chunk::<32>(),
                    r0[1..].first_chunk::<32>(),
                    r1.first_chunk::<32>(),
                    r1[1..].first_chunk::<32>(),
                ) else {
                    return false;
                };
                let v00 = crate::avx512_v4::load_u16x32(c00);
                let v01 = crate::avx512_v4::load_u16x32(c01);
                let v10 = crate::avx512_v4::load_u16x32(c10);
                let v11 = crate::avx512_v4::load_u16x32(c11);
                crate::avx512_v4::store_u16x32(&mut oc[y], avg4_u16x32(v00, v01, v10, v11, two));
            }
        }
        return true;
    }
    if width.is_multiple_of(32) {
        if yf == 0 {
            for y in 0..height {
                let p0 = y * pred_stride;
                let (Some(pr), Some(dr)) = (
                    pred.get(p0..p0 + width + 1),
                    dst.get_mut(y * width..y * width + width),
                ) else {
                    return false;
                };
                let (c0, _) = pr[..width].as_chunks::<32>();
                let (c1, _) = pr[1..].as_chunks::<32>();
                let (oc, _) = dr.as_chunks_mut::<32>();
                let groups = c0.len().min(c1.len()).min(oc.len());
                for i in 0..groups {
                    let v00 = crate::avx512_v4::load_u16x32(&c0[i]);
                    let v01 = crate::avx512_v4::load_u16x32(&c1[i]);
                    crate::avx512_v4::store_u16x32(&mut oc[i], _mm512_avg_epu16(v00, v01));
                }
            }
        } else if xf == 0 {
            for y in 0..height {
                let p0 = y * pred_stride;
                let p1 = (y + 1) * pred_stride;
                let (Some(r0), Some(r1), Some(dr)) = (
                    pred.get(p0..p0 + width),
                    pred.get(p1..p1 + width),
                    dst.get_mut(y * width..y * width + width),
                ) else {
                    return false;
                };
                let (c0, _) = r0.as_chunks::<32>();
                let (c1, _) = r1.as_chunks::<32>();
                let (oc, _) = dr.as_chunks_mut::<32>();
                let groups = c0.len().min(c1.len()).min(oc.len());
                for i in 0..groups {
                    let v00 = crate::avx512_v4::load_u16x32(&c0[i]);
                    let v10 = crate::avx512_v4::load_u16x32(&c1[i]);
                    crate::avx512_v4::store_u16x32(&mut oc[i], _mm512_avg_epu16(v00, v10));
                }
            }
        } else {
            let two = _mm512_set1_epi16(2);
            for y in 0..height {
                let p0 = y * pred_stride;
                let p1 = (y + 1) * pred_stride;
                let (Some(r0), Some(r1), Some(dr)) = (
                    pred.get(p0..p0 + width + 1),
                    pred.get(p1..p1 + width + 1),
                    dst.get_mut(y * width..y * width + width),
                ) else {
                    return false;
                };
                let (c00, _) = r0[..width].as_chunks::<32>();
                let (c01, _) = r0[1..].as_chunks::<32>();
                let (c10, _) = r1[..width].as_chunks::<32>();
                let (c11, _) = r1[1..].as_chunks::<32>();
                let (oc, _) = dr.as_chunks_mut::<32>();
                let groups = c00
                    .len()
                    .min(c01.len())
                    .min(c10.len())
                    .min(c11.len())
                    .min(oc.len());
                for i in 0..groups {
                    let v00 = crate::avx512_v4::load_u16x32(&c00[i]);
                    let v01 = crate::avx512_v4::load_u16x32(&c01[i]);
                    let v10 = crate::avx512_v4::load_u16x32(&c10[i]);
                    let v11 = crate::avx512_v4::load_u16x32(&c11[i]);
                    crate::avx512_v4::store_u16x32(
                        &mut oc[i],
                        avg4_u16x32(v00, v01, v10, v11, two),
                    );
                }
            }
        }
        return true;
    }
    if width == 16 && height.is_multiple_of(2) {
        let (oc, _) = dst.as_chunks_mut::<32>();
        let two = _mm512_set1_epi16(2);
        if yf == 0 {
            for pair in 0..oc.len() {
                let y = pair * 2;
                let (Some(ra), Some(rb)) = (
                    pred.get(y * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<17>),
                    pred.get((y + 1) * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<17>),
                ) else {
                    return false;
                };
                let (Some(a0), Some(a1), Some(b0), Some(b1)) = (
                    ra.first_chunk::<16>(),
                    ra[1..].first_chunk::<16>(),
                    rb.first_chunk::<16>(),
                    rb[1..].first_chunk::<16>(),
                ) else {
                    return false;
                };
                let v00 = _mm512_inserti64x4::<1>(
                    _mm512_castsi256_si512(crate::avx512_v4::load_u16x16(a0)),
                    crate::avx512_v4::load_u16x16(b0),
                );
                let v01 = _mm512_inserti64x4::<1>(
                    _mm512_castsi256_si512(crate::avx512_v4::load_u16x16(a1)),
                    crate::avx512_v4::load_u16x16(b1),
                );
                crate::avx512_v4::store_u16x32(&mut oc[pair], _mm512_avg_epu16(v00, v01));
            }
        } else if xf == 0 {
            for pair in 0..oc.len() {
                let y = pair * 2;
                let (Some(a0), Some(b0), Some(a1), Some(b1)) = (
                    pred.get(y * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<16>),
                    pred.get((y + 1) * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<16>),
                    pred.get((y + 1) * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<16>),
                    pred.get((y + 2) * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<16>),
                ) else {
                    return false;
                };
                let v00 = _mm512_inserti64x4::<1>(
                    _mm512_castsi256_si512(crate::avx512_v4::load_u16x16(a0)),
                    crate::avx512_v4::load_u16x16(b0),
                );
                let v10 = _mm512_inserti64x4::<1>(
                    _mm512_castsi256_si512(crate::avx512_v4::load_u16x16(a1)),
                    crate::avx512_v4::load_u16x16(b1),
                );
                crate::avx512_v4::store_u16x32(&mut oc[pair], _mm512_avg_epu16(v00, v10));
            }
        } else {
            for pair in 0..oc.len() {
                let y = pair * 2;
                let (Some(r0), Some(r1), Some(r2)) = (
                    pred.get(y * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<17>),
                    pred.get((y + 1) * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<17>),
                    pred.get((y + 2) * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<17>),
                ) else {
                    return false;
                };
                let (Some(r0a), Some(r0b), Some(r1a), Some(r1b), Some(r2a), Some(r2b)) = (
                    r0.first_chunk::<16>(),
                    r0[1..].first_chunk::<16>(),
                    r1.first_chunk::<16>(),
                    r1[1..].first_chunk::<16>(),
                    r2.first_chunk::<16>(),
                    r2[1..].first_chunk::<16>(),
                ) else {
                    return false;
                };
                let l0a = crate::avx512_v4::load_u16x16(r0a);
                let l0b = crate::avx512_v4::load_u16x16(r0b);
                let l1a = crate::avx512_v4::load_u16x16(r1a);
                let l1b = crate::avx512_v4::load_u16x16(r1b);
                let l2a = crate::avx512_v4::load_u16x16(r2a);
                let l2b = crate::avx512_v4::load_u16x16(r2b);
                let v00 = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(l0a), l1a);
                let v01 = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(l0b), l1b);
                let v10 = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(l1a), l2a);
                let v11 = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(l1b), l2b);
                crate::avx512_v4::store_u16x32(&mut oc[pair], avg4_u16x32(v00, v01, v10, v11, two));
            }
        }
        return true;
    }
    false
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn fast_bilinear_sad_v4_impl(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    (width, height): (usize, usize),
    (xf, yf): (u32, u32),
    row_step: usize,
) -> Option<u64> {
    use core::arch::x86_64::*;
    if !is_halfpel((xf, yf)) || height == 0 || width == 0 || row_step == 0 {
        return None;
    }
    let extra_x = usize::from(xf != 0);
    let extra_y = usize::from(yf != 0);
    let last_y = ((height - 1) / row_step) * row_step;
    let req_s = last_y.checked_mul(src_stride)?.checked_add(width)?;
    let req_p = (last_y + extra_y)
        .checked_mul(pred_stride)?
        .checked_add(width + extra_x)?;
    let src = src.get(..req_s)?;
    let pred = pred.get(..req_p)?;
    let mask16 = _mm512_set1_epi32(0xffff);
    let mut acc = _mm512_setzero_si512();
    if width == 32 {
        if yf == 0 {
            let mut y = 0;
            while y < height {
                let sv =
                    crate::avx512_v4::load_u16x32(src.get(y * src_stride..)?.first_chunk::<32>()?);
                let pr = pred.get(y * pred_stride..)?.first_chunk::<33>()?;
                let v00 = crate::avx512_v4::load_u16x32(pr.first_chunk::<32>()?);
                let v01 = crate::avx512_v4::load_u16x32(pr[1..].first_chunk::<32>()?);
                acc =
                    _mm512_add_epi32(acc, sad_pair_u16x32(sv, _mm512_avg_epu16(v00, v01), mask16));
                y += row_step;
            }
        } else if xf == 0 {
            let mut y = 0;
            while y < height {
                let sv =
                    crate::avx512_v4::load_u16x32(src.get(y * src_stride..)?.first_chunk::<32>()?);
                let v00 = crate::avx512_v4::load_u16x32(
                    pred.get(y * pred_stride..)?.first_chunk::<32>()?,
                );
                let v10 = crate::avx512_v4::load_u16x32(
                    pred.get((y + 1) * pred_stride..)?.first_chunk::<32>()?,
                );
                acc =
                    _mm512_add_epi32(acc, sad_pair_u16x32(sv, _mm512_avg_epu16(v00, v10), mask16));
                y += row_step;
            }
        } else {
            let two = _mm512_set1_epi16(2);
            let mut y = 0;
            while y < height {
                let sv =
                    crate::avx512_v4::load_u16x32(src.get(y * src_stride..)?.first_chunk::<32>()?);
                let r0 = pred.get(y * pred_stride..)?.first_chunk::<33>()?;
                let r1 = pred.get((y + 1) * pred_stride..)?.first_chunk::<33>()?;
                let v00 = crate::avx512_v4::load_u16x32(r0.first_chunk::<32>()?);
                let v01 = crate::avx512_v4::load_u16x32(r0[1..].first_chunk::<32>()?);
                let v10 = crate::avx512_v4::load_u16x32(r1.first_chunk::<32>()?);
                let v11 = crate::avx512_v4::load_u16x32(r1[1..].first_chunk::<32>()?);
                let interp = avg4_u16x32(v00, v01, v10, v11, two);
                acc = _mm512_add_epi32(acc, sad_pair_u16x32(sv, interp, mask16));
                y += row_step;
            }
        }
        return Some(super::reduce_add_u32x16(acc) * row_step as u64);
    }
    if width >= 32 && width.is_multiple_of(32) {
        if yf == 0 {
            let mut y = 0;
            while y < height {
                let sr = src.get(y * src_stride..y * src_stride + width)?;
                let pr = pred.get(y * pred_stride..y * pred_stride + width + 1)?;
                let (sc, _) = sr.as_chunks::<32>();
                let (c0, _) = pr[..width].as_chunks::<32>();
                let (c1, _) = pr[1..].as_chunks::<32>();
                let groups = sc.len().min(c0.len()).min(c1.len());
                for i in 0..groups {
                    let sv = crate::avx512_v4::load_u16x32(&sc[i]);
                    let v00 = crate::avx512_v4::load_u16x32(&c0[i]);
                    let v01 = crate::avx512_v4::load_u16x32(&c1[i]);
                    acc = _mm512_add_epi32(
                        acc,
                        sad_pair_u16x32(sv, _mm512_avg_epu16(v00, v01), mask16),
                    );
                }
                y += row_step;
            }
        } else if xf == 0 {
            let mut y = 0;
            while y < height {
                let sr = src.get(y * src_stride..y * src_stride + width)?;
                let r0 = pred.get(y * pred_stride..y * pred_stride + width)?;
                let r1 = pred.get((y + 1) * pred_stride..(y + 1) * pred_stride + width)?;
                let (sc, _) = sr.as_chunks::<32>();
                let (c0, _) = r0.as_chunks::<32>();
                let (c1, _) = r1.as_chunks::<32>();
                let groups = sc.len().min(c0.len()).min(c1.len());
                for i in 0..groups {
                    let sv = crate::avx512_v4::load_u16x32(&sc[i]);
                    let v00 = crate::avx512_v4::load_u16x32(&c0[i]);
                    let v10 = crate::avx512_v4::load_u16x32(&c1[i]);
                    acc = _mm512_add_epi32(
                        acc,
                        sad_pair_u16x32(sv, _mm512_avg_epu16(v00, v10), mask16),
                    );
                }
                y += row_step;
            }
        } else {
            let two = _mm512_set1_epi16(2);
            let mut y = 0;
            while y < height {
                let sr = src.get(y * src_stride..y * src_stride + width)?;
                let r0 = pred.get(y * pred_stride..y * pred_stride + width + 1)?;
                let r1 = pred.get((y + 1) * pred_stride..(y + 1) * pred_stride + width + 1)?;
                let (sc, _) = sr.as_chunks::<32>();
                let (c00, _) = r0[..width].as_chunks::<32>();
                let (c01, _) = r0[1..].as_chunks::<32>();
                let (c10, _) = r1[..width].as_chunks::<32>();
                let (c11, _) = r1[1..].as_chunks::<32>();
                let groups = sc
                    .len()
                    .min(c00.len())
                    .min(c01.len())
                    .min(c10.len())
                    .min(c11.len());
                for i in 0..groups {
                    let sv = crate::avx512_v4::load_u16x32(&sc[i]);
                    let v00 = crate::avx512_v4::load_u16x32(&c00[i]);
                    let v01 = crate::avx512_v4::load_u16x32(&c01[i]);
                    let v10 = crate::avx512_v4::load_u16x32(&c10[i]);
                    let v11 = crate::avx512_v4::load_u16x32(&c11[i]);
                    let interp = avg4_u16x32(v00, v01, v10, v11, two);
                    acc = _mm512_add_epi32(acc, sad_pair_u16x32(sv, interp, mask16));
                }
                y += row_step;
            }
        }
        return Some(super::reduce_add_u32x16(acc) * row_step as u64);
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn sad8x8_x4_v4_impl(
    src: &[u8],
    src_stride: usize,
    refs: &[u8],
    ref_stride: usize,
    cols: usize,
    out: &mut [u32],
) -> bool {
    use core::arch::x86_64::*;
    if cols < 4 || out.is_empty() || !out.len().is_multiple_of(cols * 4) {
        return false;
    }
    let rows = out.len() / (cols * 4);
    let src_w = cols * 8;
    let ref_w = src_w + 3;
    let h = rows * 8;
    let (Some(req_s), Some(req_r)) = (
        (h - 1)
            .checked_mul(src_stride)
            .and_then(|v| v.checked_add(src_w)),
        (h - 1)
            .checked_mul(ref_stride)
            .and_then(|v| v.checked_add(ref_w)),
    ) else {
        return false;
    };
    let (Some(src), Some(refs)) = (src.get(..req_s), refs.get(..req_r)) else {
        return false;
    };
    let transpose4 = const { [0i32, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15] };
    let perm4 = crate::avx512_v4::load_i32x16(&transpose4);
    let transpose2 = const { [0i32, 2, 4, 6, 1, 3, 5, 7] };
    let perm2 = crate::avx512_v4::load_i32x8(&transpose2);
    let row_u32s = cols * 4;
    for y in 0..rows {
        let Some(out_row) = out.get_mut(y * row_u32s..y * row_u32s + row_u32s) else {
            return false;
        };
        let mut x = 0;
        let blocks4 = cols / 4;
        if blocks4 > 0 {
            let (out_chunks, _) = out_row.as_chunks_mut::<16>();
            for bx in 0..blocks4.min(out_chunks.len()) {
                let mut sum01 = _mm512_setzero_si512();
                let mut sum23 = _mm512_setzero_si512();
                let col_off = bx * 32;
                for r in y * 8..y * 8 + 8 {
                    let (Some(s32), Some(r35)) = (
                        src.get(r * src_stride + col_off..)
                            .and_then(<[u8]>::first_chunk::<32>),
                        refs.get(r * ref_stride + col_off..)
                            .and_then(<[u8]>::first_chunk::<35>),
                    ) else {
                        return false;
                    };
                    let (Some(r0), Some(r1), Some(r2), Some(r3)) = (
                        r35.first_chunk::<32>(),
                        r35[1..].first_chunk::<32>(),
                        r35[2..].first_chunk::<32>(),
                        r35[3..].first_chunk::<32>(),
                    ) else {
                        return false;
                    };
                    let s = _mm512_broadcast_i64x4(crate::avx512_v4::load_u8x32(s32));
                    let c01 = _mm512_inserti64x4::<1>(
                        _mm512_castsi256_si512(crate::avx512_v4::load_u8x32(r0)),
                        crate::avx512_v4::load_u8x32(r1),
                    );
                    let c23 = _mm512_inserti64x4::<1>(
                        _mm512_castsi256_si512(crate::avx512_v4::load_u8x32(r2)),
                        crate::avx512_v4::load_u8x32(r3),
                    );
                    sum01 = _mm512_add_epi64(sum01, _mm512_sad_epu8(s, c01));
                    sum23 = _mm512_add_epi64(sum23, _mm512_sad_epu8(s, c23));
                }
                let lo = _mm512_cvtepi64_epi32(sum01);
                let hi = _mm512_cvtepi64_epi32(sum23);
                let packed = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
                let transposed = _mm512_permutexvar_epi32(perm4, packed);
                crate::avx512_v4::store_u32x16(&mut out_chunks[bx], transposed);
            }
            x = blocks4 * 4;
        }
        if x + 2 <= cols {
            let mut sum = _mm512_setzero_si512();
            let col_off = x * 8;
            for r in y * 8..y * 8 + 8 {
                let (Some(s16), Some(r19)) = (
                    src.get(r * src_stride + col_off..)
                        .and_then(<[u8]>::first_chunk::<16>),
                    refs.get(r * ref_stride + col_off..)
                        .and_then(<[u8]>::first_chunk::<19>),
                ) else {
                    return false;
                };
                let (Some(r0), Some(r1), Some(r2), Some(r3)) = (
                    r19.first_chunk::<16>(),
                    r19[1..].first_chunk::<16>(),
                    r19[2..].first_chunk::<16>(),
                    r19[3..].first_chunk::<16>(),
                ) else {
                    return false;
                };
                let s = _mm512_broadcast_i32x4(crate::avx512_v4::load_u8x16(s16));
                let c = _mm512_inserti32x4::<3>(
                    _mm512_inserti32x4::<2>(
                        _mm512_inserti32x4::<1>(
                            _mm512_castsi128_si512(crate::avx512_v4::load_u8x16(r0)),
                            crate::avx512_v4::load_u8x16(r1),
                        ),
                        crate::avx512_v4::load_u8x16(r2),
                    ),
                    crate::avx512_v4::load_u8x16(r3),
                );
                sum = _mm512_add_epi64(sum, _mm512_sad_epu8(s, c));
            }
            let narrowed = _mm256_permutevar8x32_epi32(_mm512_cvtepi64_epi32(sum), perm2);
            if let Some(dst) = out_row
                .get_mut(x * 4..)
                .and_then(<[u32]>::first_chunk_mut::<8>)
            {
                crate::avx512_v4::store_u32x8(dst, narrowed);
            }
            x += 2;
        }
        if x < cols {
            let mut sums = [_mm_setzero_si128(); 4];
            let col_off = x * 8;
            for r in y * 8..y * 8 + 8 {
                let (Some(s8), Some(r11)) = (
                    src.get(r * src_stride + col_off..)
                        .and_then(<[u8]>::first_chunk::<8>),
                    refs.get(r * ref_stride + col_off..)
                        .and_then(<[u8]>::first_chunk::<11>),
                ) else {
                    return false;
                };
                let sv = _mm_cvtsi64_si128(i64::from_le_bytes(*s8));
                for o in 0..4 {
                    let Some(r8) = r11[o..].first_chunk::<8>() else {
                        return false;
                    };
                    let rv = _mm_cvtsi64_si128(i64::from_le_bytes(*r8));
                    sums[o] = _mm_add_epi64(sums[o], _mm_sad_epu8(sv, rv));
                }
            }
            if let Some(slot) = out_row
                .get_mut(x * 4..)
                .and_then(<[u32]>::first_chunk_mut::<4>)
            {
                for o in 0..4 {
                    slot[o] = _mm_cvtsi128_si32(sums[o]) as u32;
                }
            }
        }
    }
    true
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn downscale_row_v4_impl(top: &[u8], bottom: &[u8], out: &mut [u8]) -> bool {
    use core::arch::x86_64::*;
    let len = out.len().min(top.len() / 2).min(bottom.len() / 2);
    if len < 32 {
        return false;
    }
    let (Some(top), Some(bottom), Some(out)) = (
        top.get(..2 * len),
        bottom.get(..2 * len),
        out.get_mut(..len),
    ) else {
        return false;
    };
    let mask_lo = _mm512_set1_epi16(0x00ff);
    let (tc, _) = top.as_chunks::<64>();
    let (bc, _) = bottom.as_chunks::<64>();
    let (oc, _) = out.as_chunks_mut::<32>();
    let groups = tc.len().min(bc.len()).min(oc.len());
    for i in 0..groups {
        let tv = crate::avx512_v4::load_u8x64(&tc[i]);
        let bv = crate::avx512_v4::load_u8x64(&bc[i]);
        let tsum = _mm512_add_epi16(_mm512_and_si512(tv, mask_lo), _mm512_srli_epi16::<8>(tv));
        let bsum = _mm512_add_epi16(_mm512_and_si512(bv, mask_lo), _mm512_srli_epi16::<8>(bv));
        let avg = _mm512_srli_epi16::<2>(_mm512_add_epi16(tsum, bsum));
        crate::avx512_v4::store_u8x32(&mut oc[i], _mm512_cvtepi16_epi8(avg));
    }
    if !len.is_multiple_of(32)
        && let (Some(t), Some(b), Some(dst)) = (
            top.last_chunk::<64>(),
            bottom.last_chunk::<64>(),
            out.last_chunk_mut::<32>(),
        )
    {
        let tv = crate::avx512_v4::load_u8x64(t);
        let bv = crate::avx512_v4::load_u8x64(b);
        let tsum = _mm512_add_epi16(_mm512_and_si512(tv, mask_lo), _mm512_srli_epi16::<8>(tv));
        let bsum = _mm512_add_epi16(_mm512_and_si512(bv, mask_lo), _mm512_srli_epi16::<8>(bv));
        let avg = _mm512_srli_epi16::<2>(_mm512_add_epi16(tsum, bsum));
        crate::avx512_v4::store_u8x32(dst, _mm512_cvtepi16_epi8(avg));
    }
    true
}
