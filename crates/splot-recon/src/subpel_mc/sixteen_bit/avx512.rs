// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unscaled § 7.13.3.18 interpolation of 16-bit storage in `x86-64-v4` AVX-512 lanes.

use super::super::eight_bit::avx512::alone8_v4;
use super::avx2::cells::{Placed, Reads};
use crate::PlaneSlice;
use crate::avx512_v4::{
    load_i16x16, load_i32x8, load_i32x16, load_u16x8, load_u16x16, load_u16x32, store_i16x16,
    store_i32x8, store_i32x16, store_u16x8, store_u16x16, store_u16x32,
};
use crate::subpel_mc::block::{Block, Geometry, PASSES, Sink, Taps, Window};
use crate::subpel_mc::cell::{Cell as ProgramCell, Plane, Shape, Written};
use crate::subpel_mc::{NUM_FILTER_TYPES, NUM_PHASES, SCALE_SUBPEL_BITS, SUBPEL_MASK};
use core::arch::x86_64::*;

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn weights_v4(taps: &Taps) -> [__m512i; 4] {
    let mut w = [_mm512_setzero_si512(); 4];
    for i in 0..4 {
        w[i] = _mm512_set1_epi32(taps.full[i]);
    }
    w
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn round_v4<const S: u32>(x: __m512i) -> __m512i {
    _mm512_srai_epi32::<S>(_mm512_add_epi32(x, _mm512_set1_epi32(1 << S >> 1)))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn average_v4(first: __m512i, sums: __m512i, forward: i32) -> __m512i {
    if forward == 8 {
        return round_v4::<5>(_mm512_add_epi32(first, sums));
    }
    let delta = _mm512_mullo_epi32(_mm512_sub_epi32(first, sums), _mm512_set1_epi32(forward));
    round_v4::<8>(_mm512_add_epi32(_mm512_slli_epi32::<4>(sums), delta))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn clip_u16_v4(x: __m512i, max: __m512i) -> __m256i {
    let clamped = _mm512_min_epi32(_mm512_max_epi32(x, _mm512_setzero_si512()), max);
    _mm512_cvtepi32_epi16(clamped)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn pair_v4(previous: __m512i, next: __m512i) -> __m512i {
    _mm512_mask_mov_epi16(previous, 0xAAAA_AAAAu32, _mm512_slli_epi32::<16>(next))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn interleave16_v4(x: __m512i) -> __m512i {
    _mm512_permutexvar_epi32(
        _mm512_setr_epi32(0, 8, 1, 9, 2, 10, 3, 11, 4, 12, 5, 13, 6, 14, 7, 15),
        x,
    )
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn interleave_pair8_v4(x: __m512i) -> __m512i {
    _mm512_permutexvar_epi32(
        _mm512_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7, 8, 12, 9, 13, 10, 14, 11, 15),
        x,
    )
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn row_sums16_v4<const P: usize>(row: &[u16], weights: &[__m512i; 4]) -> Option<__m512i> {
    if P == 1 {
        let chunk = row.first_chunk::<17>()?;
        let at0 = load_u16x16(chunk.first_chunk::<16>()?);
        let at1 = load_u16x16(chunk[1..].first_chunk::<16>()?);
        let low = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(at0), at1);
        return Some(_mm512_madd_epi16(low, weights[0]));
    }
    let chunk = row.first_chunk::<25>()?;
    let at0 = load_u16x16(chunk.first_chunk::<16>()?);
    let at1 = load_u16x16(chunk[1..].first_chunk::<16>()?);
    let at8 = load_u16x16(chunk[8..].first_chunk::<16>()?);
    let at9 = load_u16x16(chunk[9..].first_chunk::<16>()?);
    let low = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(at0), at1);
    let high = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(at8), at9);
    let mut sum = _mm512_madd_epi16(low, weights[0]);
    if P > 1 {
        sum = _mm512_add_epi32(
            sum,
            _mm512_madd_epi16(_mm512_alignr_epi8::<4>(high, low), weights[1]),
        );
    }
    if P > 2 {
        sum = _mm512_add_epi32(
            sum,
            _mm512_madd_epi16(_mm512_alignr_epi8::<8>(high, low), weights[2]),
        );
    }
    if P > 3 {
        sum = _mm512_add_epi32(
            sum,
            _mm512_madd_epi16(_mm512_alignr_epi8::<12>(high, low), weights[3]),
        );
    }
    Some(sum)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn sums_pair8_of<const P: usize>(
    a: (__m128i, __m128i, __m128i),
    b: (__m128i, __m128i, __m128i),
    weights: &[__m512i; 4],
) -> __m512i {
    let low = _mm512_inserti64x4::<1>(
        _mm512_castsi256_si512(_mm256_set_m128i(a.1, a.0)),
        _mm256_set_m128i(b.1, b.0),
    );
    let mut sum = _mm512_madd_epi16(low, weights[0]);
    if P > 1 {
        let high = _mm512_inserti64x4::<1>(
            _mm512_castsi256_si512(_mm256_set_m128i(_mm_srli_si128::<2>(a.2), a.2)),
            _mm256_set_m128i(_mm_srli_si128::<2>(b.2), b.2),
        );
        sum = _mm512_add_epi32(
            sum,
            _mm512_madd_epi16(_mm512_alignr_epi8::<4>(high, low), weights[1]),
        );
        if P > 2 {
            sum = _mm512_add_epi32(
                sum,
                _mm512_madd_epi16(_mm512_alignr_epi8::<8>(high, low), weights[2]),
            );
        }
        if P > 3 {
            sum = _mm512_add_epi32(
                sum,
                _mm512_madd_epi16(_mm512_alignr_epi8::<12>(high, low), weights[3]),
            );
        }
    }
    sum
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn row_sums_pair8_v4<const P: usize>(
    row_a: &[u16],
    row_b: &[u16],
    weights: &[__m512i; 4],
) -> Option<__m512i> {
    if P == 1 {
        let ca = row_a.first_chunk::<9>()?;
        let cb = row_b.first_chunk::<9>()?;
        let a = (
            load_u16x8(ca.first_chunk::<8>()?),
            load_u16x8(ca[1..].first_chunk::<8>()?),
            _mm_setzero_si128(),
        );
        let b = (
            load_u16x8(cb.first_chunk::<8>()?),
            load_u16x8(cb[1..].first_chunk::<8>()?),
            _mm_setzero_si128(),
        );
        return Some(sums_pair8_of::<1>(a, b, weights));
    }
    let ca = row_a.first_chunk::<16>()?;
    let cb = row_b.first_chunk::<16>()?;
    let a = (
        load_u16x8(ca.first_chunk::<8>()?),
        load_u16x8(ca[1..].first_chunk::<8>()?),
        load_u16x8(ca[8..].first_chunk::<8>()?),
    );
    let b = (
        load_u16x8(cb.first_chunk::<8>()?),
        load_u16x8(cb[1..].first_chunk::<8>()?),
        load_u16x8(cb[8..].first_chunk::<8>()?),
    );
    Some(sums_pair8_of::<P>(a, b, weights))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn emit16_v4(
    sink: &mut Sink<'_>,
    row: usize,
    col: usize,
    w: usize,
    values: __m512i,
    sums: __m512i,
) {
    match sink {
        Sink::PutWide {
            output,
            stride,
            max,
        } => {
            if let Some(slot) = output
                .get_mut(row * *stride + col..)
                .and_then(<[u16]>::first_chunk_mut::<16>)
            {
                store_u16x16(
                    slot,
                    clip_u16_v4(values, _mm512_set1_epi32(i32::from(*max))),
                );
            }
        }
        Sink::Prep { output, stride } => {
            if let Some(slot) = output
                .get_mut(row * *stride + col..)
                .and_then(<[i32]>::first_chunk_mut::<16>)
            {
                store_i32x16(slot, sums);
            }
        }
        Sink::PrepNarrow { output, stride } => {
            let biased = _mm512_cvtsepi32_epi16(_mm512_sub_epi32(
                sums,
                _mm512_set1_epi32(crate::subpel_mc::COMPOUND_BIAS_10BIT),
            ));
            if let Some(slot) = output
                .get_mut(row * *stride + col..)
                .and_then(<[i16]>::first_chunk_mut::<16>)
            {
                store_i16x16(slot, biased);
            }
        }
        Sink::AverageWide {
            pred0,
            forward,
            output,
            stride,
            max,
        } => {
            let first = match pred0
                .get(row * w + col..)
                .and_then(<[i32]>::first_chunk::<16>)
            {
                Some(c) => load_i32x16(c),
                None => _mm512_setzero_si512(),
            };
            let avg = average_v4(first, sums, *forward);
            if let Some(slot) = output
                .get_mut(row * *stride + col..)
                .and_then(<[u16]>::first_chunk_mut::<16>)
            {
                store_u16x16(slot, clip_u16_v4(avg, _mm512_set1_epi32(i32::from(*max))));
            }
        }
        Sink::AverageWideNarrow {
            pred0,
            forward,
            output,
            stride,
            max,
        } => {
            let bias = _mm512_set1_epi32(crate::subpel_mc::COMPOUND_BIAS_10BIT);
            let first = match pred0
                .get(row * w + col..)
                .and_then(<[i16]>::first_chunk::<16>)
            {
                Some(c) => _mm512_add_epi32(_mm512_cvtepi16_epi32(load_i16x16(c)), bias),
                None => _mm512_setzero_si512(),
            };
            let avg = average_v4(first, sums, *forward);
            if let Some(slot) = output
                .get_mut(row * *stride + col..)
                .and_then(<[u16]>::first_chunk_mut::<16>)
            {
                store_u16x16(slot, clip_u16_v4(avg, _mm512_set1_epi32(i32::from(*max))));
            }
        }
        Sink::Put { .. } | Sink::Average { .. } | Sink::AverageNarrow { .. } => {}
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn emit_pair8_v4(sink: &mut Sink<'_>, row: usize, w: usize, values: __m512i, sums: __m512i) {
    match sink {
        Sink::PutWide {
            output,
            stride,
            max,
        } => {
            let packed = clip_u16_v4(values, _mm512_set1_epi32(i32::from(*max)));
            let s = *stride;
            if let Some(slot) = output
                .get_mut(row * s..)
                .and_then(<[u16]>::first_chunk_mut::<8>)
            {
                store_u16x8(slot, _mm256_castsi256_si128(packed));
            }
            if let Some(slot) = output
                .get_mut((row + 1) * s..)
                .and_then(<[u16]>::first_chunk_mut::<8>)
            {
                store_u16x8(slot, _mm256_extracti128_si256::<1>(packed));
            }
        }
        Sink::Prep { output, stride } => {
            let s = *stride;
            if let Some(slot) = output
                .get_mut(row * s..)
                .and_then(<[i32]>::first_chunk_mut::<8>)
            {
                store_i32x8(slot, _mm512_castsi512_si256(sums));
            }
            if let Some(slot) = output
                .get_mut((row + 1) * s..)
                .and_then(<[i32]>::first_chunk_mut::<8>)
            {
                store_i32x8(slot, _mm512_extracti64x4_epi64::<1>(sums));
            }
        }
        Sink::AverageWide {
            pred0,
            forward,
            output,
            stride,
            max,
        } => {
            let lo = match pred0.get(row * w..).and_then(<[i32]>::first_chunk::<8>) {
                Some(c) => load_i32x8(c),
                None => _mm256_setzero_si256(),
            };
            let hi = match pred0
                .get((row + 1) * w..)
                .and_then(<[i32]>::first_chunk::<8>)
            {
                Some(c) => load_i32x8(c),
                None => _mm256_setzero_si256(),
            };
            let first = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
            let packed = clip_u16_v4(
                average_v4(first, sums, *forward),
                _mm512_set1_epi32(i32::from(*max)),
            );
            let s = *stride;
            if let Some(slot) = output
                .get_mut(row * s..)
                .and_then(<[u16]>::first_chunk_mut::<8>)
            {
                store_u16x8(slot, _mm256_castsi256_si128(packed));
            }
            if let Some(slot) = output
                .get_mut((row + 1) * s..)
                .and_then(<[u16]>::first_chunk_mut::<8>)
            {
                store_u16x8(slot, _mm256_extracti128_si256::<1>(packed));
            }
        }
        Sink::Put { .. }
        | Sink::PrepNarrow { .. }
        | Sink::Average { .. }
        | Sink::AverageNarrow { .. }
        | Sink::AverageWideNarrow { .. } => {}
    }
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn bilinear32_v4<const H: bool, const V: usize>(
    block: &Block<'_, u16>,
    (across, down): ((i16, i16), (i16, i16)),
    output: &mut [u16],
    out_stride: usize,
    max: u16,
) -> bool {
    let (w, h, stride) = (block.w, block.h, block.stride);
    let reach = if H { 33 } else { 32 };
    let in_rows = h + V;
    if w < 32 || h == 0 || stride < reach || out_stride < w {
        return false;
    }
    let Some(src) = block.source.get(block.origin..) else {
        return false;
    };
    if src.len() < (in_rows - 1) * stride + (w - 32) + reach
        || output.len() < (h - 1) * out_stride + w
    {
        return false;
    }
    let max_v = _mm512_set1_epi16(max as i16);
    let (h0, h1) = (_mm512_set1_epi16(across.0), _mm512_set1_epi16(across.1));
    let (v0, v1) = (_mm512_set1_epi16(down.0), _mm512_set1_epi16(down.1));
    let scaled = _mm512_set1_epi16(down.0 << 11);
    let eight = _mm512_set1_epi16(8);
    let one = _mm512_set1_epi16(1);
    let mut col = 0;
    while col < w {
        let c = col.min(w - 32);
        let mut prev = _mm512_setzero_si512();
        if V > 0 {
            let row = &src[c..];
            let Some(c0) = row.first_chunk::<32>() else {
                return false;
            };
            let first = load_u16x32(c0);
            prev = if H {
                let Some(c1) = row[1..].first_chunk::<32>() else {
                    return false;
                };
                let second = load_u16x32(c1);
                _mm512_add_epi16(
                    _mm512_mullo_epi16(first, h0),
                    _mm512_mullo_epi16(second, h1),
                )
            } else {
                first
            };
        }
        for r in 0..h {
            let row = &src[(r + V) * stride + c..];
            let Some(c0) = row.first_chunk::<32>() else {
                return false;
            };
            let first = load_u16x32(c0);
            let next = if H {
                let Some(c1) = row[1..].first_chunk::<32>() else {
                    return false;
                };
                let second = load_u16x32(c1);
                _mm512_add_epi16(
                    _mm512_mullo_epi16(first, h0),
                    _mm512_mullo_epi16(second, h1),
                )
            } else {
                first
            };
            let y = if V == 0 {
                next
            } else if !H {
                _mm512_add_epi16(_mm512_mullo_epi16(prev, v0), _mm512_mullo_epi16(next, v1))
            } else {
                let delta = _mm512_sub_epi16(prev, next);
                let near = _mm512_add_epi16(next, _mm512_mulhrs_epi16(delta, scaled));
                let low =
                    _mm512_and_si512(_mm512_srli_epi16::<3>(_mm512_mullo_epi16(delta, v0)), one);
                _mm512_sub_epi16(near, low)
            };
            prev = next;
            let put = _mm512_min_epu16(_mm512_srli_epi16::<4>(_mm512_add_epi16(y, eight)), max_v);
            if let Some(slot) = output
                .get_mut(r * out_stride + c..)
                .and_then(<[u16]>::first_chunk_mut::<32>)
            {
                store_u16x32(slot, put);
            }
        }
        col += 32;
    }
    true
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn strip16_v4<const H: usize, const V: usize>(block: &Block<'_, u16>, sink: &mut Sink<'_>) -> bool {
    let (w, h, stride) = (block.w, block.h, block.stride);
    let reach = match H {
        0 => 16,
        1 => 17,
        _ => 25,
    };
    let in_rows = if V > 0 { h + 2 * V - 1 } else { h };
    if w < 16 || h == 0 || stride < reach {
        return false;
    }
    let Some(src) = block.source.get(block.origin..) else {
        return false;
    };
    if src.len() < (in_rows - 1) * stride + (w - 16) + reach {
        return false;
    }
    let h_weights = match block.horizontal {
        Some(taps) => weights_v4(taps),
        None => [_mm512_setzero_si512(); 4],
    };
    let v_weights = match block.vertical {
        Some(taps) => weights_v4(taps),
        None => [_mm512_setzero_si512(); 4],
    };
    let put_bias = _mm512_set1_epi32(68);
    let mut col = 0;
    while col < w {
        let c = col.min(w - 16);
        if V == 0 {
            for r in 0..h {
                let row = &src[r * stride + c..];
                let x = if H > 0 {
                    let Some(s) = row_sums16_v4::<H>(row, &h_weights) else {
                        return false;
                    };
                    interleave16_v4(s)
                } else {
                    let Some(s) = row.first_chunk::<16>() else {
                        return false;
                    };
                    _mm512_cvtepu16_epi32(load_u16x16(s))
                };
                let (values, sums) = if H > 0 {
                    (
                        _mm512_srai_epi32::<7>(_mm512_add_epi32(x, put_bias)),
                        round_v4::<3>(x),
                    )
                } else {
                    (x, _mm512_slli_epi32::<4>(x))
                };
                emit16_v4(sink, r, c, w, values, sums);
            }
        } else {
            let mut ring = [_mm512_setzero_si512(); 8];
            let mut last = _mm512_setzero_si512();
            for k in 0..(2 * V - 1) {
                let row = &src[k * stride + c..];
                let cur = if H > 0 {
                    let Some(s) = row_sums16_v4::<H>(row, &h_weights) else {
                        return false;
                    };
                    round_v4::<3>(s)
                } else {
                    let Some(s) = row.first_chunk::<16>() else {
                        return false;
                    };
                    _mm512_cvtepu16_epi32(load_u16x16(s))
                };
                if k > 0 {
                    ring[k - 1] = pair_v4(last, cur);
                }
                last = cur;
            }
            for r in 0..h {
                let row = &src[(r + 2 * V - 1) * stride + c..];
                let cur = if H > 0 {
                    let Some(s) = row_sums16_v4::<H>(row, &h_weights) else {
                        return false;
                    };
                    round_v4::<3>(s)
                } else {
                    let Some(s) = row.first_chunk::<16>() else {
                        return false;
                    };
                    _mm512_cvtepu16_epi32(load_u16x16(s))
                };
                let next_pair = pair_v4(last, cur);
                last = cur;
                let mut sum =
                    _mm512_madd_epi16(if V == 1 { next_pair } else { ring[0] }, v_weights[0]);
                for p in 1..V {
                    let paired = if p + 1 < V { ring[2 * p] } else { next_pair };
                    sum = _mm512_add_epi32(sum, _mm512_madd_epi16(paired, v_weights[p]));
                }
                let y = if H > 0 { interleave16_v4(sum) } else { sum };
                let (values, sums) = if H > 0 {
                    (round_v4::<11>(y), round_v4::<7>(y))
                } else {
                    (round_v4::<7>(y), round_v4::<3>(y))
                };
                emit16_v4(sink, r, c, w, values, sums);
                if V > 1 {
                    if 2 * V > 3 {
                        ring[0] = ring[1];
                    }
                    if 2 * V > 4 {
                        ring[1] = ring[2];
                    }
                    if 2 * V > 5 {
                        ring[2] = ring[3];
                    }
                    if 2 * V > 6 {
                        ring[3] = ring[4];
                    }
                    if 2 * V > 7 {
                        ring[4] = ring[5];
                    }
                    ring[2 * V - 3] = next_pair;
                }
            }
        }
        col += 16;
    }
    true
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
#[expect(
    clippy::many_single_char_names,
    reason = "width w, height h, row r and pair chunks a, b"
)]
fn pair8_v4<const H: usize, const V: usize>(block: &Block<'_, u16>, sink: &mut Sink<'_>) -> bool {
    let (w, h, stride) = (block.w, block.h, block.stride);
    let reach = match H {
        0 => 8,
        1 => 9,
        _ => 16,
    };
    let in_rows = if V > 0 { h + 2 * V - 1 } else { h };
    if w != 8 || h == 0 || !h.is_multiple_of(2) || stride < reach {
        return false;
    }
    let Some(src) = block.source.get(block.origin..) else {
        return false;
    };
    if src.len() < (in_rows - 1) * stride + reach {
        return false;
    }
    let h_weights = match block.horizontal {
        Some(taps) => weights_v4(taps),
        None => [_mm512_setzero_si512(); 4],
    };
    let v_weights = match block.vertical {
        Some(taps) => weights_v4(taps),
        None => [_mm512_setzero_si512(); 4],
    };
    let put_bias = _mm512_set1_epi32(68);
    if V == 0 {
        for pair in 0..(h / 2) {
            let r = 2 * pair;
            let x = if H > 0 {
                let Some(s) = row_sums_pair8_v4::<H>(
                    &src[r * stride..],
                    &src[(r + 1) * stride..],
                    &h_weights,
                ) else {
                    return false;
                };
                interleave_pair8_v4(s)
            } else {
                let (Some(a), Some(b)) = (
                    src[r * stride..].first_chunk::<8>(),
                    src[(r + 1) * stride..].first_chunk::<8>(),
                ) else {
                    return false;
                };
                _mm512_cvtepu16_epi32(_mm256_set_m128i(load_u16x8(b), load_u16x8(a)))
            };
            let (values, sums) = if H > 0 {
                (
                    _mm512_srai_epi32::<7>(_mm512_add_epi32(x, put_bias)),
                    round_v4::<3>(x),
                )
            } else {
                (x, _mm512_slli_epi32::<4>(x))
            };
            emit_pair8_v4(sink, r, w, values, sums);
        }
        return true;
    }
    let mut ring = [_mm512_setzero_si512(); 4];
    let mut prev = _mm512_setzero_si512();
    for k in 0..V {
        let r0 = 2 * k;
        let cur = if H > 0 {
            let Some(s) =
                row_sums_pair8_v4::<H>(&src[r0 * stride..], &src[(r0 + 1) * stride..], &h_weights)
            else {
                return false;
            };
            round_v4::<3>(s)
        } else {
            let (Some(a), Some(b)) = (
                src[r0 * stride..].first_chunk::<8>(),
                src[(r0 + 1) * stride..].first_chunk::<8>(),
            ) else {
                return false;
            };
            _mm512_cvtepu16_epi32(_mm256_set_m128i(load_u16x8(b), load_u16x8(a)))
        };
        if k > 0 {
            ring[k - 1] = pair_v4(prev, _mm512_shuffle_i64x2::<0x4E>(prev, cur));
        }
        prev = cur;
    }
    let pairs_count = h / 2;
    for pair in 0..pairs_count {
        let r0 = 2 * (pair + V);
        let r1 = (r0 + 1).min(in_rows - 1);
        let cur = if H > 0 {
            let Some(s) =
                row_sums_pair8_v4::<H>(&src[r0 * stride..], &src[r1 * stride..], &h_weights)
            else {
                return false;
            };
            round_v4::<3>(s)
        } else {
            let (Some(a), Some(b)) = (
                src[r0 * stride..].first_chunk::<8>(),
                src[r1 * stride..].first_chunk::<8>(),
            ) else {
                return false;
            };
            _mm512_cvtepu16_epi32(_mm256_set_m128i(load_u16x8(b), load_u16x8(a)))
        };
        let next_pair = pair_v4(prev, _mm512_shuffle_i64x2::<0x4E>(prev, cur));
        prev = cur;
        let mut sum = _mm512_madd_epi16(if V == 1 { next_pair } else { ring[0] }, v_weights[0]);
        for p in 1..V {
            let paired = if p + 1 < V { ring[p] } else { next_pair };
            sum = _mm512_add_epi32(sum, _mm512_madd_epi16(paired, v_weights[p]));
        }
        let y = if H > 0 { interleave_pair8_v4(sum) } else { sum };
        let (values, sums) = if H > 0 {
            (round_v4::<11>(y), round_v4::<7>(y))
        } else {
            (round_v4::<7>(y), round_v4::<3>(y))
        };
        emit_pair8_v4(sink, 2 * pair, w, values, sums);
        if V > 1 {
            if V > 2 {
                ring[0] = ring[1];
            }
            if V > 3 {
                ring[1] = ring[2];
            }
            ring[V - 2] = next_pair;
        }
    }
    true
}

macro_rules! dispatch_hv {
    ($h:expr, $v:expr, $call:ident, $args:tt) => {
        match ($h, $v) {
            (0, 0) => $call::<0, 0> $args,
            (0, 1) => $call::<0, 1> $args,
            (0, 2) => $call::<0, 2> $args,
            (0, 3) => $call::<0, 3> $args,
            (0, 4) => $call::<0, 4> $args,
            (1, 0) => $call::<1, 0> $args,
            (1, 1) => $call::<1, 1> $args,
            (1, 2) => $call::<1, 2> $args,
            (1, 3) => $call::<1, 3> $args,
            (1, 4) => $call::<1, 4> $args,
            (2, 0) => $call::<2, 0> $args,
            (2, 1) => $call::<2, 1> $args,
            (2, 2) => $call::<2, 2> $args,
            (2, 3) => $call::<2, 3> $args,
            (2, 4) => $call::<2, 4> $args,
            (3, 0) => $call::<3, 0> $args,
            (3, 1) => $call::<3, 1> $args,
            (3, 2) => $call::<3, 2> $args,
            (3, 3) => $call::<3, 3> $args,
            (3, 4) => $call::<3, 4> $args,
            (4, 0) => $call::<4, 0> $args,
            (4, 1) => $call::<4, 1> $args,
            (4, 2) => $call::<4, 2> $args,
            (4, 3) => $call::<4, 3> $args,
            (4, 4) => $call::<4, 4> $args,
            _ => false,
        }
    };
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn predict_v4(block: &Block<'_, u16>, sink: &mut Sink<'_>) -> bool {
    if let Sink::PutWide {
        output,
        stride,
        max,
    } = sink
        && block.w >= 32
        && block.stride > 32
    {
        let (h_ok, hv) = match block.horizontal {
            Some(t) => match eighths_v4(t) {
                Some(x) => (true, Some(x)),
                None => (false, None),
            },
            None => (true, None),
        };
        let (v_ok, vv) = match block.vertical {
            Some(t) => match eighths_v4(t) {
                Some(x) => (true, Some(x)),
                None => (false, None),
            },
            None => (true, None),
        };
        if h_ok && v_ok {
            match (hv, vv) {
                (Some(hv), Some(vv)) => {
                    return bilinear32_v4::<true, 1>(block, (hv, vv), output, *stride, *max);
                }
                (Some(hv), None) => {
                    return bilinear32_v4::<true, 0>(block, (hv, (0, 0)), output, *stride, *max);
                }
                (None, Some(vv)) => {
                    return bilinear32_v4::<false, 1>(block, ((0, 0), vv), output, *stride, *max);
                }
                (None, None) => {}
            }
        }
    }
    let h = block.horizontal.map_or(0, |t| t.count);
    let v = block.vertical.map_or(0, |t| t.count);
    if block.w >= 16 {
        return dispatch_hv!(h, v, strip16_v4, (block, sink));
    }
    if block.w == 8
        && block.h.is_multiple_of(2)
        && matches!(
            sink,
            Sink::PutWide { .. } | Sink::Prep { .. } | Sink::AverageWide { .. }
        )
    {
        return dispatch_hv!(h, v, pair8_v4, (block, sink));
    }
    false
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn gather_idx_pair(reads: &Reads) -> __m512i {
    let base = _mm256_setr_epi16(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
    let idx = _mm256_add_epi16(base, _mm256_set1_epi16(reads.start));
    let clamped = _mm256_min_epi16(
        _mm256_max_epi16(idx, _mm256_setzero_si256()),
        _mm256_set1_epi16(reads.high),
    );
    let hi = _mm256_add_epi16(clamped, _mm256_set1_epi16(16));
    _mm512_inserti64x4::<1>(_mm512_castsi256_si512(clamped), hi)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn cell8_v4<const H: usize, const V: usize, const C: bool>(
    source: &[u16],
    reads: &Reads,
    (horizontal, vertical): (Option<&Taps>, Option<&Taps>),
) -> Option<[__m512i; 4]> {
    let zero = _mm512_setzero_si512();
    let h_weights = match horizontal {
        Some(taps) => weights_v4(taps),
        None => [zero; 4],
    };
    let v_weights = match vertical {
        Some(taps) => weights_v4(taps),
        None => [zero; 4],
    };
    let rows = if V > 0 { 8 + 2 * V - 1 } else { 8 };
    let stride = if C {
        reads.stride
    } else {
        u32::try_from(reads.stride).ok()? as usize
    };
    let window = if C {
        source
    } else {
        source.get(reads.base..)?.get(..(rows - 1) * stride + 16)?
    };
    let perm = if C { gather_idx_pair(reads) } else { zero };
    let (mut g0, mut g1, mut g2, mut g3) = (zero, zero, zero, zero);
    let (mut r0_p, mut r1_p, mut r2_p, mut prev) = (zero, zero, zero, zero);
    let total_pairs = if V == 0 { 4 } else { 4 + V };
    for m in 0..total_pairs {
        let r0 = 2 * m;
        let r1 = (2 * m + 1).min(rows - 1);
        let at0 = if C {
            let y = reads
                .top
                .saturating_add(r0 as i32)
                .max(reads.first)
                .min(reads.last);
            reads.base + y as usize * stride
        } else {
            r0.min(rows - 1) * stride
        };
        let at1 = if C {
            let y = reads
                .top
                .saturating_add(r1 as i32)
                .max(reads.first)
                .min(reads.last);
            reads.base + y as usize * stride
        } else {
            r1.min(rows - 1) * stride
        };
        let row0 = window.get(at0..)?;
        let row1 = window.get(at1..)?;
        let line = if H > 0 {
            if C {
                let raw0 = load_u16x16(row0.first_chunk::<16>()?);
                let raw1 = load_u16x16(row1.first_chunk::<16>()?);
                let pair = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(raw0), raw1);
                let g = _mm512_permutexvar_epi16(perm, pair);
                let ga = _mm512_castsi512_si256(g);
                let gb = _mm512_extracti64x4_epi64::<1>(g);
                let (a0, a8) = (
                    _mm256_castsi256_si128(ga),
                    _mm256_extracti128_si256::<1>(ga),
                );
                let (b0, b8) = (
                    _mm256_castsi256_si128(gb),
                    _mm256_extracti128_si256::<1>(gb),
                );
                sums_pair8_of::<H>(
                    (a0, _mm_alignr_epi8::<2>(a8, a0), a8),
                    (b0, _mm_alignr_epi8::<2>(b8, b0), b8),
                    &h_weights,
                )
            } else {
                row_sums_pair8_v4::<H>(row0, row1, &h_weights)?
            }
        } else if C {
            let raw0 = load_u16x16(row0.first_chunk::<16>()?);
            let raw1 = load_u16x16(row1.first_chunk::<16>()?);
            let pair = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(raw0), raw1);
            let g = _mm512_permutexvar_epi16(perm, pair);
            let a0 = _mm256_castsi256_si128(_mm512_castsi512_si256(g));
            let b0 = _mm256_castsi256_si128(_mm512_extracti64x4_epi64::<1>(g));
            _mm512_cvtepu16_epi32(_mm256_set_m128i(b0, a0))
        } else {
            let a0 = load_u16x8(row0.first_chunk::<8>()?);
            let b0 = load_u16x8(row1.first_chunk::<8>()?);
            _mm512_cvtepu16_epi32(_mm256_set_m128i(b0, a0))
        };
        if V == 0 {
            let y = if H > 0 {
                round_v4::<3>(interleave_pair8_v4(line))
            } else {
                _mm512_slli_epi32::<4>(line)
            };
            match m {
                0 => g0 = y,
                1 => g1 = y,
                2 => g2 = y,
                _ => g3 = y,
            }
        } else {
            let cur = if H > 0 { round_v4::<3>(line) } else { line };
            if m == 0 {
                prev = cur;
            } else {
                let next_pair = pair_v4(prev, _mm512_shuffle_i64x2::<0x4E>(prev, cur));
                prev = cur;
                if m < V {
                    match m - 1 {
                        0 => r0_p = next_pair,
                        1 => r1_p = next_pair,
                        _ => r2_p = next_pair,
                    }
                } else {
                    let mut sum =
                        _mm512_madd_epi16(if V == 1 { next_pair } else { r0_p }, v_weights[0]);
                    if V >= 2 {
                        let p1 = if V == 2 { next_pair } else { r1_p };
                        sum = _mm512_add_epi32(sum, _mm512_madd_epi16(p1, v_weights[1]));
                    }
                    if V >= 3 {
                        let p2 = if V == 3 { next_pair } else { r2_p };
                        sum = _mm512_add_epi32(sum, _mm512_madd_epi16(p2, v_weights[2]));
                    }
                    if V >= 4 {
                        sum = _mm512_add_epi32(sum, _mm512_madd_epi16(next_pair, v_weights[3]));
                    }
                    let y = if H > 0 {
                        round_v4::<7>(interleave_pair8_v4(sum))
                    } else {
                        round_v4::<3>(sum)
                    };
                    match m - V {
                        0 => g0 = y,
                        1 => g1 = y,
                        2 => g2 = y,
                        _ => g3 = y,
                    }
                    if V == 2 {
                        r0_p = next_pair;
                    } else if V == 3 {
                        r0_p = r1_p;
                        r1_p = next_pair;
                    } else if V >= 4 {
                        r0_p = r1_p;
                        r1_p = r2_p;
                        r2_p = next_pair;
                    }
                }
            }
        }
    }
    Some([g0, g1, g2, g3])
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn cell8_out_v4<const H: usize, const V: usize, const C: bool>(
    source: &[u16],
    reads: &Reads,
    taps: (Option<&Taps>, Option<&Taps>),
) -> Option<[__m512i; 4]> {
    cell8_v4::<H, V, C>(source, reads, taps)
}

macro_rules! dispatch_cell8 {
    ($h:expr, $v:expr, $c:expr, $args:tt, [$($hh:literal $vv:literal),*]) => {
        #[allow(unreachable_patterns, reason = "inline hot path listed first")]
        match ($h, $v, $c) {
            (4, 4, false) => cell8_v4::<4, 4, false> $args,
            $(($hh, $vv, false) => cell8_out_v4::<$hh, $vv, false> $args,)*
            $(($hh, $vv, true) => cell8_out_v4::<$hh, $vv, true> $args,)*
            _ => None,
        }
    };
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn cell8_of_v4(source: &[u16], placed: &Placed) -> Option<[__m512i; 4]> {
    let &(ref reads, clamped, horizontal, vertical) = placed;
    let h = horizontal.map_or(0, |t| t.count);
    let v = vertical.map_or(0, |t| t.count);
    dispatch_cell8!(
        h,
        v,
        clamped,
        (source, reads, (horizontal, vertical)),
        [0 0, 0 1, 0 2, 0 3, 0 4, 1 0, 1 1, 1 2, 1 3, 1 4, 2 0, 2 1, 2 2, 2 3, 2 4,
         3 0, 3 1, 3 2, 3 3, 3 4, 4 0, 4 1, 4 2, 4 3, 4 4]
    )
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn fullpel8_u16_v4(
    sources: [(&[u16], usize); 2],
    origins: [usize; 2],
    (forward, max): (i32, u16),
    output: &mut [u16],
    stride: usize,
) {
    let max_i32 = _mm512_set1_epi32(i32::from(max));
    let max_u16 = _mm256_set1_epi16(max as i16);
    let fw = _mm512_set1_epi32(forward);
    let bw = _mm512_set1_epi32(16 - forward);
    let bias = _mm512_set1_epi32(8);
    let (s0, st0) = sources[0];
    let (s1, st1) = sources[1];
    for g in 0..4 {
        let r = 2 * g;
        let (Some(a0), Some(a1), Some(b0), Some(b1)) = (
            s0.get(origins[0] + r * st0..)
                .and_then(<[u16]>::first_chunk::<8>),
            s0.get(origins[0] + (r + 1) * st0..)
                .and_then(<[u16]>::first_chunk::<8>),
            s1.get(origins[1] + r * st1..)
                .and_then(<[u16]>::first_chunk::<8>),
            s1.get(origins[1] + (r + 1) * st1..)
                .and_then(<[u16]>::first_chunk::<8>),
        ) else {
            return;
        };
        let va = _mm256_set_m128i(load_u16x8(a1), load_u16x8(a0));
        let vb = _mm256_set_m128i(load_u16x8(b1), load_u16x8(b0));
        let packed = if forward == 8 {
            _mm256_min_epu16(_mm256_avg_epu16(va, vb), max_u16)
        } else {
            let wa = _mm512_cvtepu16_epi32(va);
            let wb = _mm512_cvtepu16_epi32(vb);
            let sum = _mm512_add_epi32(
                _mm512_add_epi32(_mm512_mullo_epi32(wa, fw), _mm512_mullo_epi32(wb, bw)),
                bias,
            );
            clip_u16_v4(_mm512_srai_epi32::<4>(sum), max_i32)
        };
        if let Some(slot) = output
            .get_mut(r * stride..)
            .and_then(<[u16]>::first_chunk_mut::<8>)
        {
            store_u16x8(slot, _mm256_castsi256_si128(packed));
        }
        if let Some(slot) = output
            .get_mut((r + 1) * stride..)
            .and_then(<[u16]>::first_chunk_mut::<8>)
        {
            store_u16x8(slot, _mm256_extracti128_si256::<1>(packed));
        }
    }
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn store_cell8_v4(
    sources: [&[u16]; 2],
    ([a, b], mask): ([&Placed; 2], [u64; 2]),
    (forward, max): (i32, u16),
    output: &mut [u16],
    stride: usize,
) -> bool {
    let span = 7usize.checked_mul(stride);
    if stride < 8 || span.is_none_or(|span| output.len().checked_sub(8).is_none_or(|r| span > r)) {
        return false;
    }
    let still = |p: &Placed| !p.1 && p.2.is_none() && p.3.is_none();
    if still(a) && still(b) && mask == [0; 2] && (0..=16).contains(&forward) {
        fullpel8_u16_v4(
            [(sources[0], a.0.stride), (sources[1], b.0.stride)],
            [a.0.base, b.0.base],
            (forward, max),
            output,
            stride,
        );
        return true;
    }
    let (Some(mut first), Some(mut second)) =
        (cell8_of_v4(sources[0], a), cell8_of_v4(sources[1], b))
    else {
        return false;
    };
    if mask != [0; 2] {
        for g in 0..4 {
            let m0 = (mask[0] >> (16 * g)) as u16;
            let m1 = (mask[1] >> (16 * g)) as u16;
            let (x, y) = (first[g], second[g]);
            first[g] = _mm512_mask_mov_epi32(x, m1, y);
            second[g] = _mm512_mask_mov_epi32(y, m0, x);
        }
    }
    let max_v = _mm512_set1_epi32(i32::from(max));
    for g in 0..4 {
        let packed = clip_u16_v4(average_v4(first[g], second[g], forward), max_v);
        let r = 2 * g;
        if let Some(slot) = output
            .get_mut(r * stride..)
            .and_then(<[u16]>::first_chunk_mut::<8>)
        {
            store_u16x8(slot, _mm256_castsi256_si128(packed));
        }
        if let Some(slot) = output
            .get_mut((r + 1) * stride..)
            .and_then(<[u16]>::first_chunk_mut::<8>)
        {
            store_u16x8(slot, _mm256_extracti128_si256::<1>(packed));
        }
    }
    true
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn eighths_v4(taps: &Taps) -> Option<(i16, i16)> {
    let (first, second) = (taps.full[0] as i16, (taps.full[0] >> 16) as i16);
    let bilinear = taps.count == 1 && first > 0 && second > 0 && first + second == 128;
    (bilinear && first % 8 == 0 && second % 8 == 0).then_some((first / 8, second / 8))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn reads_in_place_u16_v4(base: usize, stride: usize) -> Reads {
    Reads {
        base,
        stride,
        top: 0,
        first: 0,
        last: 0,
        start: 0,
        high: 15,
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn place8_coords_v4(
    (column, row): (i32, i32),
    (columns, rows_span): (i32, i32),
    taps: (Option<&'static Taps>, Option<&'static Taps>),
    [stride, width, rows, len]: Geometry,
    bounds: [i32; 4],
) -> Option<Placed> {
    let first_x = bounds[0].max(0).min(width as i32 - 1);
    let last_x = bounds[2].max(0).min(width as i32 - 1);
    let first = bounds[1].max(0).min(rows as i32 - 1);
    let last = bounds[3].max(0).min(rows as i32 - 1);
    let inside = column >= bounds[0].max(0)
        && column + columns <= bounds[2].min(width as i32 - 1) + 1
        && row >= bounds[1].max(0)
        && row + rows_span <= bounds[3].min(rows as i32 - 1) + 1;
    if inside && rows_span > 0 {
        let origin = row as usize * stride + column as usize;
        let end = origin + (rows_span as usize - 1) * stride + 32;
        if end <= len {
            return Some((reads_in_place_u16_v4(origin, stride), false, taps.0, taps.1));
        }
    }
    if first_x > last_x || first > last {
        return None;
    }
    let col = column.max(first_x).min(last_x);
    let end = (last as usize)
        .checked_mul(stride)?
        .checked_add(col as usize + 16)?;
    if end > len {
        return None;
    }
    let reads = Reads {
        base: col as usize,
        stride,
        top: row,
        first,
        last,
        start: (column.max(first_x - 16).min(last_x + 16) - col) as i16,
        high: (last_x - col).min(15) as i16,
    };
    Some((reads, true, taps.0, taps.1))
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn compound_cell_v4(
    blocks: [&Block<'_, u16>; 2],
    clip: (i32, u16),
    output: &mut [u16],
    stride: usize,
) -> bool {
    if blocks[0].w != 8 || blocks[0].h != 8 {
        return false;
    }
    let a = (
        reads_in_place_u16_v4(blocks[0].origin, blocks[0].stride),
        false,
        blocks[0].horizontal,
        blocks[0].vertical,
    );
    let b = (
        reads_in_place_u16_v4(blocks[1].origin, blocks[1].stride),
        false,
        blocks[1].horizontal,
        blocks[1].vertical,
    );
    store_cell8_v4(
        [blocks[0].source, blocks[1].source],
        ([&a, &b], [0; 2]),
        clip,
        output,
        stride,
    )
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn compound_windows_v4(
    views: [&PlaneSlice<'_, u16>; 2],
    windows: &[Window; 2],
    bounds: [[i32; 4]; 2],
    clip: (i32, u16),
    output: &mut [u16],
    stride: usize,
) -> bool {
    if usize::from(windows[0].w) != 8 || usize::from(windows[1].w) != 8 {
        return false;
    }
    let (Some(a), Some(b)) = (
        place8_coords_v4(
            (windows[0].column, windows[0].row),
            (i32::from(windows[0].columns), i32::from(windows[0].rows)),
            (windows[0].horizontal, windows[0].vertical),
            views[0].geometry(),
            bounds[0],
        ),
        place8_coords_v4(
            (windows[1].column, windows[1].row),
            (i32::from(windows[1].columns), i32::from(windows[1].rows)),
            (windows[1].horizontal, windows[1].vertical),
            views[1].geometry(),
            bounds[1],
        ),
    ) else {
        return false;
    };
    store_cell8_v4(
        [views[0].samples(), views[1].samples()],
        ([&a, &b], [0; 2]),
        clip,
        output,
        stride,
    )
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn program_v4(
    planes: &mut [Option<Plane<'_, '_, u16>>; 2],
    shape: &Shape,
    cells: &[ProgramCell],
    clip: (i32, u16),
) -> Written {
    let &(filter, size, frame) = shape;
    let mut written = [[0u64; 4]; 2];
    if size != 8 {
        return written;
    }
    let Some((views, ..)) = &planes[0] else {
        return written;
    };
    let passes = &PASSES[filter % NUM_FILTER_TYPES];
    let geometry: [Geometry; 2] = [views[0].geometry(), views[1].geometry()];
    for index in 0..cells.len() {
        let ([row, col], placements) = cells[index];
        let mask = alone8_v4(&placements, frame);
        let mut placed: [Option<Placed>; 2] = [None; 2];
        for r in 0..2 {
            let (start, bounds) = placements[r];
            let px = ((start[0] >> 6) & SUBPEL_MASK) as usize % NUM_PHASES;
            let py = ((start[1] >> 6) & SUBPEL_MASK) as usize % NUM_PHASES;
            let lead_x = i32::from(passes.reach[0][px]);
            let lead_y = i32::from(passes.reach[0][py]);
            let trail_x = i32::from(passes.reach[1][px]);
            let trail_y = i32::from(passes.reach[1][py]);
            let col0 = (start[0] >> SCALE_SUBPEL_BITS) - lead_x;
            let row0 = (start[1] >> SCALE_SUBPEL_BITS) - lead_y;
            let cols = 8 + lead_x + trail_x;
            let rows_span = 8 + lead_y + trail_y;
            placed[r] = place8_coords_v4(
                (col0, row0),
                (cols, rows_span),
                (passes.taps[px], passes.taps[py]),
                geometry[r],
                bounds,
            );
        }
        let (Some(a), Some(b)) = (placed[0], placed[1]) else {
            continue;
        };
        for p_idx in 0..2 {
            let Some((views, output, stride)) = &mut planes[p_idx] else {
                continue;
            };
            let out_stride = *stride;
            let at = row as usize * out_stride + col as usize;
            let Some(dst) = output.get_mut(at..) else {
                continue;
            };
            if store_cell8_v4(
                [views[0].samples(), views[1].samples()],
                ([&a, &b], mask),
                clip,
                dst,
                out_stride,
            ) {
                written[p_idx][index / 64 % 4] |= 1 << (index % 64);
            }
        }
    }
    written
}
