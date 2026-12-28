// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Pure-L1 `x86-64-v4` AVX-512 encoder motion search kernels (`zmul = 0`):
//! half-pel `fast_bilinear` and 8×8 SAD for horizontal offsets and HME grids.

use splot_core::simd::SimdBackend;

#[cfg(target_arch = "x86_64")]
#[inline]
const fn is_halfpel((xf, yf): (u32, u32)) -> bool {
    (yf == 0 && xf == 4) || (xf == 0 && yf == 4) || (xf == 4 && yf == 4)
}

/// 32-sample pure-L1 ZMM half-pel bilinear prediction (`zmul = 0`).
/// Samples must satisfy `sample <= 16383` (all AV2 8/10-bit inputs `<= 1023`).
#[inline]
pub fn fast_bilinear_predict_v4(
    backend: Option<SimdBackend>,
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
        && let Some(v4) = backend.and_then(SimdBackend::avx512_v4)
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
    let _ = (backend, pred, pred_stride, dst, width, height, frac);
    false
}

/// Vertical half-pel SAD over all rows of 32- or 64-sample blocks.
/// Samples must satisfy `sample <= 16383` (all AV2 8/10-bit inputs `<= 1023`).
#[inline]
pub fn fast_bilinear_sad_v4(
    backend: Option<SimdBackend>,
    src: (&[u16], usize),
    pred: (&[u16], usize),
    dims: (usize, usize),
    frac: (u32, u32),
    row_step: usize,
) -> Option<u64> {
    #[cfg(target_arch = "x86_64")]
    if frac == (0, 4)
        && row_step == 1
        && matches!(dims.0, 32 | 64)
        && let Some(v4) = backend.and_then(SimdBackend::avx512_v4)
    {
        return crate::avx512_v4::encode_fast_bilinear_sad(v4, src, pred, dims);
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (backend, src, pred, dims, frac, row_step);
    None
}

/// SADs at consecutive horizontal offsets on small byte blocks. Returns false
/// without writing for unsupported dimensions, short slices or strides over 2²⁴.
/// For width four, selecting dwords `[2,3,3,3]` gives offsets 8 through 12 in the first five lanes.
#[cfg(target_arch = "x86_64")]
#[inline]
pub fn sad_offsets_v4(
    v4: splot_core::simd::Avx512V4,
    src: (&[u8], usize),
    refs: (&[u8], usize),
    dims: (usize, usize),
    out: &mut [u32],
) -> bool {
    crate::avx512_v4::encode_sad_offsets(v4, src, refs, dims, out)
}

/// Eight- or four-block ZMM `vpsadbw` HME 8x8 x 4-offset SAD (`zmul = 0`, `cols >= 4`).
#[inline]
pub fn sad8x8_x4_v4(
    backend: Option<SimdBackend>,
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
        && let Some(v4) = backend.and_then(SimdBackend::avx512_v4)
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
    let _ = (backend, src, src_stride, refs, ref_stride, cols, out);
    false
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
        let join = |top, bottom| {
            _mm512_inserti64x4::<1>(
                _mm512_castsi256_si512(crate::avx512_v4::load_u16x16(top)),
                crate::avx512_v4::load_u16x16(bottom),
            )
        };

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
                let v00 = join(a0, b0);
                let v01 = join(a1, b1);
                crate::avx512_v4::store_u16x32(&mut oc[pair], _mm512_avg_epu16(v00, v01));
            }
        } else if xf == 0 {
            for pair in 0..oc.len() {
                let y = pair * 2;
                let (Some(a0), Some(b0), Some(b1)) = (
                    pred.get(y * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<16>),
                    pred.get((y + 1) * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<16>),
                    pred.get((y + 2) * pred_stride..)
                        .and_then(<[u16]>::first_chunk::<16>),
                ) else {
                    return false;
                };
                let v00 = join(a0, b0);
                let v10 = join(b0, b1);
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
                let v00 = join(r0a, r1a);
                let v01 = join(r0b, r1b);
                let v10 = join(r1a, r2a);
                let v11 = join(r1b, r2b);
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
    (src, src_stride): (&[u16], usize),
    (pred, pred_stride): (&[u16], usize),
    (width, height): (usize, usize),
) -> Option<u64> {
    use core::arch::x86_64::*;
    let src = src.get(
        ..height
            .checked_sub(1)?
            .checked_mul(src_stride)?
            .checked_add(width)?,
    )?;
    let pred = pred.get(..height.checked_mul(pred_stride)?.checked_add(width)?)?;
    let load = |s: &[u16], x: usize| crate::avx512_v4::load_u16x32(&s[x..].as_chunks().0[0]);
    let run = {
        #[inline(always)]
        |w: usize| {
            let mut sums = [_mm512_setzero_si512(); 2];
            let mut prev = sums;
            for k in 0..w / 32 {
                prev[k] = load(pred, k * 32);
            }
            for i in 0..height {
                let row = &src[i * src_stride..][..w];
                let next = &pred[(i + 1) * pred_stride..][..w];
                for k in 0..w / 32 {
                    let t = load(next, k * 32);
                    let value = _mm512_avg_epu16(prev[k], t);
                    prev[k] = t;
                    let delta = _mm512_abs_epi16(_mm512_sub_epi16(load(row, k * 32), value));
                    let pairs = _mm512_madd_epi16(delta, _mm512_set1_epi16(1));
                    sums[k] = _mm512_add_epi32(sums[k], pairs);
                }
            }
            _mm512_add_epi32(sums[0], sums[1])
        }
    };
    let total = if width == 32 { run(32) } else { run(64) };
    Some(super::reduce_add_u32x16(total))
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn sad8x8_row_v4_impl(
    (src, ss): (&[u8], usize),
    (refs, rs): (&[u8], usize),
    out: &mut [u32],
) -> bool {
    use crate::avx512_v4::{load_u8x16, store_u32x8};
    use core::arch::x86_64::*;
    if ss > 1 << 24
        || rs > 1 << 24
        || out.len() < 9
        || src.len() < 7 * ss + 8
        || refs.len() < 7 * rs + out.len() + 7
    {
        return false;
    }
    let join = |a, b, c, d| {
        let pair = |lo, hi| _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(lo), hi);
        _mm512_inserti64x4::<1>(_mm512_castsi256_si512(pair(a, b)), pair(c, d))
    };
    let src = &src[..7 * ss + 8];
    let row = |i: usize| _mm_set1_epi64x(i64::from_le_bytes(src[i * ss..].as_chunks().0[0]));
    let source = |y| join(row(y), row(y + 1), row(y + 2), row(y + 3));
    let (a0, a1) = (source(0), source(4));
    let last = out.len() - 9;
    let mut x = 0;
    loop {
        let b = &refs[x..][..7 * rs + 16];
        let row = |i: usize| load_u8x16(&b[i * rs..].as_chunks().0[0]);
        let four = |y| join(row(y), row(y + 1), row(y + 2), row(y + 3));
        let (b0, b1) = (four(0), four(4));
        let costs = |a, b| {
            let lo = _mm512_dbsad_epu8::<0x94>(_mm512_shuffle_epi32::<0>(a), b);
            let hi = _mm512_dbsad_epu8::<0xe9>(_mm512_shuffle_epi32::<0x55>(a), b);
            _mm512_add_epi16(lo, hi)
        };
        let sums = _mm512_add_epi16(costs(a0, b0), costs(a1, b1));
        let y = _mm256_add_epi16(
            _mm512_castsi512_si256(sums),
            _mm512_extracti64x4_epi64::<1>(sums),
        );
        let y = _mm_add_epi16(_mm256_castsi256_si128(y), _mm256_extracti128_si256::<1>(y));
        store_u32x8(&mut out[x..].as_chunks_mut().0[0], _mm256_cvtepu16_epi32(y));
        if x == last {
            let end = _mm512_add_epi32(_mm512_sad_epu8(a0, b0), _mm512_sad_epu8(a1, b1));
            let y = _mm256_add_epi32(
                _mm512_castsi512_si256(end),
                _mm512_extracti64x4_epi64::<1>(end),
            );
            let y = _mm_add_epi32(_mm256_castsi256_si128(y), _mm256_extracti128_si256::<1>(y));
            out[x + 8] = _mm_extract_epi32::<2>(y) as u32;
            return true;
        }
        x = (x + 8).min(last);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn sad_offsets_v4_impl(
    source: (&[u8], usize),
    reference: (&[u8], usize),
    dims: (usize, usize),
    out: &mut [u32],
) -> bool {
    if dims == (4, 4) && (3..=5).contains(&out.len()) {
        use crate::avx512_v4::store_u32x8;
        use core::arch::x86_64::*;
        let ((src, ss), (refs, rs)) = (source, reference);
        if ss > 1 << 24 || rs > 1 << 24 || src.len() < 3 * ss + 4 || refs.len() < 3 * rs + 8 {
            return false;
        }
        let src = &src[..3 * ss + 4];
        let refs = &refs[..3 * rs + 8];
        let at = |i: usize| i32::from_le_bytes(src[i * ss..].as_chunks().0[0]);
        let packed = _mm_setr_epi32(at(0), at(1), at(2), at(3));
        let lanes = _mm512_permutexvar_epi32(
            _mm512_setr_epi32(0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3),
            _mm512_castsi128_si512(packed),
        );
        let row = |i: usize| i64::from_le_bytes(refs[i * rs..].as_chunks().0[0]);
        let b = _mm256_setr_epi64x(row(0), row(1), row(2), row(3));
        let windows = _mm512_permutexvar_epi64(
            _mm512_setr_epi64(0, 0, 1, 1, 2, 2, 3, 3),
            _mm512_castsi256_si512(b),
        );
        let v = _mm512_dbsad_epu8::<0x94>(lanes, windows);
        let mut costs = [0; 8];
        store_u32x8(&mut costs, offset_costs(v));
        match out.len() {
            3 => out.as_chunks_mut().0[0] = costs.as_chunks::<3>().0[0],
            4 => out.as_chunks_mut().0[0] = costs.as_chunks::<4>().0[0],
            _ => out.as_chunks_mut().0[0] = costs.as_chunks::<5>().0[0],
        }
        return true;
    }
    if dims == (8, 8) {
        return sad8x8_row_v4_impl(source, reference, out);
    }
    match dims {
        (4, 4) => offsets::<4, 4, 1>(source, reference, out),
        (4, 8) => offsets::<4, 8, 2>(source, reference, out),
        (4, 16) => offsets::<4, 16, 4>(source, reference, out),
        (4, 32) => offsets::<4, 32, 8>(source, reference, out),
        (8, 4) => offsets::<8, 4, 1>(source, reference, out),
        (8, 16) => offsets::<8, 16, 4>(source, reference, out),
        (16, 4) => offsets::<16, 4, 2>(source, reference, out),
        (16, 8) => offsets::<16, 8, 4>(source, reference, out),
        (32, 4) => offsets::<32, 4, 4>(source, reference, out),
        _ => false,
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn offset_costs(sums: core::arch::x86_64::__m512i) -> core::arch::x86_64::__m256i {
    use core::arch::x86_64::*;
    let q = _mm256_add_epi16(
        _mm512_castsi512_si256(sums),
        _mm512_extracti64x4_epi64::<1>(sums),
    );
    _mm256_cvtepu16_epi32(_mm_add_epi16(
        _mm256_castsi256_si128(q),
        _mm256_extracti128_si256::<1>(q),
    ))
}

#[cfg(target_arch = "x86_64")]
#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn offsets<const W: usize, const H: usize, const G: usize>(
    (src, ss): (&[u8], usize),
    (refs, rs): (&[u8], usize),
    out: &mut [u32],
) -> bool {
    use crate::avx512_v4::{load_u8x16, store_u32x8};
    use core::arch::x86_64::*;
    const { assert!(W * H <= 256 && W.div_ceil(8) * H == G * 4 && H.is_multiple_of(4)) };
    let need = if W == 4 { 13 } else { 9 };
    if ss > 1 << 24
        || rs > 1 << 24
        || out.len() < need
        || src.len() < (H - 1) * ss + W
        || refs.len() < (H - 1) * rs + out.len() + W - 1
    {
        return false;
    }
    let join = |a, b, c, d| {
        let pair = |lo, hi| _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(lo), hi);
        _mm512_inserti64x4::<1>(_mm512_castsi256_si512(pair(a, b)), pair(c, d))
    };
    let cols = W.div_ceil(8);
    let src = &src[..(H - 1) * ss + W];
    let groups: [_; G] = splot_core::simd::lanes_from_fn(
        #[inline(always)]
        |i| {
            let y = i / cols * 4;
            let row = |r: usize| {
                let p = &src[r * ss + i % cols * 8..];
                if W == 4 {
                    _mm_set1_epi32(i32::from_le_bytes(p.as_chunks().0[0]))
                } else {
                    _mm_set1_epi64x(i64::from_le_bytes(p.as_chunks().0[0]))
                }
            };
            join(row(y), row(y + 1), row(y + 2), row(y + 3))
        },
    );
    let last = out.len() - need;
    let mut x = 0;
    loop {
        let rows = &refs[x..][..(H - 1) * rs + cols * 8 + 8];
        let dst = &mut out[x..][..need];
        let mut sums = [_mm512_setzero_si512(); 2];
        let mut end = _mm512_setzero_si512();
        let refs4: [_; G] = splot_core::simd::lanes_from_fn(
            #[inline(always)]
            |i| {
                let y = i / cols * 4;
                let row = |r: usize| load_u8x16(&rows[r * rs + i % cols * 8..].as_chunks().0[0]);
                join(row(y), row(y + 1), row(y + 2), row(y + 3))
            },
        );
        for (a, b) in groups.into_iter().zip(refs4) {
            let lo = _mm512_dbsad_epu8::<0x94>(_mm512_shuffle_epi32::<0>(a), b);
            if W == 4 {
                let hi = _mm512_dbsad_epu8::<0xfe>(a, b);
                sums[0] = _mm512_add_epi16(sums[0], lo);
                sums[1] = _mm512_add_epi16(sums[1], hi);
            } else {
                let hi = _mm512_dbsad_epu8::<0xe9>(_mm512_shuffle_epi32::<0x55>(a), b);
                sums[0] = _mm512_add_epi16(sums[0], _mm512_add_epi16(lo, hi));
                if x == last {
                    end = _mm512_add_epi32(end, _mm512_sad_epu8(a, b));
                }
            }
        }
        let head = offset_costs(sums[0]);
        store_u32x8(&mut dst.as_chunks_mut().0[0], head);
        if W == 4 {
            let tail = _mm256_alignr_epi32::<5>(offset_costs(sums[1]), head);
            store_u32x8(&mut dst[5..].as_chunks_mut().0[0], tail);
        } else if x == last {
            let q = _mm256_add_epi32(
                _mm512_castsi512_si256(end),
                _mm512_extracti64x4_epi64::<1>(end),
            );
            let p = _mm_add_epi32(_mm256_castsi256_si128(q), _mm256_extracti128_si256::<1>(q));
            let tail = _mm_extract_epi32::<2>(p) as u32;
            dst[8] = tail;
        }
        if x == last {
            return true;
        }
        x = (x + if W == 4 { 13 } else { 8 }).min(last);
    }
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
    if cols < 4
        || out.is_empty()
        || !out.len().is_multiple_of(cols * 4)
        || src_stride > u32::MAX as usize
        || ref_stride > u32::MAX as usize
    {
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

    if cols == 8 {
        for (y, dst) in out.as_chunks_mut::<32>().0.iter_mut().enumerate() {
            grid_sads::<8>((src, src_stride), (refs, ref_stride), y, dst);
        }
    } else {
        for (y, dst) in out.chunks_exact_mut(cols * 4).enumerate() {
            for col in (0..cols).step_by(4) {
                let x = col.min(cols - 4);
                grid_sads::<4>(
                    (&src[8 * x..], src_stride),
                    (&refs[8 * x..], ref_stride),
                    y,
                    &mut dst[4 * x..],
                );
            }
        }
    }
    true
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn grid_sads<const GROUP: usize>(
    (src, src_stride): (&[u8], usize),
    (refs, ref_stride): (&[u8], usize),
    y: usize,
    dst: &mut [u32],
) {
    use core::arch::x86_64::*;
    let src = &src[(8 * y) * src_stride..][..7 * src_stride + GROUP * 8];
    let refs = &refs[(8 * y) * ref_stride..][..7 * ref_stride + GROUP * 8 + 3];
    let order =
        crate::avx512_v4::load_i32x16(&[0, 16, 8, 24, 2, 18, 10, 26, 4, 20, 12, 28, 6, 22, 14, 30]);
    let mut sums = [_mm512_setzero_si512(); 4];
    for dy in 0..8 {
        let load = |row: &[u8]| {
            if GROUP == 8 {
                crate::avx512_v4::load_u8x64(&row.as_chunks().0[0])
            } else {
                _mm512_zextsi256_si512(crate::avx512_v4::load_u8x32(&row.as_chunks().0[0]))
            }
        };
        let a = load(&src[dy * src_stride..]);
        let row = &refs[dy * ref_stride..][..GROUP * 8 + 3];
        for (i, sum) in sums.iter_mut().enumerate() {
            let b = load(&row[i..]);
            *sum = _mm512_add_epi32(*sum, _mm512_sad_epu8(a, b));
        }
    }
    let ac = _mm512_permutex2var_epi32(sums[0], order, sums[2]);
    let bd = _mm512_permutex2var_epi32(sums[1], order, sums[3]);
    let (blocks, _) = dst.as_chunks_mut::<16>();
    crate::avx512_v4::store_u32x16(&mut blocks[0], _mm512_unpacklo_epi32(ac, bd));
    if GROUP == 8 {
        crate::avx512_v4::store_u32x16(&mut blocks[1], _mm512_unpackhi_epi32(ac, bd));
    }
}
