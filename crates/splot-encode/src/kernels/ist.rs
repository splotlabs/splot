// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The forward secondary transform (§ 7.15.3) transposes the inverse.
//! Each kernel row produces `Round2Signed(row · x, 7)` from the primary
//! coefficients at the output positions. Results go to the input positions.
//! Clipped 8-bit inputs fit in signed 16-bit lanes. Split 10-bit inputs as
//! `256 * (x >> 8) + (x & 255)` and recombine the dot products before rounding.

use fearless_simd::{
    Simd, SimdBase as _, SimdCombine as _, SimdSplit as _, SimdWiden as _, i8x16, i16x16, i32x8,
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
    /// position. Both scans end at bottom right, even after transposition.
    ///
    /// # Errors
    /// Returns [`KernelError::BufferLength`] if `coeffs` misses a layout position.
    pub(crate) fn new(
        backend: SimdBackend,
        layout: &Layout,
        coeffs: &[i32],
    ) -> Result<Self, KernelError> {
        let last = layout.corner.last().copied().unwrap_or(0);
        debug_assert_eq!(layout.corner.iter().max(), Some(&last));
        let needed = usize::from(layout.inputs.iter().copied().max().unwrap_or(0).max(last)) + 1;
        if coeffs.len() < needed {
            let buffer = KernelBuffer::SecondaryTransformCoefficients;
            return Err(KernelError::buffer_length(buffer, needed, coeffs.len()));
        }
        let (mut corner, bound) = ([0; 64], layout.bound);
        super::encode_simd!(Some(backend), simd => {
            let lo = i32x8::splat(simd, -bound);
            let hi = i32x8::splat(simd, bound - 1);
            let groups = layout.corner.as_chunks::<8>().0;
            for (dst, idx) in corner.as_chunks_mut::<8>().0.iter_mut().zip(groups) {
                let lanes = idx.map(|pos| coeffs[usize::from(pos)]);
                i32x8::load_array_ref(simd, &lanes).max(lo).min(hi).store_array(dst);
            }
        });
        Ok(Self(corner))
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
    let positions = layout.inputs.iter().chain(layout.corner);
    let needed = positions.max().map_or(0, |&p| usize::from(p) + 1);
    if primary.len() < needed {
        return Err(KernelError::buffer_length(
            KernelBuffer::SecondaryTransformCoefficients,
            needed,
            primary.len(),
        ));
    }
    let mut x = [0; 48];
    for (slot, &col) in x.iter_mut().zip(layout.outputs) {
        let pos = layout.corner[usize::from(col)];
        *slot = primary[usize::from(pos)].clamp(-layout.bound, layout.bound - 1);
    }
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
    let corner = Corner::new(backend, layout, primary)?;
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

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn reduce4<S: Simd>([a, b, c, d]: [i32x8<S>; 4]) -> [i32; 4] {
    let half = {
        #[inline(always)]
        |v: i32x8<S>| {
            let (lo, hi) = v.split();
            lo + hi
        }
    };
    let (ab0, ab1) = half(a).deinterleave(half(b));
    let (cd0, cd1) = half(c).deinterleave(half(d));
    let (even, odd) = (ab0 + ab1).deinterleave(cd0 + cd1);
    (even + odd).to_array()
}

#[inline]
fn project_spec<S: Simd, const CHUNKS: usize, const SPLIT: bool>(
    simd: S,
    layout: &Layout,
    x: &[i32; 48],
    mut emit: impl FnMut(usize, i32),
) {
    splot_core::in_scope!(simd, {
        let mut packed = [(i16x16::splat(simd, 0), i16x16::splat(simd, 0)); CHUNKS];
        for (pair, v) in packed.iter_mut().zip(x.chunks_exact(LANES)) {
            let a = i32x8::from_slice(simd, &v[..8]);
            let b = i32x8::from_slice(simd, &v[8..]);
            if SPLIT {
                pair.0 = simd.relaxed_narrow_i32x8(a >> 8, b >> 8);
                pair.1 = simd.relaxed_narrow_i32x8(a & 255, b & 255);
            } else {
                pair.0 = simd.relaxed_narrow_i32x8(a, b);
            }
        }
        let width = CHUNKS * LANES;
        let row_dot = {
            #[inline(always)]
            |row: &[i8]| {
                let mut hi_acc = i32x8::splat(simd, 0);
                let mut lo_acc = i32x8::splat(simd, 0);
                for chunk in 0..CHUNKS {
                    let (lo, hi) =
                        i8x16::from_slice(simd, &row[chunk * LANES..(chunk + 1) * LANES]).widen();
                    let w = lo.combine(hi);
                    hi_acc = super::distortion::add_products(hi_acc, packed[chunk].0, w);
                    if SPLIT {
                        lo_acc = super::distortion::add_products(lo_acc, packed[chunk].1, w);
                    }
                }
                if SPLIT {
                    (hi_acc << 8) + lo_acc
                } else {
                    hi_acc
                }
            }
        };
        let (groups, tail_pos) = layout.inputs.as_chunks::<4>();
        let mut row_groups = layout.kernel.chunks_exact(4 * width);
        for (pos4, chunk) in groups.iter().zip(row_groups.by_ref()) {
            let mut acc = [i32x8::splat(simd, 0); 4];
            for (slot, row) in acc.iter_mut().zip(chunk.chunks_exact(width)) {
                *slot = row_dot(row);
            }
            for (&pos, sum) in pos4.iter().zip(reduce4(acc)) {
                emit(usize::from(pos), round2_signed_i32(sum, 7));
            }
        }
        for (&pos, row) in tail_pos
            .iter()
            .zip(row_groups.remainder().chunks_exact(width))
        {
            emit(
                usize::from(pos),
                round2_signed_i32(row_dot(row).reduce_sum(), 7),
            );
        }
    });
}

#[inline]
fn project(backend: SimdBackend, layout: &Layout, corner: &Corner, emit: impl FnMut(usize, i32)) {
    let mut sorted = [0; 48];
    let x = if layout.outputs.len() == 16
        && let Some(first) = corner.0.first_chunk::<48>()
    {
        first
    } else {
        for (slot, &column) in sorted.iter_mut().zip(layout.outputs) {
            *slot = corner.0[usize::from(column) % 64];
        }
        &sorted
    };
    super::encode_simd!(Some(backend), simd => match (layout.outputs.len(), layout.bound > 1 << 15) {
        (16, false) => project_spec::<_, 1, false>(simd, layout, x, emit),
        (16, true) => project_spec::<_, 1, true>(simd, layout, x, emit),
        (_, false) => project_spec::<_, 3, false>(simd, layout, x, emit),
        (_, true) => project_spec::<_, 3, true>(simd, layout, x, emit),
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
            let corner = Corner::new(crate::test_simd_backend(), &layout, primary).unwrap();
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
            Corner::new(crate::test_simd_backend(), &layout, &coeffs[..16]),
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
