// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The forward secondary transform (§ 7.15.3) transposes the inverse.
//! Each kernel row produces `Round2Signed(row · x, 7)` from the primary
//! coefficients at the output positions. Results go to the input positions.
//! Clipped 8-bit inputs fit in signed 16-bit lanes. Split 10-bit inputs as
//! `256 * (x >> 8) + (x & 255)` and recombine the dot products before rounding.

use fearless_simd::{
    Select, Simd, SimdBase as _, SimdCombine as _, SimdInt as _, SimdIntWiden as _, SimdMask as _,
    SimdSplit as _, SimdWiden as _, i8x16, i16x16, i32x8, i64x4, u32x8,
};

use splot_core::simd::SimdBackend;
use splot_recon::SecondaryTransformLayout as Layout;
use splot_recon::math::round2_signed_i32;

use crate::encoder_syntax::TxType;

use super::rdoq::RdoqBlock;
use super::{KernelBuffer, KernelError};

const LANES: usize = 16;

/// Lanes `3, 5, 6, 7` of the final 8-lane chunk (`59, 61, 62, 63` in `STX_SCAN_ORDER_8X8`)
/// are the `(6..8, 6..8)` sub-corner that no 8x8 IST kernel reads.
const CORNER_8X8_TAIL_MASK: [i32; 8] = [1, 1, 1, 0, 1, 0, 0, 0];

/// The clipped primary coefficients of the block corner that the kernels weigh.
pub(crate) struct Corner {
    values: [i32; 64],
    fits_i16: bool,
    energy: u64,
}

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
        let (mut values, bound) = ([0; 64], layout.bound);
        let is_8x8 = layout.corner.len() == 64;
        let (mut fits_i16, mut energy) = (true, 0u64);
        super::encode_simd!(Some(backend), simd => {
            let lo = i32x8::splat(simd, -bound);
            let hi = i32x8::splat(simd, bound - 1);
            let bias = i32x8::splat(simd, 32_768);
            let zero = i32x8::splat(simd, 0);
            let tail_mask = i32x8::load_array(simd, CORNER_8X8_TAIL_MASK).simd_ne(0);
            let mut overflow = u32x8::splat(simd, 0);
            let [mut energy_lo, mut energy_hi] = [i64x4::splat(simd, 0); 2];
            let groups = layout.corner.as_chunks::<8>().0;
            for (group_idx, (dst, idx)) in values
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .zip(groups)
                .enumerate()
            {
                let lanes = idx.map(|pos| coeffs[usize::from(pos)]);
                let clamped = i32x8::load_array_ref(simd, &lanes).max(lo).min(hi);
                clamped.store_array(dst);
                overflow |= (clamped + bias).cast_unsigned();
                let masked = if is_8x8 && group_idx == 7 {
                    tail_mask.select(clamped, zero)
                } else {
                    clamped
                };
                let (e_lo, e_hi) = masked.widening_mul(masked);
                energy_lo += e_lo;
                energy_hi += e_hi;
            }
            fits_i16 = (overflow >> 16).simd_eq(0).all_true();
            energy = (energy_lo + energy_hi).reduce_sum().cast_unsigned();
        });
        Ok(Self {
            values,
            fits_i16,
            energy,
        })
    }

    /// Sum of squared clamped corner coefficients reachable by the IST kernels.
    pub(crate) const fn corner_energy(&self) -> u64 {
        self.energy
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

/// Parameters for [`rd_score`] and [`plain_rd_score`] in 1/256-bit (`q8`) units.
#[derive(Clone, Copy, Debug)]
pub(crate) struct IstScoreParams {
    pub(crate) coeff_unit_q24: u64,
    pub(crate) dq_no_tcq: u32,
    pub(crate) tcq_on: bool,
    pub(crate) base_sign_lf_q8: u32,
    pub(crate) base_sign_hf_q8: u32,
}

#[inline]
fn step_and_dz(q2: u32, dq_no_tcq: u32, tcq_on: bool) -> (u32, u32) {
    let denom = 8 * dq_no_tcq.max(1) * if tcq_on { 2 } else { 1 };
    let step = ((u64::from(q2) + u64::from(denom) / 2) / u64::from(denom)).max(1) as u32;
    (step, step.div_ceil(2))
}

#[inline]
fn quant_dist_q8(coeff_unit_q24: u64, step: u32) -> u64 {
    let s = u128::from(step);
    u64::try_from((u128::from(coeff_unit_q24) * s * s / 12) >> 24).unwrap_or(u64::MAX)
}

#[inline]
fn flat_steps(
    block: &RdoqBlock<'_>,
    params: &IstScoreParams,
) -> ((u32, u32, u64), (u32, u32, u64)) {
    let (dc_step, dc_dz) = step_and_dz(block.dc_q2, params.dq_no_tcq, params.tcq_on);
    let (ac_step, ac_dz) = step_and_dz(block.ac_q2, params.dq_no_tcq, params.tcq_on);
    (
        (
            dc_step,
            dc_dz,
            quant_dist_q8(params.coeff_unit_q24, dc_step),
        ),
        (
            ac_step,
            ac_dz,
            quant_dist_q8(params.coeff_unit_q24, ac_step),
        ),
    )
}

#[inline]
fn step_at(
    block: &RdoqBlock<'_>,
    pos: usize,
    (dc, ac): ((u32, u32, u64), (u32, u32, u64)),
    has_qm: bool,
    params: &IstScoreParams,
) -> (u32, u32, u64) {
    if has_qm {
        let (step, dz) = step_and_dz(block.q2(pos), params.dq_no_tcq, params.tcq_on);
        (step, dz, quant_dist_q8(params.coeff_unit_q24, step))
    } else if pos == 0 {
        dc
    } else {
        ac
    }
}

#[inline]
fn coeff_save_q8(
    y: i32,
    (step, dz, qdist_q8): (u32, u32, u64),
    base_sign_q8: u32,
    coeff_unit_q24: u64,
) -> u64 {
    let abs = y.unsigned_abs();
    if abs < dz {
        return 0;
    }
    let level = ((u64::from(abs) + u64::from(step / 2)) / u64::from(step)).max(1);
    let cost = qdist_q8
        .saturating_add(u64::from(base_sign_q8))
        .saturating_add(512 * u64::from(level.ilog2()));
    let energy_q8 =
        u64::try_from((u128::from(coeff_unit_q24) * u128::from(abs) * u128::from(abs)) >> 24)
            .unwrap_or(u64::MAX);
    energy_q8.saturating_sub(cost)
}

/// Full-`n` fixed-point RD compaction score over all `layout.inputs.len()` projected
/// outputs of `corner` in 1/256-bit (`q8`) units, applying `block.q2(pos)` when QM is active.
pub(crate) fn rd_score(
    backend: SimdBackend,
    layout: &Layout,
    corner: &Corner,
    block: &RdoqBlock<'_>,
    params: &IstScoreParams,
) -> i64 {
    let flat = flat_steps(block, params);
    let has_qm = block.qm.is_some();
    let mut total = 0u64;
    let mut idx = 0usize;
    project(backend, layout, corner, |pos, v| {
        let step_params = step_at(block, pos, flat, has_qm, params);
        let base_sign = if idx < 4 {
            params.base_sign_lf_q8
        } else {
            params.base_sign_hf_q8
        };
        idx += 1;
        total = total.saturating_add(coeff_save_q8(
            v,
            step_params,
            base_sign,
            params.coeff_unit_q24,
        ));
    });
    i64::try_from(total).unwrap_or(i64::MAX)
}

/// Commensurable plain primary-transform RD compaction score over
/// `0..n_ist.min(scan.len())` using `block.q2(pos)` and `params`.
pub(crate) fn plain_rd_score(
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    scan: &[u16],
    params: &IstScoreParams,
) -> i64 {
    let n_ist = if block.log2_width < 3 || block.log2_height < 3 {
        8
    } else if (block.log2_width == 3 && block.log2_height == 3) || block.tx_type == TxType::AdstAdst
    {
        20
    } else {
        32
    };
    let flat = flat_steps(block, params);
    let has_qm = block.qm.is_some();
    let count = n_ist.min(scan.len());
    let mut total = 0u64;
    for (c, &pos_u16) in scan[..count].iter().enumerate() {
        let pos = usize::from(pos_u16);
        let y = coeffs.get(pos).copied().unwrap_or(0);
        let step_params = step_at(block, pos, flat, has_qm, params);
        let base_sign = if c < 4 {
            params.base_sign_lf_q8
        } else {
            params.base_sign_hf_q8
        };
        total = total.saturating_add(coeff_save_q8(
            y,
            step_params,
            base_sign,
            params.coeff_unit_q24,
        ));
    }
    i64::try_from(total).unwrap_or(i64::MAX)
}

/// The outputs that [`excess`] reads.
#[cfg(test)]
const RANKED_OUTPUTS: usize = 16;

/// The sum of what the square of each of the first [`RANKED_OUTPUTS`] rounded
/// outputs exceeds `floor` by.
#[cfg(test)]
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
        && let Some(first) = corner.values.first_chunk::<48>()
    {
        first
    } else {
        for (slot, &column) in sorted.iter_mut().zip(layout.outputs) {
            *slot = corner.values[usize::from(column) % 64];
        }
        &sorted
    };
    let split = layout.bound > 1 << 15 && !corner.fits_i16;
    super::encode_simd!(Some(backend), simd => match (layout.outputs.len(), split) {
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
    use crate::encoder_syntax::type_scan;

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

    fn ten_bit_params() -> impl Strategy<Value = SecondaryInverseTransform> {
        params().prop_map(|p| SecondaryInverseTransform {
            bit_depth: BitDepth::Ten,
            ..p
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
            forward_scalar(crate::test_simd_backend(), &layout, primary, &mut scalar).unwrap();
            let ranked = layout.inputs.iter().take(RANKED_OUTPUTS).map(|&pos| scalar[usize::from(pos)]);
            let expected: i64 = ranked.map(|v| (i64::from(v).pow(2) - floor as i64).max(0)).sum();
            let corner = Corner::new(crate::test_simd_backend(), &layout, primary).unwrap();
            prop_assert_eq!(excess(crate::test_simd_backend(), &layout, &corner, floor), expected.unsigned_abs());
            forward_simd(crate::test_simd_backend(), &layout, primary, &mut simd).unwrap();
            prop_assert_eq!(scalar, simd);
        }

        /// Verifies the `±32768` `fits_i16` fast-path boundary on 10-bit blocks.
        #[test]
        fn fits_i16_boundary_matches_scalar(
            params in ten_bit_params(),
            seed in prop::collection::vec(-32_768i32..=32_767, 1024),
            outlier_idx in 0..64usize,
            outlier_val in prop_oneof![Just(-32_769i32), Just(32_768i32), Just(-32_768i32), Just(32_767i32)],
        ) {
            let backend = crate::test_simd_backend();
            let layout = secondary_transform_layout(&params).unwrap();
            let mut primary = seed[..params.w * params.h].to_vec();
            let corner_in = Corner::new(backend, &layout, &primary).unwrap();
            prop_assert!(corner_in.fits_i16);

            let pos = usize::from(layout.corner[outlier_idx % layout.corner.len()]);
            primary[pos] = outlier_val;
            let corner_edge = Corner::new(backend, &layout, &primary).unwrap();
            let expect_fit = (-32_768..=32_767).contains(&outlier_val);
            prop_assert_eq!(corner_edge.fits_i16, expect_fit);

            let [mut scalar, mut simd] = [vec![0; primary.len()], vec![0; primary.len()]];
            forward_scalar(backend, &layout, &primary, &mut scalar).unwrap();
            forward_simd(backend, &layout, &primary, &mut simd).unwrap();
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
            forward_simd(crate::test_simd_backend(), &layout, &primary, &mut coeffs).unwrap();
            let leak = forward.iter().map(|v| v.abs()).sum::<i32>() / 64;
            for (r, &pos) in layout.inputs.iter().enumerate() {
                let error = (coeffs[usize::from(pos)] - forward[r]).abs();
                prop_assert!(error <= 4 + leak, "row {r}: {error} above {leak}");
            }
        }
    }

    #[test]
    fn corner_energy_excludes_8x8_unreachable_subcorner_and_keeps_index_60() {
        let backend = crate::test_simd_backend();
        for transpose in [false, true] {
            let layout = secondary_transform_layout(&SecondaryInverseTransform {
                w: 8,
                h: 8,
                n: 32,
                kernel: 0,
                sec_tx_type: 1,
                primary_scan_class: TransformClass::TwoD,
                transpose,
                bit_depth: BitDepth::Ten,
            })
            .unwrap();
            let mut coeffs = vec![0i32; 64];
            for idx in [59, 61, 62, 63] {
                coeffs[usize::from(layout.corner[idx])] = 5000;
            }
            let excluded = Corner::new(backend, &layout, &coeffs).unwrap();
            assert_eq!(excluded.corner_energy(), 0);

            coeffs[usize::from(layout.corner[60])] = -300;
            let kept = Corner::new(backend, &layout, &coeffs).unwrap();
            assert_eq!(kept.corner_energy(), 90_000);
        }

        let layout_4x4 = secondary_transform_layout(&SecondaryInverseTransform {
            w: 4,
            h: 4,
            n: 8,
            kernel: 0,
            sec_tx_type: 1,
            primary_scan_class: TransformClass::TwoD,
            transpose: false,
            bit_depth: BitDepth::Eight,
        })
        .unwrap();
        let coeffs_4x4: Vec<i32> = (1..=16).map(|v| v * 10).collect();
        let corner_4x4 = Corner::new(backend, &layout_4x4, &coeffs_4x4).unwrap();
        let expected_4x4: u64 = coeffs_4x4.iter().map(|&v| u64::from((v * v) as u32)).sum();
        assert_eq!(corner_4x4.corner_energy(), expected_4x4);
    }

    #[test]
    fn rd_score_includes_outputs_beyond_16_and_matches_plain_rd_score() {
        let backend = crate::test_simd_backend();
        let ist_params = SecondaryInverseTransform {
            w: 16,
            h: 16,
            n: 32,
            kernel: 0,
            sec_tx_type: 1,
            primary_scan_class: TransformClass::TwoD,
            transpose: false,
            bit_depth: BitDepth::Eight,
        };
        let layout = secondary_transform_layout(&ist_params).unwrap();
        let mut coeffs = vec![0i32; 256];
        for r in 16..32 {
            coeffs[usize::from(layout.inputs[r])] = 400;
        }
        secondary_inverse_transform_with(backend, &mut coeffs, &ist_params).unwrap();
        let corner = Corner::new(backend, &layout, &coeffs).unwrap();
        let score_params = IstScoreParams {
            coeff_unit_q24: 64 << 24,
            dq_no_tcq: 1,
            tcq_on: false,
            base_sign_lf_q8: 512,
            base_sign_hf_q8: 640,
        };
        assert_eq!(excess(backend, &layout, &corner, 10_000), 0);

        let mut fwd = vec![0i32; 256];
        forward_simd(backend, &layout, &coeffs, &mut fwd).unwrap();
        let scan = type_scan(16, 16, TxType::DctDct).unwrap();
        let mut block = RdoqBlock {
            dc_q2: 32,
            ac_q2: 40,
            dq_denom: 1,
            bit_depth: BitDepth::Eight,
            log2_width: 4,
            log2_height: 4,
            plane: 0,
            tx_type: TxType::DctDct,
            qm: None,
            freq_weight_alpha: 0,
        };
        let ist_score = rd_score(backend, &layout, &corner, &block, &score_params);
        assert!(ist_score > 0);
        assert_eq!(plain_rd_score(&block, &fwd, scan, &score_params), ist_score);

        let tcq_params = IstScoreParams {
            tcq_on: true,
            ..score_params
        };
        let tcq_ist_score = rd_score(backend, &layout, &corner, &block, &tcq_params);
        assert_eq!(
            plain_rd_score(&block, &fwd, scan, &tcq_params),
            tcq_ist_score
        );

        let mut near_dz = vec![0i32; 256];
        near_dz[usize::from(scan[1])] = 15;
        let dz_params = IstScoreParams {
            coeff_unit_q24: 16 << 24,
            dq_no_tcq: 1,
            tcq_on: false,
            base_sign_lf_q8: 512,
            base_sign_hf_q8: 640,
        };
        let dz_tcq_params = IstScoreParams {
            tcq_on: true,
            ..dz_params
        };
        let dz_block = RdoqBlock {
            dc_q2: 320,
            ac_q2: 320,
            ..block
        };
        assert_eq!(plain_rd_score(&dz_block, &near_dz, scan, &dz_params), 0);
        assert!(plain_rd_score(&dz_block, &near_dz, scan, &dz_tcq_params) > 0);

        let high_qm: Vec<u8> = (0..256).map(|i| 64 + (i % 64) as u8).collect();
        block.qm = Some(&high_qm);
        let qm_ist_score = rd_score(backend, &layout, &corner, &block, &score_params);
        assert!(qm_ist_score < ist_score);
        assert_eq!(
            plain_rd_score(&block, &fwd, scan, &score_params),
            qm_ist_score
        );

        block.qm = None;
        fwd[usize::from(scan[40])] = 500;
        assert_eq!(plain_rd_score(&block, &fwd, scan, &score_params), ist_score);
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
