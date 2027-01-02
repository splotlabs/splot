// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 Annex D.5 alpha blending within the intersection of texture and alpha rows.
#![allow(clippy::missing_errors_doc, reason = "contexts named at return sites")]

use fearless_simd::{Simd, i32x8, prelude::*, u8x16, u16x8, u16x16, u32x8, u64x4};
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
        if Some(width) == src_w.checked_mul(step) {
            out.copy_from_slice(&source[(first / step) as usize..][..out.len()]); // splot-copy-ok: place a native row in the presentation canvas
            return Ok(());
        }
        splot_core::with_simd!(backend, simd => splot_core::in_scope!(simd, {
            let (wid, delta) = (u64::from(width), u64::from(step) * u64::from(src_w));
            let first_num = u64::from(first) * u64::from(src_w);
            let (mut idx, mut phase) = (first_num / wid, first_num % wid);
            if width == src_w && step == 2 {
                let (chunks16, rest) = out.as_chunks_mut::<16>();
                let source = &source[first as usize..];
                for (dst, src) in chunks16.iter_mut().zip(source.chunks(32)) {
                    let lo = T::load16(simd, &group(src));
                    let hi = T::load16(simd, &group(src.get(16..).unwrap_or(&[])));
                    T::store16(simd, simd.unzip_low_u16x16(lo, hi), dst);
                }
                let tail = source.get(chunks16.len() * 32..).unwrap_or_default();
                for (dst, src) in rest.chunks_mut(8).zip(tail.chunks(16)) {
                    let lo = T::load8(simd, &group(src));
                    let hi = T::load8(simd, &group(src.get(8..).unwrap_or(&[])));
                    store(simd, simd.unzip_low_u16x8(lo, hi), dst);
                }
            } else if delta * 2 == wid && phase < delta {
                let src = &source[idx as usize..];
                let (full, tail) = out.as_chunks_mut::<16>();
                for (dst, src) in full.iter_mut().zip(src.as_chunks::<8>().0) {
                    let v = T::load8(simd, src);
                    let (lo, hi) = (simd.zip_low_u16x8(v, v), simd.zip_high_u16x8(v, v));
                    T::store16(simd, simd.combine_u16x8(lo, hi), dst);
                }
                for (dst, part) in tail.chunks_mut(8).zip(src[full.len() * 8..].chunks(4)) {
                    let v = T::load8(simd, &group(part));
                    store(simd, simd.zip_low_u16x8(v, v), dst);
                }
            } else if delta / wid <= 16 {
                let (offsets, thresh, adv, frac) = step_table(wid, delta);
                let (offsets, thresh) = (
                    u32x8::load_array(simd, offsets),
                    u32x8::load_array(simd, thresh),
                );
                let lane_id = u32x8::load_array(simd, [0, 1, 2, 3, 4, 5, 6, 7]);
                for dst in out.chunks_mut(8) {
                    let rel = u32x8::splat(simd, phase as u32)
                        .simd_ge(thresh)
                        .select(offsets + 1, offsets);
                    if delta <= wid || rel.to_array()[dst.len() - 1] < 8 {
                        let s = T::load8(simd, &group(&source[idx as usize..])).bitcast::<u8x16<_>>();
                        store(simd, s.swizzle_dyn_precise(byte_pairs(simd, rel)).bitcast(), dst);
                    } else {
                        let rel_arr = rel.to_array();
                        let mut val = u8x16::splat(simd, 0);
                        let active = lane_id.simd_lt(u32x8::splat(simd, dst.len() as u32));
                        let mut lane = 0;
                        while lane < dst.len() {
                            let w_off = rel_arr[lane];
                            let d = rel - u32x8::splat(simd, w_off);
                            let in_win = d.simd_lt(u32x8::splat(simd, 8)) & active;
                            let s = T::load8(simd, &group(&source[idx as usize + w_off as usize..]))
                                .bitcast::<u8x16<_>>();
                            let sel = byte_pairs(simd, in_win.select(d, u32x8::splat(simd, 64)));
                            val |= s.swizzle_dyn_precise(sel);
                            lane += (in_win.to_bitmask() as u8).count_ones() as usize;
                        }
                        store(simd, val.bitcast(), dst);
                    }
                    step_pos(&mut idx, &mut phase, adv, frac, wid);
                }
            } else {
                let (step_q, step_r) = (delta / wid, delta % wid);
                let last = (source.len() - 1) as u64;
                for dst in out.chunks_mut(8) {
                    let mut cur = (idx, phase);
                    let gathered = splot_core::simd::lanes_from_fn::<T, 8>(|k| {
                        let sample = source[cur.0.min(last) as usize];
                        if k < dst.len() {
                            step_pos(&mut cur.0, &mut cur.1, step_q, step_r, wid);
                        }
                        sample
                    });
                    (idx, phase) = cur;
                    store(simd, T::load8(simd, &gathered), dst);
                }
            }
        }));
        Ok(())
    }
}

#[inline(always)]
fn step_pos(idx: &mut u64, phase: &mut u64, adv: u64, frac: u64, wid: u64) {
    *idx += adv;
    *phase += frac;
    if *phase >= wid {
        *phase -= wid;
        *idx += 1;
    }
}

#[inline(always)]
fn step_table(wid: u64, delta: u64) -> ([u32; 8], [u32; 8], u64, u64) {
    let (step_q, step_r) = (delta / wid, delta % wid);
    let (mut offsets, mut thresh) = ([0u32; 8], [0u32; 8]);
    let (mut adv, mut frac) = (0u64, 0u64);
    for (off, th) in offsets.iter_mut().zip(&mut thresh) {
        (*off, *th) = (adv as u32, (wid - frac) as u32);
        step_pos(&mut adv, &mut frac, step_q, step_r, wid);
    }
    (offsets, thresh, adv, frac)
}

#[inline(always)]
fn byte_pairs<S: Simd>(simd: S, rel: u32x8<S>) -> u8x16<S> {
    let (lo, hi) = simd.split_u32x8(rel);
    (simd.narrow_u32x4(lo, hi) * 0x0202 + u16::from_ne_bytes([0, 1])).bitcast()
}

#[inline(always)]
fn group<T: IntraLaneSample, const N: usize>(src: &[T]) -> [T; N] {
    src.first_chunk()
        .copied()
        .unwrap_or_else(|| crate::sample_range::zero_padded_group(src))
}

/// Center u16 samples for signed dot products and undo that offset using the weight sum.
/// Interleaving each half separately requires swapping the middle groups after narrowing.
fn blend<S: Simd, T: IntraLaneSample, A: IntraLaneSample>(
    simd: S,
    canvas: &mut [T],
    texture: &[T],
    alpha: &[A],
    depth: u32,
) {
    splot_core::in_scope!(simd, {
        let apply = |dst: &mut [T; 16], src: &[T; 16], mask: &[A; 16]| {
            splot_core::in_scope!(simd, {
                let (bg, fg, w) = (
                    T::load16(simd, dst),
                    T::load16(simd, src),
                    A::load16(simd, mask),
                );
                let mixed = if T::MAX_VALUE == 255 && A::MAX_VALUE == 255 {
                    ((bg << 8) + (fg - bg) * w + 128) >> 8
                } else {
                    let scale = 1u16 << depth;
                    let bias = 32768u16;
                    let pairs = |a: u16x16<S>, b: u16x16<S>| {
                        splot_core::in_scope!(simd, {
                            let (a0, a1) = a.cast_signed().split();
                            let (b0, b1) = b.cast_signed().split();
                            let (lo0, hi0) = a0.interleave(b0);
                            let (lo1, hi1) = a1.interleave(b1);
                            (lo0.combine(lo1), hi0.combine(hi1))
                        })
                    };
                    let (lo, hi) = pairs(bg ^ bias, fg ^ bias);
                    let (wl, wh) = pairs(u16x16::splat(simd, scale) - w, w);
                    let round = |v: i32x8<S>| {
                        ((v + (i32::from(bias) << depth) + i32::from(scale / 2)) >> depth)
                            .cast_unsigned()
                    };
                    let out = round(lo.pairwise_dot_product(wl))
                        .narrow(round(hi.pairwise_dot_product(wh)));
                    let [g0, g2, g1, g3] = *out.bitcast::<u64x4<S>>().as_array();
                    u64x4::load_array(simd, [g0, g1, g2, g3]).bitcast::<u16x16<S>>()
                };
                T::store16(simd, mixed, dst);
            });
        };
        let (out, tail) = canvas.as_chunks_mut::<16>();
        let (fg, fg_tail) = texture.as_chunks::<16>();
        let (weights, w_tail) = alpha.as_chunks::<16>();
        for ((dst, src), mask) in out.iter_mut().zip(fg).zip(weights) {
            apply(dst, src, mask);
        }
        crate::sample_range::map_tail(tail, fg_tail, w_tail, apply);
    });
}

#[inline(always)]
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

        fn check_blend<T: AtlasSample>(be: SimdBackend, mask: u16, ad: u8) {
            let amax = 1u32 << ad;
            let mut rng = 0x75ed_c04au32;
            for pat in 0..4 {
                let mut row = |off: usize, lim: u16| {
                    core::array::from_fn::<_, 33, _>(|i| match pat {
                        0 => 0,
                        1 => lim,
                        2 => [0, lim][(i + off) & 1],
                        _ => {
                            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                            (rng >> 16) as u16 & lim
                        }
                    })
                };
                let sample = |s| T::try_from_u16(s).unwrap();
                let init = row(0, mask).map(sample);
                let tex = row(1, mask).map(sample);
                let alpha = row(0, amax as u16 - 1);
                let bytes = alpha.map(|a| a as u8);
                for len in 0..=33 {
                    let mut out = init;
                    let row = if ad == 8 {
                        AtlasAlphaRow::Eight(&bytes[..len])
                    } else {
                        AtlasAlphaRow::Ten(&alpha[..len])
                    };
                    T::blend_atlas_row(be, &mut out[..len], &tex[..len], row).unwrap();
                    for (i, &s) in out.iter().enumerate() {
                        let [bg, fg] = [init[i], tex[i]].map(|s| u32::from(s.to_u16()));
                        let want = if i < len {
                            let a = u32::from(alpha[i]);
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
            let guard = T::try_from_u16(251).unwrap();
            let ws = [
                1u32,
                18,
                36,
                82,
                192,
                230,
                288,
                384,
                524,
                576,
                1152,
                u32::MAX,
            ];
            for pat in 0..4u8 {
                let src: Vec<T> = (0..576u32)
                    .map(|i| {
                        let v = match pat {
                            0 => 0,
                            1 => mask,
                            2 => [0, mask][(i & 1) as usize],
                            _ => (i.wrapping_mul(193).wrapping_add(37) as u16) & mask,
                        };
                        T::try_from_u16(v).unwrap()
                    })
                    .collect();
                for w in ws {
                    for step in [1u32, 2] {
                        for first in [0u32, 1, 2, 7, 15, w.saturating_sub(9), w - 1] {
                            for len in [0, 1, 3, 7, 8, 9, 15, 16, 17, 31, 33] {
                                if first >= w || len > (w - first).div_ceil(step) as usize {
                                    continue;
                                }
                                let mut out = vec![guard; len + 2];
                                T::nearest_atlas_row(
                                    be,
                                    &mut out[1..=len],
                                    &src,
                                    w,
                                    first,
                                    step == 2,
                                )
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
        }

        baseline_simd!(simd => {
            let (mut luma, mut chroma) = ([20u8; 3], [20u16; 3]);
            blend(simd, &mut luma, &[220; 3], &[0u8, 128, 255], 8);
            blend(simd, &mut chroma, &[220; 3], &[0u8, 128, 255], 8);
            assert_eq!((luma, chroma), ([20, 120, 219], [20, 120, 219]));
        });
        for policy in [SimdPolicy::Auto, SimdPolicy::Sse2, SimdPolicy::Avx2] {
            if let Ok(backend) = resolve_backend(policy) {
                for ad in [8, 10] {
                    check_blend::<u8>(backend, 255, ad);
                    for mask in [255, 1023, u16::MAX] {
                        check_blend::<u16>(backend, mask, ad);
                    }
                }
                check_nearest::<u8>(backend, 255);
                check_nearest::<u16>(backend, 1023);
            }
        }
    }
}
