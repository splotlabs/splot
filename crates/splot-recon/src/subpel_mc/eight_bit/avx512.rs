// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Eight-bit unscaled § 7.13.3.18 interpolation in `x86-64-v4` AVX-512 lanes.

use super::avx2::cell::Reads;
use super::avx2::{LANE_SHUFFLES, SKIPPED};

use super::pairs;
use crate::PlaneSlice;
use crate::avx512_v4::{
    load_i16x32, load_u8x16, load_u8x32, load_u8x64, store_i16x32, store_u8x32, store_u8x64,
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
    fn new(taps: &Taps, pairs: usize) -> Self {
        let mut shuffles = [_mm512_setzero_si512(); 4];
        let mut weights = [_mm512_setzero_si512(); 4];
        let dot_pairs = taps.dot.as_chunks::<2>().0;
        for pair in 0..pairs.min(4) {
            let pat16 = LANE_SHUFFLES[pair]
                .first_chunk::<16>()
                .copied()
                .unwrap_or([0; 16]);
            shuffles[pair] = _mm512_broadcast_i32x4(load_u8x16(&pat16));
            weights[pair] = _mm512_set1_epi16(i16::from_le_bytes(dot_pairs[pair]));
        }
        Self { shuffles, weights }
    }

    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
    fn sums_n(&self, pairs: usize, bytes: __m512i) -> __m512i {
        let mut acc = _mm512_maddubs_epi16(
            _mm512_shuffle_epi8(bytes, self.shuffles[0]),
            self.weights[0],
        );
        for pair in 1..pairs.min(4) {
            acc = _mm512_add_epi16(
                acc,
                _mm512_maddubs_epi16(
                    _mm512_shuffle_epi8(bytes, self.shuffles[pair]),
                    self.weights[pair],
                ),
            );
        }
        acc
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn v_bytes_v4(taps: &Taps, pairs: usize) -> [__m512i; 4] {
    let dot_pairs = taps.dot.as_chunks::<2>().0;
    let mut b = [_mm512_setzero_si512(); 4];
    for pair in 0..pairs.min(4) {
        b[pair] = _mm512_set1_epi16(i16::from_le_bytes(dot_pairs[pair]));
    }
    b
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn v_words_v4(taps: &Taps, pairs: usize) -> [__m512i; 4] {
    let mut w = [_mm512_setzero_si512(); 4];
    for pair in 0..pairs.min(4) {
        w[pair] = _mm512_set1_epi32(taps.words[pair]);
    }
    w
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn round_pack_v4<const S1: u32>(low: __m512i, high: __m512i, v_round: __m512i) -> __m512i {
    let packed = _mm512_packs_epi32(_mm512_srai_epi32::<S1>(low), _mm512_srai_epi32::<S1>(high));
    _mm512_mulhrs_epi16(packed, v_round)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn avg8_v4(forward: i32) -> (bool, __m512i) {
    (
        forward == 8,
        _mm512_set1_epi32((forward & 0xffff) | ((16 - forward) << 16)),
    )
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn average_v4(first: __m512i, second: __m512i, (equal, weights): (bool, __m512i)) -> __m512i {
    if equal {
        return _mm512_mulhrs_epi16(_mm512_add_epi16(first, second), _mm512_set1_epi16(1 << 10));
    }
    let bias = _mm512_set1_epi32(1 << 7);
    let lo = _mm512_srai_epi32::<8>(_mm512_add_epi32(
        _mm512_madd_epi16(_mm512_unpacklo_epi16(first, second), weights),
        bias,
    ));
    let hi = _mm512_srai_epi32::<8>(_mm512_add_epi32(
        _mm512_madd_epi16(_mm512_unpackhi_epi16(first, second), weights),
        bias,
    ));
    _mm512_packs_epi32(lo, hi)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn pack_u8_v4(values: __m512i) -> __m256i {
    _mm512_cvtusepi16_epi8(_mm512_max_epi16(values, _mm512_setzero_si512()))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_h_strip32(row: &[u8], filter: &Horizontal512, hc: usize) -> Option<__m512i> {
    let chunk = row.first_chunk::<40>()?;
    let lo = load_u8x32(chunk.first_chunk()?);
    let hi = load_u8x32(chunk[8..].first_chunk()?);
    let z = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
    Some(filter.sums_n(hc, _mm512_shuffle_i64x2::<0xD8>(z, z)))
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn strip32_v4<const H: usize, const V: usize>(block: &Block<'_, u8>, sink: &mut Sink<'_>) -> bool {
    let hc = if H == 1 { pairs(block.horizontal) } else { H };
    let vc = if V == 1 { pairs(block.vertical) } else { V };
    let (w, h, stride, reach) = (block.w, block.h, block.stride, if H > 0 { 40 } else { 32 });
    let taps_m1 = (2 * vc).saturating_sub(1);
    let in_rows = if V > 0 { h + taps_m1 } else { h };
    let Some(src) = block.source.get(block.origin..) else {
        return false;
    };
    if w < 32 || h == 0 || stride < reach || src.len() < (in_rows - 1) * stride + (w - 32) + reach {
        return false;
    }
    let zero = _mm512_setzero_si512();
    let filter = if H > 0 {
        let Some(ht) = block.horizontal else {
            return false;
        };
        Horizontal512::new(ht, hc)
    } else {
        Horizontal512 {
            shuffles: [zero; 4],
            weights: [zero; 4],
        }
    };
    let (bytes, words) = if V > 0 {
        let Some(vt) = block.vertical else {
            return false;
        };
        if H > 0 {
            ([zero; 4], v_words_v4(vt, vc))
        } else {
            (v_bytes_v4(vt, vc), [zero; 4])
        }
    } else {
        ([zero; 4], [zero; 4])
    };
    let perm_v = _mm512_setr_epi64(0, 0, 1, 1, 2, 2, 3, 3);
    let (h_round, v_round) = (_mm512_set1_epi16(1 << 13), _mm512_set1_epi16(1 << 14));
    let last_ring = (2 * vc).saturating_sub(2).min(6);
    let load_line = |offset: usize| {
        if H > 0 {
            Some(_mm512_mulhrs_epi16(
                load_h_strip32(&src[offset..], &filter, hc)?,
                h_round,
            ))
        } else {
            let raw = load_u8x32(src[offset..].first_chunk()?);
            Some(_mm512_permutexvar_epi64(
                perm_v,
                _mm512_castsi256_si512(raw),
            ))
        }
    };
    macro_rules! run_strip {
        ($put:literal, |$row:ident, $c:ident, $values:ident| $emit:block) => {{
            if V == 0 {
                let round = if $put { _mm512_set1_epi16(34) } else { h_round };
                for $row in 0..h {
                    let row_base = $row * stride;
                    let mut col = 0;
                    while col < w {
                        let $c = col.min(w - 32);
                        let Some(sums) = load_h_strip32(&src[row_base + $c..], &filter, hc) else {
                            return false;
                        };
                        let $values = if $put {
                            _mm512_srai_epi16::<6>(_mm512_add_epi16(sums, round))
                        } else {
                            _mm512_mulhrs_epi16(sums, round)
                        };
                        $emit
                        col += 32;
                    }
                }
            } else {
                let scale_v = _mm512_set1_epi16(if $put { 1 << 9 } else { 1 << 13 });
                let mut col = 0;
                while col < w {
                    let $c = col.min(w - 32);
                    let mut ring = [zero; 8];
                    for k in 0..taps_m1 {
                        let Some(v) = load_line(k * stride + $c) else {
                            return false;
                        };
                        ring[k] = v;
                    }
                    for $row in 0..h {
                        let Some(next) = load_line(($row + taps_m1) * stride + $c) else {
                            return false;
                        };
                        let tap = |k: usize| if k + 1 < 2 * vc { ring[k] } else { next };
                        let $values = if H > 0 {
                            let (a0, b0) = (tap(0), tap(1));
                            let mut low =
                                _mm512_madd_epi16(_mm512_unpacklo_epi16(a0, b0), words[0]);
                            let mut high =
                                _mm512_madd_epi16(_mm512_unpackhi_epi16(a0, b0), words[0]);
                            for p in 1..vc {
                                let (a, b) = (tap(2 * p), tap(2 * p + 1));
                                let lo = _mm512_madd_epi16(_mm512_unpacklo_epi16(a, b), words[p]);
                                let hi = _mm512_madd_epi16(_mm512_unpackhi_epi16(a, b), words[p]);
                                (low, high) = (_mm512_add_epi32(low, lo), _mm512_add_epi32(high, hi));
                            }
                            if $put {
                                round_pack_v4::<9>(low, high, v_round)
                            } else {
                                round_pack_v4::<5>(low, high, v_round)
                            }
                        } else {
                            let mut sums = _mm512_maddubs_epi16(
                                _mm512_unpacklo_epi8(tap(0), tap(1)),
                                bytes[0],
                            );
                            for p in 1..vc {
                                let pairs = _mm512_unpacklo_epi8(tap(2 * p), tap(2 * p + 1));
                                sums =
                                    _mm512_add_epi16(sums, _mm512_maddubs_epi16(pairs, bytes[p]));
                            }
                            _mm512_mulhrs_epi16(sums, scale_v)
                        };
                        $emit
                        ring = [
                            ring[1], ring[2], ring[3], ring[4], ring[5], ring[6], ring[7], next,
                        ];
                        ring[last_ring] = next;
                    }
                    col += 32;
                }
            }
            true
        }};
    }
    match sink {
        Sink::Put { output, stride: st } => {
            let st = *st;
            run_strip!(true, |row, c, values| {
                if let Some(slot) = output
                    .get_mut(row * st + c..)
                    .and_then(<[u8]>::first_chunk_mut)
                {
                    store_u8x32(slot, pack_u8_v4(values));
                }
            })
        }
        Sink::PrepNarrow { output, stride: st } => {
            let st = *st;
            run_strip!(false, |row, c, values| {
                if let Some(slot) = output
                    .get_mut(row * st + c..)
                    .and_then(<[i16]>::first_chunk_mut)
                {
                    store_i16x32(slot, values);
                }
            })
        }
        Sink::AverageNarrow {
            pred0,
            forward,
            output,
            stride: st,
        } => {
            let (st, avg) = (*st, avg8_v4(*forward));
            run_strip!(false, |row, c, values| {
                let first =
                    if let Some(chunk) = pred0.get(row * w + c..).and_then(<[i16]>::first_chunk) {
                        load_i16x32(chunk)
                    } else {
                        zero
                    };
                if let Some(slot) = output
                    .get_mut(row * st + c..)
                    .and_then(<[u8]>::first_chunk_mut)
                {
                    store_u8x32(slot, pack_u8_v4(average_v4(first, values, avg)));
                }
            })
        }
        _ => false,
    }
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn predict_v4(block: &Block<'_, u8>, sink: &mut Sink<'_>) -> bool {
    let (hc, vc) = (pairs(block.horizontal), pairs(block.vertical));
    if block.w >= 64
        && ((hc == 0 && vc == 1) || (hc == 1 && vc == 0))
        && block
            .horizontal
            .or(block.vertical)
            .is_some_and(|t| t.dot[..2] == [32, 32])
        && let Sink::Put { output, stride } = sink
    {
        let shift = if hc == 1 { 1 } else { block.stride };
        let next = Block {
            origin: block.origin + shift,
            ..*block
        };
        still_average64_v4([block, &next], output, *stride);
        return true;
    }
    if block.w < 32 || hc > 4 || vc > 4 {
        return false;
    }
    match (hc, vc) {
        (1..=4, 0) => strip32_v4::<1, 0>(block, sink),
        (0, 1..=4) => strip32_v4::<0, 1>(block, sink),
        (4, 4) => strip32_v4::<4, 4>(block, sink),
        (3, 3) => strip32_v4::<3, 3>(block, sink),
        (1..=4, 1..=4) => strip32_v4::<1, 1>(block, sink),
        _ => false,
    }
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn put_v4(block: &Block<'_, u8>, output: &mut [u8], stride: usize) -> bool {
    predict_v4(block, &mut Sink::Put { output, stride })
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
#[inline]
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
fn predict_cell8<const H: usize, const V: usize, const C: bool>(
    source: &[u8],
    reads: &Reads,
    (horizontal, vertical): (&Taps, &Taps),
) -> [__m512i; 2] {
    let (hc, vc) = (
        if H == 0 { horizontal.count } else { H },
        if V == 0 { vertical.count } else { V },
    );
    let rows = if vc > 0 { 8 + 2 * vc - 1 } else { 8 };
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
    let load_group = |group: usize| {
        let r = 4 * group;
        let lo = _mm256_set_m128i(load_u8x16(rows_of[r + 1]), load_u8x16(rows_of[r]));
        let hi = _mm256_set_m128i(load_u8x16(rows_of[r + 3]), load_u8x16(rows_of[r + 2]));
        let raw = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
        if C {
            _mm512_shuffle_epi8(raw, gather)
        } else {
            raw
        }
    };
    let mut lines = [zero; 4];
    let groups_in = rows.div_ceil(4);
    if hc == 0 {
        for group in 0..groups_in {
            lines[group] = _mm512_unpacklo_epi8(load_group(group), zero);
        }
    } else {
        let filter = Horizontal512::new(horizontal, hc);
        let h_round = _mm512_set1_epi16(1 << 13);
        for group in 0..groups_in {
            lines[group] = _mm512_mulhrs_epi16(filter.sums_n(hc, load_group(group)), h_round);
        }
    }
    if vc == 0 {
        return if hc > 0 {
            [lines[0], lines[1]]
        } else {
            [
                _mm512_slli_epi16::<4>(lines[0]),
                _mm512_slli_epi16::<4>(lines[1]),
            ]
        };
    }
    let weights = v_words_v4(vertical, vc);
    let bias = _mm512_set1_epi32(if hc > 0 { 1 << 5 } else { 1 << 1 });
    let (mut sums0, mut sums1) = ([bias; 2], [bias; 2]);
    for pair_row in 0..(vc + 2) {
        let a = cell_line4(&lines, 2 * pair_row);
        let b = cell_line4(&lines, 2 * pair_row + 1);
        let (low, high) = (_mm512_unpacklo_epi16(a, b), _mm512_unpackhi_epi16(a, b));
        if pair_row < vc {
            let w = weights[pair_row];
            sums0[0] = _mm512_add_epi32(sums0[0], _mm512_madd_epi16(low, w));
            sums0[1] = _mm512_add_epi32(sums0[1], _mm512_madd_epi16(high, w));
        }
        if pair_row >= 2 && pair_row - 2 < vc {
            let w = weights[pair_row - 2];
            sums1[0] = _mm512_add_epi32(sums1[0], _mm512_madd_epi16(low, w));
            sums1[1] = _mm512_add_epi32(sums1[1], _mm512_madd_epi16(high, w));
        }
    }
    let pack = |lo, hi| {
        if hc > 0 {
            _mm512_packs_epi32(_mm512_srai_epi32::<6>(lo), _mm512_srai_epi32::<6>(hi))
        } else {
            _mm512_packs_epi32(_mm512_srai_epi32::<2>(lo), _mm512_srai_epi32::<2>(hi))
        }
    };
    [pack(sums0[0], sums0[1]), pack(sums1[0], sums1[1])]
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn groups8_v4(
    source: &[u8],
    reads: &Reads,
    horizontal: Option<&Taps>,
    vertical: Option<&Taps>,
) -> [__m512i; 2] {
    let taps = (horizontal.unwrap_or(&SKIPPED), vertical.unwrap_or(&SKIPPED));
    let (hc, vc, clamped) = (taps.0.count, taps.1.count, reads.rows.is_some());
    if hc > 4 || vc > 4 {
        return [_mm512_setzero_si512(); 2];
    }
    match (hc, vc, clamped) {
        (4, 4, false) => predict_cell8::<4, 4, false>(source, reads, taps),
        (3, 3, false) => predict_cell8::<3, 3, false>(source, reads, taps),
        (4, 4, true) => predict_cell8::<4, 4, true>(source, reads, taps),
        (_, _, false) => predict_cell8::<0, 0, false>(source, reads, taps),
        (_, _, true) => predict_cell8::<0, 0, true>(source, reads, taps),
    }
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
fn alone8_v4(placements: &[CellPlacement; 2], frame: Option<(usize, usize)>) -> [u64; 2] {
    let Some((fw, fh)) = frame else { return [0; 2] };
    let (fw, fh) = (fw as i32, fh as i32);
    let coords = placements.map(|p| (p.0[0] >> 10, p.0[1] >> 10));
    if coords
        .iter()
        .all(|&(x, y)| (x | y | (fw - 8 - x) | (fh - 8 - y)) >= 0)
    {
        return [0; 2];
    }
    let [c0, c1] = coords.map(|(sx, sy)| {
        let xmask =
            (((1u16 << (fw - sx).clamp(0, 8)) - 1) & !((1u16 << (-sx).clamp(0, 8)) - 1)) as u64;
        let ymask = (((1u128 << ((fh - sy).clamp(0, 8) * 8)) - 1)
            & !((1u128 << ((-sy).clamp(0, 8) * 8)) - 1)) as u64;
        (xmask * 0x0101_0101_0101_0101u64) & ymask
    });
    [c0 & !c1, c1 & !c0]
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn store_average8_v4(
    first: [__m512i; 2],
    second: [__m512i; 2],
    avg: (bool, __m512i),
    output: &mut [u8],
    stride: usize,
) {
    store_four_rows8(output, 0, stride, average_v4(first[0], second[0], avg));
    store_four_rows8(
        output,
        4 * stride,
        stride,
        average_v4(first[1], second[1], avg),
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
    let [first, second] = [(blocks[0], r0), (blocks[1], r1)]
        .map(|(b, r)| groups8_v4(b.source, &r, b.horizontal, b.vertical));
    store_average8_v4(first, second, avg8_v4(forward), output, stride);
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
    let row_offsets =
        core::array::from_fn(|r| (top + r as i32).max(first).min(last) as u32 * stride32);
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
    Some(groups8_v4(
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
    store_average8_v4(first, second, avg8_v4(forward), output, stride);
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
    [0, 1].map(|r| {
        let (start, b) = placements[r];
        let px = ((start[0] >> 6) & SUBPEL_MASK) as usize % NUM_PHASES;
        let py = ((start[1] >> 6) & SUBPEL_MASK) as usize % NUM_PHASES;
        let low_x = (start[0] >> SCALE_SUBPEL_BITS) - i32::from(passes.reach[0][px]);
        let low_y = (start[1] >> SCALE_SUBPEL_BITS) - i32::from(passes.reach[0][py]);
        let high_x = (start[0] >> SCALE_SUBPEL_BITS) + i32::from(passes.reach[1][px]) + 7;
        let high_y = (start[1] >> SCALE_SUBPEL_BITS) + i32::from(passes.reach[1][py]) + 7;
        let [stride, .., len] = geometry[r];
        let inside = low_x >= b[0].max(0)
            && low_y >= b[1].max(0)
            && high_x <= b[2].min(limits[r][0])
            && high_y <= b[3].min(limits[r][1])
            && (high_y as usize) * stride + (low_x as usize) + 32 <= len;
        (
            [passes.taps[px], passes.taps[py]],
            [low_x, low_y],
            inside.then(|| (low_y as usize) * stride + (low_x as usize)),
        )
    })
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn run_program_v4(
    planes: &mut [&mut Plane<'_, '_, u8>],
    written: &mut [[u64; 4]],
    geometry: &[Geometry; 2],
    (passes, frame, forward): (&'static Passes, Option<(usize, usize)>, i32),
    cells: &[Cell],
) {
    let (Some(near), Some(far)) = (read_stride_v4(geometry[0]), read_stride_v4(geometry[1])) else {
        return;
    };
    if planes.iter().all(|p| output_stride_v4(p.2).is_none()) {
        return;
    }
    let strides = [near, far];
    let (fw, fh) = frame.unwrap_or((usize::MAX, usize::MAX));
    let limits = geometry.map(|[_, w, rows, _]| [w.min(fw) as i32 - 1, rows.min(fh) as i32 - 1]);
    let avg = avg8_v4(forward);
    for (index, &([row, col], placements)) in cells.iter().enumerate() {
        let windows = cell_windows8_v4(passes, geometry, limits, &placements);
        let [r0, r1] = [0, 1].map(|r| match windows[r].2 {
            Some(base) => Some(reads_in_place_v4(base as u32, strides[r])),
            None => clamped_v4(windows[r].1, &geometry[r], placements[r].1, strides[r]),
        });
        let (Some(r0), Some(r1)) = (r0, r1) else {
            continue;
        };
        let mask = if windows[0].2.is_none() || windows[1].2.is_none() {
            alone8_v4(&placements, frame)
        } else {
            [0; 2]
        };
        for (plane, bits) in planes.iter_mut().zip(written.iter_mut()) {
            let (views, output, out_stride) = &mut **plane;
            let out_stride = *out_stride;
            if output_stride_v4(out_stride).is_none() {
                continue;
            }
            let at = row as usize * out_stride + col as usize;
            let Some(dst) = output
                .get_mut(at..)
                .filter(|dst| 7 * out_stride + 8 <= dst.len())
            else {
                continue;
            };
            let mut a = groups8_v4(views[0].samples(), &r0, windows[0].0[0], windows[0].0[1]);
            let mut b = groups8_v4(views[1].samples(), &r1, windows[1].0[0], windows[1].0[1]);
            if mask != [0; 2] {
                for g in 0..2 {
                    let (x, y) = (a[g], b[g]);
                    a[g] = _mm512_mask_mov_epi16(x, (mask[1] >> (32 * g)) as u32, y);
                    b[g] = _mm512_mask_mov_epi16(y, (mask[0] >> (32 * g)) as u32, x);
                }
            }
            store_average8_v4(a, b, avg, dst, out_stride);
            bits[index / 64 % 4] |= 1 << (index % 64);
        }
    }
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
    let cfg = (&PASSES[filter % NUM_FILTER_TYPES], frame, clip.0);
    if let [Some(u), Some(v)] = planes {
        let g = [u.0[0].geometry(), u.0[1].geometry()];
        if g == [v.0[0].geometry(), v.0[1].geometry()] {
            run_program_v4(&mut [u, v], &mut written, &g, cfg, cells);
            return written;
        }
    }
    for (plane, bits) in planes.iter_mut().zip(&mut written) {
        if let Some(p) = plane {
            let g = [p.0[0].geometry(), p.0[1].geometry()];
            run_program_v4(&mut [p], core::slice::from_mut(bits), &g, cfg, cells);
        }
    }
    written
}
