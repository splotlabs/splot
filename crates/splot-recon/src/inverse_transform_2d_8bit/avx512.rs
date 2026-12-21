// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `x86-64-v4` AVX-512 form of the § 7.15.4.1 2D inverse transform (8-bit `i16`-pair and 10-bit `i16`-pair + `i32x16`).

use core::arch::x86_64::*;

use splot_tables::tables::transform_1d::{
    ADST_KERNEL4, ADST_KERNEL8, ADST_KERNEL16, DCT_KERNEL4, DCT_KERNEL8, DCT_KERNEL16,
    DCT_KERNEL32, DDTX_KERNEL8, DDTX_KERNEL16, FDST_KERNEL4, FDST_KERNEL8, FDST_KERNEL16,
};

use super::avx2::{Pass, low_dct, pairs_of};
use super::tables::{
    self, ADST4, ADST8, ADST16, DCT4, DCT8, DCT16, DCT16_SPLIT, DCT32, DCT32_EVEN, DCT32_ODD,
    DDTX8, DDTX16, FDDT8, FDDT16, FDST4, FDST8, FDST16, ODD4, ODD8, ODD16, ODD32, RowPairs,
    SPLIT_ORDER, TWO_LEVEL_ORDER, pack,
};
use super::{FlatDequant, InverseTransformAdd};
use crate::BitDepth;
use crate::avx512_v4::{
    load_i32x8, load_i32x16, load_u8x16, load_u8x32, load_u16x16, load_u16x32, load_u32x8,
    load_u32x16, store_i32x8, store_i32x16, store_u8x16, store_u8x32, store_u16x16, store_u16x32,
};

const IDENTITY: u8 = 0;
const SPLIT: u8 = 1;
const DENSE: u8 = 2;

const PAIR: usize = 32;
const TILE_ROW: usize = 16;

const TILE: u8 = 0;
const RESIDUAL: u8 = 1;

static DCT32_ODD_HI: [[i32; 8]; 16] = {
    let mut out = [[0i32; 8]; 16];
    let mut s = 0;
    while s < 16 {
        let mut n = 0;
        while n < 8 {
            out[s][n] = DCT_KERNEL32[2 * s + 1][15 - n];
            n += 1;
        }
        s += 1;
    }
    out
};

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_i32x16_or_zero(s: &[i32], at: usize) -> __m512i {
    match s.get(at..).and_then(<[i32]>::first_chunk::<16>) {
        Some(c) => load_i32x16(c),
        None => _mm512_setzero_si512(),
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_i32x8_or_zero(s: &[i32], at: usize) -> __m256i {
    match s.get(at..).and_then(<[i32]>::first_chunk::<8>) {
        Some(c) => load_i32x8(c),
        None => _mm256_setzero_si256(),
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn store_i32x16_at(s: &mut [i32], at: usize, v: __m512i) {
    if let Some(out) = s.get_mut(at..).and_then(<[i32]>::first_chunk_mut::<16>) {
        store_i32x16(out, v);
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn store_i32x8_at(s: &mut [i32], at: usize, v: __m256i) {
    if let Some(out) = s.get_mut(at..).and_then(<[i32]>::first_chunk_mut::<8>) {
        store_i32x8(out, v);
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn weights16_v4(k: &[u32]) -> __m512i {
    match k.first_chunk::<16>() {
        Some(c) => load_u32x16(c),
        None => _mm512_setzero_si512(),
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn weights8_dup_v4(k: &[u32; 8]) -> __m512i {
    _mm512_broadcast_i64x4(load_u32x8(k))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn madd_splat_v4(acc: __m512i, v: __m512i, k: u32) -> __m512i {
    _mm512_add_epi32(acc, _mm512_madd_epi16(v, _mm512_set1_epi32(k as i32)))
}

#[derive(Clone, Copy)]
struct Round512 {
    rnd: __m512i,
    shift: __m128i,
}

impl Round512 {
    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
    fn new(shift: u32) -> Self {
        Self {
            rnd: _mm512_set1_epi32(1 << (shift - 1)),
            shift: _mm_cvtsi32_si128(shift as i32),
        }
    }

    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
    fn apply(self, v: __m512i) -> __m512i {
        _mm512_sra_epi32(_mm512_add_epi32(v, self.rnd), self.shift)
    }

    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
    fn shift_only(self, v: __m512i) -> __m512i {
        _mm512_sra_epi32(v, self.shift)
    }
}

#[derive(Clone, Copy)]
struct Input512 {
    dc: __m512i,
    ac: __m512i,
    shift: __m128i,
    rescale: __m512i,
    rescale256: __m256i,
}

impl Input512 {
    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
    fn new(dq: &FlatDequant, rescale: bool) -> Self {
        let (dc, ac) = (dq.dc as i32, dq.ac as i32);
        let scale = if rescale { 2896 * 8 - (1 << 15) } else { 0 };
        Self {
            dc: _mm512_setr_epi32(
                dc, ac, ac, ac, ac, ac, ac, ac, ac, ac, ac, ac, ac, ac, ac, ac,
            ),
            ac: _mm512_set1_epi32(ac),
            shift: _mm_cvtsi32_si128(3 + dq.denom_shift as i32),
            rescale: _mm512_set1_epi16(scale as i16),
            rescale256: _mm256_set1_epi16(scale as i16),
        }
    }

    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
    fn level(self, v: __m512i, q: __m512i) -> __m512i {
        let product = _mm512_and_si512(
            _mm512_mullo_epi32(_mm512_abs_epi32(v), q),
            _mm512_set1_epi32(0x00FF_FFFF),
        );
        let level = _mm512_srl_epi32(_mm512_add_epi32(product, _mm512_set1_epi32(4)), self.shift);
        let neg = _mm512_movepi32_mask(v);
        _mm512_mask_sub_epi32(level, neg, _mm512_setzero_si512(), level)
    }

    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
    fn pack32(self, a: __m512i, b: __m512i) -> __m512i {
        let lo = _mm512_cvtsepi32_epi16(a);
        let hi = _mm512_cvtsepi32_epi16(b);
        let x = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
        _mm512_add_epi16(x, _mm512_mulhrs_epi16(x, self.rescale))
    }

    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
    fn pack16(self, a: __m512i) -> __m256i {
        let x = _mm512_cvtsepi32_epi16(a);
        _mm256_add_epi16(x, _mm256_mulhrs_epi16(x, self.rescale256))
    }
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn stage_v4(coeffs: &[i32], input: Input512, staged: &mut [i32]) {
    let mut quant = input.dc;
    let pairs = coeffs.len() / 32;
    for i in 0..pairs {
        let base = 32 * i;
        let a = input.level(load_i32x16_or_zero(coeffs, base), quant);
        let b = input.level(load_i32x16_or_zero(coeffs, base + 16), input.ac);
        quant = input.ac;
        store_i32x16_at(staged, 16 * i, input.pack32(a, b));
    }
    let mut written = 16 * pairs;
    if coeffs.len() - 32 * pairs >= 16 {
        let a = input.level(load_i32x16_or_zero(coeffs, 32 * pairs), quant);
        store_i32x8_at(staged, written, input.pack16(a));
        written += 8;
    }
    let zero = _mm256_setzero_si256();
    store_i32x8_at(staged, written, zero);
    store_i32x8_at(staged, written + 8, zero);
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn inputs_fit_v4(coeffs: &[i32], dequant: Option<&FlatDequant>) -> bool {
    let mut largest = _mm512_setzero_si512();
    let chunks = coeffs.len() / 16;
    for i in 0..chunks {
        let v = _mm512_abs_epi32(load_i32x16_or_zero(coeffs, 16 * i));
        largest = _mm512_max_epu32(largest, v);
    }
    let rem = coeffs.len() - 16 * chunks;
    if rem > 0 {
        let mut tail = [0i32; 16];
        for i in 0..rem {
            tail[i] = coeffs[16 * chunks + i];
        }
        largest = _mm512_max_epu32(largest, _mm512_abs_epi32(load_i32x16(&tail)));
    }
    let max_u32 = _mm512_reduce_max_epu32(largest);
    let level = match dequant {
        Some(dq) => (u64::from(max_u32) * u64::from(dq.dc.max(dq.ac)) + 4) >> (3 + dq.denom_shift),
        None => u64::from(max_u32),
    };
    i16::try_from(level).is_ok()
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn i32_saturates_i16_v4(v: __m512i) -> bool {
    let shifted = _mm512_add_epi32(v, _mm512_set1_epi32(32767));
    _mm512_cmpgt_epu32_mask(shifted, _mm512_set1_epi32(65533)) != 0
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn pack_dual8_v4<const REV: bool>(v: __m512i) -> __m256i {
    let p = _mm512_cvtsepi32_epi16(v);
    let pa = _mm256_castsi256_si128(p);
    let pb = _mm256_extracti128_si256::<1>(p);
    let lo = _mm_unpacklo_epi16(pa, pb);
    let hi = _mm_unpackhi_epi16(pa, pb);
    let packed = _mm256_set_m128i(hi, lo);
    if REV {
        _mm256_permutevar8x32_epi32(packed, _mm256_setr_epi32(7, 6, 5, 4, 3, 2, 1, 0))
    } else {
        packed
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn pack_pair16_v4(ya: __m512i, yb: __m512i) -> __m512i {
    let pa = _mm512_cvtsepi32_epi16(ya);
    let pb = _mm512_cvtsepi32_epi16(yb);
    let lo = _mm256_unpacklo_epi16(pa, pb);
    let hi = _mm256_unpackhi_epi16(pa, pb);
    let z = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
    _mm512_shuffle_i64x2::<0xD8>(z, z)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
#[expect(
    clippy::many_single_char_names,
    reason = "rows a and b and transform lanes, as in § 7.15.4.1"
)]
fn row_wide_v4<const N: usize, const H: usize, const CHECK_SAT: bool>(
    staged: &[i32],
    coded: usize,
    (a, b): (usize, usize),
    kernel: &[[u32; N]; H],
    split: bool,
    round: Round512,
    out: &mut [i32],
) -> Option<bool> {
    let zero = _mm256_setzero_si256();
    let order = if N == 32 {
        &TWO_LEVEL_ORDER
    } else {
        &SPLIT_ORDER
    };
    let shuf = load_u8x32(order);
    let mut xa = [zero; 2];
    let mut xb = [zero; 2];
    let mut nonzero = 0u32;
    let ra = a.min(coded);
    let rb = b.min(coded);
    for j in 0..(N / 16) {
        let mut va = load_i32x8_or_zero(staged, (ra * N + 16 * j) / 2);
        let mut vb = load_i32x8_or_zero(staged, (rb * N + 16 * j) / 2);
        if split {
            va = _mm256_shuffle_epi8(va, shuf);
            vb = _mm256_shuffle_epi8(vb, shuf);
        }
        let ma =
            (!_mm256_movemask_ps(_mm256_castsi256_ps(_mm256_cmpeq_epi32(va, zero))) as u32) & 0xff;
        let mb =
            (!_mm256_movemask_ps(_mm256_castsi256_ps(_mm256_cmpeq_epi32(vb, zero))) as u32) & 0xff;
        nonzero |= (ma | mb) << (8 * j);
        xa[j] = va;
        xb[j] = vb;
    }
    if nonzero == 0 {
        return Some(false);
    }
    let used = (u32::BITS - nonzero.leading_zeros()).div_ceil(2) as usize;
    let z0 = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(xa[0]), xb[0]);
    let z1 = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(xa[1]), xb[1]);
    if split && N == 32 {
        let zero512 = _mm512_setzero_si512();
        let mut ee = round.rnd;
        let mut eo = zero512;
        let mut oa = zero512;
        let mut ob = zero512;
        let groups = used.div_ceil(2);
        for g in 0..groups {
            let z = if g < 2 { z0 } else { z1 };
            let gv = if g % 2 == 0 {
                _mm512_shuffle_i64x2::<0xA0>(z, z)
            } else {
                _mm512_shuffle_i64x2::<0xF5>(z, z)
            };
            let e = _mm512_shuffle_epi32::<0x00>(gv);
            let o = _mm512_shuffle_epi32::<0x55>(gv);
            let p = _mm512_shuffle_epi32::<0xAA>(gv);
            let q = _mm512_shuffle_epi32::<0xFF>(gv);
            let [ke, ko] = &DCT32_EVEN[g];
            let [a0, b0] = &DCT32_ODD[2 * g];
            let [a1, b1] = &DCT32_ODD[2 * g + 1];
            ee = _mm512_add_epi32(ee, _mm512_madd_epi16(e, weights8_dup_v4(ke)));
            eo = _mm512_add_epi32(eo, _mm512_madd_epi16(o, weights8_dup_v4(ko)));
            oa = _mm512_add_epi32(
                oa,
                _mm512_add_epi32(
                    _mm512_madd_epi16(p, weights8_dup_v4(a0)),
                    _mm512_madd_epi16(q, weights8_dup_v4(a1)),
                ),
            );
            ob = _mm512_add_epi32(
                ob,
                _mm512_add_epi32(
                    _mm512_madd_epi16(p, weights8_dup_v4(b0)),
                    _mm512_madd_epi16(q, weights8_dup_v4(b1)),
                ),
            );
        }
        let p = _mm512_add_epi32(ee, eo);
        let m = _mm512_sub_epi32(ee, eo);
        let y0 = round.shift_only(_mm512_add_epi32(p, oa));
        let y1 = round.shift_only(_mm512_add_epi32(m, ob));
        let y2 = round.shift_only(_mm512_sub_epi32(m, ob));
        let y3 = round.shift_only(_mm512_sub_epi32(p, oa));
        if CHECK_SAT
            && (i32_saturates_i16_v4(y0)
                || i32_saturates_i16_v4(y1)
                || i32_saturates_i16_v4(y2)
                || i32_saturates_i16_v4(y3))
        {
            return None;
        }
        store_i32x8_at(out, 0, pack_dual8_v4::<false>(y0));
        store_i32x8_at(out, 8, pack_dual8_v4::<true>(y1));
        store_i32x8_at(out, 16, pack_dual8_v4::<false>(y2));
        store_i32x8_at(out, 24, pack_dual8_v4::<true>(y3));
        return Some(true);
    }
    if split && N == 16 {
        let mut even = round.rnd;
        let mut odd = _mm512_setzero_si512();
        let groups = used.div_ceil(2);
        for g in 0..groups {
            let gv = if g == 0 {
                _mm512_shuffle_i64x2::<0xA0>(z0, z0)
            } else {
                _mm512_shuffle_i64x2::<0xF5>(z0, z0)
            };
            let s0 = 2 * g;
            let a0 = _mm512_shuffle_epi32::<0x00>(gv);
            let a1 = _mm512_shuffle_epi32::<0x55>(gv);
            if let (Some(k0), Some(k1)) = (
                kernel[2 * s0].first_chunk::<8>(),
                kernel[2 * s0 + 1].first_chunk::<8>(),
            ) {
                even = _mm512_add_epi32(even, _mm512_madd_epi16(a0, weights8_dup_v4(k0)));
                odd = _mm512_add_epi32(odd, _mm512_madd_epi16(a1, weights8_dup_v4(k1)));
            }
            let s1 = 2 * g + 1;
            if s1 < used {
                let a2 = _mm512_shuffle_epi32::<0xAA>(gv);
                let a3 = _mm512_shuffle_epi32::<0xFF>(gv);
                if let (Some(k0), Some(k1)) = (
                    kernel[2 * s1].first_chunk::<8>(),
                    kernel[2 * s1 + 1].first_chunk::<8>(),
                ) {
                    even = _mm512_add_epi32(even, _mm512_madd_epi16(a2, weights8_dup_v4(k0)));
                    odd = _mm512_add_epi32(odd, _mm512_madd_epi16(a3, weights8_dup_v4(k1)));
                }
            }
        }
        let y0 = round.shift_only(_mm512_add_epi32(even, odd));
        let y1 = round.shift_only(_mm512_sub_epi32(even, odd));
        if CHECK_SAT && (i32_saturates_i16_v4(y0) || i32_saturates_i16_v4(y1)) {
            return None;
        }
        store_i32x8_at(out, 0, pack_dual8_v4::<false>(y0));
        store_i32x8_at(out, 8, pack_dual8_v4::<true>(y1));
        return Some(true);
    }
    let mut sum_a = [round.rnd; 2];
    let mut sum_b = [round.rnd; 2];
    let groups = used.div_ceil(2);
    let cols16 = N / 16;
    for g in 0..groups {
        let za = _mm512_broadcast_i32x4(if g % 2 == 0 {
            _mm256_castsi256_si128(xa[g / 2])
        } else {
            _mm256_extracti128_si256::<1>(xa[g / 2])
        });
        let zb = _mm512_broadcast_i32x4(if g % 2 == 0 {
            _mm256_castsi256_si128(xb[g / 2])
        } else {
            _mm256_extracti128_si256::<1>(xb[g / 2])
        });
        let s0 = 2 * g;
        let a0 = _mm512_shuffle_epi32::<0x00>(za);
        let a1 = _mm512_shuffle_epi32::<0x55>(za);
        let b0 = _mm512_shuffle_epi32::<0x00>(zb);
        let b1 = _mm512_shuffle_epi32::<0x55>(zb);
        for c in 0..cols16 {
            let w0 = weights16_v4(&kernel[2 * s0][16 * c..]);
            let w1 = weights16_v4(&kernel[2 * s0 + 1][16 * c..]);
            sum_a[c] = _mm512_add_epi32(
                sum_a[c],
                _mm512_add_epi32(_mm512_madd_epi16(a0, w0), _mm512_madd_epi16(a1, w1)),
            );
            sum_b[c] = _mm512_add_epi32(
                sum_b[c],
                _mm512_add_epi32(_mm512_madd_epi16(b0, w0), _mm512_madd_epi16(b1, w1)),
            );
        }
        let s1 = 2 * g + 1;
        if s1 < used {
            let a2 = _mm512_shuffle_epi32::<0xAA>(za);
            let a3 = _mm512_shuffle_epi32::<0xFF>(za);
            let b2 = _mm512_shuffle_epi32::<0xAA>(zb);
            let b3 = _mm512_shuffle_epi32::<0xFF>(zb);
            for c in 0..cols16 {
                let w0 = weights16_v4(&kernel[2 * s1][16 * c..]);
                let w1 = weights16_v4(&kernel[2 * s1 + 1][16 * c..]);
                sum_a[c] = _mm512_add_epi32(
                    sum_a[c],
                    _mm512_add_epi32(_mm512_madd_epi16(a2, w0), _mm512_madd_epi16(a3, w1)),
                );
                sum_b[c] = _mm512_add_epi32(
                    sum_b[c],
                    _mm512_add_epi32(_mm512_madd_epi16(b2, w0), _mm512_madd_epi16(b3, w1)),
                );
            }
        }
    }
    for c in 0..cols16 {
        let ya = round.shift_only(sum_a[c]);
        let yb = round.shift_only(sum_b[c]);
        if CHECK_SAT && (i32_saturates_i16_v4(ya) || i32_saturates_i16_v4(yb)) {
            return None;
        }
        store_i32x16_at(out, 16 * c, pack_pair16_v4(ya, yb));
    }
    Some(true)
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn row_pass_v4<const N: usize, const H: usize, const KIND: u8, const CHECK_SAT: bool>(
    staged: &[i32],
    coded: usize,
    pairs: &RowPairs,
    (shift, scale): (u32, i32),
    kernel: &[[u32; N]; H],
    scratch: &mut [i32],
) -> Option<u32> {
    let round = Round512::new(shift);
    let mut mask = 0u32;
    let scale_v = _mm512_set1_epi32(scale);
    for &[a, b, q] in pairs {
        let (a, b, q) = (usize::from(a), usize::from(b), usize::from(q));
        if a >= coded {
            break;
        }
        let Some(out) = scratch.get_mut(q * PAIR..q * PAIR + N) else {
            break;
        };
        let written = if KIND == IDENTITY {
            let mut any = _mm512_setzero_si512();
            let ra = a.min(coded);
            let rb = b.min(coded);
            for c in 0..(N / 16) {
                let xa = load_i32x8_or_zero(staged, (ra * N + 16 * c) / 2);
                let xb = load_i32x8_or_zero(staged, (rb * N + 16 * c) / 2);
                let va = round.apply(_mm512_mullo_epi32(_mm512_cvtepi16_epi32(xa), scale_v));
                let vb = round.apply(_mm512_mullo_epi32(_mm512_cvtepi16_epi32(xb), scale_v));
                any = _mm512_or_si512(any, _mm512_or_si512(va, vb));
                if CHECK_SAT && (i32_saturates_i16_v4(va) || i32_saturates_i16_v4(vb)) {
                    return None;
                }
                store_i32x16_at(out, 16 * c, pack_pair16_v4(va, vb));
            }
            _mm512_test_epi32_mask(any, any) != 0
        } else {
            row_wide_v4::<N, H, CHECK_SAT>(
                staged,
                coded,
                (a, b),
                kernel,
                KIND == SPLIT,
                round,
                out,
            )?
        };
        mask |= u32::from(written) << q;
    }
    Some(mask)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn rows_v4<const CHECK_SAT: bool>(
    shape: &InverseTransformAdd,
    staged: &[i32],
    coded: usize,
    scratch: &mut [i32],
) -> Option<u32> {
    let p = (pairs_of(shape), u32::from(shape.row_shift));
    macro_rules! pass {
        ($n:literal, $h:literal, $kind:expr, $k:expr, $scale:expr) => {
            row_pass_v4::<$n, $h, { $kind }, CHECK_SAT>(
                staged,
                coded,
                p.0,
                (p.1, $scale),
                $k,
                scratch,
            )
        };
    }
    match shape.passes.0 {
        Pass::Identity16 => pass!(16, 8, IDENTITY, &DCT16, 256),
        Pass::Identity32 => pass!(32, 16, IDENTITY, &DCT32, 362),
        Pass::Dct16 => pass!(16, 8, SPLIT, &DCT16_SPLIT, 0),
        Pass::Adst16 => pass!(16, 8, DENSE, &ADST16, 0),
        Pass::Fdst16 => pass!(16, 8, DENSE, &FDST16, 0),
        Pass::Ddtx16 => pass!(16, 8, DENSE, &DDTX16, 0),
        Pass::Fddt16 => pass!(16, 8, DENSE, &FDDT16, 0),
        Pass::Dct32 => pass!(32, 16, SPLIT, &DCT32, 0),
        _ => Some(0),
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn stage_rows8_v4(coeffs: &[i32], h: usize, w: usize, rescale: bool, staged: &mut [i32]) -> usize {
    let coded = (coeffs.len() / 8).min(h);
    let mul = _mm256_set1_epi32(2896);
    let bias = _mm256_set1_epi32(1 << 11);
    let zero = _mm256_setzero_si256();
    let row_words = w / 2;
    for r in 0..coded {
        let mut v = load_i32x8_or_zero(coeffs, 8 * r);
        if rescale {
            v = _mm256_srai_epi32::<12>(_mm256_add_epi32(_mm256_mullo_epi32(v, mul), bias));
        }
        let packed = _mm_packs_epi32(_mm256_castsi256_si128(v), _mm256_extracti128_si256::<1>(v));
        let row_vec = _mm256_set_m128i(_mm_setzero_si128(), packed);
        store_i32x8_at(staged, r * row_words, row_vec);
        if w == 32 {
            store_i32x8_at(staged, r * row_words + 8, zero);
        }
    }
    store_i32x8_at(staged, coded * row_words, zero);
    if w == 32 {
        store_i32x8_at(staged, coded * row_words + 8, zero);
    }
    coded
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn products_v4<const H: usize, const P: usize>(
    v: &[__m512i],
    mask: u32,
    k: &[[u32; H]; P],
    init: __m512i,
) -> [__m512i; H] {
    let mut sum = [init; H];
    let n = v.len().min(P);
    for p in 0..n {
        if mask & (1 << p) != 0 {
            let vp = v[p];
            for j in 0..H {
                sum[j] = madd_splat_v4(sum[j], vp, k[p][j]);
            }
        }
    }
    sum
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn butterfly_v4<const H: usize, const M: usize>(
    e: &[__m512i; H],
    o: &[__m512i; H],
) -> [__m512i; M] {
    let mut out = [_mm512_setzero_si512(); M];
    let n = H.min(M);
    for i in 0..n {
        out[i] = _mm512_add_epi32(e[i], o[i]);
        if M - 1 - i < M {
            out[M - 1 - i] = _mm512_sub_epi32(e[i], o[i]);
        }
    }
    out
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn dct4_v4(v: &[__m512i], mask: u32, rnd: __m512i) -> [__m512i; 4] {
    let even = if !v.is_empty() && (mask & 1) != 0 {
        [
            madd_splat_v4(rnd, v[0], const { pack(64, 64) }),
            madd_splat_v4(rnd, v[0], const { pack(64, -64) }),
        ]
    } else {
        [rnd; 2]
    };
    let odd = products_v4(
        v.get(1..).unwrap_or_default(),
        mask >> 1,
        &ODD4,
        _mm512_setzero_si512(),
    );
    butterfly_v4::<2, 4>(&even, &odd)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn dct8_v4(v: &[__m512i], mask: u32, rnd: __m512i) -> [__m512i; 8] {
    let even = dct4_v4(v, mask, rnd);
    let odd = products_v4(
        v.get(2..).unwrap_or_default(),
        mask >> 2,
        &ODD8,
        _mm512_setzero_si512(),
    );
    butterfly_v4::<4, 8>(&even, &odd)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn dct16_v4(v: &[__m512i], mask: u32, rnd: __m512i) -> [__m512i; 16] {
    let even = dct8_v4(v, mask, rnd);
    let odd = products_v4(
        v.get(4..).unwrap_or_default(),
        mask >> 4,
        &ODD16,
        _mm512_setzero_si512(),
    );
    butterfly_v4::<8, 16>(&even, &odd)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
#[expect(clippy::too_many_arguments)]
fn put_col_rows_v4<const OUT: u8>(
    tile: &mut [i32; 512],
    residual: &mut [i32],
    round: Round512,
    w: usize,
    c: usize,
    (a, b): (usize, usize),
    va: __m512i,
    vb: __m512i,
) {
    let va = round.shift_only(va);
    let vb = round.shift_only(vb);
    if OUT == RESIDUAL {
        let low = _mm512_set1_epi32(-256);
        let high = _mm512_set1_epi32(255);
        store_i32x16_at(
            residual,
            a * w + 16 * c,
            _mm512_min_epi32(_mm512_max_epi32(va, low), high),
        );
        store_i32x16_at(
            residual,
            b * w + 16 * c,
            _mm512_min_epi32(_mm512_max_epi32(vb, low), high),
        );
        return;
    }
    store_i32x8_at(tile, a * TILE_ROW + 8 * c, _mm512_cvtsepi32_epi16(va));
    store_i32x8_at(tile, b * TILE_ROW + 8 * c, _mm512_cvtsepi32_epi16(vb));
}

#[inline]
fn used_pairs_v4(mask: u32, len: usize) -> usize {
    ((u32::BITS - mask.leading_zeros()) as usize)
        .next_multiple_of(2)
        .min(len)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
#[expect(
    clippy::too_many_arguments,
    clippy::many_single_char_names,
    reason = "even half e, odd inputs v, kernel k and odd sum o, as in § 7.15.2.1"
)]
fn odd_rows_v4<const H: usize, const P: usize, const OUT: u8, const U: usize>(
    e: &[__m512i; H],
    v: &[__m512i],
    k: &[[u32; H]; P],
    tile: &mut [i32; 512],
    residual: &mut [i32],
    round: Round512,
    w: usize,
    c: usize,
) {
    let lim = U.min(v.len()).min(P);
    for n in 0..H {
        let mut o = _mm512_setzero_si512();
        for p in 0..lim {
            o = madd_splat_v4(o, v[p], k[p][n]);
        }
        put_col_rows_v4::<OUT>(
            tile,
            residual,
            round,
            w,
            c,
            (n, 2 * H - 1 - n),
            _mm512_add_epi32(e[n], o),
            _mm512_sub_epi32(e[n], o),
        );
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn dense_rows_v4<const M: usize, const HM: usize, const OUT: u8, const U: usize>(
    v: &[__m512i; HM],
    k: &[[u32; M]; HM],
    tile: &mut [i32; 512],
    residual: &mut [i32],
    round: Round512,
    w: usize,
    c: usize,
) {
    let lim = U.min(HM);
    for m in 0..HM {
        let mut sa = round.rnd;
        let mut sb = round.rnd;
        for p in 0..lim {
            let vp = v[p];
            sa = madd_splat_v4(sa, vp, k[p][2 * m]);
            sb = madd_splat_v4(sb, vp, k[p][2 * m + 1]);
        }
        put_col_rows_v4::<OUT>(tile, residual, round, w, c, (2 * m, 2 * m + 1), sa, sb);
    }
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn col_pass_v4<const M: usize, const HM: usize, const KIND: u8, const OUT: u8>(
    (k, scale): (&[[u32; M]; HM], i32),
    pairs: &[i32; 16 * PAIR],
    (mask, shift, w): (u32, u32, usize),
    tile: &mut [i32; 512],
    residual: &mut [i32],
) {
    let round = Round512::new(shift);
    let cols16 = (w / 16).clamp(1, 2);
    for c in 0..cols16 {
        let mut v = [_mm512_setzero_si512(); HM];
        for q in 0..HM {
            if mask & (1 << q) != 0 {
                v[q] = load_i32x16_or_zero(pairs, q * PAIR + 16 * c);
            }
        }
        match (KIND, M) {
            (IDENTITY, _) => {
                for q in 0..HM {
                    put_col_rows_v4::<OUT>(
                        tile,
                        residual,
                        round,
                        w,
                        c,
                        (2 * q, 2 * q + 1),
                        madd_splat_v4(round.rnd, v[q], scale as u32),
                        madd_splat_v4(round.rnd, v[q], (scale as u32) << 16),
                    );
                }
            }
            (SPLIT, 4) => {
                let e = dct4_v4(&v, mask, round.rnd);
                put_col_rows_v4::<OUT>(tile, residual, round, w, c, (0, 3), e[0], e[3]);
                put_col_rows_v4::<OUT>(tile, residual, round, w, c, (1, 2), e[1], e[2]);
            }
            (SPLIT, 8) => {
                let e = dct4_v4(&v, mask, round.rnd);
                odd_rows_v4::<4, 2, OUT, 2>(
                    &e,
                    v.get(2..4).unwrap_or_default(),
                    &ODD8,
                    tile,
                    residual,
                    round,
                    w,
                    c,
                );
            }
            (SPLIT, 16) => {
                let e = dct8_v4(&v, mask, round.rnd);
                let odd_v = v.get(4..8).unwrap_or_default();
                match used_pairs_v4(mask >> 4, 4) {
                    0..=2 => {
                        odd_rows_v4::<8, 4, OUT, 2>(&e, odd_v, &ODD16, tile, residual, round, w, c);
                    }
                    _ => {
                        odd_rows_v4::<8, 4, OUT, 4>(&e, odd_v, &ODD16, tile, residual, round, w, c);
                    }
                }
            }
            (SPLIT, _) => {
                let e = dct16_v4(&v, mask, round.rnd);
                let odd_v = v.get(8..16).unwrap_or_default();
                match used_pairs_v4(mask >> 8, 8) {
                    0..=2 => {
                        odd_rows_v4::<16, 8, OUT, 2>(
                            &e, odd_v, &ODD32, tile, residual, round, w, c,
                        );
                    }
                    3..=4 => {
                        odd_rows_v4::<16, 8, OUT, 4>(
                            &e, odd_v, &ODD32, tile, residual, round, w, c,
                        );
                    }
                    _ => {
                        odd_rows_v4::<16, 8, OUT, 8>(
                            &e, odd_v, &ODD32, tile, residual, round, w, c,
                        );
                    }
                }
            }
            _ => match used_pairs_v4(mask, HM) {
                0..=2 => dense_rows_v4::<M, HM, OUT, 2>(&v, k, tile, residual, round, w, c),
                3..=4 => dense_rows_v4::<M, HM, OUT, 4>(&v, k, tile, residual, round, w, c),
                5..=8 => dense_rows_v4::<M, HM, OUT, 8>(&v, k, tile, residual, round, w, c),
                _ => dense_rows_v4::<M, HM, OUT, 16>(&v, k, tile, residual, round, w, c),
            },
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn cols_v4<const OUT: u8>(
    shape: &InverseTransformAdd,
    pairs: &[i32; 16 * PAIR],
    mask: u32,
    tile: &mut [i32; 512],
    residual: &mut [i32],
) {
    let passes = (mask, u32::from(shape.col_shift), 1usize << shape.w_log2);
    macro_rules! pass {
        ($m:literal, $hm:literal, $kind:expr, $k:expr, $scale:expr) => {
            col_pass_v4::<$m, $hm, { $kind }, OUT>(($k, $scale), pairs, passes, tile, residual)
        };
    }
    match shape.passes.1 {
        Pass::Identity4 => pass!(4, 2, IDENTITY, &DCT4, 128),
        Pass::Identity8 => pass!(8, 4, IDENTITY, &DCT8, 181),
        Pass::Identity16 => pass!(16, 8, IDENTITY, &DCT16, 256),
        Pass::Identity32 => pass!(32, 16, IDENTITY, &DCT32, 362),
        Pass::Dct4 => pass!(4, 2, SPLIT, &DCT4, 0),
        Pass::Adst4 => pass!(4, 2, DENSE, &ADST4, 0),
        Pass::Fdst4 => pass!(4, 2, DENSE, &FDST4, 0),
        Pass::Dct8 => pass!(8, 4, SPLIT, &DCT8, 0),
        Pass::Adst8 => pass!(8, 4, DENSE, &ADST8, 0),
        Pass::Fdst8 => pass!(8, 4, DENSE, &FDST8, 0),
        Pass::Ddtx8 => pass!(8, 4, DENSE, &DDTX8, 0),
        Pass::Fddt8 => pass!(8, 4, DENSE, &FDDT8, 0),
        Pass::Dct16 => pass!(16, 8, SPLIT, &DCT16, 0),
        Pass::Adst16 => pass!(16, 8, DENSE, &ADST16, 0),
        Pass::Fdst16 => pass!(16, 8, DENSE, &FDST16, 0),
        Pass::Ddtx16 => pass!(16, 8, DENSE, &DDTX16, 0),
        Pass::Fddt16 => pass!(16, 8, DENSE, &FDDT16, 0),
        Pass::Dct32 => pass!(32, 16, SPLIT, &DCT32, 0),
    }
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn add_tile_u8_v4<const W: usize>(tile: &[i32; 512], h: usize, dst: &mut [u8], stride: usize) {
    let zero = _mm512_setzero_si512();
    let rows = h.min(32);
    if W == 32 {
        for r in 0..rows {
            let res = load_i32x16_or_zero(tile, r * TILE_ROW);
            if let Some(slot) = dst
                .get_mut(r * stride..)
                .and_then(<[u8]>::first_chunk_mut::<32>)
            {
                let pred = _mm512_cvtepu8_epi16(load_u8x32(slot));
                let sum = _mm512_max_epi16(_mm512_adds_epi16(pred, res), zero);
                store_u8x32(slot, _mm512_cvtusepi16_epi8(sum));
            }
        }
        return;
    }
    let pairs = rows / 2;
    for pair in 0..pairs {
        let r0 = 2 * pair;
        let r1 = r0 + 1;
        let res0 = load_i32x8_or_zero(tile, r0 * TILE_ROW);
        let res1 = load_i32x8_or_zero(tile, r1 * TILE_ROW);
        let res = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(res0), res1);
        let (Some(p0), Some(p1)) = (
            dst.get(r0 * stride..).and_then(<[u8]>::first_chunk::<16>),
            dst.get(r1 * stride..).and_then(<[u8]>::first_chunk::<16>),
        ) else {
            return;
        };
        let pred = _mm512_cvtepu8_epi16(_mm256_set_m128i(load_u8x16(p1), load_u8x16(p0)));
        let packed = _mm512_cvtusepi16_epi8(_mm512_max_epi16(_mm512_adds_epi16(pred, res), zero));
        if let Some(slot) = dst
            .get_mut(r0 * stride..)
            .and_then(<[u8]>::first_chunk_mut::<16>)
        {
            store_u8x16(slot, _mm256_castsi256_si128(packed));
        }
        if let Some(slot) = dst
            .get_mut(r1 * stride..)
            .and_then(<[u8]>::first_chunk_mut::<16>)
        {
            store_u8x16(slot, _mm256_extracti128_si256::<1>(packed));
        }
    }
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn add_tile_u16_v4<const W: usize>(
    tile: &[i32; 512],
    h: usize,
    dst: &mut [u16],
    stride: usize,
    max: i16,
) {
    let zero = _mm512_setzero_si512();
    let max_v = _mm512_set1_epi16(max);
    let rows = h.min(32);
    if W == 32 {
        for r in 0..rows {
            let res = load_i32x16_or_zero(tile, r * TILE_ROW);
            if let Some(slot) = dst
                .get_mut(r * stride..)
                .and_then(<[u16]>::first_chunk_mut::<32>)
            {
                let pred = load_u16x32(slot);
                let sum =
                    _mm512_min_epi16(_mm512_max_epi16(_mm512_adds_epi16(pred, res), zero), max_v);
                store_u16x32(slot, sum);
            }
        }
        return;
    }
    let pairs = rows / 2;
    for pair in 0..pairs {
        let r0 = 2 * pair;
        let r1 = r0 + 1;
        let res0 = load_i32x8_or_zero(tile, r0 * TILE_ROW);
        let res1 = load_i32x8_or_zero(tile, r1 * TILE_ROW);
        let res = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(res0), res1);
        let (Some(p0), Some(p1)) = (
            dst.get(r0 * stride..).and_then(<[u16]>::first_chunk::<16>),
            dst.get(r1 * stride..).and_then(<[u16]>::first_chunk::<16>),
        ) else {
            return;
        };
        let pred =
            _mm512_inserti64x4::<1>(_mm512_castsi256_si512(load_u16x16(p0)), load_u16x16(p1));
        let sum = _mm512_min_epi16(_mm512_max_epi16(_mm512_adds_epi16(pred, res), zero), max_v);
        if let Some(slot) = dst
            .get_mut(r0 * stride..)
            .and_then(<[u16]>::first_chunk_mut::<16>)
        {
            store_u16x16(slot, _mm512_castsi512_si256(sum));
        }
        if let Some(slot) = dst
            .get_mut(r1 * stride..)
            .and_then(<[u16]>::first_chunk_mut::<16>)
        {
            store_u16x16(slot, _mm512_extracti64x4_epi64::<1>(sum));
        }
    }
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn add_low_dct_u8_v4(
    shape: &InverseTransformAdd,
    pairs: &[i32; 16 * PAIR],
    mask: u32,
    dst: &mut [u8],
    stride: usize,
) {
    let (w, h) = (1usize << shape.w_log2, 1usize << shape.h_log2);
    let weights: &[[u32; 3]] = match h {
        8 => &tables::LOW8,
        16 => &tables::LOW16,
        _ => &tables::LOW32,
    };
    let round = Round512::new(u32::from(shape.col_shift));
    let idx = [0, h / 4, h / 8];
    let zero256 = _mm256_setzero_si256();
    let cols16 = w / 16;
    for c in 0..cols16 {
        let col = 16 * c;
        let base = if mask & (1 << idx[0]) != 0 {
            load_i32x16_or_zero(pairs, idx[0] * PAIR + col)
        } else {
            _mm512_setzero_si512()
        };
        let odd = if mask & (1 << idx[1]) != 0 {
            load_i32x16_or_zero(pairs, idx[1] * PAIR + col)
        } else {
            _mm512_setzero_si512()
        };
        let even = if mask & (1 << idx[2]) != 0 {
            load_i32x16_or_zero(pairs, idx[2] * PAIR + col)
        } else {
            _mm512_setzero_si512()
        };
        for r in 0..weights.len() {
            let [k0, k1, k2] = weights[r];
            let x = madd_splat_v4(round.rnd, base, k0);
            let x = madd_splat_v4(x, odd, k1);
            let res = _mm512_cvtsepi32_epi16(round.shift_only(madd_splat_v4(x, even, k2)));
            if let Some(slot) = dst
                .get_mut(r * stride + col..)
                .and_then(<[u8]>::first_chunk_mut::<16>)
            {
                let pred = _mm256_cvtepu8_epi16(load_u8x16(slot));
                let sum = _mm256_max_epi16(_mm256_adds_epi16(pred, res), zero256);
                store_u8x16(slot, _mm256_cvtusepi16_epi8(sum));
            }
        }
    }
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn add_low_dct_u16_v4(
    shape: &InverseTransformAdd,
    pairs: &[i32; 16 * PAIR],
    mask: u32,
    dst: &mut [u16],
    stride: usize,
    max: i16,
) {
    let (w, h) = (1usize << shape.w_log2, 1usize << shape.h_log2);
    let weights: &[[u32; 3]] = match h {
        8 => &tables::LOW8,
        16 => &tables::LOW16,
        _ => &tables::LOW32,
    };
    let round = Round512::new(u32::from(shape.col_shift));
    let idx = [0, h / 4, h / 8];
    let zero256 = _mm256_setzero_si256();
    let max_v = _mm256_set1_epi16(max);
    let cols16 = w / 16;
    for c in 0..cols16 {
        let col = 16 * c;
        let base = if mask & (1 << idx[0]) != 0 {
            load_i32x16_or_zero(pairs, idx[0] * PAIR + col)
        } else {
            _mm512_setzero_si512()
        };
        let odd = if mask & (1 << idx[1]) != 0 {
            load_i32x16_or_zero(pairs, idx[1] * PAIR + col)
        } else {
            _mm512_setzero_si512()
        };
        let even = if mask & (1 << idx[2]) != 0 {
            load_i32x16_or_zero(pairs, idx[2] * PAIR + col)
        } else {
            _mm512_setzero_si512()
        };
        for r in 0..weights.len() {
            let [k0, k1, k2] = weights[r];
            let x = madd_splat_v4(round.rnd, base, k0);
            let x = madd_splat_v4(x, odd, k1);
            let res = _mm512_cvtsepi32_epi16(round.shift_only(madd_splat_v4(x, even, k2)));
            if let Some(slot) = dst
                .get_mut(r * stride + col..)
                .and_then(<[u16]>::first_chunk_mut::<16>)
            {
                let pred = load_u16x16(slot);
                let sum = _mm256_min_epi16(
                    _mm256_max_epi16(_mm256_adds_epi16(pred, res), zero256),
                    max_v,
                );
                store_u16x16(slot, sum);
            }
        }
    }
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn add_flat_u8_v4<const W: usize>(value: i32, h: usize, dst: &mut [u8], stride: usize) {
    let val = _mm512_set1_epi16(value as i16);
    let zero = _mm512_setzero_si512();
    if W == 32 {
        for r in 0..h {
            if let Some(slot) = dst
                .get_mut(r * stride..)
                .and_then(<[u8]>::first_chunk_mut::<32>)
            {
                let pred = _mm512_cvtepu8_epi16(load_u8x32(slot));
                let sum = _mm512_max_epi16(_mm512_adds_epi16(pred, val), zero);
                store_u8x32(slot, _mm512_cvtusepi16_epi8(sum));
            }
        }
        return;
    }
    let val256 = _mm256_set1_epi16(value as i16);
    let zero256 = _mm256_setzero_si256();
    for r in 0..h {
        if let Some(slot) = dst
            .get_mut(r * stride..)
            .and_then(<[u8]>::first_chunk_mut::<16>)
        {
            let pred = _mm256_cvtepu8_epi16(load_u8x16(slot));
            let sum = _mm256_max_epi16(_mm256_adds_epi16(pred, val256), zero256);
            store_u8x16(slot, _mm256_cvtusepi16_epi8(sum));
        }
    }
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn add_flat_u16_v4<const W: usize>(value: i32, h: usize, dst: &mut [u16], stride: usize, max: i16) {
    if W == 32 {
        let val = _mm512_set1_epi16(value as i16);
        let zero = _mm512_setzero_si512();
        let max_v = _mm512_set1_epi16(max);
        for r in 0..h {
            if let Some(slot) = dst
                .get_mut(r * stride..)
                .and_then(<[u16]>::first_chunk_mut::<32>)
            {
                let pred = load_u16x32(slot);
                let sum =
                    _mm512_min_epi16(_mm512_max_epi16(_mm512_adds_epi16(pred, val), zero), max_v);
                store_u16x32(slot, sum);
            }
        }
        return;
    }
    let val = _mm256_set1_epi16(value as i16);
    let zero = _mm256_setzero_si256();
    let max_v = _mm256_set1_epi16(max);
    for r in 0..h {
        if let Some(slot) = dst
            .get_mut(r * stride..)
            .and_then(<[u16]>::first_chunk_mut::<16>)
        {
            let pred = load_u16x16(slot);
            let sum = _mm256_min_epi16(_mm256_max_epi16(_mm256_adds_epi16(pred, val), zero), max_v);
            store_u16x16(slot, sum);
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn clip_round_i32_v4(v: __m512i, round: Round512, neg_b: __m512i, pos_b: __m512i) -> __m512i {
    _mm512_min_epi32(_mm512_max_epi32(round.apply(v), neg_b), pos_b)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
#[expect(clippy::too_many_arguments)]
fn load_i32_row_chunk(
    coeffs: &[i32],
    base: usize,
    in_w: usize,
    col_off: usize,
    is_dc: bool,
    dequant: Option<&Input512>,
    rescale: bool,
    neg_b: __m512i,
    pos_b: __m512i,
) -> __m512i {
    let mut v = if col_off >= in_w {
        return _mm512_setzero_si512();
    } else if in_w - col_off >= 16 && coeffs.len().saturating_sub(base + col_off) >= 16 {
        load_i32x16_or_zero(coeffs, base + col_off)
    } else {
        let mut buf = [0i32; 16];
        let avail = (in_w - col_off).min(coeffs.len().saturating_sub(base + col_off));
        for i in 0..avail {
            buf[i] = coeffs[base + col_off + i];
        }
        load_i32x16(&buf)
    };
    if let Some(dq) = dequant {
        let q = if is_dc { dq.dc } else { dq.ac };
        v = dq.level(v, q);
        v = _mm512_min_epi32(_mm512_max_epi32(v, neg_b), pos_b);
    }
    if rescale {
        let mul = _mm512_mullo_epi32(v, _mm512_set1_epi32(2896));
        v = _mm512_srai_epi32::<12>(_mm512_add_epi32(mul, _mm512_set1_epi32(1 << 11)));
    }
    _mm512_min_epi32(_mm512_max_epi32(v, neg_b), pos_b)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
#[expect(clippy::too_many_arguments)]
fn dct32_row_pair_i32_v4(
    ra: [__m512i; 2],
    rb: [__m512i; 2],
    in_w: usize,
    round: Round512,
    neg_b: __m512i,
    pos_b: __m512i,
    out_a: &mut [i32],
    out_b: Option<&mut [i32]>,
) {
    let z = [
        _mm512_inserti64x4::<1>(
            _mm512_castsi256_si512(_mm512_castsi512_si256(ra[0])),
            _mm512_castsi512_si256(rb[0]),
        ),
        _mm512_inserti64x4::<1>(
            _mm512_castsi256_si512(_mm512_extracti64x4_epi64::<1>(ra[0])),
            _mm512_extracti64x4_epi64::<1>(rb[0]),
        ),
        _mm512_inserti64x4::<1>(
            _mm512_castsi256_si512(_mm512_castsi512_si256(ra[1])),
            _mm512_castsi512_si256(rb[1]),
        ),
        _mm512_inserti64x4::<1>(
            _mm512_castsi256_si512(_mm512_extracti64x4_epi64::<1>(ra[1])),
            _mm512_extracti64x4_epi64::<1>(rb[1]),
        ),
    ];
    let zero = _mm512_setzero_si512();
    let mut ee = zero;
    let mut eo = zero;
    let mut oa = zero;
    let mut ob = zero;
    let groups = in_w / 4;
    for g in 0..groups {
        let zv = z[g / 2];
        let gv = if g % 2 == 0 {
            _mm512_shuffle_i64x2::<0xA0>(zv, zv)
        } else {
            _mm512_shuffle_i64x2::<0xF5>(zv, zv)
        };
        if _mm512_test_epi32_mask(gv, gv) == 0 {
            continue;
        }
        let x0 = _mm512_shuffle_epi32::<0x00>(gv);
        let x1 = _mm512_shuffle_epi32::<0x55>(gv);
        let x2 = _mm512_shuffle_epi32::<0xAA>(gv);
        let x3 = _mm512_shuffle_epi32::<0xFF>(gv);
        let k0 = 4 * g;
        let ke = _mm512_broadcast_i64x4(load_i32x8_or_zero(&DCT_KERNEL32[k0], 0));
        let ko = _mm512_broadcast_i64x4(load_i32x8_or_zero(&DCT_KERNEL32[k0 + 2], 0));
        let ka0 = _mm512_broadcast_i64x4(load_i32x8_or_zero(&DCT_KERNEL32[k0 + 1], 0));
        let kb0 = _mm512_broadcast_i64x4(load_i32x8_or_zero(&DCT32_ODD_HI[2 * g], 0));
        let ka1 = _mm512_broadcast_i64x4(load_i32x8_or_zero(&DCT_KERNEL32[k0 + 3], 0));
        let kb1 = _mm512_broadcast_i64x4(load_i32x8_or_zero(&DCT32_ODD_HI[2 * g + 1], 0));
        ee = _mm512_add_epi32(ee, _mm512_mullo_epi32(x0, ke));
        eo = _mm512_add_epi32(eo, _mm512_mullo_epi32(x2, ko));
        oa = _mm512_add_epi32(
            oa,
            _mm512_add_epi32(_mm512_mullo_epi32(x1, ka0), _mm512_mullo_epi32(x3, ka1)),
        );
        ob = _mm512_add_epi32(
            ob,
            _mm512_add_epi32(_mm512_mullo_epi32(x1, kb0), _mm512_mullo_epi32(x3, kb1)),
        );
    }
    let rev = _mm512_setr_epi32(7, 6, 5, 4, 3, 2, 1, 0, 15, 14, 13, 12, 11, 10, 9, 8);
    let p = _mm512_add_epi32(ee, eo);
    let m = _mm512_sub_epi32(ee, eo);
    let q0 = clip_round_i32_v4(_mm512_add_epi32(p, oa), round, neg_b, pos_b);
    let q1 = _mm512_permutexvar_epi32(
        rev,
        clip_round_i32_v4(_mm512_add_epi32(m, ob), round, neg_b, pos_b),
    );
    let q2 = clip_round_i32_v4(_mm512_sub_epi32(m, ob), round, neg_b, pos_b);
    let q3 = _mm512_permutexvar_epi32(
        rev,
        clip_round_i32_v4(_mm512_sub_epi32(p, oa), round, neg_b, pos_b),
    );
    store_i32x8_at(out_a, 0, _mm512_castsi512_si256(q0));
    store_i32x8_at(out_a, 8, _mm512_castsi512_si256(q1));
    store_i32x8_at(out_a, 16, _mm512_castsi512_si256(q2));
    store_i32x8_at(out_a, 24, _mm512_castsi512_si256(q3));
    if let Some(out_b) = out_b {
        store_i32x8_at(out_b, 0, _mm512_extracti64x4_epi64::<1>(q0));
        store_i32x8_at(out_b, 8, _mm512_extracti64x4_epi64::<1>(q1));
        store_i32x8_at(out_b, 16, _mm512_extracti64x4_epi64::<1>(q2));
        store_i32x8_at(out_b, 24, _mm512_extracti64x4_epi64::<1>(q3));
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
#[expect(clippy::too_many_arguments)]
fn dct16_row_pair_i32_v4(
    ra: __m512i,
    rb: __m512i,
    in_w: usize,
    round: Round512,
    neg_b: __m512i,
    pos_b: __m512i,
    out_a: &mut [i32],
    out_b: Option<&mut [i32]>,
) {
    let z = [
        _mm512_inserti64x4::<1>(
            _mm512_castsi256_si512(_mm512_castsi512_si256(ra)),
            _mm512_castsi512_si256(rb),
        ),
        _mm512_inserti64x4::<1>(
            _mm512_castsi256_si512(_mm512_extracti64x4_epi64::<1>(ra)),
            _mm512_extracti64x4_epi64::<1>(rb),
        ),
    ];
    let zero = _mm512_setzero_si512();
    let mut even = zero;
    let mut odd = zero;
    let groups = in_w / 4;
    for g in 0..groups {
        let zv = z[g / 2];
        let gv = if g % 2 == 0 {
            _mm512_shuffle_i64x2::<0xA0>(zv, zv)
        } else {
            _mm512_shuffle_i64x2::<0xF5>(zv, zv)
        };
        if _mm512_test_epi32_mask(gv, gv) == 0 {
            continue;
        }
        let x0 = _mm512_shuffle_epi32::<0x00>(gv);
        let x1 = _mm512_shuffle_epi32::<0x55>(gv);
        let x2 = _mm512_shuffle_epi32::<0xAA>(gv);
        let x3 = _mm512_shuffle_epi32::<0xFF>(gv);
        let k0 = 4 * g;
        let w0 = _mm512_broadcast_i64x4(load_i32x8_or_zero(&DCT_KERNEL16[k0], 0));
        let w1 = _mm512_broadcast_i64x4(load_i32x8_or_zero(&DCT_KERNEL16[k0 + 1], 0));
        let w2 = _mm512_broadcast_i64x4(load_i32x8_or_zero(&DCT_KERNEL16[k0 + 2], 0));
        let w3 = _mm512_broadcast_i64x4(load_i32x8_or_zero(&DCT_KERNEL16[k0 + 3], 0));
        even = _mm512_add_epi32(
            even,
            _mm512_add_epi32(_mm512_mullo_epi32(x0, w0), _mm512_mullo_epi32(x2, w2)),
        );
        odd = _mm512_add_epi32(
            odd,
            _mm512_add_epi32(_mm512_mullo_epi32(x1, w1), _mm512_mullo_epi32(x3, w3)),
        );
    }
    let rev = _mm512_setr_epi32(7, 6, 5, 4, 3, 2, 1, 0, 15, 14, 13, 12, 11, 10, 9, 8);
    let q0 = clip_round_i32_v4(_mm512_add_epi32(even, odd), round, neg_b, pos_b);
    let q1 = _mm512_permutexvar_epi32(
        rev,
        clip_round_i32_v4(_mm512_sub_epi32(even, odd), round, neg_b, pos_b),
    );
    store_i32x8_at(out_a, 0, _mm512_castsi512_si256(q0));
    store_i32x8_at(out_a, 8, _mm512_castsi512_si256(q1));
    if let Some(out_b) = out_b {
        store_i32x8_at(out_b, 0, _mm512_extracti64x4_epi64::<1>(q0));
        store_i32x8_at(out_b, 8, _mm512_extracti64x4_epi64::<1>(q1));
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn dense16_row_i32_v4(
    x: __m512i,
    kernel: &[[i32; 16]; 16],
    in_w: usize,
    rev_out: bool,
    round: Round512,
    neg_b: __m512i,
    pos_b: __m512i,
) -> __m512i {
    let mut sum = _mm512_setzero_si512();
    let groups = in_w / 4;
    for g in 0..groups {
        let gv = match g {
            0 => _mm512_shuffle_i64x2::<0x00>(x, x),
            1 => _mm512_shuffle_i64x2::<0x55>(x, x),
            2 => _mm512_shuffle_i64x2::<0xAA>(x, x),
            _ => _mm512_shuffle_i64x2::<0xFF>(x, x),
        };
        if _mm512_test_epi32_mask(gv, gv) == 0 {
            continue;
        }
        let k0 = 4 * g;
        let x0 = _mm512_shuffle_epi32::<0x00>(gv);
        let x1 = _mm512_shuffle_epi32::<0x55>(gv);
        let x2 = _mm512_shuffle_epi32::<0xAA>(gv);
        let x3 = _mm512_shuffle_epi32::<0xFF>(gv);
        sum = _mm512_add_epi32(sum, _mm512_mullo_epi32(x0, load_i32x16(&kernel[k0])));
        sum = _mm512_add_epi32(sum, _mm512_mullo_epi32(x1, load_i32x16(&kernel[k0 + 1])));
        sum = _mm512_add_epi32(sum, _mm512_mullo_epi32(x2, load_i32x16(&kernel[k0 + 2])));
        sum = _mm512_add_epi32(sum, _mm512_mullo_epi32(x3, load_i32x16(&kernel[k0 + 3])));
    }
    let out = clip_round_i32_v4(sum, round, neg_b, pos_b);
    if rev_out {
        _mm512_permutexvar_epi32(
            _mm512_setr_epi32(15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0),
            out,
        )
    } else {
        out
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn dct4_col_i32(v0: __m512i, v1: __m512i, v2: __m512i, v3: __m512i) -> [__m512i; 4] {
    let c64 = _mm512_set1_epi32(64);
    let a0 = _mm512_mullo_epi32(v0, c64);
    let a2 = _mm512_mullo_epi32(v2, c64);
    let e0 = _mm512_add_epi32(a0, a2);
    let e1 = _mm512_sub_epi32(a0, a2);
    let o0 = _mm512_add_epi32(
        _mm512_mullo_epi32(v1, _mm512_set1_epi32(DCT_KERNEL4[1][0])),
        _mm512_mullo_epi32(v3, _mm512_set1_epi32(DCT_KERNEL4[3][0])),
    );
    let o1 = _mm512_add_epi32(
        _mm512_mullo_epi32(v1, _mm512_set1_epi32(DCT_KERNEL4[1][1])),
        _mm512_mullo_epi32(v3, _mm512_set1_epi32(DCT_KERNEL4[3][1])),
    );
    [
        _mm512_add_epi32(e0, o0),
        _mm512_add_epi32(e1, o1),
        _mm512_sub_epi32(e1, o1),
        _mm512_sub_epi32(e0, o0),
    ]
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn dct8_col_i32(v: &[__m512i; 8]) -> [__m512i; 8] {
    let e = dct4_col_i32(v[0], v[2], v[4], v[6]);
    let mut o = [_mm512_setzero_si512(); 4];
    for n in 0..4 {
        let mut s = _mm512_mullo_epi32(v[1], _mm512_set1_epi32(DCT_KERNEL8[1][n]));
        s = _mm512_add_epi32(
            s,
            _mm512_mullo_epi32(v[3], _mm512_set1_epi32(DCT_KERNEL8[3][n])),
        );
        s = _mm512_add_epi32(
            s,
            _mm512_mullo_epi32(v[5], _mm512_set1_epi32(DCT_KERNEL8[5][n])),
        );
        s = _mm512_add_epi32(
            s,
            _mm512_mullo_epi32(v[7], _mm512_set1_epi32(DCT_KERNEL8[7][n])),
        );
        o[n] = s;
    }
    butterfly_v4::<4, 8>(&e, &o)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn dct16_col_i32(v: &[__m512i; 16], coded_limit: usize) -> [__m512i; 16] {
    let ev = [v[0], v[2], v[4], v[6], v[8], v[10], v[12], v[14]];
    let e = dct8_col_i32(&ev);
    let mut o = [_mm512_setzero_si512(); 8];
    let odd_count = coded_limit.min(16) / 2;
    for n in 0..8 {
        let mut s = _mm512_setzero_si512();
        for k in 0..odd_count {
            let idx = 2 * k + 1;
            s = _mm512_add_epi32(
                s,
                _mm512_mullo_epi32(v[idx], _mm512_set1_epi32(DCT_KERNEL16[idx][n])),
            );
        }
        o[n] = s;
    }
    butterfly_v4::<8, 16>(&e, &o)
}

enum I32Out<'a> {
    Words {
        dst: &'a mut [u16],
        stride: usize,
        max: i32,
    },
    Residual {
        out: &'a mut [i32],
        w: usize,
        bound: i32,
    },
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn emit_i32_row(out: &mut I32Out<'_>, row: usize, col: usize, v: __m512i, round: Round512) {
    let r = round.apply(v);
    match out {
        I32Out::Words { dst, stride, max } => {
            if let Some(slot) = dst
                .get_mut(row * *stride + col..)
                .and_then(<[u16]>::first_chunk_mut::<16>)
            {
                let pred = _mm512_cvtepu16_epi32(load_u16x16(slot));
                let sum = _mm512_min_epi32(
                    _mm512_max_epi32(_mm512_add_epi32(pred, r), _mm512_setzero_si512()),
                    _mm512_set1_epi32(*max),
                );
                store_u16x16(slot, _mm512_cvtepi32_epi16(sum));
            }
        }
        I32Out::Residual { out, w, bound } => {
            let clamped = _mm512_min_epi32(
                _mm512_max_epi32(r, _mm512_set1_epi32(-*bound)),
                _mm512_set1_epi32(*bound - 1),
            );
            store_i32x16_at(out, row * *w + col, clamped);
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn dense_col_i32_v4<const M: usize>(
    v: &[__m512i],
    coded: usize,
    kernel: &[[i32; M]; M],
    rev_out: bool,
    col: usize,
    round: Round512,
    out: &mut I32Out<'_>,
) {
    let lim = coded.min(M);
    for n in 0..M {
        let kn = if rev_out { M - 1 - n } else { n };
        let mut s = _mm512_setzero_si512();
        for r in 0..lim {
            s = _mm512_add_epi32(
                s,
                _mm512_mullo_epi32(v[r], _mm512_set1_epi32(kernel[r][kn])),
            );
        }
        emit_i32_row(out, n, col, s, round);
    }
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
#[expect(
    clippy::many_single_char_names,
    reason = "transform width w, height h, even e and odd o lanes"
)]
fn transform_i32_v4(
    shape: &InverseTransformAdd,
    dequant: Option<FlatDequant>,
    coeffs: &[i32],
    rows8: bool,
    bit_depth: BitDepth,
    out: &mut I32Out<'_>,
    scratch: &mut [i32; 32 * 32],
) -> bool {
    let (w, h) = (1usize << shape.w_log2, 1usize << shape.h_log2);
    if w < 16 {
        return false;
    }
    let in_w = if rows8 { 8 } else { w };
    let coded = coeffs.len().div_ceil(in_w).min(h);
    if coded == 0 {
        if let I32Out::Residual { out, .. } = out {
            out.fill(0);
        }
        return true;
    }
    let bits = u32::from(bit_depth.bits());
    let row_bound = 1i32 << (bits + 7);
    let neg_b = _mm512_set1_epi32(-row_bound);
    let pos_b = _mm512_set1_epi32(row_bound - 1);
    #[expect(
        clippy::manual_map,
        reason = "target_feature constructor cannot run inside an Option::map closure"
    )]
    let dq_in = match dequant.as_ref() {
        Some(dq) => Some(Input512::new(dq, false)),
        None => None,
    };
    let row_round = Round512::new(u32::from(shape.row_shift));
    let rescale = shape.rescale;
    match shape.passes.0 {
        Pass::Identity16 | Pass::Identity32 => {
            let scale = _mm512_set1_epi32(if w == 16 { 256 } else { 362 });
            for r in 0..coded {
                for c in 0..(w / 16) {
                    let x = load_i32_row_chunk(
                        coeffs,
                        r * in_w,
                        in_w,
                        16 * c,
                        r == 0 && c == 0,
                        dq_in.as_ref(),
                        rescale,
                        neg_b,
                        pos_b,
                    );
                    let y =
                        clip_round_i32_v4(_mm512_mullo_epi32(x, scale), row_round, neg_b, pos_b);
                    store_i32x16_at(scratch, r * w + 16 * c, y);
                }
            }
        }
        Pass::Dct32 => {
            let mut r = 0;
            while r < coded {
                let ra0 = load_i32_row_chunk(
                    coeffs,
                    r * in_w,
                    in_w,
                    0,
                    r == 0,
                    dq_in.as_ref(),
                    rescale,
                    neg_b,
                    pos_b,
                );
                let ra1 = load_i32_row_chunk(
                    coeffs,
                    r * in_w,
                    in_w,
                    16,
                    false,
                    dq_in.as_ref(),
                    rescale,
                    neg_b,
                    pos_b,
                );
                if r + 1 < coded {
                    let rb0 = load_i32_row_chunk(
                        coeffs,
                        (r + 1) * in_w,
                        in_w,
                        0,
                        false,
                        dq_in.as_ref(),
                        rescale,
                        neg_b,
                        pos_b,
                    );
                    let rb1 = load_i32_row_chunk(
                        coeffs,
                        (r + 1) * in_w,
                        in_w,
                        16,
                        false,
                        dq_in.as_ref(),
                        rescale,
                        neg_b,
                        pos_b,
                    );
                    let (left, right) = scratch.split_at_mut((r + 1) * 32);
                    dct32_row_pair_i32_v4(
                        [ra0, ra1],
                        [rb0, rb1],
                        in_w,
                        row_round,
                        neg_b,
                        pos_b,
                        &mut left[r * 32..r * 32 + 32],
                        Some(&mut right[..32]),
                    );
                } else {
                    let zero = _mm512_setzero_si512();
                    dct32_row_pair_i32_v4(
                        [ra0, ra1],
                        [zero, zero],
                        in_w,
                        row_round,
                        neg_b,
                        pos_b,
                        &mut scratch[r * 32..r * 32 + 32],
                        None,
                    );
                }
                r += 2;
            }
        }
        Pass::Dct16 => {
            let mut r = 0;
            while r < coded {
                let ra = load_i32_row_chunk(
                    coeffs,
                    r * in_w,
                    in_w,
                    0,
                    r == 0,
                    dq_in.as_ref(),
                    rescale,
                    neg_b,
                    pos_b,
                );
                if r + 1 < coded {
                    let rb = load_i32_row_chunk(
                        coeffs,
                        (r + 1) * in_w,
                        in_w,
                        0,
                        false,
                        dq_in.as_ref(),
                        rescale,
                        neg_b,
                        pos_b,
                    );
                    let (left, right) = scratch.split_at_mut((r + 1) * 16);
                    dct16_row_pair_i32_v4(
                        ra,
                        rb,
                        in_w,
                        row_round,
                        neg_b,
                        pos_b,
                        &mut left[r * 16..r * 16 + 16],
                        Some(&mut right[..16]),
                    );
                } else {
                    dct16_row_pair_i32_v4(
                        ra,
                        _mm512_setzero_si512(),
                        in_w,
                        row_round,
                        neg_b,
                        pos_b,
                        &mut scratch[r * 16..r * 16 + 16],
                        None,
                    );
                }
                r += 2;
            }
        }
        Pass::Adst16 | Pass::Fdst16 | Pass::Ddtx16 | Pass::Fddt16 => {
            let (kernel, rev) = match shape.passes.0 {
                Pass::Adst16 => (&ADST_KERNEL16, false),
                Pass::Fdst16 => (&FDST_KERNEL16, false),
                Pass::Ddtx16 => (&DDTX_KERNEL16, false),
                _ => (&DDTX_KERNEL16, true),
            };
            for r in 0..coded {
                let x = load_i32_row_chunk(
                    coeffs,
                    r * in_w,
                    in_w,
                    0,
                    r == 0,
                    dq_in.as_ref(),
                    rescale,
                    neg_b,
                    pos_b,
                );
                let y = dense16_row_i32_v4(x, kernel, in_w, rev, row_round, neg_b, pos_b);
                store_i32x16_at(scratch, r * 16, y);
            }
        }
        _ => return false,
    }
    let col_round = Round512::new(u32::from(shape.col_shift));
    let cols16 = w / 16;
    for c in 0..cols16 {
        let col = 16 * c;
        let mut v = [_mm512_setzero_si512(); 32];
        for r in 0..coded {
            v[r] = load_i32x16_or_zero(scratch, r * w + col);
        }
        match shape.passes.1 {
            Pass::Identity4 | Pass::Identity8 | Pass::Identity16 | Pass::Identity32 => {
                let scale = _mm512_set1_epi32(match h {
                    4 => 128,
                    8 => 181,
                    16 => 256,
                    _ => 362,
                });
                for r in 0..coded {
                    emit_i32_row(out, r, col, _mm512_mullo_epi32(v[r], scale), col_round);
                }
                if let I32Out::Residual {
                    out: res, w: rw, ..
                } = out
                {
                    let zero = _mm512_setzero_si512();
                    for r in coded..h {
                        store_i32x16_at(res, r * *rw + col, zero);
                    }
                }
            }
            Pass::Dct4 => {
                let y = dct4_col_i32(v[0], v[1], v[2], v[3]);
                for r in 0..4 {
                    emit_i32_row(out, r, col, y[r], col_round);
                }
            }
            Pass::Dct8 => {
                let v8 = [v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7]];
                let y = dct8_col_i32(&v8);
                for r in 0..8 {
                    emit_i32_row(out, r, col, y[r], col_round);
                }
            }
            Pass::Dct16 => {
                let v16 = [
                    v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7], v[8], v[9], v[10], v[11],
                    v[12], v[13], v[14], v[15],
                ];
                let y = dct16_col_i32(&v16, coded);
                for r in 0..16 {
                    emit_i32_row(out, r, col, y[r], col_round);
                }
            }
            Pass::Dct32 => {
                let ev = [
                    v[0], v[2], v[4], v[6], v[8], v[10], v[12], v[14], v[16], v[18], v[20], v[22],
                    v[24], v[26], v[28], v[30],
                ];
                let e = dct16_col_i32(&ev, coded.div_ceil(2));
                let odd_count = coded / 2;
                for n in 0..16 {
                    let mut o = _mm512_setzero_si512();
                    for k in 0..odd_count {
                        let idx = 2 * k + 1;
                        o = _mm512_add_epi32(
                            o,
                            _mm512_mullo_epi32(v[idx], _mm512_set1_epi32(DCT_KERNEL32[idx][n])),
                        );
                    }
                    emit_i32_row(out, n, col, _mm512_add_epi32(e[n], o), col_round);
                    emit_i32_row(out, 31 - n, col, _mm512_sub_epi32(e[n], o), col_round);
                }
            }
            Pass::Adst4 => {
                dense_col_i32_v4::<4>(&v, coded, &ADST_KERNEL4, false, col, col_round, out);
            }
            Pass::Fdst4 => {
                dense_col_i32_v4::<4>(&v, coded, &FDST_KERNEL4, false, col, col_round, out);
            }
            Pass::Adst8 => {
                dense_col_i32_v4::<8>(&v, coded, &ADST_KERNEL8, false, col, col_round, out);
            }
            Pass::Fdst8 => {
                dense_col_i32_v4::<8>(&v, coded, &FDST_KERNEL8, false, col, col_round, out);
            }
            Pass::Ddtx8 => {
                dense_col_i32_v4::<8>(&v, coded, &DDTX_KERNEL8, false, col, col_round, out);
            }
            Pass::Fddt8 => {
                dense_col_i32_v4::<8>(&v, coded, &DDTX_KERNEL8, true, col, col_round, out);
            }
            Pass::Adst16 => {
                dense_col_i32_v4::<16>(&v, coded, &ADST_KERNEL16, false, col, col_round, out);
            }
            Pass::Fdst16 => {
                dense_col_i32_v4::<16>(&v, coded, &FDST_KERNEL16, false, col, col_round, out);
            }
            Pass::Ddtx16 => {
                dense_col_i32_v4::<16>(&v, coded, &DDTX_KERNEL16, false, col, col_round, out);
            }
            Pass::Fddt16 => {
                dense_col_i32_v4::<16>(&v, coded, &DDTX_KERNEL16, true, col, col_round, out);
            }
        }
    }
    true
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn transform_u8_v4(
    shape: &InverseTransformAdd,
    dequant: Option<FlatDequant>,
    coeffs: &[i32],
    rows8: bool,
    dst: &mut [u8],
    stride: usize,
    scratch: &mut [i32; 32 * 32],
) -> bool {
    let (w, h) = (1usize << shape.w_log2, 1usize << shape.h_log2);
    if w < 16 {
        return false;
    }
    if !rows8 && let Some(value) = shape.flat_residual(coeffs, dequant, BitDepth::Eight) {
        if w == 16 {
            add_flat_u8_v4::<16>(value, h, dst, stride);
        } else {
            add_flat_u8_v4::<32>(value, h, dst, stride);
        }
        return true;
    }
    let Some((pairs, staged)) = scratch.split_first_chunk_mut::<{ 16 * 32 }>() else {
        return false;
    };
    let mask = if rows8 {
        let coded = stage_rows8_v4(coeffs, h, w, shape.rescale, staged);
        rows_v4::<false>(shape, staged, coded, pairs).unwrap_or(0)
    } else {
        let unit = FlatDequant {
            dc: 8,
            ac: 8,
            denom_shift: 0,
        };
        let input = Input512::new(dequant.as_ref().unwrap_or(&unit), shape.rescale);
        let coded = coeffs.len() >> shape.w_log2;
        stage_v4(coeffs, input, staged);
        rows_v4::<false>(shape, staged, coded, pairs).unwrap_or(0)
    };
    if mask == 0 {
        return true;
    }
    let Some(tile) = staged.first_chunk_mut::<512>() else {
        return false;
    };
    if low_dct(shape, mask) {
        add_low_dct_u8_v4(shape, pairs, mask, dst, stride);
        return true;
    }
    cols_v4::<TILE>(shape, pairs, mask, tile, &mut []);
    if w == 16 {
        add_tile_u8_v4::<16>(tile, h, dst, stride);
    } else {
        add_tile_u8_v4::<32>(tile, h, dst, stride);
    }
    true
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn transform_residual_v4(
    shape: &InverseTransformAdd,
    dequant: Option<FlatDequant>,
    coeffs: &[i32],
    bit_depth: BitDepth,
    residual: &mut [i32],
    scratch: &mut [i32; 32 * 32],
) -> bool {
    let (w, h) = (1usize << shape.w_log2, 1usize << shape.h_log2);
    if w < 16 {
        return false;
    }
    if let Some(value) = shape.flat_residual(coeffs, dequant, bit_depth) {
        let v = _mm512_set1_epi32(value);
        let chunks = residual.len() / 16;
        for i in 0..chunks {
            store_i32x16_at(residual, 16 * i, v);
        }
        return true;
    }
    if bit_depth != BitDepth::Eight {
        let bound = 1i32 << u32::from(bit_depth.bits());
        let mut out = I32Out::Residual {
            out: residual,
            w,
            bound,
        };
        return transform_i32_v4(shape, dequant, coeffs, false, bit_depth, &mut out, scratch);
    }
    if !coeffs.len().is_multiple_of(w) {
        return false;
    }
    let Some((pairs, staged)) = scratch.split_first_chunk_mut::<{ 16 * 32 }>() else {
        return false;
    };
    let unit = FlatDequant {
        dc: 8,
        ac: 8,
        denom_shift: 0,
    };
    let input = Input512::new(dequant.as_ref().unwrap_or(&unit), shape.rescale);
    let coded = coeffs.len() >> shape.w_log2;
    stage_v4(coeffs, input, staged);
    let mask = rows_v4::<false>(shape, staged, coded, pairs).unwrap_or(0);
    if mask == 0 {
        residual.fill(0);
        return true;
    }
    let Some(tile) = staged.first_chunk_mut::<512>() else {
        return false;
    };
    cols_v4::<RESIDUAL>(shape, pairs, mask, tile, residual);
    let _ = h;
    true
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn transform_words_v4(
    shape: &InverseTransformAdd,
    dequant: Option<FlatDequant>,
    coeffs: &[i32],
    rows8: bool,
    (dst, stride, bit_depth): (&mut [u16], usize, BitDepth),
    scratch: &mut [i32; 32 * 32],
) -> bool {
    let (w, h) = (1usize << shape.w_log2, 1usize << shape.h_log2);
    if w < 16 {
        return false;
    }
    let max = bit_depth.max_sample() as i16;
    if !rows8 && let Some(value) = shape.flat_residual(coeffs, dequant, bit_depth) {
        if w == 16 {
            add_flat_u16_v4::<16>(value, h, dst, stride, max);
        } else {
            add_flat_u16_v4::<32>(value, h, dst, stride, max);
        }
        return true;
    }
    if inputs_fit_v4(coeffs, dequant.as_ref())
        && let Some((pairs, staged)) = scratch.split_first_chunk_mut::<{ 16 * 32 }>()
    {
        let mask_opt = if rows8 {
            let coded = stage_rows8_v4(coeffs, h, w, shape.rescale, staged);
            rows_v4::<true>(shape, staged, coded, pairs)
        } else {
            let unit = FlatDequant {
                dc: 8,
                ac: 8,
                denom_shift: 0,
            };
            let input = Input512::new(dequant.as_ref().unwrap_or(&unit), shape.rescale);
            let coded = coeffs.len() >> shape.w_log2;
            stage_v4(coeffs, input, staged);
            rows_v4::<true>(shape, staged, coded, pairs)
        };
        if let Some(mask) = mask_opt {
            if mask == 0 {
                return true;
            }
            if low_dct(shape, mask) {
                add_low_dct_u16_v4(shape, pairs, mask, dst, stride, max);
                return true;
            }
            if let Some(tile) = staged.first_chunk_mut::<512>() {
                cols_v4::<TILE>(shape, pairs, mask, tile, &mut []);
                if w == 16 {
                    add_tile_u16_v4::<16>(tile, h, dst, stride, max);
                } else {
                    add_tile_u16_v4::<32>(tile, h, dst, stride, max);
                }
                return true;
            }
        }
    }
    let mut out = I32Out::Words {
        dst,
        stride,
        max: i32::from(max),
    };
    transform_i32_v4(shape, dequant, coeffs, rows8, bit_depth, &mut out, scratch)
}
