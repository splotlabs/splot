// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `x86-64-v4` AVX-512 kernels for § 7.13.3.6 refine-MV bilinear search windows and SAD search.

use core::arch::x86_64::*;

use crate::avx512_v4::{load_u8x16, load_u8x32, store_u8x16, store_u8x32};

const fn pairs_table(first: usize, base: usize, m: usize) -> [u8; 32] {
    let mut out = [0u8; 32];
    let mut lane = 0;
    while lane < 16 {
        let column = first + lane;
        let left = if column == 0 { 0 } else { column - 1 };
        let left = if left > m - 1 { m - 1 } else { left };
        let right = if column > m - 1 { m - 1 } else { column };
        out[2 * lane] = (left - base) as u8;
        out[2 * lane + 1] = (right - base) as u8;
        lane += 1;
    }
    out
}

const PAIRS_16: [u8; 32] = pairs_table(0, 0, 15);

const SHIFTS_16: [[u8; 32]; 5] = {
    let mut out = [[0x80; 32]; 5];
    let mut s = 0;
    while s < 5 {
        let mut lane = 0;
        while lane < 32 {
            if lane % 16 < 12 {
                out[s][lane] = (s + lane % 16) as u8;
            }
            lane += 1;
        }
        s += 1;
    }
    out
};

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_u8x16_at(src: &[u8], at: usize) -> __m128i {
    match src.get(at..).and_then(<[u8]>::first_chunk::<16>) {
        Some(c) => load_u8x16(c),
        None => _mm_setzero_si128(),
    }
}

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
        _mm512_broadcast_i64x4(load_u8x32(&SHIFTS_16[0])),
        _mm512_broadcast_i64x4(load_u8x32(&SHIFTS_16[1])),
        _mm512_broadcast_i64x4(load_u8x32(&SHIFTS_16[2])),
        _mm512_broadcast_i64x4(load_u8x32(&SHIFTS_16[3])),
        _mm512_broadcast_i64x4(load_u8x32(&SHIFTS_16[4])),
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
    [w, h]: [usize; 2],
    [h_phase, v_phase]: [u8; 2],
    output: &mut [u8],
) -> bool {
    if w != 16 {
        return false;
    }
    let out_rows = h - 1;
    let Some(src) = source.get(origin..origin + (h - 2) * stride + 16) else {
        return false;
    };
    if output.len() < out_rows * 16 {
        return false;
    }
    let tw = _mm512_set1_epi16(16 - i16::from(v_phase));
    let bw = _mm512_set1_epi16(i16::from(v_phase));
    let bias = _mm512_set1_epi16(128);
    let Some(r0_bytes) = src.first_chunk::<16>() else {
        return false;
    };
    let h_w256 = _mm256_set1_epi16((i16::from(h_phase) << 8) | (16 - i16::from(h_phase)));
    let pairs256 = load_u8x32(&PAIRS_16);
    let mut prev = _mm256_maddubs_epi16(
        _mm256_shuffle_epi8(_mm256_broadcastsi128_si256(load_u8x16(r0_bytes)), pairs256),
        h_w256,
    );
    let mut row = 0;
    while row + 1 < out_rows {
        let (r_a, r_b) = (row, row + 1);
        let b_a = if r_a == 0 {
            prev
        } else {
            let Some(bytes) = src.get(r_a * stride..).and_then(<[u8]>::first_chunk::<16>) else {
                return false;
            };
            _mm256_maddubs_epi16(
                _mm256_shuffle_epi8(_mm256_broadcastsi128_si256(load_u8x16(bytes)), pairs256),
                h_w256,
            )
        };
        let Some(bytes_b) = src.get(r_b * stride..).and_then(<[u8]>::first_chunk::<16>) else {
            return false;
        };
        let b_b = _mm256_maddubs_epi16(
            _mm256_shuffle_epi8(_mm256_broadcastsi128_si256(load_u8x16(bytes_b)), pairs256),
            h_w256,
        );
        let top = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(prev), b_a);
        let bot = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(b_a), b_b);
        let sum = _mm512_add_epi16(_mm512_mullo_epi16(top, tw), _mm512_mullo_epi16(bot, bw));
        let packed = _mm512_cvtepi16_epi8(_mm512_srli_epi16::<8>(_mm512_add_epi16(sum, bias)));
        if let Some(slot) = output
            .get_mut(row * 16..)
            .and_then(<[u8]>::first_chunk_mut::<32>)
        {
            store_u8x32(slot, packed);
        }
        prev = b_b;
        row += 2;
    }
    if row < out_rows {
        let Some(bytes) = src.get(row * stride..).and_then(<[u8]>::first_chunk::<16>) else {
            return false;
        };
        let b_last = _mm256_maddubs_epi16(
            _mm256_shuffle_epi8(_mm256_broadcastsi128_si256(load_u8x16(bytes)), pairs256),
            h_w256,
        );
        let top = _mm512_castsi256_si512(prev);
        let bot = _mm512_castsi256_si512(b_last);
        let sum = _mm512_add_epi16(_mm512_mullo_epi16(top, tw), _mm512_mullo_epi16(bot, bw));
        let packed = _mm512_cvtepi16_epi8(_mm512_srli_epi16::<8>(_mm512_add_epi16(sum, bias)));
        if let Some(slot) = output
            .get_mut(row * 16..)
            .and_then(<[u8]>::first_chunk_mut::<16>)
        {
            store_u8x16(slot, _mm256_castsi256_si128(packed));
        }
    }
    true
}
