// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 Annex D.5 alpha blending within the intersection of texture and alpha rows.
#![allow(clippy::missing_errors_doc, reason = "contexts named at return sites")]

use fearless_simd::{Simd, prelude::*, u8x16, u16x8, u16x16, u32x4, u32x8};
use splot_core::simd::SimdBackend;

use crate::error::{len_err, ovf};
use crate::{ReconSample, Result, intra_dc_math::IntraLaneSample};

/// Samples from the visible part of an alpha plane row.
#[derive(Clone, Copy, Debug)]
pub enum AtlasAlphaRow<'a> {
    /// Eight-bit samples.
    Eight(&'a [u8]),
    /// Ten-bit samples in the low ten bits of each word.
    Ten(&'a [u16]),
}

/// Decoded samples that support atlas composition.
pub trait AtlasSample: ReconSample {
    /// Blends aligned texture and alpha rows into the destination with Annex D.5 rounding.
    fn blend_atlas_row(
        backend: SimdBackend,
        canvas: &mut [Self],
        texture: &[Self],
        alpha: AtlasAlphaRow<'_>,
    ) -> Result<()>;

    /// Resamples one clipped run by selecting the sample at floor(x * source width / target width).
    fn nearest_atlas_row(
        backend: SimdBackend,
        out: &mut [Self],
        source: &[Self],
        width: u32,
        first: u32,
        subsampled_x: bool,
    ) -> Result<()>;
}

impl<T: IntraLaneSample> AtlasSample for T {
    fn blend_atlas_row(
        backend: SimdBackend,
        canvas: &mut [T],
        texture: &[T],
        alpha: AtlasAlphaRow<'_>,
    ) -> Result<()> {
        let alen = match alpha {
            AtlasAlphaRow::Eight(row) => row.len(),
            AtlasAlphaRow::Ten(row) => row.len(),
        };
        for len in [texture.len(), alen] {
            if len != canvas.len() {
                return Err(len_err(canvas.len(), len));
            }
        }
        splot_core::with_simd!(backend, simd => match alpha {
            AtlasAlphaRow::Eight(row) => blend(simd, canvas, texture, row, 8),
            AtlasAlphaRow::Ten(row) => blend(simd, canvas, texture, row, 10),
        });
        Ok(())
    }

    fn nearest_atlas_row(
        backend: SimdBackend,
        out: &mut [T],
        source: &[T],
        width: u32,
        first: u32,
        subsampled_x: bool,
    ) -> Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        if source.is_empty() {
            return Err(crate::error::zero_dim("atlas source width"));
        }
        let src_w = u32::try_from(source.len()).map_err(|_| ovf("atlas source width"))?;
        let step = 1 + u32::from(subsampled_x);
        let avail = width.saturating_sub(first).div_ceil(step) as usize;
        if out.len() > avail {
            return Err(len_err(out.len(), avail));
        }
        if width == src_w && step == 1 {
            out.copy_from_slice(&source[first as usize..][..out.len()]); // splot-copy-ok: place a native row in the presentation canvas
            return Ok(());
        }
        splot_core::with_simd!(backend, simd => splot_core::in_scope!(simd, {
            let (wid, delta) = (u64::from(width), u64::from(step) * u64::from(src_w));
            let first_num = u64::from(first) * u64::from(src_w);
            let (mut idx, mut phase) = (first_num / wid, first_num % wid);
            if width == src_w && step == 2 {
                let (chunks16, rest) = out.as_chunks_mut::<16>();
                for i in 0..chunks16.len() {
                    let s = first as usize + i * 32;
                    let lo = load16(simd, &source[s..]);
                    let hi = load16(simd, source.get(s + 16..).unwrap_or(&[]));
                    T::store16(simd, simd.unzip_low_u16x16(lo, hi), &mut chunks16[i]);
                }
                let base = first as usize + chunks16.len() * 32;
                for (grp, dst) in rest.chunks_mut(8).enumerate() {
                    let s = base + grp * 16;
                    let lo = load(simd, &source[s..]);
                    let hi = load(simd, source.get(s + 8..).unwrap_or(&[]));
                    store(simd, simd.unzip_low_u16x8(lo, hi), dst);
                }
            } else if delta <= wid {
                let (mut offsets, mut thresh) = ([0u32; 8], [0u32; 8]);
                let (mut adv, mut frac) = (0u64, 0u64);
                for (off, th) in offsets.iter_mut().zip(&mut thresh) {
                    (*off, *th) = (adv as u32, (wid - frac) as u32);
                    frac += delta;
                    if frac >= wid {
                        frac -= wid;
                        adv += 1;
                    }
                }
                let (offsets, thresh) = (u32x8::load_array(simd, offsets), u32x8::load_array(simd, thresh));
                let shuf = |ph: u64| {
                    let cross = u32x8::splat(simd, ph as u32).simd_ge(thresh);
                    let (lo, hi) = simd.split_u32x8(offsets + cross.select(u32x8::splat(simd, 1), u32x8::splat(simd, 0)));
                    (simd.narrow_u32x4(lo, hi) * 0x0202 + u16::from_ne_bytes([0, 1])).bitcast::<u8x16<_>>()
                };
                let write_grp = |dst: &mut [T], at: u64, mask| {
                    let s = load(simd, &source[at as usize..]).bitcast::<u8x16<_>>();
                    store(simd, s.swizzle_dyn_precise(mask).bitcast(), dst);
                };
                if frac == 0 {
                    let mask = shuf(phase);
                    for dst in out.chunks_mut(8) {
                        write_grp(dst, idx, mask);
                        idx += adv;
                    }
                } else {
                    for dst in out.chunks_mut(8) {
                        write_grp(dst, idx, shuf(phase));
                        idx += adv;
                        phase += frac;
                        if phase >= wid {
                            phase -= wid;
                            idx += 1;
                        }
                    }
                }
            } else {
                let (step_q, step_r) = (delta / wid, delta % wid);
                for dst in out.chunks_mut(8) {
                    let mut indices = [0; 8];
                    for slot in indices.iter_mut().take(dst.len()) {
                        *slot = idx as usize;
                        idx += step_q;
                        phase += step_r;
                        if phase >= wid {
                            phase -= wid;
                            idx += 1;
                        }
                    }
                    let (mut val, mut lane) = (u8x16::splat(simd, 0), 0);
                    while lane < dst.len() {
                        let (start, mut sel) = (indices[lane], [0x80; 16]);
                        while lane < dst.len() && indices[lane] - start < 8 {
                            let byte = 2 * (indices[lane] - start) as u8;
                            (sel[2 * lane], sel[2 * lane + 1]) = (byte, byte + 1);
                            lane += 1;
                        }
                        let s = load(simd, &source[start..]).bitcast::<u8x16<_>>();
                        val |= s.swizzle_dyn_precise(u8x16::load_array(simd, sel));
                    }
                    store(simd, val.bitcast(), dst);
                }
            }
        }));
        Ok(())
    }
}

fn load<S: Simd, T: IntraLaneSample>(simd: S, src: &[T]) -> u16x8<S> {
    if let Some(full) = src.first_chunk::<8>() {
        return T::load8(simd, full);
    }
    let mut padded = [T::default(); 8];
    padded[..src.len()].copy_from_slice(src); // splot-copy-ok: pad a partial SIMD load
    T::load8(simd, &padded)
}

fn load16<S: Simd, T: IntraLaneSample>(simd: S, src: &[T]) -> u16x16<S> {
    if let Some(full) = src.first_chunk::<16>() {
        return T::load16(simd, full);
    }
    let mut padded = [T::default(); 16];
    let n = src.len().min(16);
    padded[..n].copy_from_slice(&src[..n]); // splot-copy-ok: pad a partial SIMD load
    T::load16(simd, &padded)
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    /// Blends 16 10-bit/mixed samples via 256-bit `vpmulld` + `vpackusdw`.
    #[inline]
    fn blend_wide16_avx2(
        t: Avx2,
        bg: u16x16<fearless_simd::Avx2>,
        fg: u16x16<fearless_simd::Avx2>,
        wts: u16x16<fearless_simd::Avx2>,
        depth: u32,
    ) -> u16x16<fearless_simd::Avx2> {
        use core::arch::x86_64::{
            __m256i, _mm256_add_epi32, _mm256_castsi256_si128, _mm256_cvtepu16_epi32,
            _mm256_extracti128_si256, _mm256_mullo_epi32, _mm256_packus_epi32,
            _mm256_permute4x64_epi64, _mm256_set1_epi32, _mm256_slli_epi32, _mm256_srli_epi32,
            _mm256_sub_epi32,
        };
        use fearless_simd::SimdInto;
        let bg_v: __m256i = bg.into();
        let fg_v: __m256i = fg.into();
        let w_v: __m256i = wts.into();
        let bg_lo = _mm256_cvtepu16_epi32(_mm256_castsi256_si128(bg_v));
        let fg_lo = _mm256_cvtepu16_epi32(_mm256_castsi256_si128(fg_v));
        let w_lo = _mm256_cvtepu16_epi32(_mm256_castsi256_si128(w_v));
        let bg_hi = _mm256_cvtepu16_epi32(_mm256_extracti128_si256::<1>(bg_v));
        let fg_hi = _mm256_cvtepu16_epi32(_mm256_extracti128_si256::<1>(fg_v));
        let w_hi = _mm256_cvtepu16_epi32(_mm256_extracti128_si256::<1>(w_v));
        let (res_lo, res_hi) = if depth == 8 {
            let bias = _mm256_set1_epi32(128);
            let lo = _mm256_srli_epi32::<8>(_mm256_add_epi32(
                _mm256_add_epi32(
                    _mm256_slli_epi32::<8>(bg_lo),
                    _mm256_mullo_epi32(_mm256_sub_epi32(fg_lo, bg_lo), w_lo),
                ),
                bias,
            ));
            let hi = _mm256_srli_epi32::<8>(_mm256_add_epi32(
                _mm256_add_epi32(
                    _mm256_slli_epi32::<8>(bg_hi),
                    _mm256_mullo_epi32(_mm256_sub_epi32(fg_hi, bg_hi), w_hi),
                ),
                bias,
            ));
            (lo, hi)
        } else {
            let bias = _mm256_set1_epi32(512);
            let lo = _mm256_srli_epi32::<10>(_mm256_add_epi32(
                _mm256_add_epi32(
                    _mm256_slli_epi32::<10>(bg_lo),
                    _mm256_mullo_epi32(_mm256_sub_epi32(fg_lo, bg_lo), w_lo),
                ),
                bias,
            ));
            let hi = _mm256_srli_epi32::<10>(_mm256_add_epi32(
                _mm256_add_epi32(
                    _mm256_slli_epi32::<10>(bg_hi),
                    _mm256_mullo_epi32(_mm256_sub_epi32(fg_hi, bg_hi), w_hi),
                ),
                bias,
            ));
            (lo, hi)
        };
        _mm256_permute4x64_epi64::<0xD8>(_mm256_packus_epi32(res_lo, res_hi)).simd_into(t)
    }
);

fn blend<S: Simd, T: IntraLaneSample, A: IntraLaneSample>(
    simd: S,
    canvas: &mut [T],
    texture: &[T],
    alpha: &[A],
    depth: u32,
) {
    splot_core::in_scope!(simd, {
        let alpha_max = 1 << depth;
        let bias = u32x4::splat(simd, alpha_max / 2);
        let (out16, out_rest) = canvas.as_chunks_mut::<16>();
        let (fg16, fg_rest) = texture.as_chunks::<16>();
        let (al16, al_rest) = alpha.as_chunks::<16>();
        let n16 = out16.len().min(fg16.len()).min(al16.len());
        if T::MAX_VALUE == 255 && A::MAX_VALUE == 255 {
            let half = u16x16::splat(simd, 128);
            for i in 0..n16 {
                let wts = A::load16(simd, &al16[i]);
                let bg = T::load16(simd, &out16[i]);
                let front = T::load16(simd, &fg16[i]);
                let res = ((bg << 8) + (front - bg) * wts + half) >> 8;
                T::store16(simd, res, &mut out16[i]);
            }
        } else {
            #[cfg(target_arch = "x86_64")]
            let handled = if let Some(t) = simd.level().as_avx2() {
                for i in 0..n16 {
                    let wts = A::load16(t, &al16[i]);
                    let bg = T::load16(t, &out16[i]);
                    let front = T::load16(t, &fg16[i]);
                    let res = blend_wide16_avx2(t, bg, front, wts, depth);
                    T::store16(t, res, &mut out16[i]);
                }
                true
            } else {
                false
            };
            #[cfg(not(target_arch = "x86_64"))]
            let handled = false;
            if !handled {
                let amax16 = u16x8::splat(simd, alpha_max as u16);
                for i in 0..n16 {
                    for half in 0..2 {
                        let off = half * 8;
                        let wts = load(simd, &al16[i][off..off + 8]);
                        let bg = load(simd, &out16[i][off..off + 8]);
                        let front = load(simd, &fg16[i][off..off + 8]);
                        let (bg_lo, bg_hi) = bg.widening_mul(amax16 - wts);
                        let (fg_lo, fg_hi) = front.widening_mul(wts);
                        let res = ((bg_lo + fg_lo + bias) >> depth)
                            .narrow((bg_hi + fg_hi + bias) >> depth);
                        store(simd, res, &mut out16[i][off..off + 8]);
                    }
                }
            }
        }
        for ((out, fg), mask) in out_rest
            .chunks_mut(8)
            .zip(fg_rest.chunks(8))
            .zip(al_rest.chunks(8))
        {
            let (wts, bg, front) = (load(simd, mask), load(simd, out), load(simd, fg));
            let res = if T::MAX_VALUE == 255 && A::MAX_VALUE == 255 {
                ((bg << 8) + (front - bg) * wts + u16x8::splat(simd, 128)) >> 8
            } else {
                let (bg_lo, bg_hi) = bg.widening_mul(u16x8::splat(simd, alpha_max as u16) - wts);
                let (fg_lo, fg_hi) = front.widening_mul(wts);
                ((bg_lo + fg_lo + bias) >> depth).narrow((bg_hi + fg_hi + bias) >> depth)
            };
            store(simd, res, out);
        }
    });
}

fn store<S: Simd, T: IntraLaneSample>(simd: S, value: u16x8<S>, out: &mut [T]) {
    if let Some(chunk) = out.first_chunk_mut::<8>() {
        T::store8(simd, value, chunk);
    } else {
        let mut padded = [T::default(); 8];
        T::store8(simd, value, &mut padded);
        out.copy_from_slice(&padded[..out.len()]); // splot-copy-ok: store only visible SIMD lanes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_and_nearest_atlas_rows_match_scalar_oracle() {
        use splot_core::simd::{SimdPolicy, resolve_backend};

        fn check_blend<T: AtlasSample>(depth: u8, ad: u8) {
            let (be, mask, amax) = (crate::test_backend(), (1u16 << depth) - 1, 1u32 << ad);
            let mut rng = 0x75ed_c04au32;
            let mut mk = |pat: u8, off: usize, lim: u16| -> Vec<u16> {
                (0..33)
                    .map(|i| match pat {
                        0 => 0,
                        1 => lim,
                        2 => lim * u16::from((i + off) % 2 == 1),
                        _ => {
                            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                            (rng >> 16) as u16 & lim
                        }
                    })
                    .collect()
            };
            for pat in 0..4u8 {
                let to_t = |v: Vec<u16>| {
                    v.into_iter()
                        .map(|s| T::try_from_u16(s).unwrap())
                        .collect::<Vec<_>>()
                };
                let (init, tex, alpha) = (
                    to_t(mk(pat, 0, mask)),
                    to_t(mk(pat, 1, mask)),
                    mk(pat, 0, amax as u16 - 1),
                );
                let bytes: Vec<u8> = alpha.iter().map(|&v| v as u8).collect();
                for len in [0, 1, 7, 8, 9, 15, 16, 17, 31, 32, 33] {
                    let mut out = init.clone();
                    let row = if ad == 8 {
                        AtlasAlphaRow::Eight(&bytes[..len])
                    } else {
                        AtlasAlphaRow::Ten(&alpha[..len])
                    };
                    T::blend_atlas_row(be, &mut out[..len], &tex[..len], row).unwrap();
                    for (i, &s) in out.iter().enumerate() {
                        let (bg, fg, a) = (
                            u32::from(init[i].to_u16()),
                            u32::from(tex[i].to_u16()),
                            u32::from(alpha[i]),
                        );
                        let want = if i < len {
                            ((amax - a) * bg + a * fg + amax / 2) >> ad
                        } else {
                            bg
                        };
                        assert_eq!(u32::from(s.to_u16()), want);
                    }
                }
            }
        }
        fn check_nearest<T: AtlasSample>(be: SimdBackend, mask: u16) {
            let src: Vec<_> = (0..80u16)
                .map(|i| T::try_from_u16((i * 193 + 37) & mask).unwrap())
                .collect();
            let guard = T::try_from_u16(251).unwrap();
            for w in [17u32, 80, 129, 160, u32::MAX] {
                for step in [1u32, 2] {
                    for first in [0u32, 1, 7, 15, w - 9, w - 1] {
                        for len in [0, 1, 7, 8, 9, 16, 17, 33] {
                            if len > (w - first).div_ceil(step) as usize {
                                continue;
                            }
                            let mut out = vec![guard; len + 2];
                            T::nearest_atlas_row(be, &mut out[1..=len], &src, w, first, step == 2)
                                .unwrap();
                            assert_eq!(
                                [out[0].to_u16(), out[len + 1].to_u16()],
                                [guard.to_u16(); 2]
                            );
                            for (i, &got) in out[1..=len].iter().enumerate() {
                                let idx = ((u64::from(first) + i as u64 * u64::from(step))
                                    * src.len() as u64
                                    / u64::from(w))
                                    as usize;
                                assert_eq!(got.to_u16(), src[idx].to_u16());
                            }
                        }
                    }
                }
            }
        }

        baseline_simd!(simd => {
            let (mut luma, mut chroma) = ([20u8; 3], [20u16; 3]);
            blend(simd, &mut luma, &[220; 3], &[0u8, 128, 255], 8);
            blend(simd, &mut chroma, &[220; 3], &[0u8, 128, 255], 8);
            assert_eq!((luma, chroma), ([20, 120, 219], [20, 120, 219]));
        });
        for ad in [8, 10] {
            check_blend::<u8>(8, ad);
            check_blend::<u16>(10, ad);
        }
        for policy in [SimdPolicy::Auto, SimdPolicy::Sse2, SimdPolicy::Avx2] {
            if let Ok(backend) = resolve_backend(policy) {
                check_nearest::<u8>(backend.backend(), 255);
                check_nearest::<u16>(backend.backend(), 1023);
            }
        }
    }
}
