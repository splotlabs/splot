// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `x86-64-v4` AVX-512 dual-row 8-bit § 7.13.3.19 warped-motion kernels.

use core::arch::x86_64::{
    __m256i, __m512i, _mm_cvtsi32_si128, _mm_cvtsi128_si64, _mm_extract_epi64, _mm_shuffle_epi8,
    _mm256_add_epi32, _mm256_broadcastsi128_si256, _mm256_extract_epi32, _mm256_mullo_epi32,
    _mm256_set1_epi32, _mm256_set1_epi64x, _mm256_setr_epi32, _mm256_srli_epi32, _mm512_add_epi32,
    _mm512_castps_si512, _mm512_castsi256_si512, _mm512_castsi512_ps, _mm512_castsi512_si256,
    _mm512_cvtusepi32_epi8, _mm512_extracti64x4_epi64, _mm512_inserti64x4, _mm512_madd_epi16,
    _mm512_maddubs_epi16, _mm512_mask_mov_epi16, _mm512_max_epi32, _mm512_set1_epi16,
    _mm512_set1_epi32, _mm512_setzero_si512, _mm512_shuffle_epi8, _mm512_shuffle_i64x2,
    _mm512_shuffle_ps, _mm512_sra_epi32, _mm512_srai_epi32, _mm512_srli_epi32,
    _mm512_unpackhi_epi8, _mm512_unpackhi_epi16, _mm512_unpacklo_epi8, _mm512_unpacklo_epi16,
};

use super::eight_bit::avx2::{shared_shear, shuffle};
use super::eight_bit::{EVEN_ODD, NATURAL, RowProjection, Window, key};
use super::{
    INTER_ROUND1_NON_COMPOUND, ProjectedCenter, WARPEDDIFF_PREC_BITS, WarpPredictBlockParams,
};
use crate::PlaneSlice;
use crate::avx512_v4::{
    gather_u64x8, load_u8x16, load_u8x16_at as load_row_u8_v4, load_u8x64, store_i32x8, store_u8x16,
};

const fn dup32(half: [u8; 32]) -> [u8; 64] {
    let mut out = [0u8; 64];
    let mut i = 0;
    while i < 32 {
        out[i] = half[i];
        out[i + 32] = half[i];
        i += 1;
    }
    out
}

const SHUFFLE_A_512: [u8; 64] = dup32(shuffle(0));
const SHUFFLE_B_512: [u8; 64] = dup32(shuffle(2));

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn dual_row_keys(first: u32, col_step: i32, row_step: i32) -> (__m256i, __m256i) {
    let base_r0 = first as i32;
    let base_r1 = first.wrapping_add(row_step as u32) as i32;
    let base = _mm256_setr_epi32(
        base_r0, base_r0, base_r0, base_r0, base_r1, base_r1, base_r1, base_r1,
    );
    let step = _mm256_set1_epi32(col_step);
    let near = _mm256_add_epi32(
        base,
        _mm256_mullo_epi32(step, _mm256_setr_epi32(0, 1, 4, 5, 0, 1, 4, 5)),
    );
    let far = _mm256_add_epi32(
        base,
        _mm256_mullo_epi32(step, _mm256_setr_epi32(2, 3, 6, 7, 2, 3, 6, 7)),
    );
    (near, far)
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn filters_v4<const SHARED: bool>(
    table: &[[u8; 8]; 512],
    keys_near: __m256i,
    keys_far: __m256i,
) -> (__m512i, __m512i) {
    let rows_near = _mm256_srli_epi32::<23>(keys_near);
    let rows_far = _mm256_srli_epi32::<23>(keys_far);
    if SHARED {
        let r0_first = _mm256_extract_epi32::<0>(rows_near);
        let r0_last = _mm256_extract_epi32::<3>(rows_far);
        let r1_first = _mm256_extract_epi32::<4>(rows_near);
        let r1_last = _mm256_extract_epi32::<7>(rows_far);
        if r0_first == r0_last && r1_first == r1_last {
            let w0 = _mm256_set1_epi64x(i64::from_le_bytes(table[r0_first as usize & 511]));
            let w1 = _mm256_set1_epi64x(i64::from_le_bytes(table[r1_first as usize & 511]));
            let w = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(w0), w1);
            return (w, w);
        }
    }
    (
        gather_u64x8(table, rows_near),
        gather_u64x8(table, rows_far),
    )
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn unpack_natural_weights_v4(near: __m512i, far: __m512i) -> [__m512i; 4] {
    let zero = _mm512_setzero_si512();
    let low = _mm512_unpacklo_epi16(near, far);
    let high = _mm512_unpackhi_epi16(near, far);
    let near2 = _mm512_unpacklo_epi16(low, high);
    let far2 = _mm512_unpackhi_epi16(low, high);
    [
        _mm512_unpacklo_epi8(zero, near2),
        _mm512_unpackhi_epi8(zero, near2),
        _mm512_unpacklo_epi8(zero, far2),
        _mm512_unpackhi_epi8(zero, far2),
    ]
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn horizontal_u8_v4<const SHARED: bool>(
    window: &Window<'_>,
    alpha: i32,
    beta: i32,
    sx4: i32,
) -> [__m512i; 7] {
    let shuf_a = load_u8x64(&SHUFFLE_A_512);
    let shuf_b = load_u8x64(&SHUFFLE_B_512);
    let scale = _mm512_set1_epi16(1 << 13);
    let bias = _mm512_set1_epi32(1 << 15);
    let col_step = alpha << (23 - WARPEDDIFF_PREC_BITS);
    let row_step = beta << (23 - WARPEDDIFF_PREC_BITS);
    let step2 = _mm256_set1_epi32(row_step.wrapping_mul(2));
    let first = key(sx4.wrapping_sub(7 * beta).wrapping_sub(4 * alpha));
    let (mut keys_near, mut keys_far) = dual_row_keys(first, col_step, row_step);
    let mut source_at = window.column;
    let even_odd = &**EVEN_ODD;
    let mut pairs = [_mm512_setzero_si512(); 7];
    let mut prev = _mm512_setzero_si512();
    for j in 0..8 {
        let (taps_a, taps_b) = filters_v4::<SHARED>(even_odd, keys_near, keys_far);
        keys_near = _mm256_add_epi32(keys_near, step2);
        keys_far = _mm256_add_epi32(keys_far, step2);
        let s0 = load_row_u8_v4(window.rows, source_at);
        let s1 = if j < 7 {
            load_row_u8_v4(window.rows, source_at + window.stride)
        } else {
            s0
        };
        source_at += 2 * window.stride;
        let src = _mm512_inserti64x4::<1>(
            _mm512_castsi256_si512(_mm256_broadcastsi128_si256(s0)),
            _mm256_broadcastsi128_si256(s1),
        );
        let a = _mm512_maddubs_epi16(_mm512_shuffle_epi8(src, shuf_a), taps_a);
        let b = _mm512_maddubs_epi16(_mm512_shuffle_epi8(src, shuf_b), taps_b);
        let a32 = _mm512_madd_epi16(a, scale);
        let b32 = _mm512_madd_epi16(b, scale);
        let even = _mm512_castps_si512(_mm512_shuffle_ps::<0x88>(
            _mm512_castsi512_ps(a32),
            _mm512_castsi512_ps(b32),
        ));
        let odd = _mm512_castps_si512(_mm512_shuffle_ps::<0xDD>(
            _mm512_castsi512_ps(a32),
            _mm512_castsi512_ps(b32),
        ));
        let cur = _mm512_add_epi32(_mm512_add_epi32(even, odd), bias);
        if j > 0 {
            let next = _mm512_shuffle_i64x2::<0x4E>(prev, cur);
            pairs[j - 1] =
                _mm512_mask_mov_epi16(_mm512_srli_epi32::<16>(prev), 0xAAAA_AAAAu32, next);
        }
        prev = cur;
    }
    pairs
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn vertical_v4<const SHARED: bool>(
    pairs: &[__m512i; 7],
    gamma: i32,
    delta: i32,
    sy4: i32,
    round1: u32,
) -> [__m512i; 4] {
    let col_step = gamma << (23 - WARPEDDIFF_PREC_BITS);
    let row_step = delta << (23 - WARPEDDIFF_PREC_BITS);
    let step2 = _mm256_set1_epi32(row_step.wrapping_mul(2));
    let round = _mm512_set1_epi32(1 << (round1 + 7));
    let first = key(sy4.wrapping_sub(4 * delta).wrapping_sub(4 * gamma));
    let (mut keys_near, mut keys_far) = dual_row_keys(first, col_step, row_step);
    let natural = &**NATURAL;
    let mut out = [_mm512_setzero_si512(); 4];
    for r in 0..4 {
        let (near, far) = filters_v4::<SHARED>(natural, keys_near, keys_far);
        keys_near = _mm256_add_epi32(keys_near, step2);
        keys_far = _mm256_add_epi32(keys_far, step2);
        let w = unpack_natural_weights_v4(near, far);
        let s0 = _mm512_madd_epi16(pairs[r], w[0]);
        let s1 = _mm512_madd_epi16(pairs[r + 1], w[1]);
        let s2 = _mm512_madd_epi16(pairs[r + 2], w[2]);
        let s3 = _mm512_madd_epi16(pairs[r + 3], w[3]);
        out[r] = _mm512_add_epi32(
            round,
            _mm512_add_epi32(_mm512_add_epi32(s0, s1), _mm512_add_epi32(s2, s3)),
        );
    }
    out
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn warp_sums_u8_v4(
    window: &Window<'_>,
    [alpha, beta, gamma, delta]: [i32; 4],
    [sx4, sy4]: [i32; 2],
    round1: u32,
) -> [__m512i; 4] {
    match (shared_shear(alpha), shared_shear(gamma)) {
        (true, true) => vertical_v4::<true>(
            &horizontal_u8_v4::<true>(window, alpha, beta, sx4),
            gamma,
            delta,
            sy4,
            round1,
        ),
        (true, false) => vertical_v4::<false>(
            &horizontal_u8_v4::<true>(window, alpha, beta, sx4),
            gamma,
            delta,
            sy4,
            round1,
        ),
        (false, true) => vertical_v4::<true>(
            &horizontal_u8_v4::<false>(window, alpha, beta, sx4),
            gamma,
            delta,
            sy4,
            round1,
        ),
        (false, false) => vertical_v4::<false>(
            &horizontal_u8_v4::<false>(window, alpha, beta, sx4),
            gamma,
            delta,
            sy4,
            round1,
        ),
    }
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn section_u8_v4(
    window: &Window<'_>,
    shear: [i32; 4],
    phases: [i32; 2],
    round1: u32,
) -> [[i32; 8]; 8] {
    let shift = _mm_cvtsi32_si128(round1 as i32 + 8);
    let rows = warp_sums_u8_v4(window, shear, phases, round1);
    let mut out = [[0i32; 8]; 8];
    for r in 0..4 {
        let shifted = _mm512_sra_epi32(rows[r], shift);
        store_i32x8(&mut out[2 * r], _mm512_castsi512_si256(shifted));
        store_i32x8(&mut out[2 * r + 1], _mm512_extracti64x4_epi64::<1>(shifted));
    }
    out
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn clipped_u8_v4(
    reference: &PlaneSlice<'_, u8>,
    params: &WarpPredictBlockParams,
    projected: &ProjectedCenter,
    shear: [i32; 4],
    phases: [i32; 2],
    round1: u32,
) -> Option<[[i32; 8]; 8]> {
    let width = reference.width();
    if width < 16 {
        return None;
    }
    let limit = (width - 1).min(i32::MAX as usize) as i64;
    let (lo, hi) = (
        i64::from(params.first_x).min(limit),
        i64::from(params.last_x).min(limit),
    );
    let column = i64::from(projected.x4_int) - 7;
    let start = (column.clamp(lo, hi) as usize).min(width - 16);
    let mut idx_arr = [0u8; 16];
    for i in 0..16 {
        idx_arr[i] = ((column + i as i64).clamp(lo, hi) - start as i64) as u8;
    }
    let indices = load_u8x16(&idx_arr);
    let mut samples = [0u8; 15 * 16];
    for i in 0..15 {
        let y = (i64::from(projected.y4_int) + i as i64 - 7)
            .clamp(i64::from(params.first_y), i64::from(params.last_y));
        let src = reference
            .row(y as usize)
            .get(start..)?
            .first_chunk::<16>()?;
        let v = _mm_shuffle_epi8(load_u8x16(src), indices);
        if let Some(dst) = samples[16 * i..].first_chunk_mut::<16>() {
            store_u8x16(dst, v);
        }
    }
    Some(section_u8_v4(
        &Window {
            rows: &samples,
            column: 0,
            stride: 16,
        },
        shear,
        phases,
        round1,
    ))
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn put_row_u8_v4(
    reference: &PlaneSlice<'_, u8>,
    projection: &RowProjection,
    shear: [i32; 4],
    sections: usize,
    stride: usize,
    output: &mut [u8],
) -> u64 {
    const SHIFT: u32 = INTER_ROUND1_NON_COMPOUND + 8;
    let two_tap = shear[0] == 0 && shear[1] == 0;
    let zero = _mm512_setzero_si512();
    let mut written = 0u64;
    for index in 0..sections {
        let Some((window, phases)) = projection.place_window(reference, index, two_tap) else {
            continue;
        };
        let Some(target) = output.get_mut(8 * index..8 * index + 7 * stride + 8) else {
            continue;
        };
        let rows = warp_sums_u8_v4(&window, shear, phases, INTER_ROUND1_NON_COMPOUND);
        for r in 0..4 {
            let clamped = _mm512_max_epi32(_mm512_srai_epi32::<SHIFT>(rows[r]), zero);
            let bytes = _mm512_cvtusepi32_epi8(clamped);
            let line0 = _mm_cvtsi128_si64(bytes);
            let line1 = _mm_extract_epi64::<1>(bytes);
            if let Some(slot) = target
                .get_mut((2 * r) * stride..)
                .and_then(<[u8]>::first_chunk_mut::<8>)
            {
                *slot = line0.to_le_bytes();
            }
            if let Some(slot) = target
                .get_mut((2 * r + 1) * stride..)
                .and_then(<[u8]>::first_chunk_mut::<8>)
            {
                *slot = line1.to_le_bytes();
            }
        }
        written |= 1 << index;
    }
    written
}
