// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 Annex D.5 alpha blending within the intersection of texture and alpha rows.
#![allow(clippy::missing_errors_doc, reason = "contexts named at return sites")]

use fearless_simd::{Simd, prelude::*, u8x16, u16x8, u32x4, u32x8};
use splot_core::simd::SimdBackend;

use crate::error::{len_err, ovf};
use crate::{ReconError, ReconSample, Result, intra_dc_math::IntraLaneSample};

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
            return Err(ReconError::ZeroDimension {
                field: "atlas source width",
            });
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
                for (grp, dst) in out.chunks_mut(8).enumerate() {
                    let s = first as usize + grp * 16;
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
        for ((out, fg), mask) in canvas
            .chunks_mut(8)
            .zip(texture.chunks(8))
            .zip(alpha.chunks(8))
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
