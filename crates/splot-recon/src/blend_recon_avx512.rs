// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `x86-64-v4` AVX-512 kernels for mask blending, interintra/BAWP, and residual reconstruction.

use core::arch::x86_64::*;

use crate::avx512_v4::{
    load_i16x32, load_i32x16, load_u8x16, load_u8x32, load_u8x64, load_u16x16, load_u16x32,
    store_u8x16, store_u8x32, store_u8x64, store_u16x16, store_u16x32,
};

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn blend32_u8(p1: __m512i, diff: __m512i, m: __m512i) -> __m256i {
    let c64 = _mm512_set1_epi16(64);
    let c512 = _mm512_set1_epi32(512);
    let zero = _mm512_setzero_si512();
    let dp_lo = _mm512_unpacklo_epi16(diff, p1);
    let dp_hi = _mm512_unpackhi_epi16(diff, p1);
    let m64_lo = _mm512_unpacklo_epi16(m, c64);
    let m64_hi = _mm512_unpackhi_epi16(m, c64);
    let lo = _mm512_srai_epi32::<10>(_mm512_add_epi32(_mm512_madd_epi16(dp_lo, m64_lo), c512));
    let hi = _mm512_srai_epi32::<10>(_mm512_add_epi32(_mm512_madd_epi16(dp_hi, m64_hi), c512));
    let packed = _mm512_packs_epi32(lo, hi);
    _mm512_cvtusepi16_epi8(_mm512_max_epi16(packed, zero))
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn blend_mask_u8_v4(
    output: &mut [u8],
    stride: usize,
    preds: [&[i16]; 2],
    mask: &[u8],
    (w, h): (usize, usize),
) -> bool {
    let len = w.wrapping_mul(h);
    if w < 32
        || h == 0
        || stride < w
        || preds[0].len() < len
        || preds[1].len() < len
        || mask.len() < len
        || output.len() < (h - 1) * stride + w
    {
        return false;
    }
    let (p0_all, p1_all) = (&preds[0][..len], &preds[1][..len]);
    let mask_all = &mask[..len];
    for row in 0..h {
        let row_off = row * w;
        let out_off = row * stride;
        let mut col = 0;
        while col < w {
            let c = col.min(w - 32);
            if let (Some(a), Some(b), Some(m), Some(dst)) = (
                p0_all
                    .get(row_off + c..)
                    .and_then(<[i16]>::first_chunk::<32>),
                p1_all
                    .get(row_off + c..)
                    .and_then(<[i16]>::first_chunk::<32>),
                mask_all
                    .get(row_off + c..)
                    .and_then(<[u8]>::first_chunk::<32>),
                output
                    .get_mut(out_off + c..)
                    .and_then(<[u8]>::first_chunk_mut::<32>),
            ) {
                let p0 = load_i16x32(a);
                let p1 = load_i16x32(b);
                let mv = _mm512_cvtepu8_epi16(load_u8x32(m));
                store_u8x32(dst, blend32_u8(p1, _mm512_sub_epi16(p0, p1), mv));
            }
            col += 32;
        }
    }
    true
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn diff_weight32_i16(diff: __m512i, flip: __m512i) -> __m512i {
    let abs_d = _mm512_abs_epi16(diff);
    let w = _mm512_min_epi16(
        _mm512_add_epi16(
            _mm512_srai_epi16::<8>(_mm512_add_epi16(abs_d, _mm512_set1_epi16(8))),
            _mm512_set1_epi16(38),
        ),
        _mm512_set1_epi16(64),
    );
    _mm512_abs_epi16(_mm512_sub_epi16(flip, w))
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn blend_diff_weighted_u8_v4(
    output: &mut [u8],
    stride: usize,
    preds: [&[i16]; 2],
    (w, h): (usize, usize),
    inverse: bool,
    chroma: Option<(&mut [u8], usize, (u32, u32))>,
) -> bool {
    let len = w.wrapping_mul(h);
    if w < 32
        || !w.is_multiple_of(32)
        || h == 0
        || stride < w
        || preds[0].len() < len
        || preds[1].len() < len
        || output.len() < (h - 1) * stride + w
    {
        return false;
    }
    let flip = _mm512_set1_epi16(if inverse { 64 } else { 0 });
    let (p0_all, p1_all) = (&preds[0][..len], &preds[1][..len]);
    let ones16 = _mm512_set1_epi16(1);
    let one32 = _mm512_set1_epi32(1);
    let two32 = _mm512_set1_epi32(2);
    match chroma {
        None => {
            for row in 0..h {
                let (r_off, o_off) = (row * w, row * stride);
                for c in (0..w).step_by(32) {
                    if let (Some(a), Some(b), Some(dst)) = (
                        p0_all.get(r_off + c..).and_then(<[i16]>::first_chunk::<32>),
                        p1_all.get(r_off + c..).and_then(<[i16]>::first_chunk::<32>),
                        output
                            .get_mut(o_off + c..)
                            .and_then(<[u8]>::first_chunk_mut::<32>),
                    ) {
                        let p0 = load_i16x32(a);
                        let p1 = load_i16x32(b);
                        let diff = _mm512_sub_epi16(p0, p1);
                        let m = diff_weight32_i16(diff, flip);
                        store_u8x32(dst, blend32_u8(p1, diff, m));
                    }
                }
            }
            true
        }
        Some((cm, cs, (0, 0))) => {
            if cs < w || cm.len() < (h - 1) * cs + w {
                return false;
            }
            for row in 0..h {
                let (r_off, o_off, m_off) = (row * w, row * stride, row * cs);
                for c in (0..w).step_by(32) {
                    if let (Some(a), Some(b), Some(dst), Some(ms)) = (
                        p0_all.get(r_off + c..).and_then(<[i16]>::first_chunk::<32>),
                        p1_all.get(r_off + c..).and_then(<[i16]>::first_chunk::<32>),
                        output
                            .get_mut(o_off + c..)
                            .and_then(<[u8]>::first_chunk_mut::<32>),
                        cm.get_mut(m_off + c..)
                            .and_then(<[u8]>::first_chunk_mut::<32>),
                    ) {
                        let p0 = load_i16x32(a);
                        let p1 = load_i16x32(b);
                        let diff = _mm512_sub_epi16(p0, p1);
                        let m = diff_weight32_i16(diff, flip);
                        store_u8x32(dst, blend32_u8(p1, diff, m));
                        store_u8x32(ms, _mm512_cvtepi16_epi8(m));
                    }
                }
            }
            true
        }
        Some((cm, cs, (1, 0))) => {
            let cw = w >> 1;
            if cs < cw || cm.len() < (h - 1) * cs + cw {
                return false;
            }
            for row in 0..h {
                let (r_off, o_off, m_off) = (row * w, row * stride, row * cs);
                for c in (0..w).step_by(32) {
                    if let (Some(a), Some(b), Some(dst), Some(ms)) = (
                        p0_all.get(r_off + c..).and_then(<[i16]>::first_chunk::<32>),
                        p1_all.get(r_off + c..).and_then(<[i16]>::first_chunk::<32>),
                        output
                            .get_mut(o_off + c..)
                            .and_then(<[u8]>::first_chunk_mut::<32>),
                        cm.get_mut(m_off + (c >> 1)..)
                            .and_then(<[u8]>::first_chunk_mut::<16>),
                    ) {
                        let p0 = load_i16x32(a);
                        let p1 = load_i16x32(b);
                        let diff = _mm512_sub_epi16(p0, p1);
                        let m = diff_weight32_i16(diff, flip);
                        store_u8x32(dst, blend32_u8(p1, diff, m));
                        let sums = _mm512_srai_epi32::<1>(_mm512_add_epi32(
                            _mm512_madd_epi16(m, ones16),
                            one32,
                        ));
                        store_u8x16(ms, _mm512_cvtepi32_epi8(sums));
                    }
                }
            }
            true
        }
        Some((cm, cs, (1, 1))) => {
            let (cw, ch) = (w >> 1, h >> 1);
            if !h.is_multiple_of(2) || ch == 0 || cs < cw || cm.len() < (ch - 1) * cs + cw {
                return false;
            }
            for crow in 0..ch {
                let r0 = 2 * crow;
                let r1 = r0 + 1;
                let m_off = crow * cs;
                for c in (0..w).step_by(32) {
                    let (Some(a0), Some(b0), Some(a1), Some(b1)) = (
                        p0_all
                            .get(r0 * w + c..)
                            .and_then(<[i16]>::first_chunk::<32>),
                        p1_all
                            .get(r0 * w + c..)
                            .and_then(<[i16]>::first_chunk::<32>),
                        p0_all
                            .get(r1 * w + c..)
                            .and_then(<[i16]>::first_chunk::<32>),
                        p1_all
                            .get(r1 * w + c..)
                            .and_then(<[i16]>::first_chunk::<32>),
                    ) else {
                        continue;
                    };
                    let (p00, p10) = (load_i16x32(a0), load_i16x32(b0));
                    let (p01, p11) = (load_i16x32(a1), load_i16x32(b1));
                    let d0 = _mm512_sub_epi16(p00, p10);
                    let d1 = _mm512_sub_epi16(p01, p11);
                    let m0 = diff_weight32_i16(d0, flip);
                    let m1 = diff_weight32_i16(d1, flip);
                    if let Some(dst) = output
                        .get_mut(r0 * stride + c..)
                        .and_then(<[u8]>::first_chunk_mut::<32>)
                    {
                        store_u8x32(dst, blend32_u8(p10, d0, m0));
                    }
                    if let Some(dst) = output
                        .get_mut(r1 * stride + c..)
                        .and_then(<[u8]>::first_chunk_mut::<32>)
                    {
                        store_u8x32(dst, blend32_u8(p11, d1, m1));
                    }
                    if let Some(ms) = cm
                        .get_mut(m_off + (c >> 1)..)
                        .and_then(<[u8]>::first_chunk_mut::<16>)
                    {
                        let s0 = _mm512_madd_epi16(m0, ones16);
                        let s1 = _mm512_madd_epi16(m1, ones16);
                        let avg = _mm512_srai_epi32::<2>(_mm512_add_epi32(
                            _mm512_add_epi32(s0, s1),
                            two32,
                        ));
                        store_u8x16(ms, _mm512_cvtepi32_epi8(avg));
                    }
                }
            }
            true
        }
        _ => false,
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn wide_blend16_u16(p0: __m512i, p1: __m512i, m: __m512i, max: __m512i) -> __m256i {
    let diff = _mm512_sub_epi32(p0, p1);
    let prod = _mm512_mullo_epi32(m, diff);
    let sum = _mm512_add_epi32(
        _mm512_add_epi32(_mm512_slli_epi32::<6>(p1), prod),
        _mm512_set1_epi32(512),
    );
    let shifted = _mm512_srai_epi32::<10>(sum);
    let clamped = _mm512_min_epi32(_mm512_max_epi32(shifted, _mm512_setzero_si512()), max);
    _mm512_cvtepi32_epi16(clamped)
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn blend_mask_wide_u16_v4(
    output: &mut [u16],
    stride: usize,
    preds: [&[i32]; 2],
    mask: &[u8],
    (w, h): (usize, usize),
    max: i32,
) -> bool {
    let len = w.wrapping_mul(h);
    if w < 16
        || h == 0
        || stride < w
        || preds[0].len() < len
        || preds[1].len() < len
        || mask.len() < len
        || output.len() < (h - 1) * stride + w
    {
        return false;
    }
    let max_v = _mm512_set1_epi32(max);
    let (p0_all, p1_all) = (&preds[0][..len], &preds[1][..len]);
    let mask_all = &mask[..len];
    for row in 0..h {
        let (r_off, o_off) = (row * w, row * stride);
        let mut col = 0;
        while col < w {
            let c = col.min(w - 16);
            if let (Some(a), Some(b), Some(m), Some(dst)) = (
                p0_all.get(r_off + c..).and_then(<[i32]>::first_chunk::<16>),
                p1_all.get(r_off + c..).and_then(<[i32]>::first_chunk::<16>),
                mask_all
                    .get(r_off + c..)
                    .and_then(<[u8]>::first_chunk::<16>),
                output
                    .get_mut(o_off + c..)
                    .and_then(<[u16]>::first_chunk_mut::<16>),
            ) {
                let p0 = load_i32x16(a);
                let p1 = load_i32x16(b);
                let mv = _mm512_cvtepu8_epi32(load_u8x16(m));
                store_u16x16(dst, wide_blend16_u16(p0, p1, mv, max_v));
            }
            col += 16;
        }
    }
    true
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn wide_weight16_i32(
    p0: __m512i,
    p1: __m512i,
    flip: __m512i,
    rnd: __m512i,
    shift: __m128i,
) -> __m512i {
    let abs_d = _mm512_abs_epi32(_mm512_sub_epi32(p0, p1));
    let w = _mm512_min_epi32(
        _mm512_add_epi32(
            _mm512_sra_epi32(_mm512_add_epi32(abs_d, rnd), shift),
            _mm512_set1_epi32(38),
        ),
        _mm512_set1_epi32(64),
    );
    _mm512_abs_epi32(_mm512_sub_epi32(flip, w))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn store_u8x8_from_i32x8(dst: &mut [u8; 8], v: __m256i) {
    let bytes = _mm256_cvtepi32_epi8(v);
    *dst = _mm_cvtsi128_si64(bytes).to_le_bytes();
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn blend_diff_weighted_wide_u16_v4(
    output: &mut [u16],
    stride: usize,
    preds: [&[i32]; 2],
    (w, h): (usize, usize),
    (inverse, max, (round, shift)): (bool, i32, (i32, u32)),
    chroma: Option<(&mut [u8], usize, (u32, u32))>,
) -> bool {
    let len = w.wrapping_mul(h);
    if w < 16
        || !w.is_multiple_of(16)
        || h == 0
        || stride < w
        || preds[0].len() < len
        || preds[1].len() < len
        || output.len() < (h - 1) * stride + w
    {
        return false;
    }
    let flip = _mm512_set1_epi32(if inverse { 64 } else { 0 });
    let max_v = _mm512_set1_epi32(max);
    let rnd_v = _mm512_set1_epi32(round);
    let shift_v = _mm_cvtsi32_si128(shift as i32);
    let ones16 = _mm256_set1_epi16(1);
    let one32 = _mm256_set1_epi32(1);
    let two32 = _mm256_set1_epi32(2);
    let (p0_all, p1_all) = (&preds[0][..len], &preds[1][..len]);
    match chroma {
        None => {
            for row in 0..h {
                let (r_off, o_off) = (row * w, row * stride);
                for c in (0..w).step_by(16) {
                    if let (Some(a), Some(b), Some(dst)) = (
                        p0_all.get(r_off + c..).and_then(<[i32]>::first_chunk::<16>),
                        p1_all.get(r_off + c..).and_then(<[i32]>::first_chunk::<16>),
                        output
                            .get_mut(o_off + c..)
                            .and_then(<[u16]>::first_chunk_mut::<16>),
                    ) {
                        let (p0, p1) = (load_i32x16(a), load_i32x16(b));
                        let m = wide_weight16_i32(p0, p1, flip, rnd_v, shift_v);
                        store_u16x16(dst, wide_blend16_u16(p0, p1, m, max_v));
                    }
                }
            }
            true
        }
        Some((cm, cs, (0, 0))) => {
            if cs < w || cm.len() < (h - 1) * cs + w {
                return false;
            }
            for row in 0..h {
                let (r_off, o_off, m_off) = (row * w, row * stride, row * cs);
                for c in (0..w).step_by(16) {
                    if let (Some(a), Some(b), Some(dst), Some(ms)) = (
                        p0_all.get(r_off + c..).and_then(<[i32]>::first_chunk::<16>),
                        p1_all.get(r_off + c..).and_then(<[i32]>::first_chunk::<16>),
                        output
                            .get_mut(o_off + c..)
                            .and_then(<[u16]>::first_chunk_mut::<16>),
                        cm.get_mut(m_off + c..)
                            .and_then(<[u8]>::first_chunk_mut::<16>),
                    ) {
                        let (p0, p1) = (load_i32x16(a), load_i32x16(b));
                        let m = wide_weight16_i32(p0, p1, flip, rnd_v, shift_v);
                        store_u16x16(dst, wide_blend16_u16(p0, p1, m, max_v));
                        store_u8x16(ms, _mm512_cvtepi32_epi8(m));
                    }
                }
            }
            true
        }
        Some((cm, cs, (1, 0))) => {
            let cw = w >> 1;
            if cs < cw || cm.len() < (h - 1) * cs + cw {
                return false;
            }
            for row in 0..h {
                let (r_off, o_off, m_off) = (row * w, row * stride, row * cs);
                for c in (0..w).step_by(16) {
                    if let (Some(a), Some(b), Some(dst), Some(ms)) = (
                        p0_all.get(r_off + c..).and_then(<[i32]>::first_chunk::<16>),
                        p1_all.get(r_off + c..).and_then(<[i32]>::first_chunk::<16>),
                        output
                            .get_mut(o_off + c..)
                            .and_then(<[u16]>::first_chunk_mut::<16>),
                        cm.get_mut(m_off + (c >> 1)..)
                            .and_then(<[u8]>::first_chunk_mut::<8>),
                    ) {
                        let (p0, p1) = (load_i32x16(a), load_i32x16(b));
                        let m = wide_weight16_i32(p0, p1, flip, rnd_v, shift_v);
                        store_u16x16(dst, wide_blend16_u16(p0, p1, m, max_v));
                        let m16 = _mm512_cvtepi32_epi16(m);
                        let avg = _mm256_srai_epi32::<1>(_mm256_add_epi32(
                            _mm256_madd_epi16(m16, ones16),
                            one32,
                        ));
                        store_u8x8_from_i32x8(ms, avg);
                    }
                }
            }
            true
        }
        Some((cm, cs, (1, 1))) => {
            let (cw, ch) = (w >> 1, h >> 1);
            if !h.is_multiple_of(2) || ch == 0 || cs < cw || cm.len() < (ch - 1) * cs + cw {
                return false;
            }
            for crow in 0..ch {
                let (r0, r1, m_off) = (2 * crow, 2 * crow + 1, crow * cs);
                for c in (0..w).step_by(16) {
                    let (Some(a0), Some(b0), Some(a1), Some(b1)) = (
                        p0_all
                            .get(r0 * w + c..)
                            .and_then(<[i32]>::first_chunk::<16>),
                        p1_all
                            .get(r0 * w + c..)
                            .and_then(<[i32]>::first_chunk::<16>),
                        p0_all
                            .get(r1 * w + c..)
                            .and_then(<[i32]>::first_chunk::<16>),
                        p1_all
                            .get(r1 * w + c..)
                            .and_then(<[i32]>::first_chunk::<16>),
                    ) else {
                        continue;
                    };
                    let (p00, p10) = (load_i32x16(a0), load_i32x16(b0));
                    let (p01, p11) = (load_i32x16(a1), load_i32x16(b1));
                    let m0 = wide_weight16_i32(p00, p10, flip, rnd_v, shift_v);
                    let m1 = wide_weight16_i32(p01, p11, flip, rnd_v, shift_v);
                    if let Some(dst) = output
                        .get_mut(r0 * stride + c..)
                        .and_then(<[u16]>::first_chunk_mut::<16>)
                    {
                        store_u16x16(dst, wide_blend16_u16(p00, p10, m0, max_v));
                    }
                    if let Some(dst) = output
                        .get_mut(r1 * stride + c..)
                        .and_then(<[u16]>::first_chunk_mut::<16>)
                    {
                        store_u16x16(dst, wide_blend16_u16(p01, p11, m1, max_v));
                    }
                    if let Some(ms) = cm
                        .get_mut(m_off + (c >> 1)..)
                        .and_then(<[u8]>::first_chunk_mut::<8>)
                    {
                        let s0 = _mm256_madd_epi16(_mm512_cvtepi32_epi16(m0), ones16);
                        let s1 = _mm256_madd_epi16(_mm512_cvtepi32_epi16(m1), ones16);
                        let avg = _mm256_srai_epi32::<2>(_mm256_add_epi32(
                            _mm256_add_epi32(s0, s1),
                            two32,
                        ));
                        store_u8x8_from_i32x8(ms, avg);
                    }
                }
            }
            true
        }
        _ => false,
    }
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn subsample_mask_v4(
    luma: &[u8],
    stride: usize,
    mask: &mut [u8],
    w: usize,
    sub_y: u32,
) -> bool {
    if w < 32 || !w.is_multiple_of(32) || stride < 2 * w {
        return false;
    }
    let rows = mask.len() / w;
    if rows == 0 {
        return true;
    }
    let last_luma = ((rows - 1) << sub_y) + sub_y as usize;
    if luma.len() < last_luma * stride + 2 * w {
        return false;
    }
    let ones = _mm512_set1_epi8(1);
    let two = _mm512_set1_epi16(2);
    for y in 0..rows {
        let up = (y << sub_y) * stride;
        let lo = ((y << sub_y) + sub_y as usize) * stride;
        let out_off = y * w;
        for c in (0..w).step_by(32) {
            if let (Some(u), Some(l), Some(dst)) = (
                luma.get(up + 2 * c..).and_then(<[u8]>::first_chunk::<64>),
                luma.get(lo + 2 * c..).and_then(<[u8]>::first_chunk::<64>),
                mask.get_mut(out_off + c..)
                    .and_then(<[u8]>::first_chunk_mut::<32>),
            ) {
                let su = _mm512_maddubs_epi16(load_u8x64(u), ones);
                let sl = _mm512_maddubs_epi16(load_u8x64(l), ones);
                let avg = _mm512_srli_epi16::<2>(_mm512_add_epi16(_mm512_add_epi16(su, sl), two));
                store_u8x32(dst, _mm512_cvtepi16_epi8(avg));
            }
        }
    }
    true
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn bawp_u8_v4(
    rows: &mut [u8],
    st: usize,
    wid: usize,
    hgt: usize,
    alpha: i16,
    beta: i32,
) -> bool {
    if wid < 32
        || !wid.is_multiple_of(32)
        || st < wid
        || hgt == 0
        || rows.len() < (hgt - 1) * st + wid
    {
        return false;
    }
    let alpha_v = _mm512_set1_epi32(i32::from(alpha as u16));
    let beta_v = _mm512_set1_epi32(beta);
    let zero = _mm512_setzero_si512();
    for r in 0..hgt {
        let off = r * st;
        for c in (0..wid).step_by(32) {
            if let Some(slot) = rows
                .get_mut(off + c..)
                .and_then(<[u8]>::first_chunk_mut::<32>)
            {
                let raw = load_u8x32(slot);
                let lo = _mm512_srai_epi32::<8>(_mm512_add_epi32(
                    _mm512_madd_epi16(_mm512_cvtepu8_epi32(_mm256_castsi256_si128(raw)), alpha_v),
                    beta_v,
                ));
                let hi = _mm512_srai_epi32::<8>(_mm512_add_epi32(
                    _mm512_madd_epi16(
                        _mm512_cvtepu8_epi32(_mm256_extracti128_si256::<1>(raw)),
                        alpha_v,
                    ),
                    beta_v,
                ));
                let w_lo = _mm512_cvtsepi32_epi16(lo);
                let w_hi = _mm512_cvtsepi32_epi16(hi);
                let words = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(w_lo), w_hi);
                store_u8x32(slot, _mm512_cvtusepi16_epi8(_mm512_max_epi16(words, zero)));
            }
        }
    }
    true
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn bawp_u16_v4(
    rows: &mut [u16],
    st: usize,
    wid: usize,
    hgt: usize,
    alpha: i16,
    beta: i32,
    max: i32,
) -> bool {
    if wid < 16
        || !wid.is_multiple_of(16)
        || st < wid
        || hgt == 0
        || rows.len() < (hgt - 1) * st + wid
    {
        return false;
    }
    let alpha_v = _mm512_set1_epi32(i32::from(alpha));
    let beta_v = _mm512_set1_epi32(beta);
    let zero = _mm512_setzero_si512();
    let max_v = _mm512_set1_epi32(max);
    for r in 0..hgt {
        let off = r * st;
        for c in (0..wid).step_by(16) {
            if let Some(slot) = rows
                .get_mut(off + c..)
                .and_then(<[u16]>::first_chunk_mut::<16>)
            {
                let v = _mm512_cvtepu16_epi32(load_u16x16(slot));
                let scaled = _mm512_srai_epi32::<8>(_mm512_add_epi32(
                    _mm512_mullo_epi32(v, alpha_v),
                    beta_v,
                ));
                let clamped = _mm512_min_epi32(_mm512_max_epi32(scaled, zero), max_v);
                store_u16x16(slot, _mm512_cvtepi32_epi16(clamped));
            }
        }
    }
    true
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn interintra_bounds_ok(
    rows_len: usize,
    st: usize,
    intra_len: usize,
    intra_st: usize,
    (wid, hgt): (usize, usize),
    (mask_len, mask_st, floors): (usize, usize, Option<&[u8]>),
) -> bool {
    wid >= 32
        && wid.is_multiple_of(32)
        && hgt > 0
        && st >= wid
        && intra_st >= wid
        && rows_len >= (hgt - 1) * st + wid
        && intra_len >= (hgt - 1) * intra_st + wid
        && mask_len >= (hgt - 1) * mask_st + wid
        && floors.is_none_or(|f| f.len() >= hgt)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn interintra_mix_v4(mv: __m512i, iv: __m512i, ev: __m512i, c32: __m512i) -> __m512i {
    let sum = _mm512_add_epi16(
        _mm512_add_epi16(
            _mm512_slli_epi16::<6>(ev),
            _mm512_mullo_epi16(mv, _mm512_sub_epi16(iv, ev)),
        ),
        c32,
    );
    _mm512_srli_epi16::<6>(sum)
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn interintra_u8_block_v4(
    rows: &mut [u8],
    st: usize,
    intra: &[u8],
    intra_st: usize,
    (wid, hgt): (usize, usize),
    (mask, mask_st, floors): (&[u8], usize, Option<&[u8]>),
) -> bool {
    if !interintra_bounds_ok(
        rows.len(),
        st,
        intra.len(),
        intra_st,
        (wid, hgt),
        (mask.len(), mask_st, floors),
    ) {
        return false;
    }
    let c32 = _mm512_set1_epi16(32);
    let (mut r_off, mut i_off, mut m_off) = (0usize, 0usize, 0usize);
    if wid == 32 && mask_st == 0 {
        let Some(m0) = mask.first_chunk::<32>() else {
            return false;
        };
        let base_m = load_u8x32(m0);
        for r in 0..hgt {
            let mv = _mm512_cvtepu8_epi16(match floors {
                Some(f) => _mm256_max_epu8(base_m, _mm256_set1_epi8(f[r] as i8)),
                None => base_m,
            });
            if let (Some(dst), Some(intr)) = (
                rows.get_mut(r_off..)
                    .and_then(<[u8]>::first_chunk_mut::<32>),
                intra.get(i_off..).and_then(<[u8]>::first_chunk::<32>),
            ) {
                let iv = _mm512_cvtepu8_epi16(load_u8x32(intr));
                let ev = _mm512_cvtepu8_epi16(load_u8x32(dst));
                store_u8x32(
                    dst,
                    _mm512_cvtepi16_epi8(interintra_mix_v4(mv, iv, ev, c32)),
                );
            }
            r_off += st;
            i_off += intra_st;
        }
        return true;
    }
    for r in 0..hgt {
        let floor_v = _mm256_set1_epi8(floors.map_or(0, |f| f[r]) as i8);
        let mut c = 0;
        while c < wid {
            if let (Some(dst), Some(intr), Some(m)) = (
                rows.get_mut(r_off + c..)
                    .and_then(<[u8]>::first_chunk_mut::<32>),
                intra.get(i_off + c..).and_then(<[u8]>::first_chunk::<32>),
                mask.get(m_off + c..).and_then(<[u8]>::first_chunk::<32>),
            ) {
                let mv = _mm512_cvtepu8_epi16(_mm256_max_epu8(load_u8x32(m), floor_v));
                let iv = _mm512_cvtepu8_epi16(load_u8x32(intr));
                let ev = _mm512_cvtepu8_epi16(load_u8x32(dst));
                store_u8x32(
                    dst,
                    _mm512_cvtepi16_epi8(interintra_mix_v4(mv, iv, ev, c32)),
                );
            }
            c += 32;
        }
        r_off += st;
        i_off += intra_st;
        m_off += mask_st;
    }
    true
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn interintra_u16_block_v4(
    rows: &mut [u16],
    st: usize,
    intra: &[u16],
    intra_st: usize,
    (wid, hgt): (usize, usize),
    (mask, mask_st, floors): (&[u8], usize, Option<&[u8]>),
) -> bool {
    if !interintra_bounds_ok(
        rows.len(),
        st,
        intra.len(),
        intra_st,
        (wid, hgt),
        (mask.len(), mask_st, floors),
    ) {
        return false;
    }
    let c32 = _mm512_set1_epi16(32);
    let (mut r_off, mut i_off, mut m_off) = (0usize, 0usize, 0usize);
    if wid == 32 && mask_st == 0 {
        let Some(m0) = mask.first_chunk::<32>() else {
            return false;
        };
        let base_m = load_u8x32(m0);
        for r in 0..hgt {
            let mv = _mm512_cvtepu8_epi16(match floors {
                Some(f) => _mm256_max_epu8(base_m, _mm256_set1_epi8(f[r] as i8)),
                None => base_m,
            });
            if let (Some(dst), Some(intr)) = (
                rows.get_mut(r_off..)
                    .and_then(<[u16]>::first_chunk_mut::<32>),
                intra.get(i_off..).and_then(<[u16]>::first_chunk::<32>),
            ) {
                let res = interintra_mix_v4(mv, load_u16x32(intr), load_u16x32(dst), c32);
                store_u16x32(dst, res);
            }
            r_off += st;
            i_off += intra_st;
        }
        return true;
    }
    for r in 0..hgt {
        let floor_v = _mm256_set1_epi8(floors.map_or(0, |f| f[r]) as i8);
        let mut c = 0;
        while c < wid {
            if let (Some(dst), Some(intr), Some(m)) = (
                rows.get_mut(r_off + c..)
                    .and_then(<[u16]>::first_chunk_mut::<32>),
                intra.get(i_off + c..).and_then(<[u16]>::first_chunk::<32>),
                mask.get(m_off + c..).and_then(<[u8]>::first_chunk::<32>),
            ) {
                let mv = _mm512_cvtepu8_epi16(_mm256_max_epu8(load_u8x32(m), floor_v));
                let res = interintra_mix_v4(mv, load_u16x32(intr), load_u16x32(dst), c32);
                store_u16x32(dst, res);
            }
            c += 32;
        }
        r_off += st;
        i_off += intra_st;
        m_off += mask_st;
    }
    true
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn add_constant_u8_rows_v4(
    samples: &mut [u8],
    (base, stride, width, height): (usize, usize, usize, usize),
    residual: i32,
) -> bool {
    if width < 64
        || !width.is_multiple_of(64)
        || height == 0
        || stride < width
        || samples.len() < base + (height - 1) * stride + width
    {
        return false;
    }
    let mag = residual.unsigned_abs().min(255) as u8;
    let (plus, minus) = if residual < 0 { (0, mag) } else { (mag, 0) };
    let pv = _mm512_set1_epi8(plus as i8);
    let mv = _mm512_set1_epi8(minus as i8);
    for row in 0..height {
        let off = base + row * stride;
        let mut c = 0;
        while c < width {
            if let Some(slot) = samples
                .get_mut(off + c..)
                .and_then(<[u8]>::first_chunk_mut::<64>)
            {
                let v = _mm512_subs_epu8(_mm512_adds_epu8(load_u8x64(slot), pv), mv);
                store_u8x64(slot, v);
            }
            c += 64;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use crate::KernelSelection;
    use crate::avx512_v4;
    use crate::reconstruct::{add_constant_u8_rows_with, add_constant_u8_rows_with_kernels};
    use crate::wide_kernels::test_support::native_avx512;
    use crate::{
        BitDepth, CurrentFrameWorkspace, DecodedFrameInfo, InterIntraMode, IntraRectBlockSize,
        OutputIndex, PixelFormat, PlaneId, PlaneRect, PlaneSize,
    };

    #[test]
    fn avx512_bawp_interintra_and_reconstruct_match_reference() {
        let Some(v4) = native_avx512() else {
            return;
        };
        let resolved =
            splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Avx512).unwrap();
        let backend = resolved.backend();
        let k_v4 = KernelSelection::of(resolved);
        let k_def = KernelSelection::default();

        for (w, h) in [(32usize, 4usize), (64, 4)] {
            let stride = w + 7;
            for c in [i32::MIN, -300, -17, 0, 29, 1023, i32::MAX] {
                let mut g8: Vec<u8> = (0..h * stride).map(|i| (i * 19) as u8).collect();
                let mut e8 = g8.clone();
                add_constant_u8_rows_with_kernels(backend, k_v4, &mut g8, (0, stride, w, h), c);
                add_constant_u8_rows_with(backend, &mut e8, (0, stride, w, h), c);
                assert_eq!(g8, e8);
            }
        }

        let rc64 = PlaneRect::new(0, 0, 64, 64).unwrap();
        let info8 = DecodedFrameInfo::new(
            OutputIndex::new(0),
            BitDepth::Eight,
            PixelFormat::Monochrome,
            PlaneSize::new(64, 64).unwrap(),
            rc64,
        )
        .unwrap();
        let info10 = DecodedFrameInfo::new(
            OutputIndex::new(0),
            BitDepth::Ten,
            PixelFormat::Monochrome,
            PlaneSize::new(64, 64).unwrap(),
            rc64,
        )
        .unwrap();
        let init8: Vec<u8> = (0..64 * 64).map(|i| ((i * 37 + 11) & 0xff) as u8).collect();
        let intra8: Vec<u8> = (0..32 * 32).map(|i| ((i * 53 + 7) & 0xff) as u8).collect();
        let mut ws_v4 = CurrentFrameWorkspace::<u8>::new_recycled(info8, k_v4).unwrap();
        let mut ws_def = CurrentFrameWorkspace::<u8>::new_recycled(info8, k_def).unwrap();
        ws_v4
            .write_rect_with(backend, PlaneId::Y, rc64, &init8, 64)
            .unwrap();
        ws_def
            .write_rect_with(backend, PlaneId::Y, rc64, &init8, 64)
            .unwrap();
        let sz32 = IntraRectBlockSize::new(5, 5).unwrap();
        ws_v4
            .blend_smooth_interintra_rect_with(
                backend,
                PlaneId::Y,
                0,
                0,
                sz32,
                InterIntraMode::Smooth,
                &intra8,
            )
            .unwrap();
        ws_def
            .blend_smooth_interintra_rect_with(
                backend,
                PlaneId::Y,
                0,
                0,
                sz32,
                InterIntraMode::Smooth,
                &intra8,
            )
            .unwrap();
        ws_v4
            .apply_bawp_rect_with(backend, PlaneId::Y, rc64, 310, -2500)
            .unwrap();
        ws_def
            .apply_bawp_rect_with(backend, PlaneId::Y, rc64, 310, -2500)
            .unwrap();
        assert_eq!(
            ws_v4.freeze().unwrap().plane(PlaneId::Y).unwrap().samples(),
            ws_def
                .freeze()
                .unwrap()
                .plane(PlaneId::Y)
                .unwrap()
                .samples(),
        );

        let init10: Vec<u16> = (0..64 * 64)
            .map(|i| ((i * 73 + 13) % 1024) as u16)
            .collect();
        let intra10: Vec<u16> = (0..32 * 32).map(|i| ((i * 41 + 3) % 1024) as u16).collect();
        let mut w10_v4 = CurrentFrameWorkspace::<u16>::new_recycled(info10, k_v4).unwrap();
        let mut w10_def = CurrentFrameWorkspace::<u16>::new_recycled(info10, k_def).unwrap();
        w10_v4
            .write_rect_with(backend, PlaneId::Y, rc64, &init10, 64)
            .unwrap();
        w10_def
            .write_rect_with(backend, PlaneId::Y, rc64, &init10, 64)
            .unwrap();
        w10_v4
            .blend_smooth_interintra_rect_with(
                backend,
                PlaneId::Y,
                0,
                0,
                sz32,
                InterIntraMode::Smooth,
                &intra10,
            )
            .unwrap();
        w10_def
            .blend_smooth_interintra_rect_with(
                backend,
                PlaneId::Y,
                0,
                0,
                sz32,
                InterIntraMode::Smooth,
                &intra10,
            )
            .unwrap();
        w10_v4
            .apply_bawp_rect_with(backend, PlaneId::Y, rc64, 290, -1800)
            .unwrap();
        w10_def
            .apply_bawp_rect_with(backend, PlaneId::Y, rc64, 290, -1800)
            .unwrap();
        assert_eq!(
            w10_v4
                .freeze()
                .unwrap()
                .plane(PlaneId::Y)
                .unwrap()
                .samples(),
            w10_def
                .freeze()
                .unwrap()
                .plane(PlaneId::Y)
                .unwrap()
                .samples(),
        );
        let _ = v4;
        let _ = avx512_v4::bawp_u8;
    }
}
