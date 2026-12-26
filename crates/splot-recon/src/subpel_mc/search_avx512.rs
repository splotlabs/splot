// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `x86-64-v4` AVX-512 kernels for § 7.13.3.6 refine-MV bilinear search windows and SAD search.

use core::arch::x86_64::*;

use crate::avx512_v4::{load_u8x16, load_u8x16_at, load_u8x32, store_u8x16, store_u8x32};

use super::search_window::avx2::{PAIRS_16, SHIFTS};

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn search16_v4<const SAD_H: usize, const AREA: usize>(
    [first, second]: [&[u8]; 2],
    allow_center: bool,
) -> (i32, i32) {
    let (Some(first), Some(second)) = (first.first_chunk::<AREA>(), second.first_chunk::<AREA>())
    else {
        return (0, 0);
    };
    let mut best_sad = u32::MAX;
    if allow_center {
        let group = |p: &[u8; AREA], y: usize| {
            let row = |r: usize| {
                if y + r < SAD_H {
                    load_u8x16_at(p, 16 * (2 + y + r))
                } else {
                    _mm_setzero_si128()
                }
            };
            let lo = _mm256_set_m128i(row(2), row(0));
            let hi = _mm256_set_m128i(row(6), row(4));
            let v = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
            _mm512_shuffle_epi8(v, _mm512_broadcast_i64x4(load_u8x32(&SHIFTS[2])))
        };
        let mut sum = _mm512_setzero_si512();
        for y in (0..SAD_H).step_by(8) {
            sum = _mm512_add_epi64(sum, _mm512_sad_epu8(group(first, y), group(second, y)));
        }
        let c = _mm512_reduce_add_epi64(sum) as u32;
        best_sad = c - (c >> 3);
        if best_sad < (24 * SAD_H) as u32 {
            return (0, 0);
        }
    }
    let shifts = splot_core::simd::lanes_from_fn(
        #[inline(always)]
        |k| _mm512_broadcast_i64x4(load_u8x32(&SHIFTS[k])),
    );
    let mut sums = [_mm512_setzero_si512(); 6];
    let pair = |a, b| _mm512_shuffle_i64x2::<0x44>(a, b);
    let [far_left, near_left, _, near_right, far_right] = shifts;
    let left = _mm512_shuffle_i64x2::<0x88>(pair(far_left, near_left), pair(near_right, far_right));
    let right = _mm512_shuffle_i64x2::<0x1b>(left, left);
    let outer_rows = |p: &[u8; AREA], at: usize| {
        let a = load_u8x32(&p[at..].as_chunks().0[0]);
        let b = load_u8x32(&p[at + 48..].as_chunks().0[0]);
        _mm512_inserti64x4::<1>(_mm512_castsi256_si512(a), b)
    };
    for y in 0..SAD_H / 2 {
        let at = 32 * y;
        let forward = outer_rows(first, at);
        let rows = outer_rows(second, at);
        let reverse = _mm512_shuffle_i64x2::<0x1b>(rows, rows);
        let mut sad = |i: usize, a, b, l, r| {
            let one = _mm512_shuffle_epi8(a, l);
            let two = _mm512_shuffle_epi8(b, r);
            sums[i] = _mm512_add_epi32(sums[i], _mm512_sad_epu8(one, two));
        };
        for i in 0..5 {
            sad(i, forward, reverse, shifts[i], shifts[4 - i]);
        }
        let center_row = |p: &[u8; AREA]| _mm512_broadcast_i32x4(load_u8x16_at(p, at + 32));
        sad(5, center_row(first), center_row(second), left, right);
    }
    let ranked_costs = |a, b, raster_indices| {
        let v = _mm512_or_si512(a, _mm512_slli_epi64::<32>(b));
        let v = _mm512_add_epi32(v, _mm512_shuffle_epi32::<0x4e>(v));
        _mm512_or_si512(_mm512_slli_epi32::<5>(v), raster_indices)
    };
    let ranks = _mm512_setr_epi32(0, 1, 0, 1, 5, 6, 5, 6, 15, 16, 15, 16, 20, 21, 20, 21);
    let first_pair = ranked_costs(sums[0], sums[1], ranks);
    let second_pair = ranked_costs(
        sums[2],
        sums[3],
        _mm512_add_epi32(ranks, _mm512_set1_epi32(2)),
    );
    let ids = _mm512_setr_epi32(4, 10, 4, 10, 9, 11, 9, 11, 19, 13, 19, 13, 24, 14, 24, 14);
    let last_pair = ranked_costs(sums[4], sums[5], ids);
    let best = _mm512_reduce_min_epu32(_mm512_min_epu32(
        _mm512_min_epu32(first_pair, second_pair),
        last_pair,
    ));
    if best >> 5 >= best_sad {
        return (0, 0);
    }
    let i = (best & 31) as i32;
    (i % 5 - 2, i / 5 - 2)
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn search_bytes_v4(
    windows: [&[u8]; 2],
    geometry: [usize; 2],
    allow_center: bool,
) -> (i32, i32) {
    match geometry {
        [16, 12] => search16_v4::<12, 256>(windows, allow_center),
        [16, 20] => search16_v4::<20, 384>(windows, allow_center),
        _ => (0, 0),
    }
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn window_u8_v4(
    source: &[u8],
    [origin, stride]: [usize; 2],
    size: [usize; 2],
    phases: [u8; 2],
    output: &mut [u8],
) -> bool {
    let (Some(source), Ok(stride)) = (source.get(origin..), u32::try_from(stride)) else {
        return false;
    };
    match size {
        [16, 16] => window16::<16>(source, stride, phases, output).is_some(),
        [16, 24] => window16::<24>(source, stride, phases, output).is_some(),
        _ => false,
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn window16<const H: usize>(
    source: &[u8],
    stride: u32,
    [x, y]: [u8; 2],
    output: &mut [u8],
) -> Option<()> {
    let stride = stride as usize;
    let src = source.get(..(H - 2) * stride + 16)?;
    let (first, rest) = output
        .get_mut(..(H - 1) * 16)?
        .split_first_chunk_mut::<16>()?;
    let weights = _mm512_set1_epi16((i16::from(x) << 8) | (16 - i16::from(x)));
    let pairs = _mm512_broadcast_i64x4(load_u8x32(&PAIRS_16));
    let horizontal = |v| _mm512_maddubs_epi16(_mm512_shuffle_epi8(v, pairs), weights);
    let mut prev = horizontal(_mm512_broadcast_i32x4(load_u8x16(src.first_chunk()?)));
    let head = _mm512_srli_epi16::<4>(_mm512_add_epi16(prev, _mm512_set1_epi16(8)));
    store_u8x16(first, _mm256_castsi256_si128(_mm512_cvtepi16_epi8(head)));
    let tw = _mm512_set1_epi16(16 - i16::from(y));
    let bw = _mm512_set1_epi16(i16::from(y));
    let load = |i| _mm256_broadcastsi128_si256(load_u8x16_at(src, i * stride));
    let mut two_rows = {
        #[inline(always)]
        |i: usize, dst: &mut [u8; 32]| {
            let a = load(2 * i + 1);
            let b = load(2 * i + 2);
            let bot = horizontal(_mm512_inserti64x4::<1>(_mm512_castsi256_si512(a), b));
            let top = _mm512_shuffle_i64x2::<0x4e>(prev, bot);
            let sum = _mm512_add_epi16(_mm512_mullo_epi16(top, tw), _mm512_mullo_epi16(bot, bw));
            let value = _mm512_srli_epi16::<8>(_mm512_add_epi16(sum, _mm512_set1_epi16(128)));
            store_u8x32(dst, _mm512_cvtepi16_epi8(value));
            prev = bot;
        }
    };
    let chunks = rest.as_chunks_mut::<32>().0;
    for (i, dst) in chunks[..7].iter_mut().enumerate() {
        two_rows(i, dst);
    }
    if H == 24 {
        for (i, dst) in chunks[7..].iter_mut().enumerate() {
            two_rows(i + 7, dst);
        }
    }
    Some(())
}
