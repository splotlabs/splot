// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Pure-L1 `x86-64-v4` AVX-512 encoder distortion kernels (`satd`, `residual`, `sad_row`),
//! all `zmul = 0` so Skylake-SP stays at full AVX2 turbo frequency.

use splot_core::simd::SimdBackend;

use crate::ReconSample;

/// 4-tile 8x8 Hadamard SATD using pure L1 ZMM ops (`zmul = 0`) for 8/10-bit blocks
/// (`width >= 32`, `width % 32 == 0`, `height % 8 == 0`); returns `None` for another shape or
/// with V4 disabled. The caller must ensure that no sample is above 1023: the lanes are 16-bit.
#[inline]
pub fn satd_8x8_block_v4<T: ReconSample>(
    backend: Option<SimdBackend>,
    src: &[T],
    src_stride: usize,
    pred: &[T],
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
        let size = (src_stride, pred_stride, width, height);
        if let (Some(src), Some(pred)) = (T::u8_slice(src), T::u8_slice(pred)) {
            return crate::avx512_v4::encode_satd_8x8_block_u8(v4, src, pred, size);
        }
        if let (Some(src), Some(pred)) = (T::u16_slice(src), T::u16_slice(pred)) {
            return crate::avx512_v4::encode_satd_8x8_block_u16(v4, src, pred, size);
        }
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
    let hadamard4 = |mut v: [__m512i; 8]| {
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
        v
    };
    v = hadamard4(v);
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

    v = hadamard4(v);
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
pub(crate) fn satd_8x8_block_v4_u8(
    src: &[u8],
    pred: &[u8],
    size: (usize, usize, usize, usize),
) -> Option<u64> {
    use core::arch::x86_64::_mm512_cvtepu8_epi16;
    satd_8x8_block(src, pred, size, |lanes| {
        _mm512_cvtepu8_epi16(crate::avx512_v4::load_u8x32(lanes))
    })
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn satd_8x8_block_v4_u16(
    src: &[u16],
    pred: &[u16],
    size: (usize, usize, usize, usize),
) -> Option<u64> {
    satd_8x8_block(src, pred, size, |lanes| {
        crate::avx512_v4::load_u16x32(lanes)
    })
}

/// SATD of 32-column groups whose samples `load` widens to 16-bit lanes.
#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn satd_8x8_block<T>(
    src: &[T],
    pred: &[T],
    (src_stride, pred_stride, width, height): (usize, usize, usize, usize),
    load: impl Fn(&[T; 32]) -> core::arch::x86_64::__m512i,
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
    let mask16 = _mm512_set1_epi32(0xffff);
    let mut acc32 = _mm512_setzero_si512();
    for row in (0..height).step_by(8) {
        for col in (0..width).step_by(32) {
            let mut rows = [_mm512_setzero_si512(); 8];
            for (y, diff) in rows.iter_mut().enumerate() {
                let a = src.get((row + y) * src_stride + col..)?.first_chunk()?;
                let b = pred.get((row + y) * pred_stride + col..)?.first_chunk()?;
                *diff = _mm512_sub_epi16(load(a), load(b));
            }
            acc32 = _mm512_add_epi32(acc32, hadamard_quad_v4(rows, mask16));
        }
    }
    Some(2 * super::reduce_add_u32x16(acc32))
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
        for (&pixel, window) in s4.iter().zip(p19.array_windows::<16>()) {
            let sv = _mm512_set1_epi32(i32::from(pixel));
            let pv = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(window));
            acc = _mm512_add_epi32(acc, _mm512_abs_epi32(_mm512_sub_epi32(sv, pv)));
        }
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
