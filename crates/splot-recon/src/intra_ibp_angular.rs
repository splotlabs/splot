// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 §7.13.2.9 Intra Bilateral Prediction (IBP) angular blend.

use crate::error::{ovf, param_err};
use crate::intra::{IntraRectBlockSize, for_each_strided_16};
use crate::intra_dc_math::{DIV_LUT_BITS, IntraLaneSample, reciprocal, validate_output_shape};
use crate::intra_directional_angle::{
    DR_INTRA_DERIVATIVE, ZONE_1_MAX, ZONE_3_INDEX_BASE, ZONE_3_MIN,
};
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

static IBP_WEIGHT_TABLES: std::sync::LazyLock<Box<[[IbpWeights; 2]]>> =
    std::sync::LazyLock::new(|| {
        let mut tables =
            vec![[[[0; IBP_WEIGHT_SIZE]; IBP_WEIGHT_SIZE]; 2]; ANGLES].into_boxed_slice();
        for (angle, pair) in tables.iter_mut().enumerate() {
            let dy = DR_INTRA_DERIVATIVE[ANGLES - angle] as u64;
            for row in 0..IBP_WEIGHT_SIZE {
                for col in 0..IBP_WEIGHT_SIZE {
                    let y = (col + 1) as u64 * dy;
                    let dist = (row + 1) as u64 * 64 + y;
                    if let Some(den) = NonZeroU64::new(dist) {
                        let (shift, scale) = reciprocal(den);
                        let w = round2_unsigned(y * scale as u64, (shift - DIV_LUT_BITS) as u32);
                        assert!(w <= 128);
                        pair[0][row][col] = w as u16;
                        pair[1][col][row] = w as u16;
                    }
                }
            }
        }
        tables
    });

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
    let needed = size.sample_count();
    if second.len() < needed {
        return Err(ovf("IBP angular blend buffer too small"));
    }
    let weights = &ibp_weight_table(weight_angle)?[usize::from(p_angle >= ZONE_1_MAX)];
    let (primary, second) = (&mut primary[..required], &second[..needed]);
    if let (Some(dst), Some(src)) = (T::u16_slice_mut(primary), T::u16_slice(second)) {
        blend(backend, weights, size, primary_stride, dst, src);
        return Ok(());
    }
    if let (Some(dst), Some(src)) = (T::u8_slice_mut(primary), T::u8_slice(second)) {
        blend(backend, weights, size, primary_stride, dst, src);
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
fn blend<O: IntraLaneSample>(
    backend: SimdBackend,
    weights: &IbpWeights,
    size: IntraRectBlockSize,
    stride: usize,
    primary: &mut [O],
    second: &[O],
) {
    let width = size.width();
    let r_shift = size.height() >> (IBP_WEIGHT_SIZE_LOG2 + 1);
    #[cfg(target_arch = "x86_64")]
    if width >= 32
        && let Some(v) = backend.avx512_token()
        && (O::MAX_VALUE > 255 || width != 32 || size.height() > 4)
    {
        return v.vectorize(
            #[inline(always)]
            || blend_wide(v, weights, r_shift, width, stride, primary, second),
        );
    }
    splot_core::with_simd!(backend, simd => blend_rows(simd, weights, r_shift, width, stride, primary, second));
}

#[inline(always)]
fn blend_words<S: Simd, V: fearless_simd::SimdInt<S, Element = u16>>(
    simd: S,
    pred: V,
    edge: V,
    weight: V,
) -> V {
    let inverse = V::splat(simd, 128) - weight;
    let high = ((pred >> 7) - (edge >> 7)) * weight + (edge & 0xff80);
    let low = (pred & 127) * weight + (edge & 127) * inverse + 64;
    high + (low >> 7)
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
        _ => blend_wide(simd, weights, r_shift, width, stride, primary, second),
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
    let blend = {
        #[inline(always)]
        |a: u16x16<S>, b: u16x16<S>, packed: &[u16; 16]| {
            let weight = u16x16::load_array_ref(simd, packed);
            if O::MAX_VALUE == 255 {
                crate::intra_ibp_dc::blend_ibp_lanes(simd, false, a, b, weight)
            } else {
                blend_words(simd, a, b, weight)
            }
        }
    };
    if W != 4 {
        return for_each_strided_16(simd, W, primary, stride, second, {
            #[inline(always)]
            |row, _, a, b| {
                let mut weights = [0; 16];
                for (i, p) in weights.as_chunks_mut::<W>().0.iter_mut().enumerate() {
                    *p = source(row + i).as_chunks::<W>().0[0];
                }
                blend(a, b, &weights)
            }
        });
    }
    let groups = primary.chunks_mut(stride.saturating_mul(4));
    for (quad, (dest, other)) in groups.zip(second.as_chunks::<16>().0).enumerate() {
        let mut packed = [O::from_lane(0); 16];
        let mut weights = [0; 16];
        for (i, row) in packed.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            row.copy_from_slice(&dest[i * stride..][..4]); // splot-copy-ok: pack four strided IBP samples
            weights.as_chunks_mut::<4>().0[i] = source(quad * 4 + i).as_chunks::<4>().0[0];
        }
        let out = blend(O::load16(simd, &packed), O::load16(simd, other), &weights);
        O::store16(simd, out, &mut packed);
        for (i, row) in packed.as_chunks::<4>().0.iter().enumerate() {
            dest[i * stride..][..4].copy_from_slice(row); // splot-copy-ok: scatter one blended IBP row
        }
    }
}

#[inline(always)]
fn blend_wide<S: Simd, O: IntraLaneSample>(
    simd: S,
    weights: &IbpWeights,
    r_shift: usize,
    width: usize,
    stride: usize,
    primary: &mut [O],
    second: &[O],
) {
    match width {
        32 => wide_rows::<S, O, 32>(simd, weights, r_shift, stride, primary, second),
        _ => wide_rows::<S, O, 64>(simd, weights, r_shift, stride, primary, second),
    }
}

#[inline(always)]
fn wide_rows<S: Simd, O: IntraLaneSample, const W: usize>(
    simd: S,
    weights: &IbpWeights,
    r_shift: usize,
    stride: usize,
    primary: &mut [O],
    second: &[O],
) {
    use fearless_simd::{Bytes, u8x32, u8x64, u16x32};
    let row = |index: usize| {
        u16x16::load_array_ref(simd, &weights[(index >> r_shift) & (IBP_WEIGHT_SIZE - 1)])
    };
    if let (Some(dst), Some(src)) = (O::u8_slice_mut(primary), O::u8_slice(second)) {
        let mut rows = dst.chunks_mut(stride);
        for (index, source) in src.as_chunks::<64>().0.iter().enumerate() {
            let Some(first) = rows.next() else { break };
            let (lo, hi, weight) = if W == 32 {
                let Some(next) = rows.next() else { break };
                (
                    &mut first[..32],
                    &mut next[..32],
                    simd.combine_u16x16(row(index * 2), row(index * 2 + 1)),
                )
            } else {
                let (lo, hi) = first[..64].split_at_mut(32);
                let weights = row(index);
                (
                    lo,
                    hi,
                    simd.combine_u16x16(weights.zip_low(weights), weights.zip_high(weights)),
                )
            };
            let pred = simd
                .combine_u8x32(u8x32::from_slice(simd, lo), u8x32::from_slice(simd, hi))
                .bitcast::<u16x32<S>>();
            let edge = u8x64::load_array_ref(simd, source).bitcast::<u16x32<S>>();
            let blend = {
                #[inline(always)]
                |x: u16x32<S>, y: u16x32<S>| ((x - y) * weight + (y << 7) + 64) >> 7
            };
            let result = blend(pred & 255, edge & 255) | (blend(pred >> 8, edge >> 8) << 8);
            let (first_out, second_out) = simd.split_u8x64(result.bitcast::<u8x64<S>>());
            first_out.store_slice(lo);
            second_out.store_slice(hi);
        }
    } else if let (Some(dst), Some(src)) = (O::u16_slice_mut(primary), O::u16_slice(second)) {
        for (index, (dest, source)) in dst
            .chunks_mut(stride)
            .zip(src.as_chunks::<W>().0)
            .enumerate()
        {
            let base = row(index);
            let out = dest.as_chunks_mut::<32>().0;
            for (chunk, (output, other)) in
                out.iter_mut().zip(source.as_chunks::<32>().0).enumerate()
            {
                let curr = match (W, chunk) {
                    (32, _) => base,
                    (_, 0) => base.zip_low(base),
                    _ => base.zip_high(base),
                };
                let weight = simd.combine_u16x16(curr.zip_low(curr), curr.zip_high(curr));
                let pred = u16x32::load_array_ref(simd, output);
                let edge = u16x32::load_array_ref(simd, other);
                blend_words(simd, pred, edge, weight).store_slice(output);
            }
        }
    }
}

#[cfg(test)]
#[path = "intra_ibp_angular/tests.rs"]
mod tests;
