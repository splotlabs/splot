// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `x86-64-v4` AVX-512 kernels for § 7.13.3.6 refine-MV bilinear search windows and SAD search.

use core::arch::x86_64::*;

use crate::avx512_v4::{load_u8x16, load_u8x16_at, load_u8x32, store_u8x16, store_u8x32};

use super::search_window::avx2::{PAIRS_16, SHIFTS};

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn fold_sad_u64(v: __m512i) -> u32 {
    _mm512_reduce_add_epi64(v) as u32
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_rows4_16<const SAD_H: usize, const AREA: usize>(
    window: &[u8; AREA],
    dy: i32,
) -> [__m512i; 3] {
    let mut out = [_mm512_setzero_si512(); 3];
    let groups = SAD_H.div_ceil(8);
    for g in 0..groups {
        let base = (2 + dy) as usize + 8 * g;
        let r0 = load_u8x16_at(window, base * 16);
        let r1 = if 8 * g + 2 < SAD_H {
            load_u8x16_at(window, (base + 2) * 16)
        } else {
            _mm_setzero_si128()
        };
        let r2 = if 8 * g + 4 < SAD_H {
            load_u8x16_at(window, (base + 4) * 16)
        } else {
            _mm_setzero_si128()
        };
        let r3 = if 8 * g + 6 < SAD_H {
            load_u8x16_at(window, (base + 6) * 16)
        } else {
            _mm_setzero_si128()
        };
        let lo = _mm256_set_m128i(r1, r0);
        let hi = _mm256_set_m128i(r3, r2);
        out[g] = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
    }
    out
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn sad_rows4_16<const GROUPS: usize>(
    a: &[__m512i; 3],
    b: &[__m512i; 3],
    left: __m512i,
    right: __m512i,
) -> u32 {
    let mut sum = _mm512_setzero_si512();
    for g in 0..GROUPS {
        let s = _mm512_sad_epu8(
            _mm512_shuffle_epi8(a[g], left),
            _mm512_shuffle_epi8(b[g], right),
        );
        sum = _mm512_add_epi64(sum, s);
    }
    fold_sad_u64(sum)
}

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
    let shifts = [
        _mm512_broadcast_i64x4(load_u8x32(&SHIFTS[0])),
        _mm512_broadcast_i64x4(load_u8x32(&SHIFTS[1])),
        _mm512_broadcast_i64x4(load_u8x32(&SHIFTS[2])),
        _mm512_broadcast_i64x4(load_u8x32(&SHIFTS[3])),
        _mm512_broadcast_i64x4(load_u8x32(&SHIFTS[4])),
    ];
    let centre_a = load_rows4_16::<SAD_H, AREA>(first, 0);
    let centre_b = load_rows4_16::<SAD_H, AREA>(second, 0);
    let mut best_sad = u32::MAX;
    let mut best = (0, 0);
    if allow_center {
        let c = if SAD_H == 12 {
            sad_rows4_16::<2>(&centre_a, &centre_b, shifts[2], shifts[2])
        } else {
            sad_rows4_16::<3>(&centre_a, &centre_b, shifts[2], shifts[2])
        };
        best_sad = c - (c >> 3);
        if best_sad < (24 * SAD_H) as u32 {
            return (0, 0);
        }
    }
    for dy in -2..=2i32 {
        let (a, b) = if dy == 0 {
            (centre_a, centre_b)
        } else {
            (
                load_rows4_16::<SAD_H, AREA>(first, dy),
                load_rows4_16::<SAD_H, AREA>(second, -dy),
            )
        };
        for dx in -2..=2i32 {
            if dy == 0 && dx == 0 {
                continue;
            }
            let left = shifts[(2 + dx) as usize];
            let right = shifts[(2 - dx) as usize];
            let s = if SAD_H == 12 {
                sad_rows4_16::<2>(&a, &b, left, right)
            } else {
                sad_rows4_16::<3>(&a, &b, left, right)
            };
            if s < best_sad {
                best_sad = s;
                best = (dx, dy);
            }
        }
    }
    best
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn search_bytes_v4(
    windows: [&[u8]; 2],
    geometry: [usize; 2],
    allow_center: bool,
) -> (i32, i32) {
    match geometry {
        [16, 12] => search16_v4::<12, 256>(windows, allow_center),
        [16, _] => search16_v4::<20, 384>(windows, allow_center),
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
