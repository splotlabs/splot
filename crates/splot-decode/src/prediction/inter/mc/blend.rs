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

enum BlendOut<'a> {
    U8(&'a mut [u8]),
    U16(&'a mut [u16]),
}
impl<'a> BlendOut<'a> {
    mc_fns! {
        #[inline] fn of[T: ReconSample](s: &'a mut [T]) -> Option<Self> => if T::MAX_VALUE <= 255 { T::u8_slice_mut(s).map(Self::U8) } else { T::u16_slice_mut(s).map(Self::U16) };
        #[inline] fn len(&self) -> usize => match self { Self::U8(s) => s.len(), Self::U16(s) => s.len() };
    }
}

impl ImplicitMaskBlend {
    mc_fns! {
        pub(super) fn new(bit_depth: splot_recon::BitDepth, frame_w: usize, frame_h: usize) -> Self => Self { last: (frame_w as i32 - 1, frame_h as i32 - 1), max_sample: i32::from(bit_depth.max_sample()) };

        fn row(self, backend: SimdBackend, left: &[i32], right: &[i32], starts: [(i32, i32); 2], output: BlendOut<'_>) -> splot_recon::Result<()> => {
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
                    let weight = |r: usize, col: usize| (cols + (starts[r].0 + col as i32)).bitcast::<u32x4<_>>().simd_lt(bounds[r]).select(i32x4::splat(simd, 32), i32x4::splat(simd, 0));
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
        frame_w: usize, frame_h: usize, output: PlaneMut<'_, T>,
    ) -> splot_recon::Result<()> => {
        let sample_count = w.checked_mul(h).ok_or(ReconError::ArithmeticOverflow { context: "compound blend sample count" })?;
        let actual = output.width() * output.height();
        let output = output.into_sub(0, 0, w, h).filter(|_| pred0.len() == sample_count && pred1.len() == sample_count);
        let mut output = output.ok_or(ReconError::BufferLengthMismatch { expected: sample_count, actual })?;
        let CompoundBlend::Average { implicit_mask, cwp_weight } = blend else {
            return Err(ReconError::ArithmeticOverflow { context: "masked compound blend outside the mask kernels" });
        };
        let scalings = [scaling0, scaling1];
        if compound_average_weights_are_uniform(implicit_mask, cwp_weight, w, h, scalings, scalings, (frame_w, frame_h)) {
            for (out, (p0, p1)) in output.rows_mut().zip(pred0.chunks_exact(w.max(1)).zip(pred1.chunks_exact(w.max(1)))) { weighted_row(backend, p0, p1, bit_depth, cwp_weight, out)?; }
            return Ok(());
        }
        blend_nonuniform_implicit_mask(backend, pred0, pred1, (bit_depth, w), scalings.map(|s| [s.start_x, s.start_y]), (frame_w, frame_h), output)
    };

    pub(super) fn blend_nonuniform_implicit_mask[T: ReconSample](backend: SimdBackend, pred0: &[i32], pred1: &[i32], (bit_depth, width): (splot_recon::BitDepth, usize), starts: [[i32; 2]; 2], (frame_w, frame_h): (usize, usize), output: PlaneMut<'_, T>) -> splot_recon::Result<()> => {
        if width == 0 { return Ok(()); }
        let (rows, actual) = (pred0.len().min(pred1.len()) / width, output.width() * output.height());
        let mut output = output.into_sub(0, 0, width, rows).ok_or(ReconError::BufferLengthMismatch { expected: width * rows, actual })?;
        let (blend, ref_starts) = (ImplicitMaskBlend::new(bit_depth, frame_w, frame_h), starts.map(|[x, y]| (x >> 10, y >> 10)));
        for (r, ((o, p0), p1)) in output.rows_mut().zip(pred0.chunks_exact(width)).zip(pred1.chunks_exact(width)).enumerate() {
            let Some(o) = BlendOut::of(o) else { return Ok(()) };
            blend.row(backend, p0, p1, ref_starts.map(|(x, y)| (x, y + r as i32)), o)?;
        }
        Ok(())
    };

    pub(super) fn weighted_row[T: ReconSample](backend: SimdBackend, left: &[i32], right: &[i32], bit_depth: splot_recon::BitDepth, cwp_weight: i16, output: &mut [T]) -> splot_recon::Result<()> =>
        if let Some(out) = BlendOut::of(output) { splot_core::with_simd!(backend, simd => masked_row(simd, (left, right), i32::from(bit_depth.max_sample()), out, |_| i32x4::splat(simd, 4 * i32::from(cwp_weight)))) } else { Ok(()) };

    #[inline]
    fn masked_row[S: Simd](simd: S, (left, right): (&[i32], &[i32]), max_sample: i32, mut output: BlendOut<'_>, masks: impl Fn(usize) -> i32x4<S>) -> splot_recon::Result<()> => splot_core::in_scope!(simd, {
        let width = output.len();
        let (Some(left), Some(right)) = (left.get(..width), right.get(..width)) else {
            return Err(ReconError::BufferLengthMismatch { expected: width, actual: left.len().min(right.len()) });
        };
        let shift = 6 + INTER_POST_ROUND;
        let blend = { #[inline(always)] |col: usize, l: &[i32], r: &[i32]| ((masks(col) * (i32x4::from_slice(simd, &l[col..col + 4]) - i32x4::from_slice(simd, &r[col..col + 4])) + (i32x4::from_slice(simd, &r[col..col + 4]) << 6) + (1 << (shift - 1))) >> shift).clamp(0, max_sample).bitcast::<u32x4<S>>() };
        let mut store = {
            #[inline(always)]
            |v: u16x8<S>, start: usize, len: usize| match &mut output {
                BlendOut::U8(o) => o[start..start + len].copy_from_slice(&v.narrow(v).to_array()[..len]),
                BlendOut::U16(o) => o[start..start + len].copy_from_slice(&v.to_array()[..len]),
            }
        };
        if width < 4 {
            let pad = { #[inline(always)] |s: &[i32]| -> [i32; 4] { core::array::from_fn(|c| s.get(c).copied().unwrap_or(0)) } };
            let v = blend(0, &pad(left), &pad(right));
            store(v.narrow(v), 0, width);
            return Ok(());
        }
        let mut start = 0;
        while start + 8 <= width {
            let (mask, l, r) = (simd.combine_i32x4(masks(start), masks(start + 4)), i32x8::from_slice(simd, &left[start..start + 8]), i32x8::from_slice(simd, &right[start..start + 8]));
            let (low, high) = simd.split_i32x8(((mask * (l - r) + (r << 6) + (1 << (shift - 1))) >> shift).clamp(0, max_sample));
            store(low.bitcast::<u32x4<S>>().narrow(high.bitcast()), start, 8);
            start += 8;
        }
        for col in (start..width).step_by(4).map(|col| col.min(width - 4)) { let v = blend(col, left, right); store(v.narrow(v), col, 4); }
        Ok(())
    });
}
