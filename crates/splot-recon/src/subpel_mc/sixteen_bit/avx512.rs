// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unscaled § 7.13.3.18 interpolation of 16-bit storage in `x86-64-v4` AVX-512 lanes.

use super::avx2::eighths;
use crate::avx512_v4::{
    load_i16x16, load_i32x16_at, load_u16x16, load_u16x32, store_i16x16, store_i32x16_at,
    store_u16x16_at, store_u16x32,
};
use crate::subpel_mc::block::{Block, Sink, Taps};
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
    match forward {
        8 => round_v4::<5>(_mm512_add_epi32(first, sums)),
        w => round_v4::<8>(_mm512_add_epi32(
            _mm512_slli_epi32::<4>(sums),
            _mm512_mullo_epi32(_mm512_sub_epi32(first, sums), _mm512_set1_epi32(w)),
        )),
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn clip_u16_v4(x: __m512i, max: __m512i) -> __m256i {
    let clamped = _mm512_min_epi32(_mm512_max_epi32(x, _mm512_setzero_si512()), max);
    _mm512_cvtepi32_epi16(clamped)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn pair_v4<const H: usize>(previous: __m512i, next: __m512i) -> __m512i {
    let offsets = _mm512_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
    let stride = if H == 0 { 0x10001 } else { 0x20002 };
    let order = _mm512_add_epi32(
        _mm512_mullo_epi32(offsets, _mm512_set1_epi32(stride)),
        _mm512_set1_epi32(32 << 16),
    );
    _mm512_permutex2var_epi16(previous, order, next)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn row_sums16_v4<const P: usize>(row: &[u16], weights: &[__m512i; 4]) -> Option<__m512i> {
    let distance = 2 * P - 1;
    let chunk = row.get(..16 + distance)?;
    let lo = load_u16x16(chunk.first_chunk()?);
    let hi = load_u16x16(chunk[distance..].first_chunk()?);
    let src = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
    let columns = _mm512_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
    let starts = _mm512_mask_add_epi32(
        columns,
        0xff00,
        columns,
        _mm512_set1_epi32(16 - distance as i32),
    );
    let pairs = _mm512_mullo_epi32(starts, _mm512_set1_epi32(0x10001));
    let mut sum = _mm512_setzero_si512();
    for (p, &weight) in weights[..P].iter().enumerate() {
        let offset = _mm512_set1_epi32((1 << 16) + p as i32 * 0x20002);
        let samples = _mm512_permutexvar_epi16(_mm512_add_epi32(pairs, offset), src);
        sum = _mm512_add_epi32(sum, _mm512_madd_epi16(samples, weight));
    }
    Some(sum)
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
fn strip16_v4<const H: usize, const V: usize, const DIRECT: bool>(
    block: &Block<'_, u16>,
    sink: &mut Sink<'_>,
) -> bool {
    let (w, h, stride) = (block.w, block.h, block.stride);
    let reach = if H == 0 { 16 } else { 15 + 2 * H };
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
    let want_values = matches!(sink, Sink::PutWide { .. });
    let mut write = {
        #[inline(always)]
        |r: usize, col: usize, row: __m512i| {
            let bias = _mm512_set1_epi32(crate::subpel_mc::COMPOUND_BIAS_10BIT);
            let clipped = |value, max: u16| clip_u16_v4(value, _mm512_set1_epi32(i32::from(max)));
            match sink {
                Sink::PutWide {
                    output,
                    stride,
                    max,
                } if DIRECT => {
                    store_u16x16_at(output, r * *stride + col, clipped(row, *max));
                }
                Sink::Prep { output, stride } if DIRECT => {
                    store_i32x16_at(output, r * *stride + col, row);
                }
                Sink::PrepNarrow { output, stride } if !DIRECT => {
                    let biased = _mm512_cvtsepi32_epi16(_mm512_sub_epi32(row, bias));
                    if let Some(slot) = output
                        .get_mut(r * *stride + col..)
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
                } if !DIRECT => {
                    let first = load_i32x16_at(pred0, r * w + col);
                    let avg = average_v4(first, row, *forward);
                    store_u16x16_at(output, r * *stride + col, clipped(avg, *max));
                }
                Sink::AverageWideNarrow {
                    pred0,
                    forward,
                    output,
                    stride,
                    max,
                } if !DIRECT => {
                    let first = match pred0
                        .get(r * w + col..)
                        .and_then(<[i16]>::first_chunk::<16>)
                    {
                        Some(c) => _mm512_add_epi32(_mm512_cvtepi16_epi32(load_i16x16(c)), bias),
                        None => _mm512_setzero_si512(),
                    };
                    let avg = average_v4(first, row, *forward);
                    store_u16x16_at(output, r * *stride + col, clipped(avg, *max));
                }
                _ => {}
            }
        }
    };
    let mut col = 0;
    while col < w {
        let c = col.min(w - 16);
        if V == 0 {
            for r in 0..h {
                let row = &src[r * stride + c..];
                let Some(s) = row_sums16_v4::<H>(row, &h_weights) else {
                    return false;
                };

                let out = if want_values {
                    _mm512_srai_epi32::<7>(_mm512_add_epi32(s, put_bias))
                } else {
                    round_v4::<3>(s)
                };
                write(r, c, out);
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
                    _mm512_castsi256_si512(load_u16x16(s))
                };
                if k > 0 {
                    ring[k - 1] = pair_v4::<H>(last, cur);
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
                    _mm512_castsi256_si512(load_u16x16(s))
                };
                let next_pair = pair_v4::<H>(last, cur);
                last = cur;
                let mut sum =
                    _mm512_madd_epi16(if V == 1 { next_pair } else { ring[0] }, v_weights[0]);
                for p in 1..V {
                    let paired = if p + 1 < V { ring[2 * p] } else { next_pair };
                    sum = _mm512_add_epi32(sum, _mm512_madd_epi16(paired, v_weights[p]));
                }

                let out = if want_values {
                    if H > 0 {
                        round_v4::<11>(sum)
                    } else {
                        round_v4::<7>(sum)
                    }
                } else if H > 0 {
                    round_v4::<7>(sum)
                } else {
                    round_v4::<3>(sum)
                };
                write(r, c, out);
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

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn dispatch_sink<const H: usize, const V: usize>(
    block: &Block<'_, u16>,
    sink: &mut Sink<'_>,
) -> bool {
    match sink {
        Sink::Prep { .. } | Sink::PutWide { .. } => strip16_v4::<H, V, true>(block, sink),
        _ => strip16_v4::<H, V, false>(block, sink),
    }
}
macro_rules! dispatch_hv {
    ($h:expr, $v:expr, $call:ident, $args:tt) => {
        match ($h, $v) {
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
            Some(t) => match eighths(t) {
                Some(x) => (true, Some(x)),
                None => (false, None),
            },
            None => (true, None),
        };
        let (v_ok, vv) = match block.vertical {
            Some(t) => match eighths(t) {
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
        return dispatch_hv!(h, v, dispatch_sink, (block, sink));
    }
    false
}
