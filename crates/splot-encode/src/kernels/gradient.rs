// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The products of the horizontal and vertical gradients of a block, from
//! which the change of its samples along any direction follows.

use fearless_simd::{Simd, SimdBase as _, SimdInt as _, SimdIntWiden as _, i32x8, u16x16};
use splot_recon::ReconSample;

use super::distortion::{load4x4, load8x2, rows4x4};

/// The sums of `gx * gx`, `gx * gy` and `gy * gy` over `width x height`
/// positions, sides of 4 or a multiple of 8, at most 64, and samples of at most
/// 10 bits. `gx` is the sample to the right minus the one to the left, `gy` the
/// one above minus the one below. `src` starts above and to the left of the first
/// position.
pub(crate) fn gradient_products<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    src: (&[T], usize),
    (width, height): (usize, usize),
) -> [i64; 3] {
    super::encode_simd!(Some(backend), simd => if width == 4 || height == 4 {
        let load = {
            #[inline(always)]
            |simd, rows: &[T], stride| load4x4(simd, rows4x4(rows, stride))
        };
        products(simd, src, (width, height), (4, 4), load)
    } else {
        products(simd, src, (width, height), (8, 2), load8x2)
    })
}

/// [`gradient_products`] in tiles of the size `tile`, whose 16 samples `load`
/// reads.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn products<S: Simd, T: ReconSample>(
    simd: S,
    (src, stride): (&[T], usize),
    (width, height): (usize, usize),
    tile: (usize, usize),
    load: impl Fn(S, &[T], usize) -> u16x16<S>,
) -> [i64; 3] {
    let mut sums = [i32x8::splat(simd, 0); 3];
    for y in (0..height).step_by(tile.1) {
        for x in (0..width).step_by(tile.0) {
            let at = {
                #[inline(always)]
                |right: usize, down: usize| {
                    let first = (y + down) * stride + x + right;
                    load(simd, &src[first..], stride).cast_signed()
                }
            };
            let gx = at(2, 1) - at(0, 1);
            let gy = at(1, 0) - at(1, 2);
            for (sum, (a, b)) in sums.iter_mut().zip([(gx, gx), (gx, gy), (gy, gy)]) {
                *sum += a.pairwise_dot_product(b);
            }
        }
    }
    sums.map(|sum| sum.as_slice().iter().copied().map(i64::from).sum())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check<T: ReconSample>(size: (usize, usize), max: u32, seed: u32) {
        let (w, h) = size;
        let stride = w + 2 + seed as usize % 7;
        let value = |i: u32| match seed % 3 {
            0 => max * (i % 2),
            1 => max * (i % 4 / 2),
            _ => i.wrapping_mul(2_654_435_761).rotate_left(seed) % (max + 1),
        };
        let count = (h + 1) * stride + w + 2;
        let src: Vec<T> = (0..count as u32)
            .map(|i| T::try_from_u16(value(i) as u16).unwrap())
            .collect();
        let at = |x: usize, y: usize| i64::from(src[y * stride + x].to_u16());
        let mut expected = [0; 3];
        for (x, y) in (0..h).flat_map(|y| (0..w).map(move |x| (x + 1, y + 1))) {
            let gx = at(x + 1, y) - at(x - 1, y);
            let gy = at(x, y - 1) - at(x, y + 1);
            for (sum, product) in expected.iter_mut().zip([gx * gx, gx * gy, gy * gy]) {
                *sum += product;
            }
        }
        let found = gradient_products(crate::test_simd_backend(), (&src, stride), size);
        assert_eq!(found, expected, "{w}x{h}, max {max}, seed {seed}");
    }

    #[test]
    fn gradient_products_match_scalar() {
        let sides = [4, 8, 16, 32, 64];
        for size in sides.iter().flat_map(|&w| sides.map(|h| (w, h))) {
            for seed in 0..9 {
                check::<u8>(size, 255, seed);
                check::<u16>(size, 1023, seed);
            }
        }
    }
}
