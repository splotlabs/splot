// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Eight-bit unscaled § 7.13.3.18 interpolation in `x86-64-v4` AVX-512 lanes.

use super::avx2::cell::Reads;
use super::avx2::{LANE_SHUFFLES, SKIPPED, shapes};
use super::pairs;
use crate::PlaneSlice;
use crate::avx512_v4::{
    load_i16x16, load_i16x32, load_u8x16, load_u8x32, load_u8x64, store_i16x16, store_i16x32,
    store_u8x16, store_u8x32, store_u8x64,
};
use crate::subpel_mc::block::{Block, Geometry, PASSES, Passes, Sink, Taps, Window};
use crate::subpel_mc::cell::{Cell, Plane, Shape, Written};
use crate::subpel_mc::{
    CellPlacement, NUM_FILTER_TYPES, NUM_PHASES, SCALE_SUBPEL_BITS, SUBPEL_MASK,
};
use core::arch::x86_64::*;

struct Horizontal512 {
    shuffles: [__m512i; 4],
    weights: [__m512i; 4],
}

impl Horizontal512 {
    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
    fn new<const P: usize>(taps: &Taps) -> Self {
        let mut shuffles = [_mm512_setzero_si512(); 4];
        let mut weights = [_mm512_setzero_si512(); 4];
        let limit = P.max(1) - 1;
        let dot_pairs = taps.dot.as_chunks::<2>().0;
        for pair in 0..4 {
            let idx = pair.min(limit);
            let pat16 = LANE_SHUFFLES[idx]
                .first_chunk::<16>()
                .copied()
                .unwrap_or([0; 16]);
            shuffles[pair] = _mm512_broadcast_i32x4(load_u8x16(&pat16));
            weights[pair] = _mm512_set1_epi16(i16::from_le_bytes(dot_pairs[idx]));
        }
        Self { shuffles, weights }
    }

    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
    fn sums<const P: usize>(&self, bytes: __m512i) -> __m512i {
        let mut sums = _mm512_maddubs_epi16(
            _mm512_shuffle_epi8(bytes, self.shuffles[0]),
            self.weights[0],
        );
        for pair in 1..P {
            sums = _mm512_add_epi16(
                sums,
                _mm512_maddubs_epi16(
                    _mm512_shuffle_epi8(bytes, self.shuffles[pair]),
                    self.weights[pair],
                ),
            );
        }
        sums
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn weights_v4<const P: usize>(taps: Option<&Taps>) -> ([__m512i; 4], [__m512i; 4]) {
    let (dot, words) = taps.map_or(([0; 8], [0; 4]), |taps| (taps.dot, taps.words));
    let dot_pairs = dot.as_chunks::<2>().0;
    let limit = P.max(1) - 1;
    let mut b = [_mm512_setzero_si512(); 4];
    let mut w = [_mm512_setzero_si512(); 4];
    for pair in 0..4 {
        b[pair] = _mm512_set1_epi16(i16::from_le_bytes(dot_pairs[pair]));
        w[pair] = _mm512_set1_epi32(words[pair.min(limit)]);
    }
    (b, w)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn horizontal_value_v4<const V: usize>(put: bool, sums: __m512i) -> __m512i {
    if V == 0 && put {
        _mm512_srai_epi16::<6>(_mm512_add_epi16(sums, _mm512_set1_epi16(34)))
    } else {
        _mm512_mulhrs_epi16(sums, _mm512_set1_epi16(1 << 13))
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn round_pack_v4<const S1: u32>(low: __m512i, high: __m512i) -> __m512i {
    let packed = _mm512_packs_epi32(_mm512_srai_epi32::<S1>(low), _mm512_srai_epi32::<S1>(high));
    _mm512_mulhrs_epi16(packed, _mm512_set1_epi16(1 << 14))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn average_v4(first: __m512i, second: __m512i, forward: i32) -> __m512i {
    if forward == 8 {
        return _mm512_mulhrs_epi16(_mm512_add_epi16(first, second), _mm512_set1_epi16(1 << 10));
    }
    let weights = _mm512_set1_epi32((forward & 0xffff) | ((16 - forward) << 16));
    let bias = _mm512_set1_epi32(1 << 7);
    let low = _mm512_madd_epi16(_mm512_unpacklo_epi16(first, second), weights);
    let high = _mm512_madd_epi16(_mm512_unpackhi_epi16(first, second), weights);
    _mm512_packs_epi32(
        _mm512_srai_epi32::<8>(_mm512_add_epi32(low, bias)),
        _mm512_srai_epi32::<8>(_mm512_add_epi32(high, bias)),
    )
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn pack_u8_v4(values: __m512i) -> __m256i {
    _mm512_cvtusepi16_epi8(_mm512_max_epi16(values, _mm512_setzero_si512()))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_strip32<const H: usize, const V: usize>(
    put: bool,
    row: &[u8],
    filter: &Horizontal512,
    perm_v: __m512i,
) -> Option<__m512i> {
    if H == 0 {
        let raw = load_u8x32(row.first_chunk::<32>()?);
        return Some(if V == 0 {
            _mm512_cvtepu8_epi16(raw)
        } else {
            _mm512_permutexvar_epi64(perm_v, _mm512_castsi256_si512(raw))
        });
    }
    let chunk = row.first_chunk::<40>()?;
    let lo = load_u8x32(chunk.first_chunk::<32>()?);
    let hi = load_u8x32(chunk[8..].first_chunk::<32>()?);
    let z = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
    let bytes = _mm512_shuffle_i64x2::<0xD8>(z, z);
    Some(horizontal_value_v4::<V>(put, filter.sums::<H>(bytes)))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_pair16<const H: usize, const V: usize>(
    put: bool,
    row_a: &[u8],
    row_b: &[u8],
    filter: &Horizontal512,
    perm_v: __m512i,
) -> Option<__m512i> {
    if H == 0 {
        let a = load_u8x16(row_a.first_chunk::<16>()?);
        let b = load_u8x16(row_b.first_chunk::<16>()?);
        let raw = _mm256_set_m128i(b, a);
        return Some(if V == 0 {
            _mm512_cvtepu8_epi16(raw)
        } else {
            _mm512_permutexvar_epi64(perm_v, _mm512_castsi256_si512(raw))
        });
    }
    let ca = row_a.first_chunk::<24>()?;
    let cb = row_b.first_chunk::<24>()?;
    let lo = _mm256_set_m128i(
        load_u8x16(ca[8..].first_chunk::<16>()?),
        load_u8x16(ca.first_chunk::<16>()?),
    );
    let hi = _mm256_set_m128i(
        load_u8x16(cb[8..].first_chunk::<16>()?),
        load_u8x16(cb.first_chunk::<16>()?),
    );
    let bytes = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
    Some(horizontal_value_v4::<V>(put, filter.sums::<H>(bytes)))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn tap_strip<const V: usize>(ring: &[__m512i; 8], next: __m512i, k: usize) -> __m512i {
    if k + 1 < 2 * V { ring[k] } else { next }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn tap_pair16<const V: usize>(ring: &[__m512i; 4], next: __m512i, k: usize) -> __m512i {
    let even = if k / 2 < V { ring[k / 2] } else { next };
    if k.is_multiple_of(2) {
        even
    } else {
        let odd = if k / 2 + 1 < V { ring[k / 2 + 1] } else { next };
        _mm512_shuffle_i64x2::<0x4E>(even, odd)
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn vertical_strip<const H: usize, const V: usize>(
    put: bool,
    bytes: &[__m512i; 4],
    words: &[__m512i; 4],
    ring: &[__m512i; 8],
    next: __m512i,
) -> __m512i {
    if V == 0 {
        return if H > 0 || put {
            next
        } else {
            _mm512_slli_epi16::<4>(next)
        };
    }
    if H == 0 {
        let mut sums = _mm512_maddubs_epi16(
            _mm512_unpacklo_epi8(tap_strip::<V>(ring, next, 0), tap_strip::<V>(ring, next, 1)),
            bytes[0],
        );
        for p in 1..V {
            let pairs = _mm512_unpacklo_epi8(
                tap_strip::<V>(ring, next, 2 * p),
                tap_strip::<V>(ring, next, 2 * p + 1),
            );
            sums = _mm512_add_epi16(sums, _mm512_maddubs_epi16(pairs, bytes[p]));
        }
        return _mm512_mulhrs_epi16(sums, _mm512_set1_epi16(if put { 1 << 9 } else { 1 << 13 }));
    }
    let (a0, b0) = (tap_strip::<V>(ring, next, 0), tap_strip::<V>(ring, next, 1));
    let mut low = _mm512_madd_epi16(_mm512_unpacklo_epi16(a0, b0), words[0]);
    let mut high = _mm512_madd_epi16(_mm512_unpackhi_epi16(a0, b0), words[0]);
    for p in 1..V {
        let (a, b) = (
            tap_strip::<V>(ring, next, 2 * p),
            tap_strip::<V>(ring, next, 2 * p + 1),
        );
        low = _mm512_add_epi32(
            low,
            _mm512_madd_epi16(_mm512_unpacklo_epi16(a, b), words[p]),
        );
        high = _mm512_add_epi32(
            high,
            _mm512_madd_epi16(_mm512_unpackhi_epi16(a, b), words[p]),
        );
    }
    if put {
        round_pack_v4::<9>(low, high)
    } else {
        round_pack_v4::<5>(low, high)
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn vertical_pair16<const H: usize, const V: usize>(
    put: bool,
    bytes: &[__m512i; 4],
    words: &[__m512i; 4],
    ring: &[__m512i; 4],
    next: __m512i,
) -> __m512i {
    if V == 0 {
        return if H > 0 || put {
            next
        } else {
            _mm512_slli_epi16::<4>(next)
        };
    }
    if H == 0 {
        let mut sums = _mm512_maddubs_epi16(
            _mm512_unpacklo_epi8(
                tap_pair16::<V>(ring, next, 0),
                tap_pair16::<V>(ring, next, 1),
            ),
            bytes[0],
        );
        for p in 1..V {
            let pairs = _mm512_unpacklo_epi8(
                tap_pair16::<V>(ring, next, 2 * p),
                tap_pair16::<V>(ring, next, 2 * p + 1),
            );
            sums = _mm512_add_epi16(sums, _mm512_maddubs_epi16(pairs, bytes[p]));
        }
        return _mm512_mulhrs_epi16(sums, _mm512_set1_epi16(if put { 1 << 9 } else { 1 << 13 }));
    }
    let (a0, b0) = (
        tap_pair16::<V>(ring, next, 0),
        tap_pair16::<V>(ring, next, 1),
    );
    let mut low = _mm512_madd_epi16(_mm512_unpacklo_epi16(a0, b0), words[0]);
    let mut high = _mm512_madd_epi16(_mm512_unpackhi_epi16(a0, b0), words[0]);
    for p in 1..V {
        let (a, b) = (
            tap_pair16::<V>(ring, next, 2 * p),
            tap_pair16::<V>(ring, next, 2 * p + 1),
        );
        low = _mm512_add_epi32(
            low,
            _mm512_madd_epi16(_mm512_unpacklo_epi16(a, b), words[p]),
        );
        high = _mm512_add_epi32(
            high,
            _mm512_madd_epi16(_mm512_unpackhi_epi16(a, b), words[p]),
        );
    }
    if put {
        round_pack_v4::<9>(low, high)
    } else {
        round_pack_v4::<5>(low, high)
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn emit_strip32(sink: &mut Sink<'_>, row: usize, col: usize, w: usize, values: __m512i) {
    match sink {
        Sink::Put { output, stride } => {
            if let Some(slot) = output
                .get_mut(row * *stride + col..)
                .and_then(<[u8]>::first_chunk_mut::<32>)
            {
                store_u8x32(slot, pack_u8_v4(values));
            }
        }
        Sink::PrepNarrow { output, stride } => {
            if let Some(slot) = output
                .get_mut(row * *stride + col..)
                .and_then(<[i16]>::first_chunk_mut::<32>)
            {
                store_i16x32(slot, values);
            }
        }
        Sink::AverageNarrow {
            pred0,
            forward,
            output,
            stride,
        } => {
            let first = match pred0
                .get(row * w + col..)
                .and_then(<[i16]>::first_chunk::<32>)
            {
                Some(c) => load_i16x32(c),
                None => _mm512_setzero_si512(),
            };
            if let Some(slot) = output
                .get_mut(row * *stride + col..)
                .and_then(<[u8]>::first_chunk_mut::<32>)
            {
                store_u8x32(slot, pack_u8_v4(average_v4(first, values, *forward)));
            }
        }
        Sink::PutWide { .. }
        | Sink::Prep { .. }
        | Sink::Average { .. }
        | Sink::AverageWide { .. }
        | Sink::AverageWideNarrow { .. } => {}
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn emit_pair16(sink: &mut Sink<'_>, row: usize, w: usize, values: __m512i) {
    match sink {
        Sink::Put { output, stride } => {
            let packed = pack_u8_v4(values);
            let s = *stride;
            if let Some(slot) = output
                .get_mut(row * s..)
                .and_then(<[u8]>::first_chunk_mut::<16>)
            {
                store_u8x16(slot, _mm256_castsi256_si128(packed));
            }
            if let Some(slot) = output
                .get_mut((row + 1) * s..)
                .and_then(<[u8]>::first_chunk_mut::<16>)
            {
                store_u8x16(slot, _mm256_extracti128_si256::<1>(packed));
            }
        }
        Sink::PrepNarrow { output, stride } => {
            let s = *stride;
            if let Some(slot) = output
                .get_mut(row * s..)
                .and_then(<[i16]>::first_chunk_mut::<16>)
            {
                store_i16x16(slot, _mm512_castsi512_si256(values));
            }
            if let Some(slot) = output
                .get_mut((row + 1) * s..)
                .and_then(<[i16]>::first_chunk_mut::<16>)
            {
                store_i16x16(slot, _mm512_extracti64x4_epi64::<1>(values));
            }
        }
        Sink::AverageNarrow {
            pred0,
            forward,
            output,
            stride,
        } => {
            let lo = match pred0.get(row * w..).and_then(<[i16]>::first_chunk::<16>) {
                Some(c) => load_i16x16(c),
                None => _mm256_setzero_si256(),
            };
            let hi = match pred0
                .get((row + 1) * w..)
                .and_then(<[i16]>::first_chunk::<16>)
            {
                Some(c) => load_i16x16(c),
                None => _mm256_setzero_si256(),
            };
            let first = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
            let packed = pack_u8_v4(average_v4(first, values, *forward));
            let s = *stride;
            if let Some(slot) = output
                .get_mut(row * s..)
                .and_then(<[u8]>::first_chunk_mut::<16>)
            {
                store_u8x16(slot, _mm256_castsi256_si128(packed));
            }
            if let Some(slot) = output
                .get_mut((row + 1) * s..)
                .and_then(<[u8]>::first_chunk_mut::<16>)
            {
                store_u8x16(slot, _mm256_extracti128_si256::<1>(packed));
            }
        }
        Sink::PutWide { .. }
        | Sink::Prep { .. }
        | Sink::Average { .. }
        | Sink::AverageWide { .. }
        | Sink::AverageWideNarrow { .. } => {}
    }
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn strip32_v4<const H: usize, const V: usize>(block: &Block<'_, u8>, sink: &mut Sink<'_>) -> bool {
    let (w, h, stride) = (block.w, block.h, block.stride);
    let reach = if H > 0 { 40 } else { 32 };
    let in_rows = if V > 0 { h + 2 * V - 1 } else { h };
    if w < 32 || h == 0 || stride < reach {
        return false;
    }
    let Some(src) = block.source.get(block.origin..) else {
        return false;
    };
    let needed = (in_rows - 1) * stride + (w - 32) + reach;
    if src.len() < needed {
        return false;
    }
    let put = matches!(sink, Sink::Put { .. } | Sink::PutWide { .. });
    let filter = Horizontal512::new::<H>(block.horizontal.unwrap_or(&SKIPPED));
    let (bytes, words) = weights_v4::<V>(block.vertical);
    let perm_v = _mm512_setr_epi64(0, 0, 1, 1, 2, 2, 3, 3);
    if V == 0 {
        for row in 0..h {
            let row_base = row * stride;
            let mut col = 0;
            while col < w {
                let c = col.min(w - 32);
                let Some(next) = load_strip32::<H, V>(put, &src[row_base + c..], &filter, perm_v)
                else {
                    return false;
                };
                let values =
                    vertical_strip::<H, V>(put, &bytes, &words, &[_mm512_setzero_si512(); 8], next);
                emit_strip32(sink, row, c, w, values);
                col += 32;
            }
        }
        return true;
    }
    let mut col = 0;
    while col < w {
        let c = col.min(w - 32);
        {
            let mut ring = [_mm512_setzero_si512(); 8];
            for k in 0..(2 * V - 1) {
                let Some(v) = load_strip32::<H, V>(put, &src[k * stride + c..], &filter, perm_v)
                else {
                    return false;
                };
                ring[k] = v;
            }
            for row in 0..h {
                let Some(next) = load_strip32::<H, V>(
                    put,
                    &src[(row + 2 * V - 1) * stride + c..],
                    &filter,
                    perm_v,
                ) else {
                    return false;
                };
                let values = vertical_strip::<H, V>(put, &bytes, &words, &ring, next);
                emit_strip32(sink, row, c, w, values);
                if 2 * V > 2 {
                    ring[0] = ring[1];
                }
                if 2 * V > 3 {
                    ring[1] = ring[2];
                }
                if 2 * V > 4 {
                    ring[2] = ring[3];
                }
                if 2 * V > 5 {
                    ring[3] = ring[4];
                }
                if 2 * V > 6 {
                    ring[4] = ring[5];
                }
                if 2 * V > 7 {
                    ring[5] = ring[6];
                }
                ring[2 * V - 2] = next;
            }
        }
        col += 32;
    }
    true
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn pair16_v4<const H: usize, const V: usize>(block: &Block<'_, u8>, sink: &mut Sink<'_>) -> bool {
    let (w, h, stride) = (block.w, block.h, block.stride);
    let reach = if H > 0 { 24 } else { 16 };
    let in_rows = if V > 0 { h + 2 * V - 1 } else { h };
    if w != 16 || h == 0 || !h.is_multiple_of(2) || stride < reach {
        return false;
    }
    let Some(src) = block.source.get(block.origin..) else {
        return false;
    };
    let needed = (in_rows - 1) * stride + reach;
    if src.len() < needed {
        return false;
    }
    let put = matches!(sink, Sink::Put { .. } | Sink::PutWide { .. });
    let filter = Horizontal512::new::<H>(block.horizontal.unwrap_or(&SKIPPED));
    let (bytes, words) = weights_v4::<V>(block.vertical);
    let perm_v = _mm512_setr_epi64(0, 0, 1, 1, 2, 2, 3, 3);
    if V == 0 {
        for pair in 0..(h / 2) {
            let r = 2 * pair;
            let Some(next) = load_pair16::<H, V>(
                put,
                &src[r * stride..],
                &src[(r + 1) * stride..],
                &filter,
                perm_v,
            ) else {
                return false;
            };
            let values =
                vertical_pair16::<H, V>(put, &bytes, &words, &[_mm512_setzero_si512(); 4], next);
            emit_pair16(sink, r, w, values);
        }
        return true;
    }
    let mut ring = [_mm512_setzero_si512(); 4];
    for k in 0..V {
        let Some(v) = load_pair16::<H, V>(
            put,
            &src[(2 * k) * stride..],
            &src[(2 * k + 1) * stride..],
            &filter,
            perm_v,
        ) else {
            return false;
        };
        ring[k] = v;
    }
    let pairs_count = h / 2;
    for pair in 0..pairs_count {
        let r0 = 2 * (pair + V);
        let r1 = (r0 + 1).min(in_rows - 1);
        let Some(next) = load_pair16::<H, V>(
            put,
            &src[r0 * stride..],
            &src[r1 * stride..],
            &filter,
            perm_v,
        ) else {
            return false;
        };
        let values = vertical_pair16::<H, V>(put, &bytes, &words, &ring, next);
        emit_pair16(sink, 2 * pair, w, values);
        if V > 1 {
            ring[0] = ring[1];
        }
        if V > 2 {
            ring[1] = ring[2];
        }
        if V > 3 {
            ring[2] = ring[3];
        }
        ring[V - 1] = next;
    }
    true
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn predict_v4(block: &Block<'_, u8>, sink: &mut Sink<'_>) -> bool {
    let key = 5 * pairs(block.horizontal) + pairs(block.vertical);
    if block.w >= 32 {
        macro_rules! run32 {
            ($h:literal, $v:literal) => {
                strip32_v4::<$h, $v>(block, sink)
            };
        }
        return shapes!(key, 4, 4, run32, false);
    }
    if block.w == 16 && block.h.is_multiple_of(2) {
        macro_rules! run16 {
            ($h:literal, $v:literal) => {
                pair16_v4::<$h, $v>(block, sink)
            };
        }
        return shapes!(key, 4, 4, run16, false);
    }
    false
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn put_v4(block: &Block<'_, u8>, output: &mut [u8], stride: usize) -> bool {
    if block.w == 8 && block.h == 8 && (block.horizontal.is_some() || block.vertical.is_some()) {
        return put_cell8_v4(block, output, stride);
    }
    let mut sink = Sink::Put { output, stride };
    predict_v4(block, &mut sink)
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn still_average64_v4(blocks: [&Block<'_, u8>; 2], output: &mut [u8], stride: usize) {
    let (w, h) = (blocks[0].w, blocks[0].h);
    if w < 64 || h == 0 || stride < w {
        return;
    }
    let (s0, s1) = (blocks[0].stride, blocks[1].stride);
    let (Some(src0), Some(src1)) = (
        blocks[0].source.get(blocks[0].origin..),
        blocks[1].source.get(blocks[1].origin..),
    ) else {
        return;
    };
    let mut col = 0;
    while col < w {
        let c = col.min(w - 64);
        for row in 0..h {
            if let (Some(a), Some(b), Some(dst)) = (
                src0.get(row * s0 + c..).and_then(<[u8]>::first_chunk::<64>),
                src1.get(row * s1 + c..).and_then(<[u8]>::first_chunk::<64>),
                output
                    .get_mut(row * stride + c..)
                    .and_then(<[u8]>::first_chunk_mut::<64>),
            ) {
                store_u8x64(dst, _mm512_avg_epu8(load_u8x64(a), load_u8x64(b)));
            }
        }
        col += 64;
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn store_four_rows8(output: &mut [u8], base: usize, stride: usize, values: __m512i) {
    let packed = pack_u8_v4(values);
    let lo = _mm256_castsi256_si128(packed);
    let hi = _mm256_extracti128_si256::<1>(packed);
    let words = [
        _mm_cvtsi128_si64(lo),
        _mm_extract_epi64::<1>(lo),
        _mm_cvtsi128_si64(hi),
        _mm_extract_epi64::<1>(hi),
    ];
    for i in 0..4 {
        if let Some(slot) = output
            .get_mut(base + i * stride..)
            .and_then(<[u8]>::first_chunk_mut::<8>)
        {
            *slot = words[i].to_le_bytes();
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn cell_line4(lines: &[__m512i; 4], row: usize) -> __m512i {
    let index = row / 4;
    let first = lines[index.min(3)];
    let offset = row % 4;
    if offset == 0 {
        return first;
    }
    let second = lines[(index + 1).min(3)];
    match offset {
        1 => _mm512_alignr_epi32::<4>(second, first),
        2 => _mm512_alignr_epi32::<8>(second, first),
        _ => _mm512_alignr_epi32::<12>(second, first),
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn rows_of_v4<'a, const C: bool>(
    source: &'a [u8],
    reads: &Reads,
    rows: usize,
) -> Option<[&'a [u8; 16]; 16]> {
    let stride = reads.stride as usize;
    if C {
        let offsets = reads.rows.as_ref()?.get(..rows)?;
        let low = reads.base as usize + offsets[0] as usize;
        let span = (reads.base as usize + offsets[rows - 1] as usize).checked_sub(low)?;
        let window = source.get(low..)?.get(..span + 16)?;
        let mut out = [&[0u8; 16]; 16];
        let mut i = 0;
        while i < rows {
            let at = (reads.base as usize + offsets[i] as usize)
                .wrapping_sub(low)
                .min(span);
            out[i] = window.get(at..)?.first_chunk::<16>()?;
            i += 1;
        }
        let last = out[rows - 1];
        while i < 16 {
            out[i] = last;
            i += 1;
        }
        return Some(out);
    }
    if stride < 16 {
        return None;
    }
    let base = reads.base as usize;
    let end = (rows - 1) * stride;
    let window = source.get(base..base + end + 16)?;
    let last = window.get(end..)?.first_chunk::<16>()?;
    let mut out = [last; 16];
    let mut i = 0;
    while i + 1 < rows {
        out[i] = window.get(i * stride..)?.first_chunk::<16>()?;
        i += 1;
    }
    Some(out)
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn predict_cell8<const H: usize, const V: usize, const PUT: bool, const C: bool>(
    source: &[u8],
    reads: &Reads,
    (horizontal, vertical): (&Taps, &Taps),
) -> [__m512i; 2] {
    let rows = if V > 0 { 8 + 2 * V - 1 } else { 8 };
    let zero = _mm512_setzero_si512();
    let Some(rows_of) = rows_of_v4::<C>(source, reads, rows) else {
        return [zero; 2];
    };
    let gather = if C {
        let lanes = _mm_set_epi64x(0x0f0e_0d0c_0b0a_0908, 0x0706_0504_0302_0100);
        let lanes = _mm_add_epi8(lanes, _mm_set1_epi8(reads.start));
        let lanes = _mm_min_epi8(
            _mm_max_epi8(lanes, _mm_setzero_si128()),
            _mm_set1_epi8(reads.high),
        );
        _mm512_broadcast_i32x4(lanes)
    } else {
        zero
    };
    let filter = Horizontal512::new::<H>(horizontal);
    let mut lines = [zero; 4];
    let groups_in = rows.div_ceil(4);
    for group in 0..groups_in {
        let r = 4 * group;
        let lo = _mm256_set_m128i(load_u8x16(rows_of[r + 1]), load_u8x16(rows_of[r]));
        let hi = _mm256_set_m128i(load_u8x16(rows_of[r + 3]), load_u8x16(rows_of[r + 2]));
        let raw = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
        let bytes = if C {
            _mm512_shuffle_epi8(raw, gather)
        } else {
            raw
        };
        lines[group] = if H > 0 {
            horizontal_value_v4::<V>(PUT, filter.sums::<H>(bytes))
        } else {
            _mm512_unpacklo_epi8(bytes, zero)
        };
    }
    if V == 0 {
        return if H > 0 || PUT {
            [lines[0], lines[1]]
        } else {
            [
                _mm512_slli_epi16::<4>(lines[0]),
                _mm512_slli_epi16::<4>(lines[1]),
            ]
        };
    }
    let mut weights = [zero; 4];
    let limit = V.max(1) - 1;
    for pair in 0..4 {
        weights[pair] = _mm512_set1_epi32(vertical.words[pair.min(limit)]);
    }
    let bias = _mm512_set1_epi32(match (H > 0, PUT) {
        (true, true) => 1 << 9,
        (true, false) | (false, true) => 1 << 5,
        (false, false) => 1 << 1,
    });
    let mut sums0 = [bias; 2];
    let mut sums1 = [bias; 2];
    for pair_row in 0..(V + 2) {
        let a = cell_line4(&lines, 2 * pair_row);
        let b = cell_line4(&lines, 2 * pair_row + 1);
        let low = _mm512_unpacklo_epi16(a, b);
        let high = _mm512_unpackhi_epi16(a, b);
        if pair_row < V {
            let w = weights[pair_row];
            sums0[0] = _mm512_add_epi32(sums0[0], _mm512_madd_epi16(low, w));
            sums0[1] = _mm512_add_epi32(sums0[1], _mm512_madd_epi16(high, w));
        }
        if pair_row >= 2 && pair_row - 2 < V {
            let w = weights[pair_row - 2];
            sums1[0] = _mm512_add_epi32(sums1[0], _mm512_madd_epi16(low, w));
            sums1[1] = _mm512_add_epi32(sums1[1], _mm512_madd_epi16(high, w));
        }
    }
    [
        pack_cell8_v4::<H, PUT>(sums0[0], sums0[1]),
        pack_cell8_v4::<H, PUT>(sums1[0], sums1[1]),
    ]
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn pack_cell8_v4<const H: usize, const PUT: bool>(low: __m512i, high: __m512i) -> __m512i {
    match (H > 0, PUT) {
        (true, true) => {
            _mm512_packs_epi32(_mm512_srai_epi32::<10>(low), _mm512_srai_epi32::<10>(high))
        }
        (true, false) | (false, true) => {
            _mm512_packs_epi32(_mm512_srai_epi32::<6>(low), _mm512_srai_epi32::<6>(high))
        }
        (false, false) => {
            _mm512_packs_epi32(_mm512_srai_epi32::<2>(low), _mm512_srai_epi32::<2>(high))
        }
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn groups8_v4<const PUT: bool>(
    source: &[u8],
    reads: &Reads,
    horizontal: Option<&Taps>,
    vertical: Option<&Taps>,
) -> [__m512i; 2] {
    let taps = (horizontal.unwrap_or(&SKIPPED), vertical.unwrap_or(&SKIPPED));
    let key = 5 * taps.0.count + taps.1.count;
    macro_rules! cell {
        ($h:literal, $v:literal) => {
            if !PUT && reads.rows.is_some() {
                predict_cell8::<$h, $v, PUT, true>(source, reads, taps)
            } else {
                predict_cell8::<$h, $v, PUT, false>(source, reads, taps)
            }
        };
    }
    shapes!(key, 4, 4, cell, [_mm512_setzero_si512(); 2])
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn read_stride_v4([stride, .., len]: Geometry) -> Option<u32> {
    u32::try_from(len).ok()?;
    u32::try_from(stride).ok().filter(|&s| s >= 16)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn output_stride_v4(stride: usize) -> Option<u32> {
    u32::try_from(stride).ok().filter(|&s| s <= u32::MAX / 8)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn reads_in_place_v4(base: u32, stride: u32) -> Reads {
    Reads {
        base,
        stride,
        rows: None,
        start: 0,
        high: 15,
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn reads_of8_v4(block: &Block<'_, u8>) -> Option<Reads> {
    if block.w != 8 || block.h != 8 {
        return None;
    }
    let stride = read_stride_v4([block.stride, 0, 0, block.source.len()])?;
    Some(reads_in_place_v4(block.origin as u32, stride))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn window_origin8_v4(
    window: &Window,
    [stride, width, rows, len]: Geometry,
    [first_x, first_y, last_x, last_y]: [i32; 4],
) -> Option<usize> {
    let inside = window.column >= first_x.max(0)
        && window.column + i32::from(window.columns) <= last_x.min(width as i32 - 1) + 1
        && window.row >= first_y.max(0)
        && window.row + i32::from(window.rows) <= last_y.min(rows as i32 - 1) + 1;
    if !inside {
        return None;
    }
    let origin = window.row as usize * stride + window.column as usize;
    let end = origin + usize::from(window.rows).checked_sub(1)? * stride + 32;
    (end <= len).then_some(origin)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn alone8_v4(
    placements: &[CellPlacement; 2],
    frame: Option<(usize, usize)>,
) -> [u64; 2] {
    let Some((fw, fh)) = frame else {
        return [0; 2];
    };
    let s0 = placements[0].0;
    let s1 = placements[1].0;
    let (x0, y0) = (s0[0] >> 10, s0[1] >> 10);
    let (x1, y1) = (s1[0] >> 10, s1[1] >> 10);
    let o0 = x0 | y0 | (fw as i32 - 8 - x0) | (fh as i32 - 8 - y0);
    let o1 = x1 | y1 | (fw as i32 - 8 - x1) | (fh as i32 - 8 - y1);
    if (o0 | o1) >= 0 {
        return [0; 2];
    }
    let cols = 0x0101_0101_0101_0101u64;
    let mut cov = [0u64; 2];
    let mut r = 0;
    while r < 2 {
        let sx = placements[r].0[0] >> 10;
        let sy = placements[r].0[1] >> 10;
        let hx = (fw as i32 - sx).clamp(0, 8) as u32;
        let lx = (-sx).clamp(0, 8) as u32;
        let xmask = (((1u16 << hx) - 1) & !((1u16 << lx) - 1)) as u64;
        let hy = (fh as i32 - sy).clamp(0, 8) as u32;
        let ly = (-sy).clamp(0, 8) as u32;
        let ymask = (((1u128 << (hy * 8)) - 1) & !((1u128 << (ly * 8)) - 1)) as u64;
        cov[r] = (xmask * cols) & ymask;
        r += 1;
    }
    [cov[0] & !cov[1], cov[1] & !cov[0]]
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn put_cell8_v4(block: &Block<'_, u8>, output: &mut [u8], stride: usize) -> bool {
    let Some(reads) = reads_of8_v4(block) else {
        return false;
    };
    let groups = groups8_v4::<true>(block.source, &reads, block.horizontal, block.vertical);
    store_four_rows8(output, 0, stride, groups[0]);
    store_four_rows8(output, 4 * stride, stride, groups[1]);
    true
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn store_average8_v4(
    first: [__m512i; 2],
    second: [__m512i; 2],
    forward: i32,
    output: &mut [u8],
    stride: usize,
) {
    store_four_rows8(output, 0, stride, average_v4(first[0], second[0], forward));
    store_four_rows8(
        output,
        4 * stride,
        stride,
        average_v4(first[1], second[1], forward),
    );
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn compound_cell_v4(
    blocks: [&Block<'_, u8>; 2],
    forward: i32,
    output: &mut [u8],
    stride: usize,
) -> bool {
    if blocks[0].w != 8 || blocks[0].h != 8 || output_stride_v4(stride).is_none() {
        return false;
    }
    let (Some(r0), Some(r1)) = (reads_of8_v4(blocks[0]), reads_of8_v4(blocks[1])) else {
        return false;
    };
    let first = groups8_v4::<false>(
        blocks[0].source,
        &r0,
        blocks[0].horizontal,
        blocks[0].vertical,
    );
    let second = groups8_v4::<false>(
        blocks[1].source,
        &r1,
        blocks[1].horizontal,
        blocks[1].vertical,
    );
    store_average8_v4(first, second, forward, output, stride);
    true
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn clamped_v4(at: [i32; 2], geometry: &Geometry, bounds: [i32; 4], stride32: u32) -> Option<Reads> {
    let [stride, width, rows, len] = *geometry;
    let first_x = bounds[0].max(0).min(width as i32 - 1);
    let last_x = bounds[2].max(0).min(width as i32 - 1);
    let first = bounds[1].max(0).min(rows as i32 - 1);
    let last = bounds[3].max(0).min(rows as i32 - 1);
    if first_x > last_x || first > last {
        return None;
    }
    let column = at[0].max(first_x).min(last_x);
    if last as usize * stride + column as usize + 16 > len {
        return None;
    }
    let start = at[0].max(first_x - 16).min(last_x + 16) - column;
    let top = at[1].max(first - 16).min(last);
    let mut row_offsets = [0u32; 16];
    for r in 0..16 {
        let clamped_row = (top + r as i32).max(first).min(last) as u32;
        row_offsets[r] = clamped_row * stride32;
    }
    Some(Reads {
        base: column as u32,
        stride: stride32,
        rows: Some(row_offsets),
        start: start as i8,
        high: (last_x - column).min(15) as i8,
    })
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn window_groups8_v4(
    view: &PlaneSlice<'_, u8>,
    window: &Window,
    bounds: [i32; 4],
) -> Option<[__m512i; 2]> {
    if usize::from(window.w) != 8 {
        return None;
    }
    let geometry = view.geometry();
    let stride = read_stride_v4(geometry)?;
    let reads = match window_origin8_v4(window, geometry, bounds) {
        Some(base) => reads_in_place_v4(base as u32, stride),
        None => clamped_v4([window.column, window.row], &geometry, bounds, stride)?,
    };
    Some(groups8_v4::<false>(
        view.samples(),
        &reads,
        window.horizontal,
        window.vertical,
    ))
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn compound_windows_v4(
    views: [&PlaneSlice<'_, u8>; 2],
    windows: &[Window; 2],
    bounds: [[i32; 4]; 2],
    forward: i32,
    output: &mut [u8],
    stride: usize,
) -> bool {
    if usize::from(windows[0].w) != 8
        || usize::from(windows[1].w) != 8
        || stride < 8
        || 7 * stride + 8 > output.len()
        || output_stride_v4(stride).is_none()
    {
        return false;
    }
    let (Some(first), Some(second)) = (
        window_groups8_v4(views[0], &windows[0], bounds[0]),
        window_groups8_v4(views[1], &windows[1], bounds[1]),
    ) else {
        return false;
    };
    store_average8_v4(first, second, forward, output, stride);
    true
}

type CellWindow = ([Option<&'static Taps>; 2], [i32; 2], Option<usize>);

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn cell_windows8_v4(
    passes: &'static Passes,
    geometry: &[Geometry; 2],
    limits: [[i32; 2]; 2],
    placements: &[CellPlacement; 2],
) -> [CellWindow; 2] {
    let mut out: [CellWindow; 2] = [([None; 2], [0; 2], None); 2];
    for r in 0..2 {
        let (start, b) = placements[r];
        let px = ((start[0] >> 6) & SUBPEL_MASK) as usize % NUM_PHASES;
        let py = ((start[1] >> 6) & SUBPEL_MASK) as usize % NUM_PHASES;
        let low_x = (start[0] >> SCALE_SUBPEL_BITS) - i32::from(passes.reach[0][px]);
        let low_y = (start[1] >> SCALE_SUBPEL_BITS) - i32::from(passes.reach[0][py]);
        let high_x = (start[0] >> SCALE_SUBPEL_BITS) + i32::from(passes.reach[1][px]) + 7;
        let high_y = (start[1] >> SCALE_SUBPEL_BITS) + i32::from(passes.reach[1][py]) + 7;
        let from_x = b[0].max(0);
        let from_y = b[1].max(0);
        let to_x = b[2].min(limits[r][0]);
        let to_y = b[3].min(limits[r][1]);
        let [stride, .., len] = geometry[r];
        let inside = low_x >= from_x
            && low_y >= from_y
            && high_x <= to_x
            && high_y <= to_y
            && (high_y as usize) * stride + (low_x as usize) + 32 <= len;
        out[r] = (
            [passes.taps[px], passes.taps[py]],
            [low_x, low_y],
            inside.then(|| (low_y as usize) * stride + (low_x as usize)),
        );
    }
    out
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn program_v4(
    planes: &mut [Option<Plane<'_, '_, u8>>; 2],
    shape: &Shape,
    cells: &[Cell],
    clip: (i32, u16),
) -> Written {
    let &(filter, size, frame) = shape;
    let mut written = [[0u64; 4]; 2];
    if size != 8 {
        return written;
    }
    let passes = &PASSES[filter % NUM_FILTER_TYPES];
    let (fw, fh) = frame.unwrap_or((usize::MAX, usize::MAX));
    let forward = clip.0;
    for plane_idx in 0..2 {
        let Some((views, output, stride)) = &mut planes[plane_idx] else {
            continue;
        };
        let geometry = [views[0].geometry(), views[1].geometry()];
        let (Some(near), Some(far)) = (read_stride_v4(geometry[0]), read_stride_v4(geometry[1]))
        else {
            continue;
        };
        let limits = [
            [
                geometry[0][1].min(fw) as i32 - 1,
                geometry[0][2].min(fh) as i32 - 1,
            ],
            [
                geometry[1][1].min(fw) as i32 - 1,
                geometry[1][2].min(fh) as i32 - 1,
            ],
        ];
        let src0 = views[0].samples();
        let src1 = views[1].samples();
        let out_stride = *stride;
        if output_stride_v4(out_stride).is_none() {
            continue;
        }
        for index in 0..cells.len() {
            let ([row, col], placements) = cells[index];
            let windows = cell_windows8_v4(passes, &geometry, limits, &placements);
            let first_reads = match windows[0].2 {
                Some(base) => Some(reads_in_place_v4(base as u32, near)),
                None => clamped_v4(windows[0].1, &geometry[0], placements[0].1, near),
            };
            let second_reads = match windows[1].2 {
                Some(base) => Some(reads_in_place_v4(base as u32, far)),
                None => clamped_v4(windows[1].1, &geometry[1], placements[1].1, far),
            };
            let (Some(r0), Some(r1)) = (first_reads, second_reads) else {
                continue;
            };
            let mut a = groups8_v4::<false>(src0, &r0, windows[0].0[0], windows[0].0[1]);
            let mut b = groups8_v4::<false>(src1, &r1, windows[1].0[0], windows[1].0[1]);
            if windows[0].2.is_none() || windows[1].2.is_none() {
                let mask = alone8_v4(&placements, frame);
                if mask != [0; 2] {
                    for g in 0..2 {
                        let m0 = (mask[0] >> (32 * g)) as u32;
                        let m1 = (mask[1] >> (32 * g)) as u32;
                        let (x, y) = (a[g], b[g]);
                        a[g] = _mm512_mask_mov_epi16(x, m1, y);
                        b[g] = _mm512_mask_mov_epi16(y, m0, x);
                    }
                }
            }
            let at = row as usize * out_stride + col as usize;
            let Some(dst) = output
                .get_mut(at..)
                .filter(|dst| 7 * out_stride + 8 <= dst.len())
            else {
                continue;
            };
            store_average8_v4(a, b, forward, dst, out_stride);
            written[plane_idx][index / 64 % 4] |= 1 << (index % 64);
        }
    }
    written
}
