// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The forward secondary transform (§ 7.15.3) transposes the inverse.
//! Each kernel row produces `Round2Signed(row · x, 7)` from the primary
//! coefficients at the output positions. Results go to the input positions.
//! Clipped 8-bit inputs fit in signed 16-bit lanes. Split 10-bit inputs as
//! `256 * (x >> 8) + (x & 255)` and recombine the dot products before rounding.

use fearless_simd::{
    Simd as _, SimdBase as _, SimdCombine as _, SimdIntWiden as _, SimdWiden as _, i8x16, i16x16,
    i32x8,
};

use splot_core::simd::SimdBackend;
use splot_recon::SecondaryTransformLayout as Layout;
use splot_recon::math::round2_signed_i32;

use super::{KernelBuffer, KernelError};

const LANES: usize = 16;

/// The clipped primary coefficients of the block corner that the kernels weigh.
pub(crate) struct Corner([i32; 64]);

impl Corner {
    /// Reads the corner of `layout` in `coeffs`, which holds every layout
    /// position. The corner serves every kernel of the block.
    ///
    /// # Errors
    /// Returns [`KernelError::BufferLength`] if `coeffs` misses a layout position.
    pub(crate) fn new(layout: &Layout, coeffs: &[i32]) -> Result<Self, KernelError> {
        let positions = layout.inputs.iter().chain(layout.corner);
        let needed = positions.max().map_or(0, |&p| usize::from(p) + 1);
        if coeffs.len() < needed {
            let buffer = KernelBuffer::SecondaryTransformCoefficients;
            return Err(KernelError::buffer_length(buffer, needed, coeffs.len()));
        }
        let (mut corner, bound) = ([0; 64], layout.bound);
        for (slot, &pos) in corner.iter_mut().zip(layout.corner) {
            *slot = coeffs[usize::from(pos)].clamp(-bound, bound - 1);
        }
        Ok(Self(corner))
    }

    /// The coefficients in the order of the kernel columns of `layout`.
    fn columns(&self, layout: &Layout) -> [i32; 48] {
        let mut x = [0; 48];
        for (slot, &column) in x.iter_mut().zip(layout.outputs) {
            *slot = self.0[column as usize % 64];
        }
        x
    }
}

/// The scalar forward secondary transform of `primary` into `coeffs`.
///
/// # Errors
/// Returns [`KernelError::BufferLength`] if a buffer misses a layout position.
#[cfg(test)]
pub(crate) fn forward_scalar(
    _: SimdBackend,
    layout: &Layout,
    primary: &[i32],
    coeffs: &mut [i32],
) -> Result<(), KernelError> {
    let x = Corner::new(layout, primary)?.columns(layout);
    zeroed(primary, coeffs)?;
    let rows = layout.kernel.chunks_exact(layout.outputs.len());
    for (&pos, row) in layout.inputs.iter().zip(rows) {
        let sum = row.iter().zip(&x).map(|(&k, &v)| i32::from(k) * v).sum();
        coeffs[usize::from(pos)] = round2_signed_i32(sum, 7);
    }
    Ok(())
}

/// The forward secondary transform of `primary` into `coeffs` using signed
/// pairwise products.
///
/// # Errors
/// Returns [`KernelError::BufferLength`] if a buffer misses a layout position.
pub(crate) fn forward_simd(
    backend: SimdBackend,
    layout: &Layout,
    primary: &[i32],
    coeffs: &mut [i32],
) -> Result<(), KernelError> {
    let corner = Corner::new(layout, primary)?;
    zeroed(primary, coeffs)?;
    project(backend, layout, &corner, |i, v| coeffs[i] = v);
    Ok(())
}

/// Clears `coeffs`, which must be as long as `primary`.
fn zeroed(primary: &[i32], coeffs: &mut [i32]) -> Result<(), KernelError> {
    if coeffs.len() != primary.len() {
        let buffer = KernelBuffer::SecondaryTransformCoefficients;
        return Err(KernelError::buffer_length(
            buffer,
            primary.len(),
            coeffs.len(),
        ));
    }
    coeffs.fill(0);
    Ok(())
}

/// The outputs that [`excess`] reads. A kernel puts most of its energy there, and
/// a ranking by all 32 saves no more bits.
const RANKED_OUTPUTS: usize = 16;

/// The sum of what the square of each of the first [`RANKED_OUTPUTS`] rounded
/// outputs exceeds `floor` by.
pub(crate) fn excess(backend: SimdBackend, layout: &Layout, corner: &Corner, floor: u64) -> u64 {
    let inputs = &layout.inputs[..layout.inputs.len().min(RANKED_OUTPUTS)];
    let mut sum = 0;
    project(backend, &Layout { inputs, ..*layout }, corner, |_, v| {
        sum += u64::from(v.unsigned_abs()).pow(2).saturating_sub(floor);
    });
    sum
}

#[inline]
fn project(
    backend: SimdBackend,
    layout: &Layout,
    corner: &Corner,
    mut emit: impl FnMut(usize, i32),
) {
    let (x, width) = (corner.columns(layout), layout.outputs.len());
    super::encode_simd!(Some(backend),simd => {
        let split = layout.bound > 1 << 15;
        let mut packed = [(i16x16::splat(simd, 0), i16x16::splat(simd, 0)); 3];
        for (pair, v) in packed.iter_mut().zip(x[..width].chunks_exact(LANES)) {
            let a = i32x8::from_slice(simd, &v[..8]);
            let b = i32x8::from_slice(simd, &v[8..]);
            if split {
                pair.0 = simd.relaxed_narrow_i32x8(a >> 8, b >> 8);
                pair.1 = simd.relaxed_narrow_i32x8(a & 255, b & 255);
            } else {
                pair.0 = simd.relaxed_narrow_i32x8(a, b);
            }
        }
        let rows = layout.kernel.chunks_exact(width);
        for (&pos, row) in layout.inputs.iter().zip(rows) {
            let mut acc = i32x8::splat(simd, 0);
            for (k, &(high, low)) in row.chunks_exact(LANES).zip(&packed) {
                let (lo, hi) = i8x16::from_slice(simd, k).widen();
                let w = lo.combine(hi);
                let dot = high.pairwise_dot_product(w);
                acc += if split {
                    (dot << 8) + low.pairwise_dot_product(w)
                } else {
                    dot
                };
            }
            emit(usize::from(pos), round2_signed_i32(acc.reduce_sum(), 7));
        }
    });
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use splot_recon::{
        BitDepth, SecondaryInverseTransform, TransformClass, secondary_inverse_transform_with,
        secondary_transform_layout,
    };

    use super::*;

    fn params() -> impl Strategy<Value = SecondaryInverseTransform> {
        let sides = || prop_oneof![Just(4usize), Just(8), Just(16), Just(32)];
        (
            sides(),
            sides(),
            0..14usize,
            1..4usize,
            any::<bool>(),
            0..3usize,
            any::<bool>(),
        )
            .prop_flat_map(|(w, h, kernel, sec_tx_type, transpose, class, ten)| {
                let large = w >= 8 && h >= 8;
                let (height, sets): (usize, usize) = if large { (32, 11) } else { (8, 14) };
                (1..=height).prop_map(move |n| SecondaryInverseTransform {
                    w,
                    h,
                    n,
                    kernel: kernel % sets,
                    sec_tx_type,
                    primary_scan_class: [
                        TransformClass::TwoD,
                        TransformClass::Horizontal,
                        TransformClass::Vertical,
                    ][class],
                    transpose,
                    bit_depth: if ten { BitDepth::Ten } else { BitDepth::Eight },
                })
            })
    }

    proptest! {
        /// Coefficients of asymmetric range and sign, past the clip bound too.
        #[test]
        fn simd_matches_scalar(
            params in params(),
            seed in prop::collection::vec(-300_000i32..170_000, 1024),
            floor in prop_oneof![Just(0u64), 1..1u64 << 34],
        ) {
            let layout = secondary_transform_layout(&params).unwrap();
            let primary = &seed[..params.w * params.h];
            let [mut scalar, mut simd] = [vec![7; primary.len()], vec![9; primary.len()]];
            forward_scalar(crate::test_simd_backend(),&layout, primary, &mut scalar).unwrap();
            let ranked = layout.inputs.iter().take(RANKED_OUTPUTS).map(|&pos| scalar[usize::from(pos)]);
            let expected: i64 = ranked.map(|v| (i64::from(v).pow(2) - floor as i64).max(0)).sum();
            let corner = Corner::new(&layout, primary).unwrap();
            prop_assert_eq!(excess(crate::test_simd_backend(), &layout, &corner, floor), expected.unsigned_abs());
            forward_simd(crate::test_simd_backend(),&layout, primary, &mut simd).unwrap();
            prop_assert_eq!(scalar, simd);
        }

        /// The forward transform of the decoder's inverse returns the inputs
        /// within a few units plus the leak of a Gram matrix within 1.5% of
        /// `128^2` times identity.
        #[test]
        fn forward_undoes_inverse(
            params in params().prop_filter("full height", |p| p.n == if p.w >= 8 && p.h >= 8 { 32 } else { 8 }),
            values in prop::collection::vec(-900i32..2_500, 48),
        ) {
            let layout = secondary_transform_layout(&params).unwrap();
            let mut coeffs = vec![0; params.w * params.h];
            let forward = &values[..params.n];
            for (r, &pos) in layout.inputs.iter().enumerate() {
                coeffs[usize::from(pos)] = forward[r];
            }
            secondary_inverse_transform_with(
                crate::test_simd_backend(),
                &mut coeffs,
                &params,
            )
            .unwrap();
            let primary = coeffs.clone();
            forward_simd(crate::test_simd_backend(),&layout, &primary, &mut coeffs).unwrap();
            let leak = forward.iter().map(|v| v.abs()).sum::<i32>() / 64;
            for (r, &pos) in layout.inputs.iter().enumerate() {
                let error = (coeffs[usize::from(pos)] - forward[r]).abs();
                prop_assert!(error <= 4 + leak, "row {r}: {error} above {leak}");
            }
        }
    }

    #[test]
    fn rejects_a_short_block() {
        let layout = secondary_transform_layout(&SecondaryInverseTransform {
            w: 8,
            h: 8,
            n: 20,
            kernel: 1,
            sec_tx_type: 2,
            primary_scan_class: TransformClass::TwoD,
            transpose: false,
            bit_depth: BitDepth::Eight,
        })
        .unwrap();
        let mut coeffs = [19; 64];
        assert!(matches!(
            Corner::new(&layout, &coeffs[..16]),
            Err(KernelError::BufferLength { .. })
        ));
        for (primary, out) in [(16, 16), (64, 16), (16, 64)] {
            assert!(matches!(
                forward_simd(
                    crate::test_simd_backend(),
                    &layout,
                    &[3; 64][..primary],
                    &mut coeffs[..out]
                ),
                Err(KernelError::BufferLength { .. })
            ));
        }
        assert_eq!(coeffs, [19; 64]);
    }
}
