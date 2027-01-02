// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! 512-bit `x86-64-v4` AVX-512 leaf kernels for AV2 § 7.18 (`docs/spec/av2/v1.0.0/sections/07_decoding_process.md`) CDEF interior row segments:
//! 64-pixel 8-bit luma, 2×32-pixel 10/12-bit luma, and 32-pixel 10/12-bit chroma pair.

use core::arch::x86_64::*;

use crate::avx512_v4::{load_u8x64, load_u16x8, pack_i128x4, store_u8x64, store_u16x32};

use super::*;

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_u16x8_at(src: &[u16], at: usize) -> __m128i {
    match src.get(at..).and_then(<[u16]>::first_chunk::<8>) {
        Some(c) => load_u16x8(c),
        None => _mm_setzero_si128(),
    }
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_luma_u8_block(bytes: &[u8; LUMA_PADDED_BYTES], off: usize, idx: __m512i) -> __m512i {
    match bytes.get(off..).and_then(<[u8]>::first_chunk::<128>) {
        Some(v) => {
            let (lo, hi) = v.split_at(64);
            match (lo.first_chunk::<64>(), hi.first_chunk::<64>()) {
                (Some(lo), Some(hi)) => {
                    _mm512_permutex2var_epi64(load_u8x64(lo), idx, load_u8x64(hi))
                }
                _ => _mm512_setzero_si512(),
            }
        }
        None => _mm512_setzero_si512(),
    }
}

macro_rules! by_cdef_mode {
    ($mode:expr, |$m:ident| $body:expr) => {
        match $mode {
            CDEF_LINEAR => {
                const $m: u8 = CDEF_LINEAR;
                $body
            }
            CDEF_CLAMPED => {
                const $m: u8 = CDEF_CLAMPED;
                $body
            }
            _ => {
                const $m: u8 = CDEF_GENERAL;
                $body
            }
        }
    };
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn sum_taps_i8<const MODE: u8>(
    bytes: &[u8; LUMA_PADDED_BYTES],
    taps: &[u8],
    center: __m512i,
    idx: __m512i,
    (thresh, neg_or_mask, s128): (__m512i, __m512i, __m128i),
    track_minmax: bool,
    minmax: &mut [__m512i; 2],
) -> __m512i {
    let zero = _mm512_setzero_si512();
    let mut acc = zero;
    let [mut min_d, mut max_d] = *minmax;
    for &off in taps {
        let diff = _mm512_subs_epi8(load_luma_u8_block(bytes, usize::from(off), idx), center);
        if track_minmax {
            min_d = _mm512_min_epi8(min_d, diff);
            max_d = _mm512_max_epi8(max_d, diff);
        }
        let val = match MODE {
            CDEF_LINEAR => diff,
            CDEF_CLAMPED => _mm512_max_epi8(_mm512_min_epi8(diff, thresh), neg_or_mask),
            _ => {
                let mag = _mm512_abs_epi8(diff);
                let shifted = _mm512_and_si512(_mm512_srl_epi16(mag, s128), neg_or_mask);
                let clip = _mm512_subs_epu8(thresh, shifted);
                _mm512_max_epi8(_mm512_min_epi8(diff, clip), _mm512_sub_epi8(zero, clip))
            }
        };
        acc = _mm512_add_epi8(acc, val);
    }
    *minmax = [min_d, max_d];
    acc
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn sum_luma_u8<const MODE: u8>(
    bytes: &[u8; LUMA_PADDED_BYTES],
    plan: &CdefFilterPlan,
    center: __m512i,
    idx: __m512i,
    (has_pri, has_sec, heavy_first): (bool, bool, bool),
) -> (__m512i, __m512i, [__m512i; 2]) {
    let filter = &plan.filter;
    let track = has_pri && has_sec;
    let starts = &LUMA_BYTE_STARTS[filter.dir & 7];
    let zero = _mm512_setzero_si512();
    let mut minmax = [zero; 2];
    let tap_params = |strength: i32, adj: i8| match MODE {
        CDEF_LINEAR => (zero, zero, _mm_setzero_si128()),
        CDEF_CLAMPED => {
            let thresh = _mm512_set1_epi8(strength as i8);
            (thresh, _mm512_sub_epi8(zero, thresh), _mm_setzero_si128())
        }
        _ => {
            let adj = (adj as u32).min(8);
            let mask = if adj >= 8 { 0 } else { 0xffu8 >> adj };
            (
                _mm512_set1_epi8(strength as i8),
                _mm512_set1_epi8(mask as i8),
                _mm_cvtsi32_si128(adj as i32),
            )
        }
    };
    let mut sum_taps = |taps: &[u8], params| {
        sum_taps_i8::<MODE>(bytes, taps, center, idx, params, track, &mut minmax)
    };
    let primary = if has_pri {
        let params = tap_params(filter.pri_str, plan.adj[0]);
        let p0 = sum_taps(&starts[0..2], params);
        let p1 = sum_taps(&starts[2..4], params);
        let sum = _mm512_add_epi8(p0, p1);
        if heavy_first {
            _mm512_add_epi8(sum, p0)
        } else {
            sum
        }
    } else {
        zero
    };
    let secondary = if has_sec {
        let params = tap_params(filter.sec_str, plan.adj[1]);
        let f0 = sum_taps(&starts[4..8], params);
        let f1 = sum_taps(&starts[8..12], params);
        _mm512_add_epi8(_mm512_add_epi8(f0, f0), f1)
    } else {
        zero
    };
    (primary, secondary, minmax)
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn filter_luma_u8_v4(
    bytes: &[u8; LUMA_PADDED_BYTES],
    range: i32,
    plan: &CdefFilterPlan,
    (out, out_stride): (&mut [u8], usize),
) -> bool {
    if !plan.wide8 || !(8..=(1 << 24)).contains(&out_stride) || out.len() < 7 * out_stride + 8 {
        return false;
    }
    let filter = &plan.filter;
    let (has_pri, has_sec) = (filter.pri_str != 0, filter.sec_str != 0);
    if !has_pri && !has_sec {
        return true;
    }
    let track = has_pri && has_sec;
    let idx = _mm512_setr_epi64(0, 2, 4, 6, 8, 10, 12, 14);
    let center = load_luma_u8_block(bytes, 2 * LUMA_BYTE_STRIDE + 2, idx);
    let heavy_first = (filter.pri_str >> filter.coeff_shift) & 1 == 0;
    let pri_weight = if heavy_first { 2 } else { 3 };
    let flags = (has_pri, has_sec, heavy_first);
    let (primary, secondary, minmax) = by_cdef_mode!(plan.mode(range), |M| sum_luma_u8::<M>(
        bytes, plan, center, idx, flags
    ));

    let weights = _mm512_set1_epi16(i16::from_le_bytes([pri_weight, 1]));
    let round = |lanes: __m512i| -> __m512i {
        let sum = _mm512_maddubs_epi16(weights, lanes);
        _mm512_mulhrs_epi16(
            _mm512_add_epi16(sum, _mm512_srai_epi16::<15>(sum)),
            _mm512_set1_epi16(1 << 11),
        )
    };
    let mut offset = _mm512_packs_epi16(
        round(_mm512_unpacklo_epi8(primary, secondary)),
        round(_mm512_unpackhi_epi8(primary, secondary)),
    );
    if track {
        offset = _mm512_min_epi8(_mm512_max_epi8(offset, minmax[0]), minmax[1]);
    }
    let result = _mm512_xor_si512(
        _mm512_add_epi8(center, offset),
        _mm512_set1_epi8(0x80u8 as i8),
    );
    let mut buf = [0u8; 64];
    store_u8x64(&mut buf, result);
    for (dst, src) in out.chunks_mut(out_stride).zip(buf.as_chunks::<8>().0) {
        if let Some(slot) = dst.first_chunk_mut::<8>() {
            *slot = *src;
        }
    }
    true
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn load_u16_quad(pad: &[u16], base: usize, stride: usize) -> __m512i {
    pack_i128x4(
        load_u16x8_at(pad, base),
        load_u16x8_at(pad, base + stride),
        load_u16x8_at(pad, base + 2 * stride),
        load_u16x8_at(pad, base + 3 * stride),
    )
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn sum_taps_u16<const N: usize, const STRIDE: usize, const MODE: u8>(
    pad: &[u16; N],
    taps: &[u8],
    center: __m512i,
    (thresh, neg_thresh, s128): (__m512i, __m512i, __m128i),
    track_minmax: bool,
    minmax: &mut [__m512i; 2],
) -> __m512i {
    let zero = _mm512_setzero_si512();
    let mut acc = zero;
    let [mut min_v, mut max_v] = *minmax;
    for &off in taps {
        let v = load_u16_quad(pad, usize::from(off), STRIDE);
        if track_minmax {
            min_v = _mm512_min_epi16(min_v, v);
            max_v = _mm512_max_epi16(max_v, v);
        }
        let diff = _mm512_sub_epi16(v, center);
        let val = match MODE {
            CDEF_LINEAR => diff,
            CDEF_CLAMPED => _mm512_max_epi16(_mm512_min_epi16(diff, thresh), neg_thresh),
            _ => {
                let mag = _mm512_abs_epi16(diff);
                let clip = _mm512_subs_epu16(thresh, _mm512_srl_epi16(mag, s128));
                _mm512_max_epi16(_mm512_min_epi16(diff, clip), _mm512_sub_epi16(zero, clip))
            }
        };
        acc = _mm512_add_epi16(acc, val);
    }
    *minmax = [min_v, max_v];
    acc
}

#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn filter_u16_zmm<const N: usize, const STRIDE: usize, const MODE: u8>(
    pad: &[u16; N],
    center_off: usize,
    starts: &[u8; 12],
    plan: &CdefFilterPlan,
) -> __m512i {
    let filter = &plan.filter;
    let (has_pri, has_sec) = (filter.pri_str != 0, filter.sec_str != 0);
    let track = has_pri && has_sec;
    let zero = _mm512_setzero_si512();
    let center = load_u16_quad(pad, center_off, STRIDE);
    let mut minmax = [center, center];
    let mut sum = zero;
    let tap_params = |strength: i32, adj: i8| match MODE {
        CDEF_LINEAR => (zero, zero, _mm_setzero_si128()),
        CDEF_CLAMPED => {
            let thresh = _mm512_set1_epi16(strength as i16);
            (thresh, _mm512_sub_epi16(zero, thresh), _mm_setzero_si128())
        }
        _ => (
            _mm512_set1_epi16(strength as i16),
            zero,
            _mm_cvtsi32_si128(i32::from(adj)),
        ),
    };
    let mut sum_taps = |taps: &[u8], params| {
        sum_taps_u16::<N, STRIDE, MODE>(pad, taps, center, params, track, &mut minmax)
    };
    if has_pri {
        let [t0, t1] = cdef_primary_taps(filter.pri_str, filter.coeff_shift);
        let params = tap_params(filter.pri_str, plan.adj[0]);
        let p0 = sum_taps(&starts[0..2], params);
        let p1 = sum_taps(&starts[2..4], params);
        sum = _mm512_add_epi16(
            _mm512_mullo_epi16(p0, _mm512_set1_epi16(t0 as i16)),
            _mm512_mullo_epi16(p1, _mm512_set1_epi16(t1 as i16)),
        );
    }
    if has_sec {
        let params = tap_params(filter.sec_str, plan.adj[1]);
        let f0 = sum_taps(&starts[4..8], params);
        let f1 = sum_taps(&starts[8..12], params);
        sum = _mm512_add_epi16(sum, _mm512_add_epi16(_mm512_add_epi16(f0, f0), f1));
    }
    let offset = _mm512_srai_epi16::<4>(_mm512_add_epi16(
        _mm512_add_epi16(sum, _mm512_set1_epi16(8)),
        _mm512_srai_epi16::<15>(sum),
    ));
    let filtered = _mm512_add_epi16(center, offset);
    if track {
        _mm512_min_epi16(_mm512_max_epi16(filtered, minmax[0]), minmax[1])
    } else {
        filtered
    }
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn filter_luma_u16_v4(
    pad: &[u16; CDEF_SEGMENT_BLOCK_AREA],
    [base, max]: [u16; 2],
    plan: &CdefFilterPlan,
    (out, out_stride): (&mut [u16], usize),
) -> bool {
    const REACH: usize = CDEF_SEGMENT_BLOCK_AREA - 4 * CDEF_SEGMENT_STRIDE;
    if !(8..=(1 << 24)).contains(&out_stride) || out.len() < 7 * out_stride + 8 {
        return false;
    }
    let mode = plan.mode(i32::from(max) - i32::from(base));
    let starts = &CDEF_SEGMENT_TAP_STARTS[plan.filter.dir & 7];
    let center_off = 2 * CDEF_SEGMENT_STRIDE + 2;
    let (Some(first), Some(last)) = (pad.first_chunk(), pad.last_chunk()) else {
        return false;
    };
    let mut buf = [0u16; 64];
    by_cdef_mode!(mode, |M| for (src, dst) in
        [first, last].into_iter().zip(buf.as_chunks_mut::<32>().0)
    {
        store_u16x32(
            dst,
            filter_u16_zmm::<REACH, CDEF_SEGMENT_STRIDE, M>(src, center_off, starts, plan),
        );
    });
    for (dst, src) in out.chunks_mut(out_stride).zip(buf.as_chunks::<8>().0) {
        if let Some(slot) = dst.first_chunk_mut::<8>() {
            *slot = *src;
        }
    }
    true
}

#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn filter_pair_u16_v4(
    pad: &[u16; CDEF_PAIR_SEGMENT_BLOCK_AREA],
    range: u16,
    plan: &CdefFilterPlan,
    out: &mut [u16; CDEF_PAIR_OUTPUT],
) -> bool {
    let mode = plan.mode(i32::from(range));
    let starts = &CDEF_PAIR_SEGMENT_TAP_STARTS[plan.filter.dir & 7];
    let center_off = 2 * CDEF_PAIR_SEGMENT_STRIDE + 4;
    let z = by_cdef_mode!(mode, |M| filter_u16_zmm::<
        CDEF_PAIR_SEGMENT_BLOCK_AREA,
        CDEF_PAIR_SEGMENT_STRIDE,
        M,
    >(pad, center_off, starts, plan));
    store_u16x32(out, z);
    true
}
