// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `x86-64-v4` AVX-512 directional intra 8-bit wide line and 16x16 transpose kernels.

use core::arch::x86_64::{
    __m128i, __m256i, __m512i, _mm_set1_epi16, _mm256_adds_epi16, _mm256_maddubs_epi16,
    _mm256_mulhrs_epi16, _mm256_packus_epi16, _mm256_set1_epi16, _mm256_unpackhi_epi8,
    _mm256_unpacklo_epi8, _mm512_adds_epi16, _mm512_castsi128_si512, _mm512_castsi256_si512,
    _mm512_castsi512_si128, _mm512_castsi512_si256, _mm512_extracti32x4_epi32,
    _mm512_extracti64x4_epi64, _mm512_inserti32x4, _mm512_inserti64x4, _mm512_maddubs_epi16,
    _mm512_mulhrs_epi16, _mm512_packus_epi16, _mm512_permutexvar_epi32, _mm512_set1_epi16,
    _mm512_setzero_si512, _mm512_shuffle_i64x2, _mm512_unpackhi_epi8, _mm512_unpackhi_epi16,
    _mm512_unpackhi_epi32, _mm512_unpackhi_epi64, _mm512_unpacklo_epi8, _mm512_unpacklo_epi16,
    _mm512_unpacklo_epi32, _mm512_unpacklo_epi64,
};

use super::{LineFilter, PADDED_LEN, TAPS, pack_avx2_taps};
use crate::avx512_v4::{
    load_i32x16, load_u8x16, load_u8x32, load_u8x64, load_u16x16, store_u8x16, store_u8x32,
    store_u8x64, store_u16x16,
};

const TRANSPOSE_U8_PERM: [i32; 16] = [0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15];

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn filter_u8x64_v4(
    x0: __m512i,
    x1: __m512i,
    x2: __m512i,
    x3: __m512i,
    t01: __m512i,
    t23: __m512i,
) -> __m512i {
    let round = _mm512_set1_epi16(256);
    let low = _mm512_adds_epi16(
        _mm512_maddubs_epi16(_mm512_unpacklo_epi8(x0, x1), t01),
        _mm512_maddubs_epi16(_mm512_unpacklo_epi8(x2, x3), t23),
    );
    let high = _mm512_adds_epi16(
        _mm512_maddubs_epi16(_mm512_unpackhi_epi8(x0, x1), t01),
        _mm512_maddubs_epi16(_mm512_unpackhi_epi8(x2, x3), t23),
    );
    _mm512_packus_epi16(
        _mm512_mulhrs_epi16(low, round),
        _mm512_mulhrs_epi16(high, round),
    )
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn filter_u8x32_in_v4(window: &[u8], pair01: i16, pair23: i16) -> __m256i {
    let t01 = _mm256_set1_epi16(pair01);
    let t23 = _mm256_set1_epi16(pair23);
    let round = _mm256_set1_epi16(256);
    let x0 = load_u8x32_at(window, 0);
    let x1 = load_u8x32_at(window, 1);
    let x2 = load_u8x32_at(window, 2);
    let x3 = load_u8x32_at(window, 3);
    let low = _mm256_adds_epi16(
        _mm256_maddubs_epi16(_mm256_unpacklo_epi8(x0, x1), t01),
        _mm256_maddubs_epi16(_mm256_unpacklo_epi8(x2, x3), t23),
    );
    let high = _mm256_adds_epi16(
        _mm256_maddubs_epi16(_mm256_unpackhi_epi8(x0, x1), t01),
        _mm256_maddubs_epi16(_mm256_unpackhi_epi8(x2, x3), t23),
    );
    _mm256_packus_epi16(
        _mm256_mulhrs_epi16(low, round),
        _mm256_mulhrs_epi16(high, round),
    )
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_u8x64_at(samples: &[u8], at: usize) -> __m512i {
    match samples.get(at..).and_then(<[u8]>::first_chunk::<64>) {
        Some(chunk) => load_u8x64(chunk),
        None => _mm512_setzero_si512(),
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_u8x32_at(samples: &[u8], at: usize) -> __m256i {
    match samples.get(at..).and_then(<[u8]>::first_chunk::<32>) {
        Some(chunk) => load_u8x32(chunk),
        None => _mm256_set1_epi16(0),
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_u8x16_at(samples: &[u8], at: usize) -> __m128i {
    match samples.get(at..).and_then(<[u8]>::first_chunk::<16>) {
        Some(chunk) => load_u8x16(chunk),
        None => _mm_set1_epi16(0),
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_u16x16_at(samples: &[u16], at: usize) -> __m256i {
    match samples.get(at..).and_then(<[u16]>::first_chunk::<16>) {
        Some(chunk) => load_u16x16(chunk),
        None => _mm256_set1_epi16(0),
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn pack_four_128(r0: __m128i, r1: __m128i, r2: __m128i, r3: __m128i) -> __m512i {
    let z = _mm512_inserti32x4::<1>(_mm512_castsi128_si512(r0), r1);
    let z = _mm512_inserti32x4::<2>(z, r2);
    _mm512_inserti32x4::<3>(z, r3)
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn full_line_u8_v4(window: &[u8], taps: [i8; 4], out: &mut [u8]) {
    let [pair01, pair23] = pack_avx2_taps(taps);
    let t01 = _mm512_set1_epi16(pair01);
    let t23 = _mm512_set1_epi16(pair23);
    let len = out.len();
    if len < 64 {
        if len >= 32 {
            let tail = len - 32;
            let x0 = _mm512_inserti64x4::<1>(
                _mm512_castsi256_si512(load_u8x32_at(window, 0)),
                load_u8x32_at(window, tail),
            );
            let x1 = _mm512_inserti64x4::<1>(
                _mm512_castsi256_si512(load_u8x32_at(window, 1)),
                load_u8x32_at(window, tail + 1),
            );
            let x2 = _mm512_inserti64x4::<1>(
                _mm512_castsi256_si512(load_u8x32_at(window, 2)),
                load_u8x32_at(window, tail + 2),
            );
            let x3 = _mm512_inserti64x4::<1>(
                _mm512_castsi256_si512(load_u8x32_at(window, 3)),
                load_u8x32_at(window, tail + 3),
            );
            let res = filter_u8x64_v4(x0, x1, x2, x3, t01, t23);
            if let Some(head) = out.first_chunk_mut::<32>() {
                store_u8x32(head, _mm512_castsi512_si256(res));
            }
            if let Some(last) = out.last_chunk_mut::<32>() {
                store_u8x32(last, _mm512_extracti64x4_epi64::<1>(res));
            }
        }
        return;
    }
    let mut at = 0;
    while at + 64 <= len {
        let res = filter_u8x64_v4(
            load_u8x64_at(window, at),
            load_u8x64_at(window, at + 1),
            load_u8x64_at(window, at + 2),
            load_u8x64_at(window, at + 3),
            t01,
            t23,
        );
        if let Some(dst) = out.get_mut(at..).and_then(<[u8]>::first_chunk_mut::<64>) {
            store_u8x64(dst, res);
        }
        at += 64;
    }
    if at < len {
        let tail = len - 64;
        let res = filter_u8x64_v4(
            load_u8x64_at(window, tail),
            load_u8x64_at(window, tail + 1),
            load_u8x64_at(window, tail + 2),
            load_u8x64_at(window, tail + 3),
            t01,
            t23,
        );
        if let Some(dst) = out.last_chunk_mut::<64>() {
            store_u8x64(dst, res);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "flat AVX-512 kernel entry parameters"
)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn block_lines_u8_v4(
    edge_samples: &[u8; PADDED_LEN],
    edge_end: usize,
    filter: LineFilter,
    step: usize,
    mrl: usize,
    len: usize,
    count: usize,
    out: &mut [u8],
    stride: usize,
) {
    let lead = usize::from(filter == LineFilter::Idif);
    let fidx = filter as usize;
    let mut idx = mrl * step;
    if len == 64 {
        for r in 0..count {
            idx += step;
            let first = ((idx >> 6) + lead).min(edge_end);
            let shift = (idx >> 1) & 31;
            let Some(dst) = out
                .get_mut(r * stride..)
                .and_then(<[u8]>::first_chunk_mut::<64>)
            else {
                continue;
            };
            if shift == 0 {
                store_u8x64(dst, load_u8x64_at(edge_samples, first + 1));
            } else {
                let [p01, p23] = pack_avx2_taps(TAPS[fidx][shift]);
                let res = filter_u8x64_v4(
                    load_u8x64_at(edge_samples, first),
                    load_u8x64_at(edge_samples, first + 1),
                    load_u8x64_at(edge_samples, first + 2),
                    load_u8x64_at(edge_samples, first + 3),
                    _mm512_set1_epi16(p01),
                    _mm512_set1_epi16(p23),
                );
                store_u8x64(dst, res);
            }
        }
        return;
    }
    if len == 32 {
        let mut r = 0;
        while r + 2 <= count {
            let idx0 = idx + step;
            let idx1 = idx0 + step;
            idx = idx1;
            let f0 = ((idx0 >> 6) + lead).min(edge_end);
            let f1 = ((idx1 >> 6) + lead).min(edge_end);
            let s0 = (idx0 >> 1) & 31;
            let s1 = (idx1 >> 1) & 31;
            if s0 != 0 && s1 != 0 {
                let [p01_0, p23_0] = pack_avx2_taps(TAPS[fidx][s0]);
                let [p01_1, p23_1] = pack_avx2_taps(TAPS[fidx][s1]);
                let t01 = _mm512_inserti64x4::<1>(
                    _mm512_castsi256_si512(_mm256_set1_epi16(p01_0)),
                    _mm256_set1_epi16(p01_1),
                );
                let t23 = _mm512_inserti64x4::<1>(
                    _mm512_castsi256_si512(_mm256_set1_epi16(p23_0)),
                    _mm256_set1_epi16(p23_1),
                );
                let x0 = _mm512_inserti64x4::<1>(
                    _mm512_castsi256_si512(load_u8x32_at(edge_samples, f0)),
                    load_u8x32_at(edge_samples, f1),
                );
                let x1 = _mm512_inserti64x4::<1>(
                    _mm512_castsi256_si512(load_u8x32_at(edge_samples, f0 + 1)),
                    load_u8x32_at(edge_samples, f1 + 1),
                );
                let x2 = _mm512_inserti64x4::<1>(
                    _mm512_castsi256_si512(load_u8x32_at(edge_samples, f0 + 2)),
                    load_u8x32_at(edge_samples, f1 + 2),
                );
                let x3 = _mm512_inserti64x4::<1>(
                    _mm512_castsi256_si512(load_u8x32_at(edge_samples, f0 + 3)),
                    load_u8x32_at(edge_samples, f1 + 3),
                );
                let res = filter_u8x64_v4(x0, x1, x2, x3, t01, t23);
                if let Some(d0) = out
                    .get_mut(r * stride..)
                    .and_then(<[u8]>::first_chunk_mut::<32>)
                {
                    store_u8x32(d0, _mm512_castsi512_si256(res));
                }
                if let Some(d1) = out
                    .get_mut((r + 1) * stride..)
                    .and_then(<[u8]>::first_chunk_mut::<32>)
                {
                    store_u8x32(d1, _mm512_extracti64x4_epi64::<1>(res));
                }
            } else {
                let pairs = [(f0, s0), (f1, s1)];
                for k in 0..2 {
                    let (f, s) = pairs[k];
                    if let Some(d) = out
                        .get_mut((r + k) * stride..)
                        .and_then(<[u8]>::first_chunk_mut::<32>)
                    {
                        if s == 0 {
                            store_u8x32(d, load_u8x32_at(edge_samples, f + 1));
                        } else {
                            let [p01, p23] = pack_avx2_taps(TAPS[fidx][s]);
                            store_u8x32(d, filter_u8x32_in_v4(&edge_samples[f..], p01, p23));
                        }
                    }
                }
            }
            r += 2;
        }
    }
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn transpose_u8_v4(
    width: usize,
    height: usize,
    columns: &[u8],
    output: &mut [u8],
    stride: usize,
) {
    let perm = load_i32x16(&TRANSPOSE_U8_PERM);
    let mut c0 = 0;
    while c0 + 16 <= width {
        let mut r0 = 0;
        while r0 + 16 <= height {
            let z0 = pack_four_128(
                load_u8x16_at(columns, c0 * height + r0),
                load_u8x16_at(columns, (c0 + 4) * height + r0),
                load_u8x16_at(columns, (c0 + 8) * height + r0),
                load_u8x16_at(columns, (c0 + 12) * height + r0),
            );
            let z1 = pack_four_128(
                load_u8x16_at(columns, (c0 + 1) * height + r0),
                load_u8x16_at(columns, (c0 + 5) * height + r0),
                load_u8x16_at(columns, (c0 + 9) * height + r0),
                load_u8x16_at(columns, (c0 + 13) * height + r0),
            );
            let z2 = pack_four_128(
                load_u8x16_at(columns, (c0 + 2) * height + r0),
                load_u8x16_at(columns, (c0 + 6) * height + r0),
                load_u8x16_at(columns, (c0 + 10) * height + r0),
                load_u8x16_at(columns, (c0 + 14) * height + r0),
            );
            let z3 = pack_four_128(
                load_u8x16_at(columns, (c0 + 3) * height + r0),
                load_u8x16_at(columns, (c0 + 7) * height + r0),
                load_u8x16_at(columns, (c0 + 11) * height + r0),
                load_u8x16_at(columns, (c0 + 15) * height + r0),
            );
            let a0 = _mm512_unpacklo_epi8(z0, z1);
            let a1 = _mm512_unpackhi_epi8(z0, z1);
            let a2 = _mm512_unpacklo_epi8(z2, z3);
            let a3 = _mm512_unpackhi_epi8(z2, z3);
            let b0 = _mm512_unpacklo_epi16(a0, a2);
            let b1 = _mm512_unpackhi_epi16(a0, a2);
            let b2 = _mm512_unpacklo_epi16(a1, a3);
            let b3 = _mm512_unpackhi_epi16(a1, a3);
            let groups = [
                _mm512_permutexvar_epi32(perm, b0),
                _mm512_permutexvar_epi32(perm, b1),
                _mm512_permutexvar_epi32(perm, b2),
                _mm512_permutexvar_epi32(perm, b3),
            ];
            for g in 0..4 {
                let base_r = r0 + 4 * g;
                let p = groups[g];
                if let Some(d) = output
                    .get_mut(base_r * stride + c0..)
                    .and_then(<[u8]>::first_chunk_mut::<16>)
                {
                    store_u8x16(d, _mm512_castsi512_si128(p));
                }
                if let Some(d) = output
                    .get_mut((base_r + 1) * stride + c0..)
                    .and_then(<[u8]>::first_chunk_mut::<16>)
                {
                    store_u8x16(d, _mm512_extracti32x4_epi32::<1>(p));
                }
                if let Some(d) = output
                    .get_mut((base_r + 2) * stride + c0..)
                    .and_then(<[u8]>::first_chunk_mut::<16>)
                {
                    store_u8x16(d, _mm512_extracti32x4_epi32::<2>(p));
                }
                if let Some(d) = output
                    .get_mut((base_r + 3) * stride + c0..)
                    .and_then(<[u8]>::first_chunk_mut::<16>)
                {
                    store_u8x16(d, _mm512_extracti32x4_epi32::<3>(p));
                }
            }
            r0 += 16;
        }
        c0 += 16;
    }
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn transpose_u16_v4(
    width: usize,
    height: usize,
    columns: &[u16],
    output: &mut [u16],
    stride: usize,
) {
    let mut c0 = 0;
    while c0 + 16 <= width {
        let mut r0 = 0;
        while r0 + 16 <= height {
            let mut z = [_mm512_setzero_si512(); 8];
            for k in 0..8 {
                let lo = load_u16x16_at(columns, (c0 + k) * height + r0);
                let hi = load_u16x16_at(columns, (c0 + k + 8) * height + r0);
                z[k] = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
            }
            let s1 = [
                _mm512_unpacklo_epi16(z[0], z[1]),
                _mm512_unpackhi_epi16(z[0], z[1]),
                _mm512_unpacklo_epi16(z[2], z[3]),
                _mm512_unpackhi_epi16(z[2], z[3]),
                _mm512_unpacklo_epi16(z[4], z[5]),
                _mm512_unpackhi_epi16(z[4], z[5]),
                _mm512_unpacklo_epi16(z[6], z[7]),
                _mm512_unpackhi_epi16(z[6], z[7]),
            ];
            let s2 = [
                _mm512_unpacklo_epi32(s1[0], s1[2]),
                _mm512_unpackhi_epi32(s1[0], s1[2]),
                _mm512_unpacklo_epi32(s1[1], s1[3]),
                _mm512_unpackhi_epi32(s1[1], s1[3]),
                _mm512_unpacklo_epi32(s1[4], s1[6]),
                _mm512_unpackhi_epi32(s1[4], s1[6]),
                _mm512_unpacklo_epi32(s1[5], s1[7]),
                _mm512_unpackhi_epi32(s1[5], s1[7]),
            ];
            let s3 = [
                _mm512_unpacklo_epi64(s2[0], s2[4]),
                _mm512_unpackhi_epi64(s2[0], s2[4]),
                _mm512_unpacklo_epi64(s2[1], s2[5]),
                _mm512_unpackhi_epi64(s2[1], s2[5]),
                _mm512_unpacklo_epi64(s2[2], s2[6]),
                _mm512_unpackhi_epi64(s2[2], s2[6]),
                _mm512_unpacklo_epi64(s2[3], s2[7]),
                _mm512_unpackhi_epi64(s2[3], s2[7]),
            ];
            for m in 0..8 {
                let ordered = _mm512_shuffle_i64x2::<0xD8>(s3[m], s3[m]);
                if let Some(d0) = output
                    .get_mut((r0 + m) * stride + c0..)
                    .and_then(<[u16]>::first_chunk_mut::<16>)
                {
                    store_u16x16(d0, _mm512_castsi512_si256(ordered));
                }
                if let Some(d1) = output
                    .get_mut((r0 + 8 + m) * stride + c0..)
                    .and_then(<[u16]>::first_chunk_mut::<16>)
                {
                    store_u16x16(d1, _mm512_extracti64x4_epi64::<1>(ordered));
                }
            }
            r0 += 16;
        }
        c0 += 16;
    }
}
