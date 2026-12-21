// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `x86-64-v4` AVX-512 4-row 8x8 unit and dual-row 16-wide tile optical-flow kernels.

use core::arch::x86_64::{
    __m128i, __m512i, _mm_add_epi32, _mm_cvtsi32_si128, _mm_cvtsi128_si32, _mm_set1_epi64x,
    _mm_shuffle_epi32, _mm256_add_epi32, _mm256_castsi256_si128, _mm256_extracti128_si256,
    _mm256_setr_epi64x, _mm512_abs_epi16, _mm512_add_epi16, _mm512_add_epi32, _mm512_alignr_epi8,
    _mm512_alignr_epi32, _mm512_broadcast_i64x4, _mm512_castsi128_si512, _mm512_castsi256_si512,
    _mm512_castsi512_si256, _mm512_cmpgt_epi16_mask, _mm512_cvtepu8_epi16,
    _mm512_extracti64x4_epi64, _mm512_inserti32x4, _mm512_inserti64x4, _mm512_madd_epi16,
    _mm512_mask_srli_epi16, _mm512_mask_sub_epi16, _mm512_max_epi16, _mm512_min_epi16,
    _mm512_min_epu16, _mm512_mullo_epi16, _mm512_permutexvar_epi16, _mm512_set1_epi16,
    _mm512_setzero_si512, _mm512_shuffle_epi8, _mm512_shuffle_i64x2, _mm512_sra_epi16,
    _mm512_srai_epi16, _mm512_srli_epi16, _mm512_sub_epi16,
};

use super::OptflowSums;
use crate::BitDepth;
use crate::avx512_v4::{load_i16x32, load_u8x16, load_u8x64, load_u16x8, load_u16x16};

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn reduce_distances_v4(distances: [i32; 2]) -> [i32; 2] {
    let a = distances[0].unsigned_abs();
    let b = distances[1].unsigned_abs();
    let (m0, m1) = match a.cmp(&b) {
        core::cmp::Ordering::Equal => (1, 1),
        core::cmp::Ordering::Greater => (2, 1),
        core::cmp::Ordering::Less => (1, 2),
    };
    [
        if distances[0] < 0 { -m0 } else { m0 },
        if distances[1] < 0 { -m1 } else { m1 },
    ]
}

const REVERSE_64: [u8; 64] = {
    let mut out = [0u8; 64];
    let mut byte = 0;
    while byte < 64 {
        out[byte] = (14 - (byte % 16) / 2 * 2 + byte % 2) as u8;
        byte += 1;
    }
    out
};

const fn perm_shift_16(delta: isize) -> [i16; 32] {
    let mut out = [0i16; 32];
    let mut c = 0usize;
    while c < 16 {
        let v = c as isize + delta;
        let clamped = if v < 0 {
            0
        } else if v > 15 {
            15
        } else {
            v
        } as i16;
        out[c] = clamped;
        out[16 + c] = 16 + clamped;
        c += 1;
    }
    out
}

const NEXT_16: [i16; 32] = perm_shift_16(1);
const NEXT2_16: [i16; 32] = perm_shift_16(2);
const PREV_16: [i16; 32] = perm_shift_16(-1);
const PREV2_16: [i16; 32] = perm_shift_16(-2);

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn reduce_sum_i32x16(v: __m512i) -> i32 {
    let s256 = _mm256_add_epi32(_mm512_castsi512_si256(v), _mm512_extracti64x4_epi64::<1>(v));
    let s128 = _mm_add_epi32(
        _mm256_castsi256_si128(s256),
        _mm256_extracti128_si256::<1>(s256),
    );
    let s64 = _mm_add_epi32(s128, _mm_shuffle_epi32::<0x4E>(s128));
    let s32 = _mm_add_epi32(s64, _mm_shuffle_epi32::<0xB1>(s64));
    _mm_cvtsi128_si32(s32)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn weighted_difference_v4(
    left: __m512i,
    right: __m512i,
    distances: [i32; 2],
    downshift: u32,
) -> (__m512i, __m512i) {
    let near = _mm512_set1_epi16(distances[0] as i16);
    let far = _mm512_set1_epi16(distances[1] as i16);
    let w = _mm512_sub_epi16(
        _mm512_mullo_epi16(left, near),
        _mm512_mullo_epi16(right, far),
    );
    let d = _mm512_sub_epi16(left, right);
    if downshift == 0 {
        return (w, d);
    }
    let half = _mm512_set1_epi16(1i16 << (downshift - 1));
    let shift = _mm_cvtsi32_si128(downshift as i32);
    let wr = _mm512_sra_epi16(
        _mm512_add_epi16(_mm512_add_epi16(w, half), _mm512_srai_epi16::<15>(w)),
        shift,
    );
    let dr = _mm512_sra_epi16(
        _mm512_add_epi16(_mm512_add_epi16(d, half), _mm512_srai_epi16::<15>(d)),
        shift,
    );
    (wr, dr)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn gradient_v4(
    near0: __m512i,
    near1: __m512i,
    far0: __m512i,
    far1: __m512i,
    edge_mask: u32,
) -> __m512i {
    let near = _mm512_mullo_epi16(_mm512_sub_epi16(near0, near1), _mm512_set1_epi16(42));
    let far = _mm512_mullo_epi16(_mm512_sub_epi16(far0, far1), _mm512_set1_epi16(5));
    let mag = _mm512_sub_epi16(_mm512_max_epi16(near, far), _mm512_min_epi16(near, far));
    let inner = _mm512_srli_epi16::<7>(_mm512_add_epi16(mag, _mm512_set1_epi16(64)));
    let rounded = if edge_mask == 0 {
        inner
    } else {
        _mm512_mask_srli_epi16::<6>(
            inner,
            edge_mask,
            _mm512_add_epi16(mag, _mm512_set1_epi16(32)),
        )
    };
    let neg = _mm512_cmpgt_epi16_mask(far, near);
    _mm512_mask_sub_epi16(rounded, neg, _mm512_setzero_si512(), rounded)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn horiz_grad_4rows_v4(rows: __m512i, rev_idx: __m512i) -> __m512i {
    let rev = _mm512_shuffle_epi8(rows, rev_idx);
    let next = _mm512_alignr_epi8::<2>(rev, rows);
    let next2 = _mm512_alignr_epi8::<2>(rev, next);
    let prev = _mm512_alignr_epi8::<14>(rows, rev);
    let prev2 = _mm512_alignr_epi8::<14>(prev, rev);
    gradient_v4(next, prev, next2, prev2, 0x8181_8181u32)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn sums_8x8_halves_v4(
    w_top: __m512i,
    w_bot: __m512i,
    d_top: __m512i,
    d_bot: __m512i,
) -> [[__m512i; 5]; 2] {
    let rev_idx = load_u8x64(&REVERSE_64);
    let u_top = horiz_grad_4rows_v4(w_top, rev_idx);
    let u_bot = horiz_grad_4rows_v4(w_bot, rev_idx);
    let top_next = _mm512_alignr_epi32::<4>(w_bot, w_top);
    let mid_shift = _mm512_alignr_epi32::<8>(w_bot, w_top);
    let top_prev = _mm512_shuffle_i64x2::<0x90>(w_top, w_top);
    let top_prev2 = _mm512_shuffle_i64x2::<0x40>(w_top, w_top);
    let v_top = gradient_v4(top_next, top_prev, mid_shift, top_prev2, 0x0000_00FFu32);
    let bot_prev = _mm512_alignr_epi32::<12>(w_bot, w_top);
    let bot_next = _mm512_shuffle_i64x2::<0xF9>(w_bot, w_bot);
    let bot_next2 = _mm512_shuffle_i64x2::<0xFE>(w_bot, w_bot);
    let v_bot = gradient_v4(bot_next, bot_prev, bot_next2, mid_shift, 0xFF00_0000u32);
    [
        [
            _mm512_madd_epi16(u_top, u_top),
            _mm512_madd_epi16(v_top, v_top),
            _mm512_madd_epi16(u_top, v_top),
            _mm512_madd_epi16(u_top, d_top),
            _mm512_madd_epi16(v_top, d_top),
        ],
        [
            _mm512_madd_epi16(u_bot, u_bot),
            _mm512_madd_epi16(v_bot, v_bot),
            _mm512_madd_epi16(u_bot, v_bot),
            _mm512_madd_epi16(u_bot, d_bot),
            _mm512_madd_epi16(v_bot, d_bot),
        ],
    ]
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_8x8_u8_zmm(samples: &[u8], stride: usize) -> Option<__m512i> {
    if samples.len() < 7 * stride + 8 {
        return None;
    }
    let mut r = [0i64; 8];
    for row in 0..8 {
        let slot = samples[row * stride..].first_chunk::<8>()?;
        r[row] = i64::from_le_bytes(*slot);
    }
    let lo = _mm256_setr_epi64x(r[0], r[1], r[2], r[3]);
    let hi = _mm256_setr_epi64x(r[4], r[5], r[6], r[7]);
    Some(_mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn pack4_128(r0: __m128i, r1: __m128i, r2: __m128i, r3: __m128i) -> __m512i {
    let z = _mm512_inserti32x4::<1>(_mm512_castsi128_si512(r0), r1);
    let z = _mm512_inserti32x4::<2>(z, r2);
    _mm512_inserti32x4::<3>(z, r3)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_8x8_u16_pair_zmm(samples: &[u16], stride: usize) -> Option<(__m512i, __m512i)> {
    if samples.len() < 7 * stride + 8 {
        return None;
    }
    let mut lanes = [_mm_set1_epi64x(0); 8];
    for row in 0..8 {
        let slot = samples[row * stride..].first_chunk::<8>()?;
        lanes[row] = load_u16x8(slot);
    }
    Some((
        pack4_128(lanes[0], lanes[1], lanes[2], lanes[3]),
        pack4_128(lanes[4], lanes[5], lanes[6], lanes[7]),
    ))
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn optflow_unit_8x8_u16_v4(
    first: (&[u16], usize),
    second: (&[u16], usize),
    bit_depth: BitDepth,
    distances: [i32; 2],
    threshold: u32,
    sums: &mut OptflowSums,
    lane: usize,
) -> bool {
    let (Some((a_top, a_bot)), Some((b_top, b_bot))) = (
        load_8x8_u16_pair_zmm(first.0, first.1),
        load_8x8_u16_pair_zmm(second.0, second.1),
    ) else {
        return false;
    };
    let downshift = u32::from(bit_depth.bits().saturating_sub(8));
    let diff_sum = _mm512_add_epi16(
        _mm512_abs_epi16(_mm512_sub_epi16(a_top, b_top)),
        _mm512_abs_epi16(_mm512_sub_epi16(a_bot, b_bot)),
    );
    let sad = reduce_sum_i32x16(_mm512_madd_epi16(diff_sum, _mm512_set1_epi16(1))) as u32;
    if (sad >> downshift) < threshold {
        return false;
    }
    let mut unit = [0i32; 5];
    if sad != 0 && !distances.contains(&0) {
        let dist = reduce_distances_v4(distances);
        let (w_top, d_top) = weighted_difference_v4(a_top, b_top, dist, downshift);
        let (w_bot, d_bot) = weighted_difference_v4(a_bot, b_bot, dist, downshift);
        let [top_s, bot_s] = sums_8x8_halves_v4(w_top, w_bot, d_top, d_bot);
        for s in 0..5 {
            unit[s] =
                reduce_sum_i32x16(_mm512_add_epi32(top_s[s], bot_s[s])) + i32::from(s < 2) * 64;
        }
    }
    let slot = lane % 8;
    for s in 0..5 {
        sums[s][slot] = unit[s];
    }
    true
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn tile_8x8_finish_v4(
    w_top: __m512i,
    w_bot: __m512i,
    d_top: __m512i,
    d_bot: __m512i,
    quarters: bool,
) -> OptflowSums {
    let [top_s, bot_s] = sums_8x8_halves_v4(w_top, w_bot, d_top, d_bot);
    if !quarters {
        let mut out = [[0i32; 8]; 5];
        for s in 0..5 {
            let v = reduce_sum_i32x16(_mm512_add_epi32(top_s[s], bot_s[s])) + i32::from(s < 2) * 64;
            out[s] = [v; 8];
        }
        return out;
    }
    let mut units = [[16; 8], [16; 8], [0; 8], [0; 8], [0; 8]];
    let halves = [top_s, bot_s];
    for half in 0..2 {
        for s in 0..5 {
            let v = halves[half][s];
            let s256 =
                _mm256_add_epi32(_mm512_castsi512_si256(v), _mm512_extracti64x4_epi64::<1>(v));
            let s128 = _mm_add_epi32(
                _mm256_castsi256_si128(s256),
                _mm256_extracti128_si256::<1>(s256),
            );
            let mut lanes = [0i32; 4];
            crate::avx512_v4::store_i32x4(&mut lanes, s128);
            units[s][2 * half] += lanes[0] + lanes[1];
            units[s][2 * half + 1] += lanes[2] + lanes[3];
        }
    }
    units
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn sum4_i32(v: __m128i) -> i32 {
    let s64 = _mm_add_epi32(v, _mm_shuffle_epi32::<0x4E>(v));
    _mm_cvtsi128_si32(_mm_add_epi32(s64, _mm_shuffle_epi32::<0xB1>(s64)))
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn reduce_left_right_16(acc: __m512i) -> [i32; 2] {
    let s256 = _mm256_add_epi32(
        _mm512_castsi512_si256(acc),
        _mm512_extracti64x4_epi64::<1>(acc),
    );
    [
        sum4_i32(_mm256_castsi256_si128(s256)),
        sum4_i32(_mm256_extracti128_si256::<1>(s256)),
    ]
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn tile_16_sums_v4<const H_PAIRS: usize>(
    w_pairs: &[__m512i; 8],
    d_pairs: &[__m512i; 8],
) -> OptflowSums {
    let next_idx = load_i16x32(&NEXT_16);
    let next2_idx = load_i16x32(&NEXT2_16);
    let prev_idx = load_i16x32(&PREV_16);
    let prev2_idx = load_i16x32(&PREV2_16);
    let mut units = [[64; 8], [64; 8], [0; 8], [0; 8], [0; 8]];
    let num_halves = H_PAIRS / 4;
    for half in 0..num_halves {
        let mut sums = [_mm512_setzero_si512(); 5];
        for p in 0..4 {
            let k = half * 4 + p;
            let cur = w_pairs[k];
            let u = gradient_v4(
                _mm512_permutexvar_epi16(next_idx, cur),
                _mm512_permutexvar_epi16(prev_idx, cur),
                _mm512_permutexvar_epi16(next2_idx, cur),
                _mm512_permutexvar_epi16(prev2_idx, cur),
                0x8001_8001u32,
            );
            let (v_next, v_next2) = if k + 1 < H_PAIRS {
                (
                    _mm512_shuffle_i64x2::<0x4E>(cur, w_pairs[k + 1]),
                    w_pairs[k + 1],
                )
            } else {
                let last_row = _mm512_broadcast_i64x4(_mm512_extracti64x4_epi64::<1>(cur));
                (last_row, last_row)
            };
            let (v_prev, v_prev2) = if k > 0 {
                (
                    _mm512_shuffle_i64x2::<0x4E>(w_pairs[k - 1], cur),
                    w_pairs[k - 1],
                )
            } else {
                let first_row = _mm512_broadcast_i64x4(_mm512_castsi512_si256(cur));
                (first_row, first_row)
            };
            let v_mask = if k == 0 {
                0x0000_FFFFu32
            } else if k + 1 == H_PAIRS {
                0xFFFF_0000u32
            } else {
                0u32
            };
            let v = gradient_v4(v_next, v_prev, v_next2, v_prev2, v_mask);
            let w = d_pairs[k];
            sums[0] = _mm512_add_epi32(sums[0], _mm512_madd_epi16(u, u));
            sums[1] = _mm512_add_epi32(sums[1], _mm512_madd_epi16(v, v));
            sums[2] = _mm512_add_epi32(sums[2], _mm512_madd_epi16(u, v));
            sums[3] = _mm512_add_epi32(sums[3], _mm512_madd_epi16(u, w));
            sums[4] = _mm512_add_epi32(sums[4], _mm512_madd_epi16(v, w));
        }
        for s in 0..5 {
            let [left, right] = reduce_left_right_16(sums[s]);
            units[s][half * 2] += left;
            units[s][half * 2 + 1] += right;
        }
    }
    units
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_pair_16_u8(pred: &[u8], at0: usize, at1: usize) -> __m512i {
    let last = pred.len().saturating_sub(16);
    let r0 = match pred
        .get(at0.min(last)..)
        .and_then(<[u8]>::first_chunk::<16>)
    {
        Some(c) => load_u8x16(c),
        None => _mm_set1_epi64x(0),
    };
    let r1 = match pred
        .get(at1.min(last)..)
        .and_then(<[u8]>::first_chunk::<16>)
    {
        Some(c) => load_u8x16(c),
        None => _mm_set1_epi64x(0),
    };
    let packed = _mm512_castsi512_si256(_mm512_inserti32x4::<1>(_mm512_castsi128_si512(r0), r1));
    _mm512_cvtepu8_epi16(packed)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_pair_16_u16(pred: &[u16], at0: usize, at1: usize, max_v: __m512i) -> __m512i {
    let last = pred.len().saturating_sub(16);
    let r0 = match pred
        .get(at0.min(last)..)
        .and_then(<[u16]>::first_chunk::<16>)
    {
        Some(c) => load_u16x16(c),
        None => _mm256_setr_epi64x(0, 0, 0, 0),
    };
    let r1 = match pred
        .get(at1.min(last)..)
        .and_then(<[u16]>::first_chunk::<16>)
    {
        Some(c) => load_u16x16(c),
        None => _mm256_setr_epi64x(0, 0, 0, 0),
    };
    _mm512_min_epu16(
        _mm512_inserti64x4::<1>(_mm512_castsi256_si512(r0), r1),
        max_v,
    )
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn optflow_tile_u8_v4(
    preds: [&[u8]; 2],
    starts: [usize; 2],
    stride: usize,
    size: [usize; 2],
    distances: [i32; 2],
    downshift: u32,
    quarters: bool,
) -> OptflowSums {
    if size == [8, 8] {
        let a64 = load_8x8_u8_zmm(&preds[0][starts[0]..], stride).unwrap_or(_mm512_setzero_si512());
        let b64 = load_8x8_u8_zmm(&preds[1][starts[1]..], stride).unwrap_or(_mm512_setzero_si512());
        let a_top = _mm512_cvtepu8_epi16(_mm512_castsi512_si256(a64));
        let a_bot = _mm512_cvtepu8_epi16(_mm512_extracti64x4_epi64::<1>(a64));
        let b_top = _mm512_cvtepu8_epi16(_mm512_castsi512_si256(b64));
        let b_bot = _mm512_cvtepu8_epi16(_mm512_extracti64x4_epi64::<1>(b64));
        let (w_top, d_top) = weighted_difference_v4(a_top, b_top, distances, downshift);
        let (w_bot, d_bot) = weighted_difference_v4(a_bot, b_bot, distances, downshift);
        return tile_8x8_finish_v4(w_top, w_bot, d_top, d_bot, quarters);
    }
    let pairs = size[1] / 2;
    let mut w_pairs = [_mm512_setzero_si512(); 8];
    let mut d_pairs = [_mm512_setzero_si512(); 8];
    for k in 0..pairs {
        let off0 = (2 * k) * stride;
        let off1 = off0 + stride;
        let a = load_pair_16_u8(preds[0], starts[0] + off0, starts[0] + off1);
        let b = load_pair_16_u8(preds[1], starts[1] + off0, starts[1] + off1);
        let (w, d) = weighted_difference_v4(a, b, distances, downshift);
        w_pairs[k] = w;
        d_pairs[k] = d;
    }
    if pairs == 8 {
        tile_16_sums_v4::<8>(&w_pairs, &d_pairs)
    } else {
        tile_16_sums_v4::<4>(&w_pairs, &d_pairs)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "flat AVX-512 kernel entry parameters"
)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn optflow_tile_u16_v4(
    preds: [&[u16]; 2],
    starts: [usize; 2],
    stride: usize,
    size: [usize; 2],
    distances: [i32; 2],
    downshift: u32,
    max: u16,
    quarters: bool,
) -> OptflowSums {
    let max_v = _mm512_set1_epi16(max as i16);
    if size == [8, 8] {
        let (a_top, a_bot) = load_8x8_u16_pair_zmm(&preds[0][starts[0]..], stride)
            .unwrap_or((_mm512_setzero_si512(), _mm512_setzero_si512()));
        let (b_top, b_bot) = load_8x8_u16_pair_zmm(&preds[1][starts[1]..], stride)
            .unwrap_or((_mm512_setzero_si512(), _mm512_setzero_si512()));
        let (w_top, d_top) = weighted_difference_v4(
            _mm512_min_epu16(a_top, max_v),
            _mm512_min_epu16(b_top, max_v),
            distances,
            downshift,
        );
        let (w_bot, d_bot) = weighted_difference_v4(
            _mm512_min_epu16(a_bot, max_v),
            _mm512_min_epu16(b_bot, max_v),
            distances,
            downshift,
        );
        return tile_8x8_finish_v4(w_top, w_bot, d_top, d_bot, quarters);
    }
    let pairs = size[1] / 2;
    let mut w_pairs = [_mm512_setzero_si512(); 8];
    let mut d_pairs = [_mm512_setzero_si512(); 8];
    for k in 0..pairs {
        let off0 = (2 * k) * stride;
        let off1 = off0 + stride;
        let a = load_pair_16_u16(preds[0], starts[0] + off0, starts[0] + off1, max_v);
        let b = load_pair_16_u16(preds[1], starts[1] + off0, starts[1] + off1, max_v);
        let (w, d) = weighted_difference_v4(a, b, distances, downshift);
        w_pairs[k] = w;
        d_pairs[k] = d;
    }
    if pairs == 8 {
        tile_16_sums_v4::<8>(&w_pairs, &d_pairs)
    } else {
        tile_16_sums_v4::<4>(&w_pairs, &d_pairs)
    }
}
