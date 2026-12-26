// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Intra prediction costs from the original luma plane.

use fearless_simd::{
    Bytes as _, Simd, SimdBase as _, SimdCombine as _, SimdInt as _, SimdWiden as _, u16x8, u16x16,
    u32x8, u64x4,
};
use splot_recon::ReconSample;

use super::{load4x4, load8x2, rows4x4};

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
        _ => {
            let vertical = T::lanes(simd, &above.as_chunks().0[0]);
            for (y, l) in left.iter().enumerate() {
                let row = &src[y * stride..];
                let side = u16x16::splat(simd, l.to_u16());
                visit(T::lanes(simd, &row.as_chunks().0[0]), vertical, side);
            }
        }
    }
}

/// Each lane sums at most 64 absolute differences per strip. At 10 bits
/// this is at most 65,472. Widen before accumulating the next strip.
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
            let (lo, hi) = sums.widen();
            *dst += lo + hi;
        }
    }
    full.map(u32x8::reduce_sum)
}
