// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Pure-L1 `x86-64-v4` AVX-512 encoder row/block kernels (`zmul = 0`):
//! `pair_sum`, Wiener `pair_features`/`differences`, `compound_diff_mask`, and sorted palette.

use splot_core::simd::SimdBackend;

/// Reduces 64-wide residual blocks by pairwise summing (`zmul = 0`, `pair_width`, `out_w == 32`).
#[inline]
pub fn pair_sum_v4(
    backend: Option<SimdBackend>,
    stride: usize,
    dims: (usize, usize),
    pairs: (bool, bool),
    residual: &[i32],
    out: &mut [i32],
) -> bool {
    let (out_w, out_h) = dims;
    let (pair_width, pair_height) = pairs;
    #[cfg(target_arch = "x86_64")]
    if pair_width
        && out_w == 32
        && stride == 64
        && out_h > 0
        && out.len() >= out_w * out_h
        && let Some(v4) = backend.and_then(SimdBackend::avx512_v4)
    {
        return crate::avx512_v4::encode_pair_sum(
            v4,
            stride,
            out_w,
            out_h,
            pair_width,
            pair_height,
            residual,
            out,
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (
        backend,
        stride,
        out_w,
        out_h,
        pair_width,
        pair_height,
        residual,
        out,
    );
    false
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn v4_for_slices(
    backend: Option<SimdBackend>,
    min_len: usize,
    len: usize,
    srcs: &[&[u16]],
) -> Option<splot_core::simd::Avx512V4> {
    let v4 = backend.and_then(SimdBackend::avx512_v4)?;
    (len >= min_len && srcs.iter().all(|s| s.len() >= len)).then_some(v4)
}

/// Computes `plus + minus - 2 * centre` (`zmul = 0`, `len >= 128`) in 16-lane ZMM registers.
#[inline]
pub fn pair_features_v4(
    backend: Option<SimdBackend>,
    plus: &[u16],
    minus: &[u16],
    centre: &[u16],
    out: &mut [i32],
) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        v4_for_slices(backend, 128, out.len(), &[plus, minus, centre]).is_some_and(|v4| {
            crate::avx512_v4::encode_wiener_pair_features(v4, plus, minus, centre, out);
            true
        })
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (backend, plus, minus, centre, out);
        false
    }
}

/// Computes `a - b` (`zmul = 0`, `len >= 64`) in 16-lane ZMM registers.
#[inline]
pub fn differences_v4(backend: Option<SimdBackend>, a: &[u16], b: &[u16], out: &mut [i32]) -> bool {
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = v4_for_slices(backend, 64, out.len(), &[a, b]) {
        crate::avx512_v4::encode_wiener_differences(v4, a, b, out);
        return true;
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (backend, a, b, out);
    false
}

/// Pure-L1 compound difference mask (`zmul = 0`, `len >= 128`).
#[inline]
pub fn compound_diff_mask_v4(
    backend: Option<SimdBackend>,
    p0: &[u16],
    p1: &[u16],
    shift: u32,
    out: &mut [u8],
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if p0.len().min(p1.len()).min(out.len()) >= 128
        && let Some(v4) = backend.and_then(SimdBackend::avx512_v4)
    {
        crate::avx512_v4::encode_compound_diff_mask(v4, p0, p1, shift, out);
        return true;
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (backend, p0, p1, shift, out);
    false
}

/// Pure-L1 sorted-palette midpoint classification (`zmul = 0`, `len >= 64`).
#[inline]
pub fn colours_nearest_sorted_v4(
    backend: Option<SimdBackend>,
    samples: &[u16],
    midpoints: &[u16],
    out: &mut [u8],
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if samples.len().min(out.len()) >= 64
        && !midpoints.is_empty()
        && midpoints.len() <= 7
        && let Some(v4) = backend.and_then(SimdBackend::avx512_v4)
    {
        crate::avx512_v4::encode_colours_nearest_sorted(v4, samples, midpoints, out);
        return true;
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (backend, samples, midpoints, out);
    false
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn pair_sum_v4_impl(
    stride: usize,
    out_w: usize,
    out_h: usize,
    pair_width: bool,
    pair_height: bool,
    residual: &[i32],
    out: &mut [i32],
) -> bool {
    use core::arch::x86_64::*;
    if !pair_width || out_w != 32 || stride != 64 || out_h == 0 {
        return false;
    }
    let Some(total) = out_w.checked_mul(out_h) else {
        return false;
    };
    let Some(out) = out.get_mut(..total) else {
        return false;
    };
    let in_rows = if pair_height { 2 * out_h } else { out_h };
    let Some(req) = in_rows.checked_mul(stride) else {
        return false;
    };
    let Some(residual) = residual.get(..req) else {
        return false;
    };
    let even_idx = const { [0i32, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30] };
    let odd_idx = const { [1i32, 3, 5, 7, 9, 11, 13, 15, 17, 19, 21, 23, 25, 27, 29, 31] };
    let ev = crate::avx512_v4::load_i32x16(&even_idx);
    let od = crate::avx512_v4::load_i32x16(&odd_idx);
    if pair_height {
        let (rc, _) = residual.as_chunks::<128>();
        let (oc, _) = out.as_chunks_mut::<32>();
        let groups = rc.len().min(oc.len());
        for i in 0..groups {
            let r = &rc[i];
            let (Some(t0), Some(t1), Some(t2), Some(t3)) = (
                r.first_chunk::<16>(),
                r[16..].first_chunk::<16>(),
                r[32..].first_chunk::<16>(),
                r[48..].first_chunk::<16>(),
            ) else {
                return false;
            };
            let (Some(b0), Some(b1), Some(b2), Some(b3)) = (
                r[64..].first_chunk::<16>(),
                r[80..].first_chunk::<16>(),
                r[96..].first_chunk::<16>(),
                r[112..].first_chunk::<16>(),
            ) else {
                return false;
            };
            let v0 = _mm512_add_epi32(
                crate::avx512_v4::load_i32x16(t0),
                crate::avx512_v4::load_i32x16(b0),
            );
            let v1 = _mm512_add_epi32(
                crate::avx512_v4::load_i32x16(t1),
                crate::avx512_v4::load_i32x16(b1),
            );
            let v2 = _mm512_add_epi32(
                crate::avx512_v4::load_i32x16(t2),
                crate::avx512_v4::load_i32x16(b2),
            );
            let v3 = _mm512_add_epi32(
                crate::avx512_v4::load_i32x16(t3),
                crate::avx512_v4::load_i32x16(b3),
            );
            if let Some(o0) = oc[i].first_chunk_mut::<16>() {
                crate::avx512_v4::store_i32x16(
                    o0,
                    _mm512_add_epi32(
                        _mm512_permutex2var_epi32(v0, ev, v1),
                        _mm512_permutex2var_epi32(v0, od, v1),
                    ),
                );
            }
            if let Some(o1) = oc[i].last_chunk_mut::<16>() {
                crate::avx512_v4::store_i32x16(
                    o1,
                    _mm512_add_epi32(
                        _mm512_permutex2var_epi32(v2, ev, v3),
                        _mm512_permutex2var_epi32(v2, od, v3),
                    ),
                );
            }
        }
    } else {
        let (rc, _) = residual.as_chunks::<32>();
        let (oc, _) = out.as_chunks_mut::<16>();
        let groups = rc.len().min(oc.len());
        for i in 0..groups {
            let (Some(r0), Some(r1)) = (rc[i].first_chunk::<16>(), rc[i][16..].first_chunk::<16>())
            else {
                return false;
            };
            let v0 = crate::avx512_v4::load_i32x16(r0);
            let v1 = crate::avx512_v4::load_i32x16(r1);
            let s = _mm512_add_epi32(
                _mm512_permutex2var_epi32(v0, ev, v1),
                _mm512_permutex2var_epi32(v0, od, v1),
            );
            crate::avx512_v4::store_i32x16(&mut oc[i], s);
        }
    }
    true
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn pair_features_v4_impl(plus: &[u16], minus: &[u16], centre: &[u16], out: &mut [i32]) {
    use core::arch::x86_64::*;
    let n = out.len().min(plus.len()).min(minus.len()).min(centre.len());
    if n < 16 {
        return;
    }
    let (plus, minus, centre, out) = (&plus[..n], &minus[..n], &centre[..n], &mut out[..n]);
    let (pc, _) = plus.as_chunks::<16>();
    let (mc, _) = minus.as_chunks::<16>();
    let (cc, _) = centre.as_chunks::<16>();
    let (oc, _) = out.as_chunks_mut::<16>();
    let groups = pc.len().min(mc.len()).min(cc.len()).min(oc.len());
    for i in 0..groups {
        let vp = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(&pc[i]));
        let vm = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(&mc[i]));
        let vc = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(&cc[i]));
        let res = _mm512_sub_epi32(_mm512_add_epi32(vp, vm), _mm512_slli_epi32::<1>(vc));
        crate::avx512_v4::store_i32x16(&mut oc[i], res);
    }
    if !n.is_multiple_of(16)
        && let (Some(p), Some(m), Some(c), Some(dst)) = (
            plus.last_chunk::<16>(),
            minus.last_chunk::<16>(),
            centre.last_chunk::<16>(),
            out.last_chunk_mut::<16>(),
        )
    {
        let vp = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(p));
        let vm = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(m));
        let vc = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(c));
        let res = _mm512_sub_epi32(_mm512_add_epi32(vp, vm), _mm512_slli_epi32::<1>(vc));
        crate::avx512_v4::store_i32x16(dst, res);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn differences_v4_impl(a: &[u16], b: &[u16], out: &mut [i32]) {
    use core::arch::x86_64::*;
    let n = out.len().min(a.len()).min(b.len());
    if n < 16 {
        return;
    }
    let (a, b, out) = (&a[..n], &b[..n], &mut out[..n]);
    let (ac, _) = a.as_chunks::<16>();
    let (bc, _) = b.as_chunks::<16>();
    let (oc, _) = out.as_chunks_mut::<16>();
    let groups = ac.len().min(bc.len()).min(oc.len());
    for i in 0..groups {
        let va = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(&ac[i]));
        let vb = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(&bc[i]));
        crate::avx512_v4::store_i32x16(&mut oc[i], _mm512_sub_epi32(va, vb));
    }
    if !n.is_multiple_of(16)
        && let (Some(pa), Some(pb), Some(dst)) = (
            a.last_chunk::<16>(),
            b.last_chunk::<16>(),
            out.last_chunk_mut::<16>(),
        )
    {
        let va = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(pa));
        let vb = _mm512_cvtepu16_epi32(crate::avx512_v4::load_u16x16(pb));
        crate::avx512_v4::store_i32x16(dst, _mm512_sub_epi32(va, vb));
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn compound_diff_mask_v4_impl(p0: &[u16], p1: &[u16], shift: u32, out: &mut [u8]) {
    use core::arch::x86_64::*;
    let len = p0.len().min(p1.len()).min(out.len());
    if len < 32 {
        return;
    }
    let (p0, p1, out) = (&p0[..len], &p1[..len], &mut out[..len]);
    let shift_v = _mm_cvtsi32_si128(shift.saturating_add(4).min(16) as i32);
    let base_v = _mm512_set1_epi16(38);
    let max_v = _mm512_set1_epi16(64);
    let (c0, _) = p0.as_chunks::<32>();
    let (c1, _) = p1.as_chunks::<32>();
    let (co, _) = out.as_chunks_mut::<32>();
    let groups = c0.len().min(c1.len()).min(co.len());
    for i in 0..groups {
        let va = crate::avx512_v4::load_u16x32(&c0[i]);
        let vb = crate::avx512_v4::load_u16x32(&c1[i]);
        let diff = _mm512_sub_epi16(_mm512_max_epu16(va, vb), _mm512_min_epu16(va, vb));
        let w = _mm512_min_epu16(
            _mm512_add_epi16(_mm512_srl_epi16(diff, shift_v), base_v),
            max_v,
        );
        crate::avx512_v4::store_u8x32(&mut co[i], _mm512_cvtepi16_epi8(w));
    }
    if !len.is_multiple_of(32)
        && let (Some(a), Some(b), Some(dst)) = (
            p0.last_chunk::<32>(),
            p1.last_chunk::<32>(),
            out.last_chunk_mut::<32>(),
        )
    {
        let va = crate::avx512_v4::load_u16x32(a);
        let vb = crate::avx512_v4::load_u16x32(b);
        let diff = _mm512_sub_epi16(_mm512_max_epu16(va, vb), _mm512_min_epu16(va, vb));
        let w = _mm512_min_epu16(
            _mm512_add_epi16(_mm512_srl_epi16(diff, shift_v), base_v),
            max_v,
        );
        crate::avx512_v4::store_u8x32(dst, _mm512_cvtepi16_epi8(w));
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn colours_nearest_mc<const MC: usize>(samples: &[u16], midpoints: &[u16; MC], out: &mut [u8]) {
    use core::arch::x86_64::*;
    let zero = _mm512_setzero_si512();
    let ones = _mm512_set1_epi16(1);
    let mut mids = [zero; MC];
    for j in 0..MC {
        mids[j] = _mm512_set1_epi16(midpoints[j] as i16);
    }
    let (cs, _) = samples.as_chunks::<32>();
    let (co, _) = out.as_chunks_mut::<32>();
    let groups = cs.len().min(co.len());
    for i in 0..groups {
        let v = crate::avx512_v4::load_u16x32(&cs[i]);
        let mut idx = zero;
        for j in 0..MC {
            let gt = _mm512_cmpgt_epu16_mask(v, mids[j]);
            idx = _mm512_mask_add_epi16(idx, gt, idx, ones);
        }
        crate::avx512_v4::store_u8x32(&mut co[i], _mm512_cvtepi16_epi8(idx));
    }
    if !samples.len().is_multiple_of(32)
        && let (Some(s), Some(o)) = (samples.last_chunk::<32>(), out.last_chunk_mut::<32>())
    {
        let v = crate::avx512_v4::load_u16x32(s);
        let mut idx = zero;
        for j in 0..MC {
            let gt = _mm512_cmpgt_epu16_mask(v, mids[j]);
            idx = _mm512_mask_add_epi16(idx, gt, idx, ones);
        }
        crate::avx512_v4::store_u8x32(o, _mm512_cvtepi16_epi8(idx));
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn colours_nearest_sorted_v4_impl(samples: &[u16], midpoints: &[u16], out: &mut [u8]) {
    let len = samples.len().min(out.len());
    if len < 32 {
        return;
    }
    let (samples, out) = (&samples[..len], &mut out[..len]);
    match midpoints {
        [m0] => colours_nearest_mc(samples, &[*m0], out),
        [m0, m1] => colours_nearest_mc(samples, &[*m0, *m1], out),
        [m0, m1, m2] => colours_nearest_mc(samples, &[*m0, *m1, *m2], out),
        [m0, m1, m2, m3] => colours_nearest_mc(samples, &[*m0, *m1, *m2, *m3], out),
        [m0, m1, m2, m3, m4] => colours_nearest_mc(samples, &[*m0, *m1, *m2, *m3, *m4], out),
        [m0, m1, m2, m3, m4, m5] => {
            colours_nearest_mc(samples, &[*m0, *m1, *m2, *m3, *m4, *m5], out);
        }
        [m0, m1, m2, m3, m4, m5, m6] => {
            colours_nearest_mc(samples, &[*m0, *m1, *m2, *m3, *m4, *m5, *m6], out);
        }
        _ => {}
    }
}
