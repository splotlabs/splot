// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use fearless_simd::{
    Bytes as _, Select as _, Simd, SimdBase as _, SimdNarrow as _, i32x4, i32x8, u16x8, u32x4,
};

mc_structs! {
    #[derive(Clone, Copy)]
    pub(super) struct ImplicitMaskBlend { last: (i32, i32), max_sample: i32 }
}

impl ImplicitMaskBlend {
    mc_fns! {
        pub(super) fn new(bit_depth: splot_recon::BitDepth, frame_w: usize, frame_h: usize) -> Self => Self {
            last: (frame_w as i32 - 1, frame_h as i32 - 1),
            max_sample: i32::from(bit_depth.max_sample()),
        };

        fn row[T: ReconSample](self, backend: SimdBackend, left: &[i32], right: &[i32], starts: [(i32, i32); 2], output: &mut [T]) -> splot_recon::Result<()> => {
            let bounds = starts.map(|(_, y)| if (0..=self.last.1).contains(&y) { self.last.0 as u32 + 1 } else { 0 });
            let width = output.len() as i32;
            let row_weight = |r: usize| {
                let (first, bound) = (starts[r].0, bounds[r] as i32);
                let end = first + width;
                if bound == 0 || end <= 0 || first >= bound { Some(0) } else { (first >= 0 && end <= bound).then_some(32) }
            };
            splot_core::with_simd!(backend, simd => {
                if let (Some(w0), Some(w1)) = (row_weight(0), row_weight(1)) {
                    let mask = i32x4::splat(simd, w0 - w1 + 32);
                    masked_row(simd, (left, right), self.max_sample, output, |_| mask)
                } else {
                    let cols = i32x4::from_slice(simd, &[0, 1, 2, 3]);
                    let weight = |r: usize, col: usize| {
                        (cols + (starts[r].0 + col as i32)).bitcast::<u32x4<_>>().simd_lt(bounds[r]).select(i32x4::splat(simd, 32), i32x4::splat(simd, 0))
                    };
                    masked_row(simd, (left, right), self.max_sample, output, |col| weight(0, col) - weight(1, col) + 32)
                }
            })
        };
    }
}

mc_fns! {
    #[expect(clippy::too_many_arguments)]
    pub(super) fn blend_compound_average[T: ReconSample](
        backend: SimdBackend, pred0: &[i32], pred1: &[i32], bit_depth: splot_recon::BitDepth,
        w: usize, h: usize, blend: CompoundBlend, scaling0: PlaneScaling, scaling1: PlaneScaling,
        frame_w: usize, frame_h: usize, output: &mut [T], stride: usize,
    ) -> splot_recon::Result<()> => {
        let sample_count = w.checked_mul(h).ok_or(ReconError::ArithmeticOverflow { context: "compound blend sample count" })?;
        let required = h.checked_sub(1).map_or(Some(0), |rows| rows.checked_mul(stride)?.checked_add(w));
        if stride < w || required != Some(output.len()) || pred0.len() != sample_count || pred1.len() != sample_count {
            return Err(ReconError::BufferLengthMismatch { expected: sample_count, actual: output.len() });
        }
        let CompoundBlend::Average { implicit_mask, cwp_weight } = blend else {
            return Err(ReconError::ArithmeticOverflow { context: "masked compound blend outside the mask kernels" });
        };
        let scalings = [scaling0, scaling1];
        if compound_average_weights_are_uniform(implicit_mask, cwp_weight, w, h, scalings, scalings, (frame_w, frame_h)) {
            let preds = pred0.chunks_exact(w.max(1)).zip(pred1.chunks_exact(w.max(1)));
            for (out, (p0, p1)) in output.chunks_mut(stride.max(1)).zip(preds) {
                weighted_row(backend, p0, p1, bit_depth, cwp_weight, &mut out[..w])?;
            }
            return Ok(());
        }
        blend_nonuniform_implicit_mask(backend, pred0, pred1, (bit_depth, w), scalings, (frame_w, frame_h), output, stride)
    };

    #[expect(clippy::too_many_arguments)]
    pub(super) fn blend_nonuniform_implicit_mask[T: ReconSample](
        backend: SimdBackend, pred0: &[i32], pred1: &[i32], (bit_depth, width): (splot_recon::BitDepth, usize),
        scaling_templates: [PlaneScaling; 2], (frame_w, frame_h): (usize, usize), output: &mut [T], output_stride: usize,
    ) -> splot_recon::Result<()> => {
        if output.is_empty() { return Ok(()); }
        let blend = ImplicitMaskBlend::new(bit_depth, frame_w, frame_h);
        let ref_starts = scaling_templates.map(|s| (s.start_x >> 10, s.start_y >> 10));
        for (row, ((out, p0), p1)) in output.chunks_mut(output_stride.max(1)).zip(pred0.chunks(width)).zip(pred1.chunks(width)).enumerate() {
            blend.row(backend, p0, p1, ref_starts.map(|(x, y)| (x, y + row as i32)), &mut out[..width])?;
        }
        Ok(())
    };

    pub(super) fn weighted_row[T: ReconSample](backend: SimdBackend, left: &[i32], right: &[i32], bit_depth: splot_recon::BitDepth, cwp_weight: i16, output: &mut [T]) -> splot_recon::Result<()> => {
        let (max_sample, weight) = (i32::from(bit_depth.max_sample()), 4 * i32::from(cwp_weight));
        splot_core::with_simd!(backend, simd => masked_row(simd, (left, right), max_sample, output, |_| i32x4::splat(simd, weight)))
    };

    #[inline]
    fn masked_row[S: Simd, T: ReconSample](simd: S, (left, right): (&[i32], &[i32]), max_sample: i32, output: &mut [T], masks: impl Fn(usize) -> i32x4<S>) -> splot_recon::Result<()> => splot_core::in_scope!(simd, {
        let width = output.len();
        let (Some(left), Some(right)) = (left.get(..width), right.get(..width)) else {
            return Err(ReconError::BufferLengthMismatch { expected: width, actual: left.len().min(right.len()) });
        };
        let shift = 6 + INTER_POST_ROUND;
        let blend = {
            #[inline(always)]
            |col: usize, l: &[i32], r: &[i32]| {
                let (mask, l, r) = (masks(col), i32x4::from_slice(simd, &l[col..col + 4]), i32x4::from_slice(simd, &r[col..col + 4]));
                ((mask * (l - r) + (r << 6) + (1 << (shift - 1))) >> shift).clamp(0, max_sample).bitcast::<u32x4<S>>()
            }
        };
        let store = {
            #[inline(always)]
            |values: u16x8<S>, out: &mut [T]| {
                if let Some(out) = T::u8_slice_mut(out) { out.copy_from_slice(&values.narrow(values).to_array()[..out.len()]); }
                else if let Some(out) = T::u16_slice_mut(out) { out.copy_from_slice(&values.to_array()[..out.len()]); }
            }
        };
        if width < 4 {
            let pad = { #[inline(always)] |s: &[i32]| -> [i32; 4] { core::array::from_fn(|c| s.get(c).copied().unwrap_or(0)) } };
            let v = blend(0, &pad(left), &pad(right));
            store(v.narrow(v), output);
            return Ok(());
        }
        let mut start = 0;
        while start + 8 <= width {
            let (mask, l, r) = (simd.combine_i32x4(masks(start), masks(start + 4)), i32x8::from_slice(simd, &left[start..start + 8]), i32x8::from_slice(simd, &right[start..start + 8]));
            let (low, high) = simd.split_i32x8(((mask * (l - r) + (r << 6) + (1 << (shift - 1))) >> shift).clamp(0, max_sample));
            store(low.bitcast::<u32x4<S>>().narrow(high.bitcast()), &mut output[start..start + 8]);
            start += 8;
        }
        for col in (start..width).step_by(4).map(|col| col.min(width - 4)) {
            let v = blend(col, left, right);
            store(v.narrow(v), &mut output[col..col + 4]);
        }
        Ok(())
    });
}
