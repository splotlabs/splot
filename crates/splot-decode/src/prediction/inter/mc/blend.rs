// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use fearless_simd::{
    Bytes as _, Select as _, Simd, SimdBase as _, SimdNarrow as _, i32x4, i32x8, u16x8, u32x4,
};

#[expect(clippy::too_many_arguments)]
pub(super) fn blend_compound_average<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    pred0: &[i32],
    pred1: &[i32],
    bit_depth: splot_recon::BitDepth,
    w: usize,
    h: usize,
    blend: CompoundBlend,
    scaling0: PlaneScaling,
    scaling1: PlaneScaling,
    frame_w: usize,
    frame_h: usize,
    output: &mut [T],
    stride: usize,
) -> splot_recon::Result<()> {
    let sample_count = w.checked_mul(h).ok_or(ReconError::ArithmeticOverflow {
        context: "compound blend sample count",
    })?;
    let required = h
        .checked_sub(1)
        .map_or(Some(0), |rows| rows.checked_mul(stride)?.checked_add(w));
    if stride < w
        || required != Some(output.len())
        || pred0.len() != sample_count
        || pred1.len() != sample_count
    {
        return Err(ReconError::BufferLengthMismatch {
            expected: sample_count,
            actual: output.len(),
        });
    }
    let CompoundBlend::Average {
        implicit_mask,
        cwp_weight,
    } = blend
    else {
        return Err(ReconError::ArithmeticOverflow {
            context: "masked compound blend outside the mask kernels",
        });
    };
    let scaling_templates = [scaling0, scaling1];
    if compound_average_weights_are_uniform(
        implicit_mask,
        cwp_weight,
        w,
        h,
        scaling_templates,
        scaling_templates,
        (frame_w, frame_h),
    ) {
        let preds = pred0
            .chunks_exact(w.max(1))
            .zip(pred1.chunks_exact(w.max(1)));
        for (output, (pred0, pred1)) in output.chunks_mut(stride.max(1)).zip(preds) {
            weighted_row(
                backend,
                pred0,
                pred1,
                bit_depth,
                cwp_weight,
                &mut output[..w],
            )?;
        }
        return Ok(());
    }
    blend_nonuniform_implicit_mask(
        backend,
        pred0,
        pred1,
        (bit_depth, w),
        scaling_templates,
        (frame_w, frame_h),
        output,
        stride,
    )
}

/// Clips each of `samples` to `0..=max_sample` (at most 1023) into `output`, eight at a time.
pub(super) fn clip_samples_into<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    samples: &[i32],
    max_sample: i32,
    output: &mut [T],
) {
    splot_core::with_simd!(backend, simd => {
        let clip = |samples: &[i32; 8]| {
            let half = |lanes: &[i32]| i32x4::from_slice(simd, lanes).clamp(0, max_sample).bitcast::<u32x4<_>>();
            half(&samples[..4]).narrow(half(&samples[4..]))
        };
        let samples = samples.as_chunks::<8>().0.iter();
        if let Some(output) = T::u8_slice_mut(output) {
            for (output, samples) in output.as_chunks_mut::<8>().0.iter_mut().zip(samples) {
                let values = clip(samples);
                *output = *values.narrow(values).to_array().first_chunk::<8>().unwrap_or(&[0; 8]);
            }
        } else if let Some(output) = T::u16_slice_mut(output) {
            for (output, samples) in output.as_chunks_mut::<8>().0.iter_mut().zip(samples) {
                *output = clip(samples).to_array();
            }
        }
    });
}

#[cfg(test)]
#[test]
fn clipped_samples_match_the_sample_clip() {
    fn check<T: ReconSample>(max_sample: i32) {
        let vals = [
            i32::MIN,
            -70_000,
            -1,
            0,
            1,
            254,
            255,
            256,
            1023,
            1024,
            70_000,
            i32::MAX,
        ];
        let samples: Vec<i32> = (0..64)
            .map(|i| vals[i % vals.len()] + (i as i32 % 3) * i32::from(i > 60))
            .collect();
        for len in [16, 64] {
            let mut out = vec![T::default(); len];
            crate::test_support::with_auto_backend!(b => clip_samples_into(b, &samples[..len], max_sample, &mut out));
            for (got, &s) in out.iter().zip(&samples) {
                assert_eq!(i32::from(got.to_u16()), s.clamp(0, max_sample));
            }
        }
    }
    check::<u8>(255);
    check::<u16>(255);
    check::<u16>(1023);
}

/// The § 7.13.3.14 implicit-mask blend of a translational region whose
/// reference starts `scalings` hold, in rows of `width` samples.
#[expect(clippy::too_many_arguments)]
pub(super) fn blend_nonuniform_implicit_mask<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    pred0: &[i32],
    pred1: &[i32],
    (bit_depth, width): (splot_recon::BitDepth, usize),
    scaling_templates: [PlaneScaling; 2],
    (frame_w, frame_h): (usize, usize),
    output: &mut [T],
    output_stride: usize,
) -> splot_recon::Result<()> {
    if output.is_empty() {
        return Ok(());
    }
    let blend = ImplicitMaskBlend::new(bit_depth, frame_w, frame_h);
    let reference_starts =
        scaling_templates.map(|scaling| (scaling.start_x >> 10, scaling.start_y >> 10));
    for (row, ((output, pred0), pred1)) in output
        .chunks_mut(output_stride.max(1))
        .zip(pred0.chunks(width))
        .zip(pred1.chunks(width))
        .enumerate()
    {
        let starts = reference_starts.map(|(x, y)| (x, y + row as i32));
        blend.row(backend, pred0, pred1, starts, &mut output[..width])?;
    }
    Ok(())
}

/// The implicit-mask weights: a reference whose sample position falls outside
/// the frame yields its whole weight to the other reference.
#[derive(Clone, Copy)]
pub(super) struct ImplicitMaskBlend {
    last: (i32, i32),
    max_sample: i32,
}

impl ImplicitMaskBlend {
    pub(super) fn new(bit_depth: splot_recon::BitDepth, frame_w: usize, frame_h: usize) -> Self {
        Self {
            last: (frame_w as i32 - 1, frame_h as i32 - 1),
            max_sample: i32::from(bit_depth.max_sample()),
        }
    }

    fn row<T: ReconSample>(
        self,
        backend: splot_core::simd::SimdBackend,
        left: &[i32],
        right: &[i32],
        starts: [(i32, i32); 2],
        output: &mut [T],
    ) -> splot_recon::Result<()> {
        let bounds = starts.map(|(_, y)| {
            if (0..=self.last.1).contains(&y) {
                self.last.0 as u32 + 1
            } else {
                0
            }
        });
        let width = output.len() as i32;
        let row_weight = |reference: usize| {
            let (first, bound) = (starts[reference].0, bounds[reference] as i32);
            let end = first + width;
            if bound == 0 || end <= 0 || first >= bound {
                Some(0)
            } else {
                (first >= 0 && end <= bound).then_some(32)
            }
        };
        splot_core::with_simd!(backend, simd => {
            if let (Some(weight0), Some(weight1)) = (row_weight(0), row_weight(1)) {
                let mask = i32x4::splat(simd, weight0 - weight1 + 32);
                masked_row(simd, (left, right), self.max_sample, output, |_| mask)
            } else {
                let columns = i32x4::from_slice(simd, &[0, 1, 2, 3]);
                let weight = |reference: usize, col: usize| {
                    let x = columns + (starts[reference].0 + col as i32);
                    x.bitcast::<u32x4<_>>()
                        .simd_lt(bounds[reference])
                        .select(i32x4::splat(simd, 32), i32x4::splat(simd, 0))
                };
                let masks = |col: usize| weight(0, col) - weight(1, col) + 32;
                masked_row(simd, (left, right), self.max_sample, output, masks)
            }
        })
    }
}

/// The § 7.13.3.16 `cwpWeight` blend of a row: [`masked_row`] with the
/// mask `4 * cwp_weight`, the same rounding at four times the scale.
pub(super) fn weighted_row<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    left: &[i32],
    right: &[i32],
    bit_depth: splot_recon::BitDepth,
    cwp_weight: i16,
    output: &mut [T],
) -> splot_recon::Result<()> {
    let max_sample = i32::from(bit_depth.max_sample());
    let weight = 4 * i32::from(cwp_weight);
    splot_core::with_simd!(backend, simd => masked_row(simd, (left, right), max_sample, output, |_| {
        i32x4::splat(simd, weight)
    }))
}

/// `Round2(mask * left + (64 - mask) * right, 6 + InterPostRound)` of each
/// sample of `output`, clipped to `0..=max_sample` (§ 7.13.3.30), as
/// `mask * (left - right) + 64 * right` in eight lanes, with `masks(col)` the
/// masks of columns `col..col + 4`. A ragged end repeats the last four columns; a row
/// under four samples is padded.
#[inline]
fn masked_row<S: Simd, T: ReconSample>(
    simd: S,
    (left, right): (&[i32], &[i32]),
    max_sample: i32,
    output: &mut [T],
    masks: impl Fn(usize) -> i32x4<S>,
) -> splot_recon::Result<()> {
    splot_core::in_scope!(simd, {
        let width = output.len();
        let (Some(left), Some(right)) = (left.get(..width), right.get(..width)) else {
            return Err(ReconError::BufferLengthMismatch {
                expected: width,
                actual: left.len().min(right.len()),
            });
        };
        let shift = 6 + INTER_POST_ROUND;
        let blend = {
            #[inline(always)]
            |col: usize, left: &[i32], right: &[i32]| {
                let (mask, l, r) = (
                    masks(col),
                    i32x4::from_slice(simd, &left[col..col + 4]),
                    i32x4::from_slice(simd, &right[col..col + 4]),
                );
                let value = (mask * (l - r) + (r << 6) + (1 << (shift - 1))) >> shift;
                value.clamp(0, max_sample).bitcast::<u32x4<S>>()
            }
        };
        let store = {
            #[inline(always)]
            |values: u16x8<S>, output: &mut [T]| {
                if let Some(output) = T::u8_slice_mut(output) {
                    output.copy_from_slice(&values.narrow(values).to_array()[..output.len()]);
                } else if let Some(output) = T::u16_slice_mut(output) {
                    output.copy_from_slice(&values.to_array()[..output.len()]);
                }
            }
        };
        if width < 4 {
            let pad = {
                #[inline(always)]
                |samples: &[i32]| -> [i32; 4] {
                    core::array::from_fn(|col| samples.get(col).copied().unwrap_or(0))
                }
            };
            let value = blend(0, &pad(left), &pad(right));
            store(value.narrow(value), output);
            return Ok(());
        }
        let mut start = 0;
        while start + 8 <= width {
            let (mask, l, r) = (
                simd.combine_i32x4(masks(start), masks(start + 4)),
                i32x8::from_slice(simd, &left[start..start + 8]),
                i32x8::from_slice(simd, &right[start..start + 8]),
            );
            let value = (mask * (l - r) + (r << 6) + (1 << (shift - 1))) >> shift;
            let (low, high) = simd.split_i32x8(value.clamp(0, max_sample));
            let values = low.bitcast::<u32x4<S>>().narrow(high.bitcast());
            store(values, &mut output[start..start + 8]);
            start += 8;
        }
        for col in (start..width).step_by(4).map(|col| col.min(width - 4)) {
            let value = blend(col, left, right);
            store(value.narrow(value), &mut output[col..col + 4]);
        }
        Ok(())
    })
}
