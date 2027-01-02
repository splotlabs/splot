// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unscaled § 7.13.3.18 interpolation of 16-bit storage in `x86-64-v4` AVX-512 lanes.

use super::avx2::eighths;
use crate::avx512_v4::{
    load_i16x16, load_i32x16_at, load_u16x16, load_u16x32, store_i16x16, store_i16x32,
    store_i32x16_at, store_u16x16_at, store_u16x32,
};
use crate::subpel_mc::block::{Block, Sink, Taps};
use core::arch::x86_64::*;

const fn pair_order(step: u16) -> [u16; 32] {
    let (mut out, mut i) = ([0u16; 32], 0);
    while i < 16 {
        let base = step * i as u16;
        (out[2 * i], out[2 * i + 1]) = (base, 32 + base);
        i += 1;
    }
    out
}

const PAIR_ORDER_U16: [u16; 32] = pair_order(1);
const PAIR_ORDER_I32: [u16; 32] = pair_order(2);

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn weights_v4(taps: &Taps, count: usize) -> [__m512i; 4] {
    let mut w = [_mm512_setzero_si512(); 4];
    for i in 0..count.min(4) {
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
fn average_v4(first: __m512i, sums: __m512i, equal: bool, fwd: __m512i) -> __m512i {
    if equal {
        round_v4::<5>(_mm512_add_epi32(first, sums))
    } else {
        round_v4::<8>(_mm512_add_epi32(
            _mm512_slli_epi32::<4>(sums),
            _mm512_mullo_epi32(_mm512_sub_epi32(first, sums), fwd),
        ))
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn clip_u16_v4(x: __m512i, max: __m512i) -> __m256i {
    _mm512_cvtepi32_epi16(_mm512_min_epi32(
        _mm512_max_epi32(x, _mm512_setzero_si512()),
        max,
    ))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn h_indices_v4(hc: usize, distance: usize) -> [__m512i; 4] {
    let cols = _mm512_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
    let starts = _mm512_mask_add_epi32(cols, 0xff00, cols, _mm512_set1_epi32(16 - distance as i32));
    let pairs = _mm512_mullo_epi32(starts, _mm512_set1_epi32(0x10001));
    let mut out = [_mm512_setzero_si512(); 4];
    for p in 0..hc.min(4) {
        out[p] = _mm512_add_epi32(pairs, _mm512_set1_epi32((1 << 16) + p as i32 * 0x20002));
    }
    out
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn row_sums16_v4(
    row: &[u16],
    h_idx: &[__m512i; 4],
    weights: &[__m512i; 4],
    hc: usize,
    reach: usize,
) -> Option<__m512i> {
    let chunk = row.get(..reach)?;
    let lo = load_u16x16(chunk.first_chunk()?);
    let hi = load_u16x16(chunk[reach - 16..].first_chunk()?);
    let src = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
    let mut sum = _mm512_madd_epi16(_mm512_permutexvar_epi16(h_idx[0], src), weights[0]);
    for p in 1..hc.min(4) {
        let s = _mm512_permutexvar_epi16(h_idx[p], src);
        sum = _mm512_add_epi32(sum, _mm512_madd_epi16(s, weights[p]));
    }
    Some(sum)
}

/// Narrow compound predictions keep four fractional bits and round the
/// vertical interpolation once. Direct output drops those bits, so remove
/// the first rounding bit before rounding to a sample.
#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn bilinear32_v4<const H: bool, const V: usize>(
    block: &Block<'_, u16>,
    (across, down): ((i16, i16), (i16, i16)),
    sink: &mut Sink<'_>,
) -> bool {
    let (w, h, stride, reach) = (block.w, block.h, block.stride, if H { 33 } else { 32 });
    let (out_len, out_stride) = match sink {
        Sink::PutWide { output, stride, .. } => (output.len(), *stride),
        Sink::PrepNarrow { output, stride } => (output.len(), *stride),
        _ => return false,
    };
    let Some(src) = block.source.get(block.origin..) else {
        return false;
    };
    if w < 32
        || h == 0
        || stride < reach
        || out_stride < w
        || src.len() < (h + V - 1) * stride + (w - 32) + reach
        || out_len < (h - 1) * out_stride + w
    {
        return false;
    }
    let (h0, h1) = (_mm512_set1_epi16(across.0), _mm512_set1_epi16(across.1));
    let (v0, v1) = (_mm512_set1_epi16(down.0), _mm512_set1_epi16(down.1));
    let (scaled, eight, one) = (
        _mm512_set1_epi16(down.0 << 11),
        _mm512_set1_epi16(8),
        _mm512_set1_epi16(1),
    );
    let load_row = |offset: usize| {
        let row = src.get(offset..)?;
        let first = load_u16x32(row.first_chunk()?);
        if !H {
            return Some(first);
        }
        let second = load_u16x32(row[1..].first_chunk()?);
        Some(_mm512_add_epi16(
            _mm512_mullo_epi16(first, h0),
            _mm512_mullo_epi16(second, h1),
        ))
    };
    macro_rules! run_bilinear {
        ($narrow:literal, |$off:ident, $y:ident| $store:block) => {{
            let mut col = 0;
            while col < w {
                let c = col.min(w - 32);
                let mut prev = if V > 0 {
                    let Some(top) = load_row(c) else {
                        return false;
                    };
                    top
                } else {
                    _mm512_setzero_si512()
                };
                for r in 0..h {
                    let Some(next) = load_row((r + V) * stride + c) else {
                        return false;
                    };
                    let $y = if V == 0 {
                        next
                    } else if !H {
                        _mm512_add_epi16(_mm512_mullo_epi16(prev, v0), _mm512_mullo_epi16(next, v1))
                    } else {
                        let d = _mm512_sub_epi16(prev, next);
                        let near = _mm512_add_epi16(next, _mm512_mulhrs_epi16(d, scaled));
                        if $narrow {
                            near
                        } else {
                            let bit = _mm512_and_si512(
                                _mm512_srli_epi16::<3>(_mm512_mullo_epi16(d, v0)),
                                one,
                            );
                            _mm512_sub_epi16(near, bit)
                        }
                    };
                    prev = next;
                    let $off = r * out_stride + c;
                    $store
                }
                col += 32;
            }
            true
        }};
    }
    match sink {
        Sink::PutWide { output, max, .. } => {
            let max_v = _mm512_set1_epi16(*max as i16);
            run_bilinear!(false, |off, y| {
                let put =
                    _mm512_min_epu16(_mm512_srli_epi16::<4>(_mm512_add_epi16(y, eight)), max_v);
                if let Some(slot) = output.get_mut(off..).and_then(<[u16]>::first_chunk_mut) {
                    store_u16x32(slot, put);
                }
            })
        }
        Sink::PrepNarrow { output, .. } => {
            let bias = _mm512_set1_epi16(crate::subpel_mc::COMPOUND_BIAS_10BIT as i16);
            run_bilinear!(true, |off, y| {
                if let Some(slot) = output.get_mut(off..).and_then(<[i16]>::first_chunk_mut) {
                    store_i16x32(slot, _mm512_sub_epi16(y, bias));
                }
            })
        }
        _ => false,
    }
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn strip16_v4<const H: usize, const V: usize>(block: &Block<'_, u16>, sink: &mut Sink<'_>) -> bool {
    let hc = if H == 1 {
        block.horizontal.map_or(0, |t| t.count)
    } else {
        H
    };
    let vc = if V == 1 {
        block.vertical.map_or(0, |t| t.count)
    } else {
        V
    };
    let (w, h, stride) = (block.w, block.h, block.stride);
    let reach = if H > 0 { 15 + 2 * hc } else { 16 };
    let taps_m1 = (2 * vc).saturating_sub(1);
    let in_rows = if V > 0 { h + taps_m1 } else { h };
    let Some(src) = block.source.get(block.origin..) else {
        return false;
    };
    if w < 16 || h == 0 || stride < reach || src.len() < (in_rows - 1) * stride + (w - 16) + reach {
        return false;
    }
    let zero = _mm512_setzero_si512();
    let (h_idx, h_weights) = if H > 0 {
        let Some(ht) = block.horizontal else {
            return false;
        };
        (h_indices_v4(hc, reach - 16), weights_v4(ht, hc))
    } else {
        ([zero; 4], [zero; 4])
    };
    let (v_weights, pair_order) = if V > 0 {
        let Some(vt) = block.vertical else {
            return false;
        };
        let order = load_u16x32(if H > 0 {
            &PAIR_ORDER_I32
        } else {
            &PAIR_ORDER_U16
        });
        (weights_v4(vt, vc), order)
    } else {
        ([zero; 4], zero)
    };
    let (put_bias, last_ring) = (_mm512_set1_epi32(68), (2 * vc).saturating_sub(3).min(5));
    let load_cur = |offset: usize| {
        let row = &src[offset..];
        if H > 0 {
            Some(round_v4::<3>(row_sums16_v4(
                row, &h_idx, &h_weights, hc, reach,
            )?))
        } else {
            Some(_mm512_castsi256_si512(load_u16x16(row.first_chunk()?)))
        }
    };
    macro_rules! run_strip {
        ($want_values:literal, |$r:ident, $c:ident, $out:ident| $emit:block) => {{
            let mut col = 0;
            while col < w {
                let $c = col.min(w - 16);
                if V == 0 {
                    for $r in 0..h {
                        let Some(s) =
                            row_sums16_v4(&src[$r * stride + $c..], &h_idx, &h_weights, hc, reach)
                        else {
                            return false;
                        };
                        let $out = if $want_values {
                            _mm512_srai_epi32::<7>(_mm512_add_epi32(s, put_bias))
                        } else {
                            round_v4::<3>(s)
                        };
                        $emit
                    }
                } else {
                    let (mut ring, mut last) = ([zero; 8], zero);
                    for k in 0..taps_m1 {
                        let Some(cur) = load_cur(k * stride + $c) else {
                            return false;
                        };
                        if k > 0 {
                            ring[k - 1] = _mm512_permutex2var_epi16(last, pair_order, cur);
                        }
                        last = cur;
                    }
                    for $r in 0..h {
                        let Some(cur) = load_cur(($r + taps_m1) * stride + $c) else {
                            return false;
                        };
                        let next_pair = _mm512_permutex2var_epi16(last, pair_order, cur);
                        last = cur;
                        let mut sum = _mm512_madd_epi16(
                            if vc == 1 { next_pair } else { ring[0] },
                            v_weights[0],
                        );
                        for p in 1..vc {
                            let paired = if p + 1 < vc { ring[2 * p] } else { next_pair };
                            sum = _mm512_add_epi32(sum, _mm512_madd_epi16(paired, v_weights[p]));
                        }
                        let $out = match ($want_values, H > 0) {
                            (true, true) => round_v4::<11>(sum),
                            (true, false) | (false, true) => round_v4::<7>(sum),
                            (false, false) => round_v4::<3>(sum),
                        };
                        $emit
                        if vc > 1 {
                            ring = [
                                ring[1], ring[2], ring[3], ring[4], ring[5], ring[6], ring[7],
                                next_pair,
                            ];
                            ring[last_ring] = next_pair;
                        }
                    }
                }
                col += 16;
            }
            true
        }};
    }
    let bias = _mm512_set1_epi32(crate::subpel_mc::COMPOUND_BIAS_10BIT);
    match sink {
        Sink::PutWide {
            output,
            stride: st,
            max,
        } => {
            let (st, max_v) = (*st, _mm512_set1_epi32(i32::from(*max)));
            run_strip!(true, |r, c, row| {
                store_u16x16_at(output, r * st + c, clip_u16_v4(row, max_v));
            })
        }
        Sink::Prep {
            output, stride: st, ..
        } => {
            let st = *st;
            run_strip!(false, |r, c, row| {
                store_i32x16_at(output, r * st + c, row);
            })
        }
        Sink::PrepNarrow { output, stride: st } => {
            let st = *st;
            run_strip!(false, |r, c, row| {
                let biased = _mm512_cvtsepi32_epi16(_mm512_sub_epi32(row, bias));
                if let Some(slot) = output
                    .get_mut(r * st + c..)
                    .and_then(<[i16]>::first_chunk_mut)
                {
                    store_i16x16(slot, biased);
                }
            })
        }
        Sink::AverageWide {
            pred0,
            forward,
            output,
            stride: st,
            max,
        } => {
            let (st, max_v) = (*st, _mm512_set1_epi32(i32::from(*max)));
            let (eq, fwd) = (*forward == 8, _mm512_set1_epi32(*forward));
            run_strip!(false, |r, c, row| {
                let first = load_i32x16_at(pred0, r * w + c);
                store_u16x16_at(
                    output,
                    r * st + c,
                    clip_u16_v4(average_v4(first, row, eq, fwd), max_v),
                );
            })
        }
        Sink::AverageWideNarrow {
            pred0,
            forward,
            output,
            stride: st,
            max,
        } => {
            let (st, max_v) = (*st, _mm512_set1_epi32(i32::from(*max)));
            let (eq, fwd) = (*forward == 8, _mm512_set1_epi32(*forward));
            run_strip!(false, |r, c, row| {
                let first = pred0
                    .get(r * w + c..)
                    .and_then(<[i16]>::first_chunk)
                    .map_or(zero, |chunk| {
                        _mm512_add_epi32(_mm512_cvtepi16_epi32(load_i16x16(chunk)), bias)
                    });
                store_u16x16_at(
                    output,
                    r * st + c,
                    clip_u16_v4(average_v4(first, row, eq, fwd), max_v),
                );
            })
        }
        _ => false,
    }
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn predict_v4(block: &Block<'_, u16>, sink: &mut Sink<'_>) -> bool {
    if matches!(sink, Sink::PutWide { .. } | Sink::PrepNarrow { .. })
        && block.w >= 32
        && block.stride > 32
    {
        match (block.horizontal.map(eighths), block.vertical.map(eighths)) {
            (Some(Some(h)), Some(Some(v))) => return bilinear32_v4::<true, 1>(block, (h, v), sink),
            (Some(Some(h)), None) => return bilinear32_v4::<true, 0>(block, (h, (0, 0)), sink),
            (None, Some(Some(v))) => return bilinear32_v4::<false, 1>(block, ((0, 0), v), sink),
            _ => {}
        }
    }
    let hc = block.horizontal.map_or(0, |t| t.count);
    let vc = block.vertical.map_or(0, |t| t.count);
    if block.w < 16 || hc > 4 || vc > 4 {
        return false;
    }
    match (hc, vc) {
        (0, 1..=4) => strip16_v4::<0, 1>(block, sink),
        (1..=4, 0) => strip16_v4::<1, 0>(block, sink),
        (4, 4) => strip16_v4::<4, 4>(block, sink),
        (3, 3) => strip16_v4::<3, 3>(block, sink),
        (1..=4, 1..=4) => strip16_v4::<1, 1>(block, sink),
        _ => false,
    }
}
