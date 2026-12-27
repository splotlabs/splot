// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 §7.13.2.9 Intra Bilateral Prediction (IBP) angular blend.

use crate::error::{ovf, param_err};
use crate::intra::{IntraRectBlockSize, for_each_strided_16};
use crate::intra_dc_math::{DIV_LUT_BITS, IntraLaneSample, reciprocal, validate_output_shape};
use crate::intra_directional_angle::{
    DR_INTRA_DERIVATIVE, ZONE_1_MAX, ZONE_3_INDEX_BASE, ZONE_3_MIN,
};
use crate::intra_ibp_dc::blend_ibp_lanes;
use crate::{ReconSample, Result};
use core::num::NonZeroU64;
use fearless_simd::{Simd, SimdBase, u16x16};
use splot_core::math::round2_unsigned;
use splot_core::simd::SimdBackend;

const IBP_WEIGHT_SIZE_LOG2: u32 = 4;
const IBP_WEIGHT_SIZE: usize = 1 << IBP_WEIGHT_SIZE_LOG2;
const IBP_WEIGHT_MIN_ANGLE: u16 = 39;

fn weight_angle(p_angle: u16) -> Result<u16> {
    if p_angle > 0 && p_angle < ZONE_1_MAX {
        Ok(p_angle)
    } else if p_angle > ZONE_3_MIN && p_angle < ZONE_3_INDEX_BASE {
        Ok(ZONE_3_INDEX_BASE - p_angle)
    } else {
        Err(param_err("IBP angular blend angle"))
    }
}

type IbpWeights = [[u16; IBP_WEIGHT_SIZE]; IBP_WEIGHT_SIZE];
const ANGLES: usize = (ZONE_1_MAX - IBP_WEIGHT_MIN_ANGLE) as usize;

static IBP_WEIGHT_TABLES: [[IbpWeights; 2]; ANGLES] = {
    let mut tables = [[[[0; IBP_WEIGHT_SIZE]; IBP_WEIGHT_SIZE]; 2]; ANGLES];
    let mut angle = 0;
    while angle < ANGLES {
        let dy = DR_INTRA_DERIVATIVE[ANGLES - angle] as u64;
        let mut row = 0;
        while row < IBP_WEIGHT_SIZE {
            let mut col = 0;
            while col < IBP_WEIGHT_SIZE {
                let y = (col + 1) as u64 * dy;
                let dist = (row + 1) as u64 * 64 + y;
                if let Some(den) = NonZeroU64::new(dist) {
                    let (shift, scale) = reciprocal(den);
                    let w = round2_unsigned(y * scale as u64, (shift - DIV_LUT_BITS) as u32);
                    assert!(w <= 128);
                    tables[angle][0][row][col] = w as u16;
                    tables[angle][1][col][row] = w as u16;
                }
                col += 1;
            }
            row += 1;
        }
        angle += 1;
    }
    tables
};

fn ibp_weight_table(p_angle: u16) -> Result<&'static [IbpWeights; 2]> {
    IBP_WEIGHT_TABLES
        .get(usize::from(p_angle.saturating_sub(IBP_WEIGHT_MIN_ANGLE)))
        .ok_or(ovf("IBP angular weight angle index"))
}

/// Blends opposite-zone directional predictions in place with strided `primary` using `backend`. The caller checks the § 7.13.2.7 `useIBP` condition.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn apply_ibp_dr_blend_rect_strided_with<T: ReconSample>(
    backend: SimdBackend,
    size: IntraRectBlockSize,
    p_angle: u16,
    primary: &mut [T],
    primary_stride: usize,
    second: &[T],
) -> Result<()> {
    let weight_angle = weight_angle(p_angle)?;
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
    let r_shift = height >> (IBP_WEIGHT_SIZE_LOG2 + 1);
    let (primary, second) = (&mut primary[..required], &second[..needed]);
    if let (Some(primary), Some(second)) = (T::u16_slice_mut(primary), T::u16_slice(second)) {
        splot_core::with_simd!(backend, simd => blend_rows(simd, weights, r_shift, width, primary_stride, primary, second));
        return Ok(());
    }
    if let (Some(primary), Some(second)) = (T::u8_slice_mut(primary), T::u8_slice(second)) {
        splot_core::with_simd!(backend, simd => blend_rows(simd, weights, r_shift, width, primary_stride, primary, second));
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
    let backend = crate::test_backend();
    apply_ibp_dr_blend_rect_strided_with(backend, size, p_angle, primary, size.width(), second)
}

#[inline(always)]
fn blend_rows<S: Simd, O: IntraLaneSample>(
    simd: S,
    weights: &IbpWeights,
    r_shift: usize,
    width: usize,
    stride: usize,
    primary: &mut [O],
    second: &[O],
) {
    let source = |row: usize| &weights[(row >> r_shift) & (IBP_WEIGHT_SIZE - 1)];
    match width {
        4 => packed_rows::<_, _, 4>(simd, source, stride, primary, second),
        8 => packed_rows::<_, _, 8>(simd, source, stride, primary, second),
        16 => packed_rows::<_, _, 16>(simd, source, stride, primary, second),
        _ => for_each_strided_16(simd, width, primary, stride, second, {
            #[inline(always)]
            |row, column, a, b| {
                let double = |w: u16x16<S>, col: usize| {
                    if col & 16 == 0 {
                        w.zip_low(w)
                    } else {
                        w.zip_high(w)
                    }
                };
                let w = u16x16::load_array_ref(simd, source(row));
                let w = if width == 64 {
                    double(w, column >> 1)
                } else {
                    w
                };
                blend_ibp_lanes(simd, O::MAX_VALUE > 255, a, b, double(w, column))
            }
        }),
    }
}

#[inline(always)]
fn packed_rows<'a, S: Simd, O: IntraLaneSample, const W: usize>(
    simd: S,
    source: impl Fn(usize) -> &'a [u16; 16],
    stride: usize,
    primary: &mut [O],
    second: &[O],
) {
    for_each_strided_16(simd, W, primary, stride, second, {
        #[inline(always)]
        |row, _, a, b| {
            let mut packed = [0; 16];
            for (i, p) in packed.as_chunks_mut::<W>().0.iter_mut().enumerate() {
                *p = source(row + i).as_chunks::<W>().0[0];
            }
            let weight = u16x16::load_array_ref(simd, &packed);
            blend_ibp_lanes(simd, O::MAX_VALUE > 255, a, b, weight)
        }
    });
}

#[cfg(test)]
#[path = "intra_ibp_angular/tests.rs"]
mod tests;
