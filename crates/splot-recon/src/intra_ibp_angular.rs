// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 §7.13.2.9 Intra Bilateral Prediction (IBP) angular blend.

use crate::error::ovf;
use crate::intra::{IntraRectBlockSize, for_each_strided_16};
use crate::intra_dc_math::{
    DIV_LUT_BITS, IntraLaneSample, resolve_divisor_32, round2_u32, validate_output_shape,
};
use crate::intra_directional_angle::{
    DR_INTRA_DERIVATIVE, ZONE_1_MAX, ZONE_3_INDEX_BASE, ZONE_3_MIN,
};
use crate::intra_ibp_dc::blend_ibp_lanes;
use crate::{ReconSample, Result};
use fearless_simd::{Simd, SimdBase, u16x16};
use splot_core::simd::SimdBackend;
use std::sync::OnceLock;

const IBP_WEIGHT_SIZE_LOG2: u32 = 4;
const IBP_WEIGHT_SIZE: usize = 1 << IBP_WEIGHT_SIZE_LOG2;
const IBP_WEIGHT_MIN_ANGLE: u16 = 39;

// AV2 §7.13.2.9 `angle_to_mode_index[90]`; slot 15 is disabled.
#[rustfmt::skip]
const ANGLE_TO_MODE_INDEX: [u8; 90] = [
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15,
    15, 0,  0,  15, 0,  0,  14, 0,  0,  13, 0,  0,  12, 0,  0,  11, 0,  0,
    10, 0,  0,  0,  9,  0,  0,  8,  0,  0,  7,  0,  0,  6,  0,  0,  5,  0,
    0,  4,  0,  0,  3,  0,  0,  0,  0,  2,  0,  0,  1,  0,  0,  0,  0,  0,
];

// AV2 §7.13.2.9 `is_ibp_enabled[16]`.
const IS_IBP_ENABLED: [bool; 16] = [
    false, true, false, false, true, false, true, false, true, false, false, true, false, true,
    false, true,
];

#[cfg(test)]
fn ibp_blend_fires(p_angle: u16) -> bool {
    enabled_weight_angle(p_angle).is_some()
}

fn enabled_weight_angle(p_angle: u16) -> Option<u16> {
    let weight_angle = if p_angle > 0 && p_angle < ZONE_1_MAX {
        p_angle
    } else if p_angle > ZONE_3_MIN && p_angle < ZONE_3_INDEX_BASE {
        ZONE_3_INDEX_BASE - p_angle
    } else {
        return None;
    };
    let mode_index = *ANGLE_TO_MODE_INDEX.get(usize::from(weight_angle))?;
    IS_IBP_ENABLED
        .get(usize::from(mode_index))
        .copied()
        .unwrap_or(false)
        .then_some(weight_angle)
}

type IbpWeights = [[u16; IBP_WEIGHT_SIZE]; IBP_WEIGHT_SIZE];

static IBP_WEIGHT_TABLES: [OnceLock<[IbpWeights; 2]>; ZONE_1_MAX as usize + 1] =
    [const { OnceLock::new() }; ZONE_1_MAX as usize + 1];

fn ibp_weight_table(p_angle: u16) -> Result<&'static [IbpWeights; 2]> {
    let slot = IBP_WEIGHT_TABLES
        .get(usize::from(p_angle.max(IBP_WEIGHT_MIN_ANGLE)))
        .ok_or(ovf("IBP angular weight angle index"))?;
    if let Some(weights) = slot.get() {
        return Ok(weights);
    }
    let weights = ibp_weights(p_angle)?;
    let transposed = core::array::from_fn(|column| weights.map(|row| row[column]));
    Ok(slot.get_or_init(|| [weights, transposed]))
}

fn ibp_weights(p_angle: u16) -> Result<IbpWeights> {
    let index = usize::from(
        ZONE_1_MAX
            .checked_sub(p_angle.max(IBP_WEIGHT_MIN_ANGLE))
            .ok_or(ovf("IBP angular weight angle index"))?,
    );
    let dy = i32::from(
        *DR_INTRA_DERIVATIVE
            .get(index)
            .ok_or(ovf("IBP angular weight derivative lookup"))?,
    );
    let mut weights: IbpWeights = [[0; IBP_WEIGHT_SIZE]; IBP_WEIGHT_SIZE];
    for (row_idx, row) in weights.iter_mut().enumerate() {
        let mut y = dy;
        for slot in row.iter_mut() {
            let dist =
                ((i32::try_from(row_idx).map_err(|_| ovf("IBP angular weight row index"))? + 1)
                    << 6)
                    + y;
            let dist_u32 =
                u32::try_from(dist).map_err(|_| ovf("IBP angular weight distance range"))?;
            let (shift_raw, div) = resolve_divisor_32(dist_u32)?;
            let shift = shift_raw
                .checked_sub(DIV_LUT_BITS)
                .ok_or(ovf("IBP angular weight shift"))?;
            let product = y
                .checked_mul(i32::from(div))
                .and_then(|prod| u32::try_from(prod).ok())
                .ok_or(ovf("IBP angular weight product"))?;
            *slot = round2_u32(product, shift) as u16;
            y += dy;
        }
    }
    Ok(weights)
}

/// Blends opposite-zone directional predictions in place using caller-selected `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn apply_ibp_dr_blend_rect_with<T: ReconSample>(
    backend: SimdBackend,
    size: IntraRectBlockSize,
    p_angle: u16,
    primary: &mut [T],
    second: &[T],
) -> Result<()> {
    apply_ibp_dr_blend_rect_strided_with(backend, size, p_angle, primary, size.width(), second)
}

/// Blends opposite-zone directional predictions in place with strided `primary` using `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn apply_ibp_dr_blend_rect_strided_with<T: ReconSample>(
    backend: SimdBackend,
    size: IntraRectBlockSize,
    p_angle: u16,
    primary: &mut [T],
    primary_stride: usize,
    second: &[T],
) -> Result<()> {
    let Some(weight_angle) = enabled_weight_angle(p_angle) else {
        return Ok(());
    };
    let required = validate_output_shape(
        size,
        primary.len(),
        primary_stride,
        "IBP angular blend buffer too small",
    )?;
    let (width, height) = (size.width(), size.height());
    let needed = size.sample_count();
    if second.len() < needed {
        return Err(ovf("IBP angular blend buffer too small"));
    }
    let weights = &ibp_weight_table(weight_angle)?[usize::from(p_angle >= ZONE_1_MAX)];
    let shift = IBP_WEIGHT_SIZE_LOG2 + 1;
    let shifts = ((width as u32) >> shift, (height as u32) >> shift);
    let (primary, second) = (&mut primary[..required], &second[..needed]);
    if let (Some(primary), Some(second)) = (T::u16_slice_mut(primary), T::u16_slice(second)) {
        splot_core::with_simd!(backend, simd => blend_rows(simd, weights, shifts, width, primary_stride, true, primary, second));
        return Ok(());
    }
    if let (Some(primary), Some(second)) = (T::u8_slice_mut(primary), T::u8_slice(second)) {
        splot_core::with_simd!(backend, simd => blend_rows(simd, weights, shifts, width, primary_stride, false, primary, second));
        return Ok(());
    }
    Err(ovf("IBP angular blend sample type"))
}

#[cfg(test)]
pub(crate) fn apply_ibp_dr_blend_rect<T: ReconSample>(
    size: IntraRectBlockSize,
    p_angle: u16,
    primary: &mut [T],
    second: &[T],
) -> Result<()> {
    apply_ibp_dr_blend_rect_with(crate::test_backend(), size, p_angle, primary, second)
}

#[inline]
#[expect(clippy::too_many_arguments)]
fn blend_rows<S: Simd, O: IntraLaneSample>(
    simd: S,
    weights: &IbpWeights,
    (c_shift, r_shift): (u32, u32),
    width: usize,
    primary_stride: usize,
    wide: bool,
    primary: &mut [O],
    second: &[O],
) {
    let row_weights = |row: usize| &weights[(row >> r_shift) & (IBP_WEIGHT_SIZE - 1)];
    let mut expanded = [0u16; 64];
    let mut expanded_row = usize::MAX;
    for_each_strided_16(
        simd,
        width,
        primary,
        primary_stride,
        second,
        |row, column, a, b| {
            let weight = match width {
                4 | 8 => {
                    let mut group = [0u16; 16];
                    for (r, lanes) in group.chunks_exact_mut(width).enumerate() {
                        lanes.copy_from_slice(&row_weights(row + r)[..width]); // splot-copy-ok: pack IBP row weights
                    }
                    u16x16::from_slice(simd, &group)
                }
                16 => u16x16::from_slice(simd, row_weights(row)),
                _ => {
                    let weight_row = row >> r_shift;
                    if weight_row != expanded_row {
                        let row_w = row_weights(row);
                        for (col, slot) in expanded.iter_mut().take(width).enumerate() {
                            *slot = row_w[(col >> c_shift) & (IBP_WEIGHT_SIZE - 1)];
                        }
                        expanded_row = weight_row;
                    }
                    u16x16::from_slice(simd, &expanded[column..column + 16])
                }
            };
            blend_ibp_lanes(simd, wide, a, b, weight)
        },
    );
}

#[cfg(test)]
#[path = "intra_ibp_angular/tests.rs"]
mod tests;
