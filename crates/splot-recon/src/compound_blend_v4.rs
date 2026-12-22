// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `x86-64-v4` AVX-512 equal-weight compound average blend kernels (pure L1 ZMM, zero multiplies).

use crate::{KernelSelection, ReconSample};

/// Blends equal-weight (`mask == 32`) compound `i32` predictions into a strided `u8` or `u16` output block (`w >= 32`).
#[inline]
pub fn blend_compound_uniform_v4<T: ReconSample>(
    kernels: KernelSelection,
    [pred0, pred1]: [&[i32]; 2],
    (w, h): (usize, usize),
    (mask, shift, max_sample): (i32, u32, i32),
    (output, stride): (&mut [T], usize),
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && w >= 32
        && h > 0
        && mask == 32
        && shift == 10
    {
        if let Some(o) = T::u8_slice_mut(output) {
            return crate::avx512_v4::compound_blend_uniform_u8(
                v4, pred0, pred1, w, h, max_sample, o, stride,
            );
        }
        if let Some(o) = T::u16_slice_mut(output) {
            return crate::avx512_v4::compound_blend_uniform_u16(
                v4, pred0, pred1, w, h, max_sample, o, stride,
            );
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (
        kernels, pred0, pred1, w, h, mask, shift, max_sample, output, stride,
    );
    false
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
fn blend16_equal(
    l: core::arch::x86_64::__m512i,
    r: core::arch::x86_64::__m512i,
    round_v: core::arch::x86_64::__m512i,
    zero: core::arch::x86_64::__m512i,
    max_v: core::arch::x86_64::__m512i,
) -> core::arch::x86_64::__m512i {
    use core::arch::x86_64::*;
    let sum = _mm512_add_epi32(_mm512_add_epi32(l, r), round_v);
    let shifted = _mm512_srai_epi32::<5>(sum);
    _mm512_min_epi32(_mm512_max_epi32(shifted, zero), max_v)
}

#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
#[expect(clippy::too_many_arguments)]
fn blend_uniform_v4<const IS_U8: bool>(
    pred0: &[i32],
    pred1: &[i32],
    w: usize,
    h: usize,
    max_sample: i32,
    out8: &mut [u8],
    out16: &mut [u16],
    stride: usize,
) -> bool {
    use core::arch::x86_64::*;
    if w < 32 || h == 0 || stride < w {
        return false;
    }
    let (Some(total), Some(out_req)) = (
        w.checked_mul(h),
        (h - 1).checked_mul(stride).and_then(|v| v.checked_add(w)),
    ) else {
        return false;
    };
    let (Some(p0), Some(p1)) = (pred0.get(..total), pred1.get(..total)) else {
        return false;
    };
    let out_len = if IS_U8 { out8.len() } else { out16.len() };
    if out_len < out_req {
        return false;
    }
    let zero = _mm512_setzero_si512();
    let round_v = _mm512_set1_epi32(16);
    let max_v = _mm512_set1_epi32(max_sample);
    if w == 32 {
        let (c0, _) = p0.as_chunks::<32>();
        let (c1, _) = p1.as_chunks::<32>();
        let rows = h.min(c0.len()).min(c1.len());
        for y in 0..rows {
            let (Some(a0), Some(a1), Some(b0), Some(b1)) = (
                c0[y].first_chunk::<16>(),
                c0[y][16..].first_chunk::<16>(),
                c1[y].first_chunk::<16>(),
                c1[y][16..].first_chunk::<16>(),
            ) else {
                return false;
            };
            let v0 = blend16_equal(
                crate::avx512_v4::load_i32x16(a0),
                crate::avx512_v4::load_i32x16(b0),
                round_v,
                zero,
                max_v,
            );
            let v1 = blend16_equal(
                crate::avx512_v4::load_i32x16(a1),
                crate::avx512_v4::load_i32x16(b1),
                round_v,
                zero,
                max_v,
            );
            let at = y * stride;
            if IS_U8 {
                crate::avx512_v4::store_u8x16_at(out8, at, _mm512_cvtepi32_epi8(v0));
                crate::avx512_v4::store_u8x16_at(out8, at + 16, _mm512_cvtepi32_epi8(v1));
            } else {
                crate::avx512_v4::store_u16x16_at(out16, at, _mm512_cvtepi32_epi16(v0));
                crate::avx512_v4::store_u16x16_at(out16, at + 16, _mm512_cvtepi32_epi16(v1));
            }
        }
        return true;
    }
    let has_tail = !w.is_multiple_of(16);
    for y in 0..h {
        let pbase = y * w;
        let obase = y * stride;
        let (Some(r0), Some(r1)) = (p0.get(pbase..pbase + w), p1.get(pbase..pbase + w)) else {
            return false;
        };
        let (c0, _) = r0.as_chunks::<16>();
        let (c1, _) = r1.as_chunks::<16>();
        let groups = c0.len().min(c1.len());
        for i in 0..groups {
            let v = blend16_equal(
                crate::avx512_v4::load_i32x16(&c0[i]),
                crate::avx512_v4::load_i32x16(&c1[i]),
                round_v,
                zero,
                max_v,
            );
            let at = obase + i * 16;
            if IS_U8 {
                crate::avx512_v4::store_u8x16_at(out8, at, _mm512_cvtepi32_epi8(v));
            } else {
                crate::avx512_v4::store_u16x16_at(out16, at, _mm512_cvtepi32_epi16(v));
            }
        }
        if has_tail && let (Some(a), Some(b)) = (r0.last_chunk::<16>(), r1.last_chunk::<16>()) {
            let v = blend16_equal(
                crate::avx512_v4::load_i32x16(a),
                crate::avx512_v4::load_i32x16(b),
                round_v,
                zero,
                max_v,
            );
            let at = obase + w - 16;
            if IS_U8 {
                crate::avx512_v4::store_u8x16_at(out8, at, _mm512_cvtepi32_epi8(v));
            } else {
                crate::avx512_v4::store_u16x16_at(out16, at, _mm512_cvtepi32_epi16(v));
            }
        }
    }
    true
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn blend_compound_uniform_u8_v4_impl(
    pred0: &[i32],
    pred1: &[i32],
    w: usize,
    h: usize,
    max_sample: i32,
    output: &mut [u8],
    stride: usize,
) -> bool {
    blend_uniform_v4::<true>(pred0, pred1, w, h, max_sample, output, &mut [], stride)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn blend_compound_uniform_u16_v4_impl(
    pred0: &[i32],
    pred1: &[i32],
    w: usize,
    h: usize,
    max_sample: i32,
    output: &mut [u16],
    stride: usize,
) -> bool {
    blend_uniform_v4::<false>(pred0, pred1, w, h, max_sample, &mut [], output, stride)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compound_blend_v4_matches_scalar() {
        let Some(resolved) =
            splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).ok()
        else {
            return;
        };
        let kernels = KernelSelection::of(resolved);
        #[cfg(target_arch = "x86_64")]
        if std::env::var_os("SPLOT_REQUIRE_AVX512").is_some() {
            assert!(
                kernels.avx512_v4().is_some(),
                "SPLOT_REQUIRE_AVX512 set without Avx512V4"
            );
        }
        let expect_v4 = kernels.has_avx512_v4();
        let mut seed = 0xDEAD_BEEF_4242_1337u64;
        for &(w, h) in &[(32, 8), (32, 32), (40, 16), (64, 32)] {
            let p0: Vec<i32> = (0..w * h)
                .map(|_| (crate::lcg_next(&mut seed) as i32 % 40_000) - 8_000)
                .collect();
            let p1: Vec<i32> = (0..w * h)
                .map(|_| (crate::lcg_next(&mut seed) as i32 % 40_000) - 8_000)
                .collect();
            let stride = w + 5;
            let mut out8 = vec![0u8; h * stride];
            let ran8 = blend_compound_uniform_v4(
                kernels,
                [&p0, &p1],
                (w, h),
                (32, 10, 255),
                (&mut out8, stride),
            );
            assert_eq!(ran8, expect_v4, "u8 dispatch mismatch at {w}x{h}");
            if ran8 {
                for y in 0..h {
                    for x in 0..w {
                        let (l, r) = (p0[y * w + x], p1[y * w + x]);
                        let exp = ((32 * (l - r) + (r << 6) + 512) >> 10).clamp(0, 255) as u8;
                        assert_eq!(out8[y * stride + x], exp);
                    }
                }
            }
            let mut out16 = vec![0u16; h * stride];
            let ran16 = blend_compound_uniform_v4(
                kernels,
                [&p0, &p1],
                (w, h),
                (32, 10, 1023),
                (&mut out16, stride),
            );
            assert_eq!(ran16, expect_v4, "u16 dispatch mismatch at {w}x{h}");
            if ran16 {
                for y in 0..h {
                    for x in 0..w {
                        let (l, r) = (p0[y * w + x], p1[y * w + x]);
                        let exp = ((32 * (l - r) + (r << 6) + 512) >> 10).clamp(0, 1023) as u16;
                        assert_eq!(out16[y * stride + x], exp);
                    }
                }
            }
        }
    }
}
