// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Intra prediction costs and residuals from the original luma plane.

use fearless_simd::{
    Bytes as _, Simd, SimdBase as _, SimdCombine as _, SimdInt as _, SimdIntWiden as _,
    SimdWiden as _, u16x8, u16x16, u32x8, u64x4,
};
use splot_core::simd::SimdBackend;
use splot_recon::ReconSample;

use super::{BlockDims, load4x4, load8x2, rows4x4};

/// Loads the left border, including any extension, in groups of four or eight.
/// The final group overlaps if the extension has fewer than eight samples.
#[inline]
pub(crate) fn read_column<T: ReconSample>(samples: &[T], stride: usize, out: &mut [T]) {
    #[inline]
    fn gather<T: Copy, const N: usize>(samples: &[T], stride: usize, out: &mut [T]) {
        assert!(stride <= usize::MAX / N);
        let last = (N - 1) * stride;
        let load = {
            #[inline(always)]
            |i: usize| {
                let group = &samples[i * stride..][..=last];
                splot_core::simd::lanes_from_fn(
                    #[inline(always)]
                    |j| group[j * stride],
                )
            }
        };
        for (i, word) in out.as_chunks_mut::<N>().0.iter_mut().enumerate() {
            *word = load(i * N);
        }
        let n = out.len();
        if !n.is_multiple_of(N) {
            out[n - N..].copy_from_slice(&load(n - N));
        }
    }
    if out.len() >= 8 {
        gather::<T, 8>(samples, stride, out);
    } else {
        gather::<T, 4>(samples, stride, out);
    }
}

/// Visit 16 source samples and both directional predictions in raster order.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn source_packs<S: Simd, T: ReconSample>(
    simd: S,
    (src, stride): (&[T], usize),
    above: &[T],
    left: &[T],
    mut visit: impl FnMut(u16x16<S>, u16x16<S>, u16x16<S>),
) {
    match above.len() {
        4 => {
            let vertical = load4x4(simd, rows4x4(above, 0));
            for (i, col) in left.as_chunks::<4>().0.iter().enumerate() {
                let row = &src[i * 4 * stride..];
                let samples = load4x4(simd, rows4x4(row, stride));
                let side = u64x4::load_array(
                    simd,
                    splot_core::simd::lanes_from_fn(
                        #[inline(always)]
                        |j| u64::from(col[j].to_u16()) * 0x0001_0001_0001_0001,
                    ),
                );
                visit(samples, vertical, side.bitcast());
            }
        }
        8 => {
            let vertical = load8x2(simd, above, 0);
            let splat = {
                #[inline(always)]
                |v: T| u16x8::splat(simd, v.to_u16())
            };
            for (i, &[a, b]) in left.as_chunks::<2>().0.iter().enumerate() {
                let row = &src[i * 2 * stride..];
                visit(
                    load8x2(simd, row, stride),
                    vertical,
                    splat(a).combine(splat(b)),
                );
            }
        }
        16 => {
            let vertical = T::lanes(simd, &above.as_chunks().0[0]);
            for (y, l) in left.iter().enumerate() {
                let row = &src[y * stride..];
                let side = u16x16::splat(simd, l.to_u16());
                visit(T::lanes(simd, &row.as_chunks().0[0]), vertical, side);
            }
        }
        _ => {
            for (y, l) in left.iter().enumerate() {
                let row = &src[y * stride..][..above.len()];
                let side = u16x16::splat(simd, l.to_u16());
                for (s, a) in row
                    .as_chunks::<16>()
                    .0
                    .iter()
                    .zip(above.as_chunks::<16>().0)
                {
                    visit(T::lanes(simd, s), T::lanes(simd, a), side);
                }
            }
        }
    }
}

/// Return the least SAD and write the corresponding nonzero residual.
/// Strict comparisons break ties in DC, vertical, horizontal order.
pub(crate) fn source_intra<T: ReconSample>(
    backend: SimdBackend,
    (luma, stride, mid): (&[T], usize, u16),
    (x, y): (usize, usize),
    size: BlockDims,
    out: &mut [i32],
) -> u32 {
    let (w, h) = (size.width(), size.height());
    let at = y * stride + x;
    let src = (&luma[at..], stride);
    let mut left = [T::default(); 64];
    let left = &mut left[..h];
    let empty = [T::default(); 64];
    let above = if y > 0 {
        &luma[at - stride..][..w]
    } else {
        &empty[..w]
    };
    if x > 0 {
        read_column(&luma[at - 1..], stride, left);
    }
    let count = (if y > 0 { w } else { 0 } + if x > 0 { h } else { 0 }) as u32;
    crate::kernels::encode_simd!(Some(backend), simd => {
        let edges = (x > 0, y > 0);
        if w == 4 && h == 4 {
            best_residual(simd, src, (&above[..4], &left[..4]), edges, mid, count, &mut out[..16])
        } else {
            best_residual(simd, src, (above, left), edges, mid, count, out)
        }
    })
}

/// Each lane sums at most 64 absolute differences per strip. At 10 bits
/// this is at most 65,472. Signed word pairs suffice for all byte inputs,
/// and at 10 bits for 32 rows or fewer or more than one row per pack.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn mode_sads<S: Simd, T: ReconSample>(
    simd: S,
    src: (&[T], usize),
    above: &[T],
    left: &[T],
    flat: u16x16<S>,
) -> [u32; 3] {
    let mut full = [u32x8::splat(simd, 0); 3];
    for (c, a) in above.chunks(16).enumerate() {
        let input = (&src.0[c * 16..], src.1);
        let mut partial = [u16x16::splat(simd, 0); 3];
        source_packs(
            simd,
            input,
            a,
            left,
            #[inline(always)]
            |s, a, l| {
                partial[0] += (s - flat).cast_signed().unsigned_abs();
                partial[1] += (s - a).cast_signed().unsigned_abs();
                partial[2] += (s - l).cast_signed().unsigned_abs();
            },
        );
        for (dst, sums) in full.iter_mut().zip(partial) {
            if T::MAX_VALUE == 255 || left.len() <= 32 || a.len() < 16 {
                *dst += sums.cast_signed().pairwise_widening_add().cast_unsigned();
            } else {
                let (lo, hi) = sums.widen();
                *dst += lo + hi;
            }
        }
    }
    full.map(u32x8::reduce_sum)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn best_residual<S: Simd, T: ReconSample>(
    simd: S,
    src: (&[T], usize),
    (above, left): (&[T], &[T]),
    (has_left, has_top): (bool, bool),
    mid: u16,
    count: u32,
    out: &mut [i32],
) -> u32 {
    let mut edge = u16x16::splat(simd, 0);
    for values in [above, left] {
        if values.len() < 16 {
            edge += super::load_last16(simd, values);
        } else {
            for pack in values.as_chunks::<16>().0 {
                edge += T::lanes(simd, pack);
            }
        }
    }
    let sum = edge.cast_signed().pairwise_widening_add().reduce_sum() as u32;
    let dc = (sum + count / 2)
        .checked_div(count)
        .map_or(mid, |v| v as u16);
    let flat = u16x16::splat(simd, dc);
    let [mut best, vertical, horizontal] = mode_sads(simd, src, above, left, flat);
    let top = has_top && vertical < best;
    if top {
        best = vertical;
    }
    let side = has_left && horizontal < best;
    if side {
        best = horizontal;
    }
    if best > 0 {
        let mut chunks = out[..above.len() * left.len()]
            .as_chunks_mut::<16>()
            .0
            .iter_mut();
        source_packs(
            simd,
            src,
            above,
            left,
            #[inline(always)]
            |s, a, l| {
                let p = if side {
                    l
                } else if top {
                    a
                } else {
                    flat
                };
                let (lo, hi) = (s - p).cast_signed().widen();
                if let Some(dst) = chunks.next() {
                    lo.combine(hi).store_array(dst);
                }
            },
        );
    }
    best
}
