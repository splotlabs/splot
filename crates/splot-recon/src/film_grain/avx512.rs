// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `x86-64-v4` AVX-512 film-grain synthesis kernels using `vpermi2w` 256-entry LUTs and fused chroma passes.

use core::arch::x86_64::*;

use crate::avx512_v4::{
    gather_i32x16, load_i16x16, load_i16x32, load_u8x16, load_u8x32, load_u8x64, load_u16x16,
    load_u16x32, store_i16x32, store_u8x16, store_u8x32, store_u16x16, store_u16x32,
};

use super::{ChromaMix, NoiseParams, SCALING_LUT_LEN, ScaleLut, ScaleTable};

/// Parameters for applying one film-grain stripe to a plane on `x86-64-v4`.
#[derive(Clone, Copy)]
pub(crate) struct StripeV4Params {
    pub(crate) plane: usize,
    pub(crate) plane_width: usize,
    pub(crate) luma_width: usize,
    pub(crate) row_start: usize,
    pub(crate) rows: usize,
    pub(crate) sub_x: usize,
    pub(crate) sub_y: usize,
    pub(crate) luma_size: usize,
    pub(crate) overlap: bool,
    pub(crate) grain_range: (i32, i32),
    pub(crate) noise_params: NoiseParams,
    pub(crate) mix: Option<ChromaMix>,
}

const SHIFT1_NEXT: [i16; 32] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26,
    27, 28, 29, 30, 31, 32,
];

const SHIFT1_LAST: [i16; 32] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26,
    27, 28, 29, 30, 31, 31,
];

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn build_lut_u16_v4(table: &[u8; 256], extra_bits: u8) -> [__m512i; 8] {
    let mut cur = [_mm512_setzero_si512(); 8];
    let mut k = 0usize;
    while k < 8 {
        if let Some(chunk) = table.get(k * 32..).and_then(<[u8]>::first_chunk::<32>) {
            cur[k] = _mm512_cvtepu8_epi16(load_u8x32(chunk));
        }
        k += 1;
    }
    if extra_bits == 0 {
        return cur;
    }
    let idx_next = load_i16x32(&SHIFT1_NEXT);
    let idx_last = load_i16x32(&SHIFT1_LAST);
    let mut packed = [_mm512_setzero_si512(); 8];
    k = 0;
    while k < 7 {
        let nxt = _mm512_permutex2var_epi16(cur[k], idx_next, cur[k + 1]);
        packed[k] = _mm512_or_si512(cur[k], _mm512_slli_epi16::<8>(nxt));
        k += 1;
    }
    let last_nxt = _mm512_permutexvar_epi16(idx_last, cur[7]);
    packed[7] = _mm512_or_si512(cur[7], _mm512_slli_epi16::<8>(last_nxt));
    packed
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn lookup_256_u16_v4(t: &[__m512i; 8], idx: __m512i) -> __m512i {
    let q0 = _mm512_permutex2var_epi16(t[0], idx, t[1]);
    let q1 = _mm512_permutex2var_epi16(t[2], idx, t[3]);
    let q2 = _mm512_permutex2var_epi16(t[4], idx, t[5]);
    let q3 = _mm512_permutex2var_epi16(t[6], idx, t[7]);
    let m6 = _mm512_test_epi16_mask(idx, _mm512_set1_epi16(0x40));
    let m7 = _mm512_test_epi16_mask(idx, _mm512_set1_epi16(0x80));
    let lo = _mm512_mask_blend_epi16(m6, q0, q1);
    let hi = _mm512_mask_blend_epi16(m6, q2, q3);
    _mm512_mask_blend_epi16(m7, lo, hi)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn scale_from_lut_u16_v4(t: &[__m512i; 8], orig_or_idx: __m512i, extra_bits: u8) -> __m512i {
    let max255 = _mm512_set1_epi16(255);
    if extra_bits == 0 {
        return lookup_256_u16_v4(t, _mm512_min_epu16(orig_or_idx, max255));
    }
    let idx = if extra_bits == 2 {
        _mm512_min_epu16(_mm512_srli_epi16::<2>(orig_or_idx), max255)
    } else {
        let shift_xmm = _mm_cvtsi32_si128(i32::from(extra_bits));
        _mm512_min_epu16(_mm512_srl_epi16(orig_or_idx, shift_xmm), max255)
    };
    let raw = lookup_256_u16_v4(t, idx);
    let s = _mm512_and_si512(raw, max255);
    let n = _mm512_srli_epi16::<8>(raw);
    let diff = _mm512_sub_epi16(n, s);
    if extra_bits == 2 {
        let rem = _mm512_and_si512(orig_or_idx, _mm512_set1_epi16(3));
        let prod = _mm512_mullo_epi16(diff, rem);
        let interp = _mm512_srai_epi16::<2>(_mm512_add_epi16(prod, _mm512_set1_epi16(2)));
        _mm512_add_epi16(s, interp)
    } else {
        let shift = i32::from(extra_bits);
        let mask = _mm512_set1_epi16((1_i16 << extra_bits) - 1);
        let round = _mm512_set1_epi16(1_i16 << (extra_bits - 1));
        let rem = _mm512_and_si512(orig_or_idx, mask);
        let prod = _mm512_mullo_epi16(diff, rem);
        let interp = _mm512_sra_epi16(_mm512_add_epi16(prod, round), _mm_cvtsi32_si128(shift));
        _mm512_add_epi16(s, interp)
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn add_noise_vec_v4(
    orig: __m512i,
    scale: __m512i,
    noise: __m512i,
    extra: u8,
    shift_xmm: __m128i,
    min_v: __m512i,
    max_v: __m512i,
) -> __m512i {
    let product = if extra == 0 {
        _mm512_mullo_epi16(scale, noise)
    } else if extra == 2 {
        let low = _mm512_and_si512(noise, _mm512_set1_epi16(3));
        let hi_part = _mm512_mullo_epi16(scale, _mm512_srai_epi16::<2>(noise));
        let lo_part = _mm512_srai_epi16::<2>(_mm512_mullo_epi16(scale, low));
        _mm512_add_epi16(hi_part, lo_part)
    } else {
        let extra_xmm = _mm_cvtsi32_si128(i32::from(extra));
        let low = _mm512_and_si512(noise, _mm512_set1_epi16((1_i16 << extra) - 1));
        let hi_part = _mm512_mullo_epi16(scale, _mm512_sra_epi16(noise, extra_xmm));
        let lo_part = _mm512_sra_epi16(_mm512_mullo_epi16(scale, low), extra_xmm);
        _mm512_add_epi16(hi_part, lo_part)
    };
    let shifted = _mm512_sra_epi16(product, shift_xmm);
    let delta = _mm512_srai_epi16::<1>(_mm512_add_epi16(shifted, _mm512_set1_epi16(1)));
    let sum = _mm512_add_epi16(orig, delta);
    _mm512_min_epi16(_mm512_max_epi16(sum, min_v), max_v)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn merge_chroma_index_v4(
    avg: __m512i,
    orig: __m512i,
    mix: Option<ChromaMix>,
    max_index: i32,
) -> __m512i {
    let Some(mix) = mix else {
        return avg;
    };
    let packed_w = (u32::from(mix.luma_mult as u16) | (u32::from(mix.mult as u16) << 16)) as i32;
    let weights = _mm512_set1_epi32(packed_w);
    let offset = _mm512_set1_epi32(mix.offset);
    let zero = _mm512_setzero_si512();
    let max_v = _mm512_set1_epi32(max_index);
    let lo_pairs = _mm512_unpacklo_epi16(avg, orig);
    let hi_pairs = _mm512_unpackhi_epi16(avg, orig);
    let lo_dot = _mm512_add_epi32(
        _mm512_srai_epi32::<6>(_mm512_madd_epi16(lo_pairs, weights)),
        offset,
    );
    let hi_dot = _mm512_add_epi32(
        _mm512_srai_epi32::<6>(_mm512_madd_epi16(hi_pairs, weights)),
        offset,
    );
    let lo_c = _mm512_min_epi32(_mm512_max_epi32(lo_dot, zero), max_v);
    let hi_c = _mm512_min_epi32(_mm512_max_epi32(hi_dot, zero), max_v);
    _mm512_packs_epi32(lo_c, hi_c)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load32_u8(src: &[u8; 32]) -> __m512i {
    _mm512_cvtepu8_epi16(load_u8x32(src))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn store32_u8(dst: &mut [u8; 32], val: __m512i) {
    store_u8x32(dst, _mm512_cvtepi16_epi8(val));
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load16_u8_i32(src: &[u8; 16]) -> __m512i {
    _mm512_cvtepu8_epi32(load_u8x16(src))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn store16_u8_i32(dst: &mut [u8; 16], val: __m512i) {
    store_u8x16(dst, _mm512_cvtepi32_epi8(val));
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn luma_avg_u8_64(pairs: &[u8; 64]) -> __m512i {
    let sums = _mm512_maddubs_epi16(load_u8x64(pairs), _mm512_set1_epi8(1));
    _mm512_srli_epi16::<1>(_mm512_add_epi16(sums, _mm512_set1_epi16(1)))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load16_u16_i32(src: &[u16; 16]) -> __m512i {
    _mm512_cvtepu16_epi32(load_u16x16(src))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn store16_u16_i32(dst: &mut [u16; 16], val: __m512i) {
    store_u16x16(dst, _mm512_cvtepi32_epi16(val));
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn luma_avg_u16_64(pairs: &[u16; 64]) -> __m512i {
    let (Some(lo), Some(hi)) = (
        pairs.first_chunk::<32>(),
        pairs.get(32..).and_then(<[u16]>::first_chunk::<32>),
    ) else {
        return _mm512_setzero_si512();
    };
    let ones16 = _mm512_set1_epi16(1);
    let ones32 = _mm512_set1_epi32(1);
    let s0 = _mm512_srli_epi32::<1>(_mm512_add_epi32(
        _mm512_madd_epi16(load_u16x32(lo), ones16),
        ones32,
    ));
    let s1 = _mm512_srli_epi32::<1>(_mm512_add_epi32(
        _mm512_madd_epi16(load_u16x32(hi), ones16),
        ones32,
    ));
    _mm512_inserti64x4::<1>(
        _mm512_castsi256_si512(_mm512_cvtepi32_epi16(s0)),
        _mm512_cvtepi32_epi16(s1),
    )
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn apply_wide16_v4(
    orig: __m512i,
    idx_i32: __m512i,
    grain: __m512i,
    coarse: &[i32; SCALING_LUT_LEN],
    bit_depth: u8,
    params: NoiseParams,
) -> __m512i {
    let shift = i32::from(bit_depth - 8);
    let zero = _mm512_setzero_si512();
    let max_x = _mm512_set1_epi32(255);
    let x = if shift == 0 {
        _mm512_min_epi32(_mm512_max_epi32(idx_i32, zero), max_x)
    } else {
        let shift_xmm = _mm_cvtsi32_si128(shift);
        _mm512_min_epi32(
            _mm512_max_epi32(_mm512_sra_epi32(idx_i32, shift_xmm), zero),
            max_x,
        )
    };
    let start = gather_i32x16(coarse, x);
    let scale = if shift == 0 {
        start
    } else {
        let shift_xmm = _mm_cvtsi32_si128(shift);
        let hi = gather_i32x16(coarse, _mm512_add_epi32(x, _mm512_set1_epi32(1)));
        let rem = _mm512_sub_epi32(idx_i32, _mm512_sll_epi32(x, shift_xmm));
        let round = _mm512_set1_epi32(1_i32 << (shift - 1));
        let diff = _mm512_sub_epi32(hi, start);
        let interp = _mm512_sra_epi32(
            _mm512_add_epi32(_mm512_mullo_epi32(diff, rem), round),
            shift_xmm,
        );
        _mm512_add_epi32(start, interp)
    };
    let prod = _mm512_mullo_epi32(scale, grain);
    let delta = if params.shift == 0 {
        prod
    } else {
        let p_shift = i32::from(params.shift);
        let p_round = _mm512_set1_epi32(1_i32 << (p_shift - 1));
        _mm512_sra_epi32(_mm512_add_epi32(prod, p_round), _mm_cvtsi32_si128(p_shift))
    };
    let sum = _mm512_add_epi32(orig, delta);
    _mm512_min_epi32(
        _mm512_max_epi32(sum, _mm512_set1_epi32(params.min)),
        _mm512_set1_epi32(params.max),
    )
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn blend_noise_row_v4(
    output: &mut [i16],
    old: &[i16],
    new: &[i16],
    weights: [i16; 2],
    (grain_min, grain_max): (i32, i32),
) {
    let len = output.len().min(old.len()).min(new.len());
    if len < 32 {
        return;
    }
    let w0 = _mm512_set1_epi16(weights[0]);
    let w1 = _mm512_set1_epi16(weights[1]);
    let c16 = _mm512_set1_epi16(16);
    let low = _mm512_set1_epi16(grain_min as i16);
    let high = _mm512_set1_epi16(grain_max as i16);
    let mut col = 0usize;
    while col < len {
        let c = col.min(len - 32);
        if let (Some(a), Some(b), Some(dst)) = (
            old.get(c..).and_then(<[i16]>::first_chunk::<32>),
            new.get(c..).and_then(<[i16]>::first_chunk::<32>),
            output.get_mut(c..).and_then(<[i16]>::first_chunk_mut::<32>),
        ) {
            let sum = _mm512_add_epi16(
                _mm512_mullo_epi16(load_i16x32(a), w0),
                _mm512_mullo_epi16(load_i16x32(b), w1),
            );
            let res = _mm512_min_epi16(
                _mm512_max_epi16(_mm512_srai_epi16::<5>(_mm512_add_epi16(sum, c16)), low),
                high,
            );
            store_i16x32(dst, res);
        }
        col += 32;
    }
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn scale_index_row_v4(
    scale: &mut [i16],
    index: &[i16],
    table: &[u8; 256],
    extra_bits: u8,
) {
    let len = scale.len().min(index.len());
    if len < 32 {
        return;
    }
    let lut_v = build_lut_u16_v4(table, extra_bits);
    let zero = _mm512_setzero_si512();
    let mut col = 0usize;
    while col < len {
        let c = col.min(len - 32);
        if let (Some(inp), Some(out)) = (
            index.get(c..).and_then(<[i16]>::first_chunk::<32>),
            scale.get_mut(c..).and_then(<[i16]>::first_chunk_mut::<32>),
        ) {
            let clamped = _mm512_max_epi16(load_i16x32(inp), zero);
            store_i16x32(out, scale_from_lut_u16_v4(&lut_v, clamped, extra_bits));
        }
        col += 32;
    }
}

macro_rules! impl_grain_sample_v4 {
    (
        $ty:ty,
        $force_extra0:expr,
        $load32:ident,
        $store32:ident,
        $load16_i32:ident,
        $store16_i32:ident,
        $luma_avg64:ident,
        $chroma_idx:ident,
        $add_noise:ident,
        $add_luma:ident,
        $add_wide:ident,
        $apply_stripe:ident,
        $luma_bytes_inner:ident,
        $luma_flat_inner:ident,
        $chroma_fused_inner:ident
    ) => {
        #[inline]
        #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
        fn $luma_bytes_inner(
            dst: &mut [$ty],
            src: &[$ty],
            noise: &[i16],
            lut_v: &[__m512i; 8],
            params: NoiseParams,
        ) {
            let len = dst.len().min(src.len()).min(noise.len());
            if len < 32 {
                return;
            }
            let extra = if $force_extra0 { 0 } else { params.extra_bits };
            let shift_xmm = _mm_cvtsi32_si128(i32::from(params.shift - extra - 1));
            let min_v = _mm512_set1_epi16(params.min as i16);
            let max_v = _mm512_set1_epi16(params.max as i16);
            let mut col = 0usize;
            while col < len {
                let c = col.min(len - 32);
                if let (Some(s), Some(ns), Some(out)) = (
                    src.get(c..).and_then(<[$ty]>::first_chunk::<32>),
                    noise.get(c..).and_then(<[i16]>::first_chunk::<32>),
                    dst.get_mut(c..).and_then(<[$ty]>::first_chunk_mut::<32>),
                ) {
                    let orig = $load32(s);
                    let scale = if $force_extra0 {
                        lookup_256_u16_v4(lut_v, orig)
                    } else {
                        scale_from_lut_u16_v4(lut_v, orig, extra)
                    };
                    let res = add_noise_vec_v4(
                        orig,
                        scale,
                        load_i16x32(ns),
                        extra,
                        shift_xmm,
                        min_v,
                        max_v,
                    );
                    $store32(out, res);
                }
                col += 32;
            }
        }

        #[inline]
        #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
        fn $luma_flat_inner(
            dst: &mut [$ty],
            src: &[$ty],
            noise: &[i16],
            flat: u8,
            params: NoiseParams,
        ) {
            let len = dst.len().min(src.len()).min(noise.len());
            if len < 32 {
                return;
            }
            let extra = if $force_extra0 { 0 } else { params.extra_bits };
            let scale = _mm512_set1_epi16(i16::from(flat));
            let shift_xmm = _mm_cvtsi32_si128(i32::from(params.shift - extra - 1));
            let min_v = _mm512_set1_epi16(params.min as i16);
            let max_v = _mm512_set1_epi16(params.max as i16);
            let mut col = 0usize;
            while col < len {
                let c = col.min(len - 32);
                if let (Some(s), Some(ns), Some(out)) = (
                    src.get(c..).and_then(<[$ty]>::first_chunk::<32>),
                    noise.get(c..).and_then(<[i16]>::first_chunk::<32>),
                    dst.get_mut(c..).and_then(<[$ty]>::first_chunk_mut::<32>),
                ) {
                    let orig = $load32(s);
                    let res = add_noise_vec_v4(
                        orig,
                        scale,
                        load_i16x32(ns),
                        extra,
                        shift_xmm,
                        min_v,
                        max_v,
                    );
                    $store32(out, res);
                }
                col += 32;
            }
        }

        #[inline]
        #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
        #[expect(clippy::too_many_arguments)]
        fn $chroma_fused_inner(
            dst: &mut [$ty],
            src: &[$ty],
            luma: &[$ty],
            noise: &[i16],
            lut_v: &[__m512i; 8],
            sub_x: usize,
            mix: Option<ChromaMix>,
            max_index: i32,
            params: NoiseParams,
        ) {
            let len = dst.len().min(src.len()).min(noise.len());
            if len < 32 {
                return;
            }
            let extra = if $force_extra0 { 0 } else { params.extra_bits };
            let shift_xmm = _mm_cvtsi32_si128(i32::from(params.shift - extra - 1));
            let min_v = _mm512_set1_epi16(params.min as i16);
            let max_v = _mm512_set1_epi16(params.max as i16);
            let zero = _mm512_setzero_si512();
            let full = (len / 32).min(luma.len() / (32 << sub_x));
            let mut idx = 0usize;
            while idx < full {
                let c = idx * 32;
                if let (Some(ch), Some(ns), Some(out)) = (
                    src.get(c..).and_then(<[$ty]>::first_chunk::<32>),
                    noise.get(c..).and_then(<[i16]>::first_chunk::<32>),
                    dst.get_mut(c..).and_then(<[$ty]>::first_chunk_mut::<32>),
                ) {
                    let avg = if sub_x == 1 {
                        if let Some(lp) = luma.get(c * 2..).and_then(<[$ty]>::first_chunk::<64>) {
                            $luma_avg64(lp)
                        } else {
                            break;
                        }
                    } else if let Some(lp) = luma.get(c..).and_then(<[$ty]>::first_chunk::<32>) {
                        $load32(lp)
                    } else {
                        break;
                    };
                    let orig = $load32(ch);
                    let cidx =
                        _mm512_max_epi16(merge_chroma_index_v4(avg, orig, mix, max_index), zero);
                    let scale = if $force_extra0 {
                        lookup_256_u16_v4(lut_v, cidx)
                    } else {
                        scale_from_lut_u16_v4(lut_v, cidx, extra)
                    };
                    let res = add_noise_vec_v4(
                        orig,
                        scale,
                        load_i16x32(ns),
                        extra,
                        shift_xmm,
                        min_v,
                        max_v,
                    );
                    $store32(out, res);
                }
                idx += 1;
            }
            if full * 32 == len {
                return;
            }
            let start = len - 32;
            let luma_end = luma.len().min(len << sub_x);
            let window = &luma[start << sub_x..luma_end];
            let avg = if sub_x == 1 {
                let mut pairs = [0 as $ty; 64];
                let copy_len = window.len().min(64);
                let mut i = 0usize;
                while i < copy_len {
                    pairs[i] = window[i];
                    i += 1;
                }
                if copy_len < 64 && (copy_len & 1) == 1 {
                    pairs[copy_len] = window[copy_len - 1];
                }
                $luma_avg64(&pairs)
            } else if let Some(lp) = window.first_chunk::<32>() {
                $load32(lp)
            } else {
                return;
            };
            if let (Some(ch), Some(ns), Some(out)) = (
                src.get(start..).and_then(<[$ty]>::first_chunk::<32>),
                noise.get(start..).and_then(<[i16]>::first_chunk::<32>),
                dst.get_mut(start..)
                    .and_then(<[$ty]>::first_chunk_mut::<32>),
            ) {
                let orig = $load32(ch);
                let cidx = _mm512_max_epi16(merge_chroma_index_v4(avg, orig, mix, max_index), zero);
                let scale = if $force_extra0 {
                    lookup_256_u16_v4(lut_v, cidx)
                } else {
                    scale_from_lut_u16_v4(lut_v, cidx, extra)
                };
                let res =
                    add_noise_vec_v4(orig, scale, load_i16x32(ns), extra, shift_xmm, min_v, max_v);
                $store32(out, res);
            }
        }

        #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
        pub(crate) fn $chroma_idx(
            index: &mut [i16],
            chroma: &[$ty],
            luma: &[$ty],
            sub_x: usize,
            mix: Option<ChromaMix>,
            max_index: i32,
        ) {
            let len = index.len().min(chroma.len());
            if len < 32 {
                return;
            }
            let full = (len / 32).min(luma.len() / (32 << sub_x));
            let mut idx = 0usize;
            while idx < full {
                let c = idx * 32;
                if let (Some(ch), Some(dst)) = (
                    chroma.get(c..).and_then(<[$ty]>::first_chunk::<32>),
                    index.get_mut(c..).and_then(<[i16]>::first_chunk_mut::<32>),
                ) {
                    let avg = if sub_x == 1 {
                        if let Some(lp) = luma.get(c * 2..).and_then(<[$ty]>::first_chunk::<64>) {
                            $luma_avg64(lp)
                        } else {
                            break;
                        }
                    } else if let Some(lp) = luma.get(c..).and_then(<[$ty]>::first_chunk::<32>) {
                        $load32(lp)
                    } else {
                        break;
                    };
                    store_i16x32(dst, merge_chroma_index_v4(avg, $load32(ch), mix, max_index));
                }
                idx += 1;
            }
            if full * 32 == len {
                return;
            }
            let start = len - 32;
            let luma_end = luma.len().min(len << sub_x);
            let window = &luma[start << sub_x..luma_end];
            let avg = if sub_x == 1 {
                let mut pairs = [0 as $ty; 64];
                let copy_len = window.len().min(64);
                let mut i = 0usize;
                while i < copy_len {
                    pairs[i] = window[i];
                    i += 1;
                }
                if copy_len < 64 && (copy_len & 1) == 1 {
                    pairs[copy_len] = window[copy_len - 1];
                }
                $luma_avg64(&pairs)
            } else if let Some(lp) = window.first_chunk::<32>() {
                $load32(lp)
            } else {
                return;
            };
            if let (Some(ch), Some(dst)) = (
                chroma.get(start..).and_then(<[$ty]>::first_chunk::<32>),
                index
                    .get_mut(start..)
                    .and_then(<[i16]>::first_chunk_mut::<32>),
            ) {
                store_i16x32(dst, merge_chroma_index_v4(avg, $load32(ch), mix, max_index));
            }
        }

        #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
        pub(crate) fn $add_noise(
            dst: &mut [$ty],
            src: &[$ty],
            scale: &[i16],
            noise: &[i16],
            params: NoiseParams,
        ) {
            let len = dst.len().min(src.len()).min(scale.len()).min(noise.len());
            if len < 32 {
                return;
            }
            let extra = params.extra_bits;
            let shift_xmm = _mm_cvtsi32_si128(i32::from(params.shift - extra - 1));
            let min_v = _mm512_set1_epi16(params.min as i16);
            let max_v = _mm512_set1_epi16(params.max as i16);
            let mut col = 0usize;
            while col < len {
                let c = col.min(len - 32);
                if let (Some(s), Some(sc), Some(ns), Some(out)) = (
                    src.get(c..).and_then(<[$ty]>::first_chunk::<32>),
                    scale.get(c..).and_then(<[i16]>::first_chunk::<32>),
                    noise.get(c..).and_then(<[i16]>::first_chunk::<32>),
                    dst.get_mut(c..).and_then(<[$ty]>::first_chunk_mut::<32>),
                ) {
                    let res = add_noise_vec_v4(
                        $load32(s),
                        load_i16x32(sc),
                        load_i16x32(ns),
                        extra,
                        shift_xmm,
                        min_v,
                        max_v,
                    );
                    $store32(out, res);
                }
                col += 32;
            }
        }

        #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
        pub(crate) fn $add_wide(
            dst: &mut [$ty],
            src: &[$ty],
            index: Option<&[i16]>,
            noise: &[i16],
            coarse: &[i32; SCALING_LUT_LEN],
            bit_depth: u8,
            params: NoiseParams,
        ) {
            let mut len = dst.len().min(src.len()).min(noise.len());
            if let Some(index) = index {
                len = len.min(index.len());
            }
            if len < 16 {
                return;
            }
            let mut col = 0usize;
            while col < len {
                let c = col.min(len - 16);
                if let (Some(s), Some(ns), Some(out)) = (
                    src.get(c..).and_then(<[$ty]>::first_chunk::<16>),
                    noise.get(c..).and_then(<[i16]>::first_chunk::<16>),
                    dst.get_mut(c..).and_then(<[$ty]>::first_chunk_mut::<16>),
                ) {
                    let orig = $load16_i32(s);
                    let idx_i32 = match index {
                        Some(index) => {
                            if let Some(ix) = index.get(c..).and_then(<[i16]>::first_chunk::<16>) {
                                _mm512_cvtepi16_epi32(load_i16x16(ix))
                            } else {
                                break;
                            }
                        }
                        None => orig,
                    };
                    let grain = _mm512_cvtepi16_epi32(load_i16x16(ns));
                    $store16_i32(
                        out,
                        apply_wide16_v4(orig, idx_i32, grain, coarse, bit_depth, params),
                    );
                }
                col += 16;
            }
        }

        #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
        pub(crate) fn $add_luma(
            dst: &mut [$ty],
            src: &[$ty],
            lut: &ScaleLut,
            noise: &[i16],
            params: NoiseParams,
        ) {
            match &lut.table {
                ScaleTable::Flat(flat) => $luma_flat_inner(dst, src, noise, *flat, params),
                ScaleTable::Bytes { table, .. } => {
                    let extra = if $force_extra0 { 0 } else { params.extra_bits };
                    let lut_v = build_lut_u16_v4(table, extra);
                    $luma_bytes_inner(dst, src, noise, &lut_v, params);
                }
                ScaleTable::Wide { coarse, .. } => {
                    $add_wide(dst, src, None, noise, coarse, lut.bit_depth, params);
                }
            }
        }

        #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
        #[expect(clippy::too_many_arguments)]
        pub(crate) fn $apply_stripe(
            src_samples: &[$ty],
            src_stride: usize,
            luma_samples: &[$ty],
            luma_stride: usize,
            dst_samples: &mut [$ty],
            dst_stride: usize,
            fresh_stripe: &[i16],
            old_stripe: &[i16],
            stripe_width: usize,
            noise_scratch: &mut [i16],
            index_scratch: &mut [i16],
            lut: &ScaleLut,
            cfg: StripeV4Params,
        ) {
            let w = cfg.plane_width;
            let plane_sub_y = if cfg.plane > 0 { cfg.sub_y } else { 0 };
            let blend_rows = if plane_sub_y == 0 { 2 } else { 1 };
            let old_base_row = cfg.luma_size >> plane_sub_y;
            let max_index = (1_i32 << lut.bit_depth) - 1;
            let extra = if $force_extra0 {
                0
            } else {
                cfg.noise_params.extra_bits
            };
            let lut_v = match &lut.table {
                ScaleTable::Bytes { table, .. } => Some(build_lut_u16_v4(table, extra)),
                _ => None,
            };
            let mut stripe_row = 0usize;
            while stripe_row < cfg.rows {
                let row = cfg.row_start + stripe_row;
                let fresh_off = stripe_row * stripe_width;
                let fresh = &fresh_stripe[fresh_off..fresh_off + w];
                let noise_row: &[i16] = if cfg.overlap && stripe_row < blend_rows {
                    let old_off = (stripe_row + old_base_row) * stripe_width;
                    let old = &old_stripe[old_off..old_off + w];
                    let weights = match (plane_sub_y, stripe_row) {
                        (0, 0) => [27, 17],
                        (0, _) => [17, 27],
                        _ => [23, 22],
                    };
                    blend_noise_row_v4(
                        &mut noise_scratch[..w],
                        old,
                        fresh,
                        weights,
                        cfg.grain_range,
                    );
                    &noise_scratch[..w]
                } else {
                    fresh
                };
                let src_off = row * src_stride;
                let dst_off = row * dst_stride;
                if w < dst_stride {
                    let mut pad = w;
                    while pad < dst_stride {
                        dst_samples[dst_off + pad] = 0;
                        pad += 1;
                    }
                }
                let src = &src_samples[src_off..src_off + w];
                let dst = &mut dst_samples[dst_off..dst_off + w];
                if cfg.plane == 0 {
                    match &lut.table {
                        ScaleTable::Flat(flat) => {
                            $luma_flat_inner(dst, src, noise_row, *flat, cfg.noise_params);
                        }
                        ScaleTable::Bytes { .. } => {
                            if let Some(ref lv) = lut_v {
                                $luma_bytes_inner(dst, src, noise_row, lv, cfg.noise_params);
                            }
                        }
                        ScaleTable::Wide { coarse, .. } => {
                            $add_wide(
                                dst,
                                src,
                                None,
                                noise_row,
                                coarse,
                                lut.bit_depth,
                                cfg.noise_params,
                            );
                        }
                    }
                } else {
                    let luma_off = (row << cfg.sub_y) * luma_stride;
                    let luma = &luma_samples[luma_off..luma_off + cfg.luma_width];
                    match &lut.table {
                        ScaleTable::Flat(flat) => {
                            $luma_flat_inner(dst, src, noise_row, *flat, cfg.noise_params);
                        }
                        ScaleTable::Bytes { .. } => {
                            if let Some(ref lv) = lut_v {
                                $chroma_fused_inner(
                                    dst,
                                    src,
                                    luma,
                                    noise_row,
                                    lv,
                                    cfg.sub_x,
                                    cfg.mix,
                                    max_index,
                                    cfg.noise_params,
                                );
                            }
                        }
                        ScaleTable::Wide { coarse, .. } => {
                            let index = &mut index_scratch[..w];
                            $chroma_idx(index, src, luma, cfg.sub_x, cfg.mix, max_index);
                            $add_wide(
                                dst,
                                src,
                                Some(index),
                                noise_row,
                                coarse,
                                lut.bit_depth,
                                cfg.noise_params,
                            );
                        }
                    }
                }
                stripe_row += 1;
            }
        }
    };
}

impl_grain_sample_v4!(
    u8,
    true,
    load32_u8,
    store32_u8,
    load16_u8_i32,
    store16_u8_i32,
    luma_avg_u8_64,
    chroma_index_row_v4_u8,
    add_noise_row_v4_u8,
    add_luma_noise_row_v4_u8,
    add_wide_scale_noise_row_v4_u8,
    apply_stripe_u8_v4,
    add_luma_row_bytes_u8_inner,
    add_luma_row_flat_u8_inner,
    add_chroma_fused_bytes_u8
);

impl_grain_sample_v4!(
    u16,
    false,
    load_u16x32,
    store_u16x32,
    load16_u16_i32,
    store16_u16_i32,
    luma_avg_u16_64,
    chroma_index_row_v4_u16,
    add_noise_row_v4_u16,
    add_luma_noise_row_v4_u16,
    add_wide_scale_noise_row_v4_u16,
    apply_stripe_u16_v4,
    add_luma_row_bytes_u16_inner,
    add_luma_row_flat_u16_inner,
    add_chroma_fused_bytes_u16
);
