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

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn sum_taps_i8(
    bytes: &[u8; LUMA_PADDED_BYTES],
    taps: &[u8],
    center: __m512i,
    idx: __m512i,
    (thresh, s128, smask): (__m512i, __m128i, __m512i),
    (linear, track_minmax): (bool, bool),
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
        let val = if linear {
            diff
        } else {
            let mag = _mm512_abs_epi8(diff);
            let shifted = _mm512_and_si512(_mm512_srl_epi16(mag, s128), smask);
            let clip = _mm512_subs_epu8(thresh, shifted);
            _mm512_max_epi8(_mm512_min_epi8(diff, clip), _mm512_sub_epi8(zero, clip))
        };
        acc = _mm512_add_epi8(acc, val);
    }
    *minmax = [min_d, max_d];
    acc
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
    let has_pri = filter.pri_str != 0;
    let has_sec = filter.sec_str != 0;
    if !has_pri && !has_sec {
        return true;
    }
    let track = has_pri && has_sec;
    let mode = plan.mode(range);
    let linear = mode == CDEF_LINEAR;
    let clamped = mode == CDEF_CLAMPED;
    let idx = _mm512_setr_epi64(0, 2, 4, 6, 8, 10, 12, 14);
    let starts = &LUMA_BYTE_STARTS[filter.dir & 7];
    let center = load_luma_u8_block(bytes, 2 * LUMA_BYTE_STRIDE + 2, idx);
    let mut minmax = [_mm512_setzero_si512(); 2];

    let shift_params = |strength: i32, adj: i8| {
        let adj = if clamped { 8 } else { (adj as u32).min(8) };
        let mask = if adj >= 8 { 0 } else { 0xffu8 >> adj };
        (
            _mm512_set1_epi8(strength as i8),
            _mm_cvtsi32_si128(adj as i32),
            _mm512_set1_epi8(mask as i8),
        )
    };

    let heavy_first = (filter.pri_str >> filter.coeff_shift) & 1 == 0;
    let pri_weight: i16 = if heavy_first { 2 } else { 3 };
    let primary = if has_pri {
        let params = shift_params(filter.pri_str, plan.adj[0]);
        let p0 = sum_taps_i8(
            bytes,
            &starts[0..2],
            center,
            idx,
            params,
            (linear, track),
            &mut minmax,
        );
        let p1 = sum_taps_i8(
            bytes,
            &starts[2..4],
            center,
            idx,
            params,
            (linear, track),
            &mut minmax,
        );
        let sum = _mm512_add_epi8(p0, p1);
        if heavy_first {
            _mm512_add_epi8(sum, p0)
        } else {
            sum
        }
    } else {
        _mm512_setzero_si512()
    };

    let secondary = if has_sec {
        let params = shift_params(filter.sec_str, plan.adj[1]);
        let f0 = sum_taps_i8(
            bytes,
            &starts[4..8],
            center,
            idx,
            params,
            (linear, track),
            &mut minmax,
        );
        let f1 = sum_taps_i8(
            bytes,
            &starts[8..12],
            center,
            idx,
            params,
            (linear, track),
            &mut minmax,
        );
        _mm512_add_epi8(_mm512_add_epi8(f0, f0), f1)
    } else {
        _mm512_setzero_si512()
    };

    let pw = _mm512_set1_epi16(pri_weight);
    let eight = _mm512_set1_epi16(8);
    let round_half = |p: __m256i, s: __m256i| -> __m256i {
        let sum = _mm512_add_epi16(
            _mm512_mullo_epi16(_mm512_cvtepi8_epi16(p), pw),
            _mm512_cvtepi8_epi16(s),
        );
        let rounded = _mm512_srai_epi16::<4>(_mm512_add_epi16(
            _mm512_add_epi16(sum, eight),
            _mm512_srai_epi16::<15>(sum),
        ));
        _mm512_cvtepi16_epi8(rounded)
    };
    let lo = round_half(
        _mm512_castsi512_si256(primary),
        _mm512_castsi512_si256(secondary),
    );
    let hi = round_half(
        _mm512_extracti64x4_epi64::<1>(primary),
        _mm512_extracti64x4_epi64::<1>(secondary),
    );
    let mut offset = _mm512_inserti64x4::<1>(_mm512_castsi256_si512(lo), hi);
    if track {
        offset = _mm512_min_epi8(_mm512_max_epi8(offset, minmax[0]), minmax[1]);
    }
    let result = _mm512_xor_si512(
        _mm512_add_epi8(center, offset),
        _mm512_set1_epi8(0x80u8 as i8),
    );
    let mut buf = [0u8; 64];
    store_u8x64(&mut buf, result);
    for (row, src) in buf.chunks_exact(8).enumerate() {
        let Some(dst) = out.get_mut(row * out_stride..row * out_stride + 8) else {
            return false;
        };
        dst.copy_from_slice(src); // splot-copy-ok: publish the filtered 8x8 luma rows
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

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn sum_taps_u16(
    pad: &[u16],
    (base_off, stride): (usize, usize),
    taps: &[u8],
    center: __m512i,
    (thresh, s128): (__m512i, __m128i),
    (linear, track_minmax): (bool, bool),
    minmax: &mut [__m512i; 2],
) -> __m512i {
    let zero = _mm512_setzero_si512();
    let mut acc = zero;
    let [mut min_v, mut max_v] = *minmax;
    for &off in taps {
        let v = load_u16_quad(pad, base_off + usize::from(off), stride);
        if track_minmax {
            min_v = _mm512_min_epi16(min_v, v);
            max_v = _mm512_max_epi16(max_v, v);
        }
        let diff = _mm512_sub_epi16(v, center);
        let val = if linear {
            diff
        } else {
            let mag = _mm512_abs_epi16(diff);
            let clip = _mm512_subs_epu16(thresh, _mm512_srl_epi16(mag, s128));
            _mm512_max_epi16(_mm512_min_epi16(diff, clip), _mm512_sub_epi16(zero, clip))
        };
        acc = _mm512_add_epi16(acc, val);
    }
    *minmax = [min_v, max_v];
    acc
}

#[inline(never)]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn filter_u16_zmm(
    pad: &[u16],
    stride: usize,
    row_base: usize,
    center_off: usize,
    starts: &[u8; 12],
    plan: &CdefFilterPlan,
    mode: u8,
) -> __m512i {
    let base_off = row_base * stride;
    let filter = &plan.filter;
    let has_pri = filter.pri_str != 0;
    let has_sec = filter.sec_str != 0;
    let track = has_pri && has_sec;
    let linear = mode == CDEF_LINEAR;
    let clamped = mode == CDEF_CLAMPED;
    let center = load_u16_quad(pad, base_off + center_off, stride);
    let mut minmax = [center, center];
    let mut sum = _mm512_setzero_si512();
    if has_pri {
        let [t0, t1] = cdef_primary_taps(filter.pri_str, filter.coeff_shift);
        let params = (
            _mm512_set1_epi16(filter.pri_str as i16),
            _mm_cvtsi32_si128(if clamped { 16 } else { i32::from(plan.adj[0]) }),
        );
        let p0 = sum_taps_u16(
            pad,
            (base_off, stride),
            &starts[0..2],
            center,
            params,
            (linear, track),
            &mut minmax,
        );
        let p1 = sum_taps_u16(
            pad,
            (base_off, stride),
            &starts[2..4],
            center,
            params,
            (linear, track),
            &mut minmax,
        );
        sum = _mm512_add_epi16(
            _mm512_mullo_epi16(p0, _mm512_set1_epi16(t0 as i16)),
            _mm512_mullo_epi16(p1, _mm512_set1_epi16(t1 as i16)),
        );
    }
    if has_sec {
        let params = (
            _mm512_set1_epi16(filter.sec_str as i16),
            _mm_cvtsi32_si128(if clamped { 16 } else { i32::from(plan.adj[1]) }),
        );
        let f0 = sum_taps_u16(
            pad,
            (base_off, stride),
            &starts[4..8],
            center,
            params,
            (linear, track),
            &mut minmax,
        );
        let f1 = sum_taps_u16(
            pad,
            (base_off, stride),
            &starts[8..12],
            center,
            params,
            (linear, track),
            &mut minmax,
        );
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
    if !(8..=(1 << 24)).contains(&out_stride) || out.len() < 7 * out_stride + 8 {
        return false;
    }
    let mode = plan.mode(i32::from(max) - i32::from(base));
    let starts = &CDEF_SEGMENT_TAP_STARTS[plan.filter.dir & 7];
    let center_off = 2 * CDEF_SEGMENT_STRIDE + 2;
    let mut buf = [0u16; 32];
    for half in 0..2 {
        let z = filter_u16_zmm(
            pad,
            CDEF_SEGMENT_STRIDE,
            4 * half,
            center_off,
            starts,
            plan,
            mode,
        );
        store_u16x32(&mut buf, z);
        for (r, src) in buf.chunks_exact(8).enumerate() {
            let at = (4 * half + r) * out_stride;
            let Some(dst) = out.get_mut(at..at + 8) else {
                return false;
            };
            dst.copy_from_slice(src); // splot-copy-ok: publish the filtered 8x8 luma rows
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
    let z = filter_u16_zmm(
        pad,
        CDEF_PAIR_SEGMENT_STRIDE,
        0,
        2 * CDEF_PAIR_SEGMENT_STRIDE + 4,
        starts,
        plan,
        mode,
    );
    store_u16x32(out, z);
    true
}
