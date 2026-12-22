// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Pure-L1 `x86-64-v4` AVX-512 encoder distortion kernels (`satd`, `sad`, `residual`, `sad_row`),
//! all `zmul = 0` so Skylake-SP stays at full AVX2 turbo frequency.

use splot_core::simd::SimdBackend;

/// 4-tile 8x8 Hadamard SATD using pure L1 ZMM ops (`zmul = 0`) for 8/10-bit blocks
/// (`width >= 32`, `width % 32 == 0`, `height % 8 == 0`); returns `None` if unsupported shape,
/// V4 disabled, or any sample exceeds 1023.
#[inline]
pub fn satd_8x8_block_v4(
    backend: Option<SimdBackend>,
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    width: usize,
    height: usize,
) -> Option<u64> {
    #[cfg(target_arch = "x86_64")]
    if width >= 32
        && width.is_multiple_of(32)
        && height > 0
        && height.is_multiple_of(8)
        && src_stride >= width
        && pred_stride >= width
        && let Some(v4) = backend.and_then(SimdBackend::avx512_v4)
    {
        return crate::avx512_v4::encode_satd_8x8_block(
            v4,
            src,
            src_stride,
            pred,
            pred_stride,
            width,
            height,
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (backend, src, src_stride, pred, pred_stride, width, height);
    None
}

/// 32-sample ZMM SAD (`zmul = 0`) for strided `u16` blocks (exact for all `u16` values).
#[inline]
pub fn sad_u16_v4(
    backend: Option<SimdBackend>,
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    width: usize,
    height: usize,
) -> Option<u32> {
    #[cfg(target_arch = "x86_64")]
    if ((width >= 32 && width.is_multiple_of(32)) || (width == 16 && height >= 4))
        && src_stride >= width
        && pred_stride >= width
        && let Some(v4) = backend.and_then(SimdBackend::avx512_v4)
    {
        return crate::avx512_v4::encode_sad_u16(
            v4,
            src,
            src_stride,
            pred,
            pred_stride,
            width,
            height,
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (backend, src, src_stride, pred, pred_stride, width, height);
    None
}

/// 16-sample ZMM `u16 -> i32` residual (`src - pred`, `zmul = 0`) for strided blocks (`width >= 32`).
#[inline]
pub fn residual_u16_v4(
    backend: Option<SimdBackend>,
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: (usize, usize),
    out: &mut [i32],
) -> bool {
    let (width, height) = dims;
    #[cfg(target_arch = "x86_64")]
    if width >= 32
        && width.is_multiple_of(32)
        && height > 0
        && src_stride >= width
        && pred_stride >= width
        && out.len() >= width * height
        && let Some(v4) = backend.and_then(SimdBackend::avx512_v4)
    {
        return crate::avx512_v4::encode_residual_u16(
            v4,
            src,
            src_stride,
            pred,
            pred_stride,
            width,
            height,
            out,
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (
        backend,
        src,
        src_stride,
        pred,
        pred_stride,
        width,
        height,
        out,
    );
    false
}

/// 16-candidate-per-ZMM SAD (`zmul = 0`) for 4-wide candidate rows (`candidates >= 16`).
#[inline]
pub fn sad_row_candidates_v4(
    backend: Option<SimdBackend>,
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    height: usize,
    out: &mut [u32],
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if out.len() >= 16
        && height > 0
        && src_stride >= 4
        && pred_stride >= out.len() + 3
        && let Some(v4) = backend.and_then(SimdBackend::avx512_v4)
    {
        return crate::avx512_v4::encode_sad_row_candidates(
            v4,
            src,
            src_stride,
            pred,
            pred_stride,
            height,
            out,
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (backend, src, src_stride, pred, pred_stride, height, out);
    false
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn hadamard_quad_v4(
    mut v: [core::arch::x86_64::__m512i; 8],
    mask16: core::arch::x86_64::__m512i,
) -> core::arch::x86_64::__m512i {
    use core::arch::x86_64::*;
    let mut k = 0;
    while k < 8 {
        let (x, y) = (v[k], v[k + 1]);
        v[k] = _mm512_add_epi16(x, y);
        v[k + 1] = _mm512_sub_epi16(x, y);
        k += 2;
    }
    let mut base = 0;
    while base < 8 {
        for j in 0..2 {
            let (x, y) = (v[base + j], v[base + j + 2]);
            v[base + j] = _mm512_add_epi16(x, y);
            v[base + j + 2] = _mm512_sub_epi16(x, y);
        }
        base += 4;
    }
    for j in 0..4 {
        let (x, y) = (v[j], v[j + 4]);
        v[j] = _mm512_add_epi16(x, y);
        v[j + 4] = _mm512_sub_epi16(x, y);
    }
    let t0 = _mm512_unpacklo_epi16(v[0], v[1]);
    let t1 = _mm512_unpackhi_epi16(v[0], v[1]);
    let t2 = _mm512_unpacklo_epi16(v[2], v[3]);
    let t3 = _mm512_unpackhi_epi16(v[2], v[3]);
    let t4 = _mm512_unpacklo_epi16(v[4], v[5]);
    let t5 = _mm512_unpackhi_epi16(v[4], v[5]);
    let t6 = _mm512_unpacklo_epi16(v[6], v[7]);
    let t7 = _mm512_unpackhi_epi16(v[6], v[7]);

    let s0 = _mm512_unpacklo_epi32(t0, t2);
    let s1 = _mm512_unpackhi_epi32(t0, t2);
    let s2 = _mm512_unpacklo_epi32(t1, t3);
    let s3 = _mm512_unpackhi_epi32(t1, t3);
    let s4 = _mm512_unpacklo_epi32(t4, t6);
    let s5 = _mm512_unpackhi_epi32(t4, t6);
    let s6 = _mm512_unpacklo_epi32(t5, t7);
    let s7 = _mm512_unpackhi_epi32(t5, t7);

    v[0] = _mm512_unpacklo_epi64(s0, s4);
    v[1] = _mm512_unpackhi_epi64(s0, s4);
    v[2] = _mm512_unpacklo_epi64(s1, s5);
    v[3] = _mm512_unpackhi_epi64(s1, s5);
    v[4] = _mm512_unpacklo_epi64(s2, s6);
    v[5] = _mm512_unpackhi_epi64(s2, s6);
    v[6] = _mm512_unpacklo_epi64(s3, s7);
    v[7] = _mm512_unpackhi_epi64(s3, s7);

    let mut k2 = 0;
    while k2 < 8 {
        let (x, y) = (v[k2], v[k2 + 1]);
        v[k2] = _mm512_add_epi16(x, y);
        v[k2 + 1] = _mm512_sub_epi16(x, y);
        k2 += 2;
    }
    let mut base2 = 0;
    while base2 < 8 {
        for j in 0..2 {
            let (x, y) = (v[base2 + j], v[base2 + j + 2]);
            v[base2 + j] = _mm512_add_epi16(x, y);
            v[base2 + j + 2] = _mm512_sub_epi16(x, y);
        }
        base2 += 4;
    }
    let m0 = _mm512_max_epi16(_mm512_abs_epi16(v[0]), _mm512_abs_epi16(v[4]));
    let m1 = _mm512_max_epi16(_mm512_abs_epi16(v[1]), _mm512_abs_epi16(v[5]));
    let m2 = _mm512_max_epi16(_mm512_abs_epi16(v[2]), _mm512_abs_epi16(v[6]));
    let m3 = _mm512_max_epi16(_mm512_abs_epi16(v[3]), _mm512_abs_epi16(v[7]));
    let s01 = _mm512_add_epi16(m0, m1);
    let s23 = _mm512_add_epi16(m2, m3);
    let sum01 = _mm512_add_epi32(_mm512_and_si512(s01, mask16), _mm512_srli_epi32::<16>(s01));
    let sum23 = _mm512_add_epi32(_mm512_and_si512(s23, mask16), _mm512_srli_epi32::<16>(s23));
    _mm512_add_epi32(sum01, sum23)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn satd_8x8_block_v4_impl(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    width: usize,
    height: usize,
) -> Option<u64> {
    use core::arch::x86_64::*;
    if height == 0
        || !height.is_multiple_of(8)
        || width < 32
        || !width.is_multiple_of(32)
        || src_stride < width
        || pred_stride < width
    {
        return None;
    }
    let req_s = (height - 1).checked_mul(src_stride)?.checked_add(width)?;
    let req_p = (height - 1).checked_mul(pred_stride)?.checked_add(width)?;
    let src = src.get(..req_s)?;
    let pred = pred.get(..req_p)?;
    let zero = _mm512_setzero_si512();
    let mask16 = _mm512_set1_epi32(0xffff);
    let mut or_bits = zero;
    let mut acc32 = zero;
    let mut row = 0;
    while row < height {
        let s0 = src
            .get(row * src_stride..row * src_stride + width)?
            .as_chunks::<32>()
            .0;
        let s1 = src
            .get((row + 1) * src_stride..(row + 1) * src_stride + width)?
            .as_chunks::<32>()
            .0;
        let s2 = src
            .get((row + 2) * src_stride..(row + 2) * src_stride + width)?
            .as_chunks::<32>()
            .0;
        let s3 = src
            .get((row + 3) * src_stride..(row + 3) * src_stride + width)?
            .as_chunks::<32>()
            .0;
        let s4 = src
            .get((row + 4) * src_stride..(row + 4) * src_stride + width)?
            .as_chunks::<32>()
            .0;
        let s5 = src
            .get((row + 5) * src_stride..(row + 5) * src_stride + width)?
            .as_chunks::<32>()
            .0;
        let s6 = src
            .get((row + 6) * src_stride..(row + 6) * src_stride + width)?
            .as_chunks::<32>()
            .0;
        let s7 = src
            .get((row + 7) * src_stride..(row + 7) * src_stride + width)?
            .as_chunks::<32>()
            .0;
        let p0 = pred
            .get(row * pred_stride..row * pred_stride + width)?
            .as_chunks::<32>()
            .0;
        let p1 = pred
            .get((row + 1) * pred_stride..(row + 1) * pred_stride + width)?
            .as_chunks::<32>()
            .0;
        let p2 = pred
            .get((row + 2) * pred_stride..(row + 2) * pred_stride + width)?
            .as_chunks::<32>()
            .0;
        let p3 = pred
            .get((row + 3) * pred_stride..(row + 3) * pred_stride + width)?
            .as_chunks::<32>()
            .0;
        let p4 = pred
            .get((row + 4) * pred_stride..(row + 4) * pred_stride + width)?
            .as_chunks::<32>()
            .0;
        let p5 = pred
            .get((row + 5) * pred_stride..(row + 5) * pred_stride + width)?
            .as_chunks::<32>()
            .0;
        let p6 = pred
            .get((row + 6) * pred_stride..(row + 6) * pred_stride + width)?
            .as_chunks::<32>()
            .0;
        let p7 = pred
            .get((row + 7) * pred_stride..(row + 7) * pred_stride + width)?
            .as_chunks::<32>()
            .0;
        let groups = s0
            .len()
            .min(s1.len())
            .min(s2.len())
            .min(s3.len())
            .min(s4.len())
            .min(s5.len())
            .min(s6.len())
            .min(s7.len())
            .min(p0.len())
            .min(p1.len())
            .min(p2.len())
            .min(p3.len())
            .min(p4.len())
            .min(p5.len())
            .min(p6.len())
            .min(p7.len());
        for c in 0..groups {
            let a0 = crate::avx512_v4::load_u16x32(&s0[c]);
            let b0 = crate::avx512_v4::load_u16x32(&p0[c]);
            let a1 = crate::avx512_v4::load_u16x32(&s1[c]);
            let b1 = crate::avx512_v4::load_u16x32(&p1[c]);
            let a2 = crate::avx512_v4::load_u16x32(&s2[c]);
            let b2 = crate::avx512_v4::load_u16x32(&p2[c]);
            let a3 = crate::avx512_v4::load_u16x32(&s3[c]);
            let b3 = crate::avx512_v4::load_u16x32(&p3[c]);
            let a4 = crate::avx512_v4::load_u16x32(&s4[c]);
            let b4 = crate::avx512_v4::load_u16x32(&p4[c]);
            let a5 = crate::avx512_v4::load_u16x32(&s5[c]);
            let b5 = crate::avx512_v4::load_u16x32(&p5[c]);
            let a6 = crate::avx512_v4::load_u16x32(&s6[c]);
            let b6 = crate::avx512_v4::load_u16x32(&p6[c]);
            let a7 = crate::avx512_v4::load_u16x32(&s7[c]);
            let b7 = crate::avx512_v4::load_u16x32(&p7[c]);
            let o01 = _mm512_or_si512(_mm512_or_si512(a0, b0), _mm512_or_si512(a1, b1));
            let o23 = _mm512_or_si512(_mm512_or_si512(a2, b2), _mm512_or_si512(a3, b3));
            let o45 = _mm512_or_si512(_mm512_or_si512(a4, b4), _mm512_or_si512(a5, b5));
            let o67 = _mm512_or_si512(_mm512_or_si512(a6, b6), _mm512_or_si512(a7, b7));
            or_bits = _mm512_or_si512(
                or_bits,
                _mm512_or_si512(_mm512_or_si512(o01, o23), _mm512_or_si512(o45, o67)),
            );
            let rows = [
                _mm512_sub_epi16(a0, b0),
                _mm512_sub_epi16(a1, b1),
                _mm512_sub_epi16(a2, b2),
                _mm512_sub_epi16(a3, b3),
                _mm512_sub_epi16(a4, b4),
                _mm512_sub_epi16(a5, b5),
                _mm512_sub_epi16(a6, b6),
                _mm512_sub_epi16(a7, b7),
            ];
            acc32 = _mm512_add_epi32(acc32, hadamard_quad_v4(rows, mask16));
        }
        row += 8;
    }
    if _mm512_test_epi16_mask(or_bits, _mm512_set1_epi16(!0x03ffu16 as i16)) != 0 {
        return None;
    }
    Some(2 * super::reduce_add_u32x16(acc32))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn sad_u16_v4_impl(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    width: usize,
    height: usize,
) -> Option<u32> {
    use core::arch::x86_64::*;
    if height == 0 || width == 0 || src_stride < width || pred_stride < width {
        return None;
    }
    let req_s = (height - 1).checked_mul(src_stride)?.checked_add(width)?;
    let req_p = (height - 1).checked_mul(pred_stride)?.checked_add(width)?;
    let src = src.get(..req_s)?;
    let pred = pred.get(..req_p)?;
    let mask16 = _mm512_set1_epi32(0xffff);
    let mut acc = _mm512_setzero_si512();
    if width == 32 {
        for y in 0..height {
            let a = crate::avx512_v4::load_u16x32(src.get(y * src_stride..)?.first_chunk::<32>()?);
            let b =
                crate::avx512_v4::load_u16x32(pred.get(y * pred_stride..)?.first_chunk::<32>()?);
            let diff = _mm512_sub_epi16(_mm512_max_epu16(a, b), _mm512_min_epu16(a, b));
            let lo = _mm512_and_si512(diff, mask16);
            let hi = _mm512_srli_epi32::<16>(diff);
            acc = _mm512_add_epi32(acc, _mm512_add_epi32(lo, hi));
        }
    } else if width.is_multiple_of(32) {
        for y in 0..height {
            let sbase = y * src_stride;
            let pbase = y * pred_stride;
            let (sc, _) = src.get(sbase..sbase + width)?.as_chunks::<32>();
            let (pc, _) = pred.get(pbase..pbase + width)?.as_chunks::<32>();
            let groups = sc.len().min(pc.len());
            for i in 0..groups {
                let a = crate::avx512_v4::load_u16x32(&sc[i]);
                let b = crate::avx512_v4::load_u16x32(&pc[i]);
                let diff = _mm512_sub_epi16(_mm512_max_epu16(a, b), _mm512_min_epu16(a, b));
                let lo = _mm512_and_si512(diff, mask16);
                let hi = _mm512_srli_epi32::<16>(diff);
                acc = _mm512_add_epi32(acc, _mm512_add_epi32(lo, hi));
            }
        }
    } else if width == 16 {
        let mut y = 0;
        while y + 2 <= height {
            let a0 = crate::avx512_v4::load_u16x16(src.get(y * src_stride..)?.first_chunk::<16>()?);
            let a1 = crate::avx512_v4::load_u16x16(
                src.get((y + 1) * src_stride..)?.first_chunk::<16>()?,
            );
            let b0 =
                crate::avx512_v4::load_u16x16(pred.get(y * pred_stride..)?.first_chunk::<16>()?);
            let b1 = crate::avx512_v4::load_u16x16(
                pred.get((y + 1) * pred_stride..)?.first_chunk::<16>()?,
            );
            let a = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(a0), a1);
            let b = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(b0), b1);
            let diff = _mm512_sub_epi16(_mm512_max_epu16(a, b), _mm512_min_epu16(a, b));
            let lo = _mm512_and_si512(diff, mask16);
            let hi = _mm512_srli_epi32::<16>(diff);
            acc = _mm512_add_epi32(acc, _mm512_add_epi32(lo, hi));
            y += 2;
        }
        if y < height {
            let a0 = crate::avx512_v4::load_u16x16(src.get(y * src_stride..)?.first_chunk::<16>()?);
            let b0 =
                crate::avx512_v4::load_u16x16(pred.get(y * pred_stride..)?.first_chunk::<16>()?);
            let a = _mm512_zextsi256_si512(a0);
            let b = _mm512_zextsi256_si512(b0);
            let diff = _mm512_sub_epi16(_mm512_max_epu16(a, b), _mm512_min_epu16(a, b));
            let lo = _mm512_and_si512(diff, mask16);
            let hi = _mm512_srli_epi32::<16>(diff);
            acc = _mm512_add_epi32(acc, _mm512_add_epi32(lo, hi));
        }
    } else {
        return None;
    }
    Some(super::reduce_add_u32x16(acc) as u32)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn residual_u16_v4_impl(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    width: usize,
    height: usize,
    out: &mut [i32],
) -> bool {
    use core::arch::x86_64::*;
    if height == 0
        || width < 16
        || !width.is_multiple_of(16)
        || src_stride < width
        || pred_stride < width
    {
        return false;
    }
    let (Some(total), Some(req_s), Some(req_p)) = (
        width.checked_mul(height),
        (height - 1)
            .checked_mul(src_stride)
            .and_then(|v| v.checked_add(width)),
        (height - 1)
            .checked_mul(pred_stride)
            .and_then(|v| v.checked_add(width)),
    ) else {
        return false;
    };
    let (Some(src), Some(pred), Some(out)) =
        (src.get(..req_s), pred.get(..req_p), out.get_mut(..total))
    else {
        return false;
    };
    for y in 0..height {
        let sbase = y * src_stride;
        let pbase = y * pred_stride;
        let obase = y * width;
        let (Some(sr), Some(pr), Some(or)) = (
            src.get(sbase..sbase + width),
            pred.get(pbase..pbase + width),
            out.get_mut(obase..obase + width),
        ) else {
            return false;
        };
        let (sc, _) = sr.as_chunks::<16>();
        let (pc, _) = pr.as_chunks::<16>();
        let (oc, _) = or.as_chunks_mut::<16>();
        let groups = sc.len().min(pc.len()).min(oc.len());
        for i in 0..groups {
            let va = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(&sc[i]));
            let vb = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(&pc[i]));
            crate::avx512_v4::store_i32x16(&mut oc[i], _mm512_sub_epi32(va, vb));
        }
    }
    true
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn sad_row_candidates_group16(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    height: usize,
    col: usize,
) -> Option<core::arch::x86_64::__m512i> {
    use core::arch::x86_64::*;
    let mut acc = _mm512_setzero_si512();
    for y in 0..height {
        let s4 = src.get(y * src_stride..)?.first_chunk::<4>()?;
        let p19 = pred.get(y * pred_stride + col..)?.first_chunk::<19>()?;
        let p0 = p19.first_chunk::<16>()?;
        let p1 = p19[1..].first_chunk::<16>()?;
        let p2 = p19[2..].first_chunk::<16>()?;
        let p3 = p19[3..].first_chunk::<16>()?;
        let sv0 = _mm512_set1_epi32(i32::from(s4[0]));
        let pv0 = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(p0));
        acc = _mm512_add_epi32(acc, _mm512_abs_epi32(_mm512_sub_epi32(sv0, pv0)));
        let sv1 = _mm512_set1_epi32(i32::from(s4[1]));
        let pv1 = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(p1));
        acc = _mm512_add_epi32(acc, _mm512_abs_epi32(_mm512_sub_epi32(sv1, pv1)));
        let sv2 = _mm512_set1_epi32(i32::from(s4[2]));
        let pv2 = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(p2));
        acc = _mm512_add_epi32(acc, _mm512_abs_epi32(_mm512_sub_epi32(sv2, pv2)));
        let sv3 = _mm512_set1_epi32(i32::from(s4[3]));
        let pv3 = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(p3));
        acc = _mm512_add_epi32(acc, _mm512_abs_epi32(_mm512_sub_epi32(sv3, pv3)));
    }
    Some(acc)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn sad_row_candidates_v4_impl(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    height: usize,
    out: &mut [u32],
) -> bool {
    let count = out.len();
    if count < 16 || height == 0 || src_stride < 4 || pred_stride < count + 3 {
        return false;
    }
    let (Some(req_s), Some(req_p)) = (
        (height - 1)
            .checked_mul(src_stride)
            .and_then(|v| v.checked_add(4)),
        (height - 1)
            .checked_mul(pred_stride)
            .and_then(|v| v.checked_add(count + 3)),
    ) else {
        return false;
    };
    let (Some(src), Some(pred)) = (src.get(..req_s), pred.get(..req_p)) else {
        return false;
    };
    let (oc, _) = out.as_chunks_mut::<16>();
    for i in 0..oc.len() {
        let Some(acc) =
            sad_row_candidates_group16(src, src_stride, pred, pred_stride, height, i * 16)
        else {
            return false;
        };
        crate::avx512_v4::store_u32x16(&mut oc[i], acc);
    }
    if !count.is_multiple_of(16) {
        let tail = count - 16;
        let (Some(acc), Some(dst)) = (
            sad_row_candidates_group16(src, src_stride, pred, pred_stride, height, tail),
            out.last_chunk_mut::<16>(),
        ) else {
            return false;
        };
        crate::avx512_v4::store_u32x16(dst, acc);
    }
    true
}
