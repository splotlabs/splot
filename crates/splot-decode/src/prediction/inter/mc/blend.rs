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
        backend: SimdBackend, kernels: KernelSelection, pred0: &[i32], pred1: &[i32], bit_depth: splot_recon::BitDepth,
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
            #[cfg(target_arch = "x86_64")]
            if w >= 32 && kernels.has_avx512_v4() {
                let mask = 4 * i32::from(cwp_weight);
                let shift = 6 + INTER_POST_ROUND;
                let max_sample = i32::from(bit_depth.max_sample());
                if let Some(o) = T::u8_slice_mut(&mut *output) {
                    if splot_recon::compound_blend_v4::blend_compound_uniform_u8_v4(kernels, [pred0, pred1], (w, h), (mask, shift, max_sample), (o, stride)) { return Ok(()); }
                } else if let Some(o) = T::u16_slice_mut(&mut *output)
                    && splot_recon::compound_blend_v4::blend_compound_uniform_u16_v4(kernels, [pred0, pred1], (w, h), (mask, shift, max_sample), (o, stride)) { return Ok(()); }
            }
            #[cfg(not(target_arch = "x86_64"))]
            let _ = kernels;
            for (out, (p0, p1)) in output.chunks_mut(stride.max(1)).zip(pred0.chunks_exact(w.max(1)).zip(pred1.chunks_exact(w.max(1)))) { weighted_row(backend, p0, p1, bit_depth, cwp_weight, &mut out[..w])?; }
            return Ok(());
        }
        blend_nonuniform_implicit_mask(backend, pred0, pred1, (bit_depth, w), scalings.map(|s| [s.start_x, s.start_y]), (frame_w, frame_h), output, stride)
    };

    #[expect(clippy::too_many_arguments)]
    pub(super) fn blend_nonuniform_implicit_mask[T: ReconSample](backend: SimdBackend, pred0: &[i32], pred1: &[i32], (bit_depth, width): (splot_recon::BitDepth, usize), starts: [[i32; 2]; 2], frame: (usize, usize), output: &mut [T], output_stride: usize) -> splot_recon::Result<()> =>
        if let Some(out) = BlendOut::of(output) { blend_nonuniform_raw(backend, pred0, pred1, (bit_depth, width), starts, frame, out, output_stride) } else { Ok(()) };

    #[expect(clippy::too_many_arguments)]
    fn blend_nonuniform_raw(backend: SimdBackend, pred0: &[i32], pred1: &[i32], (bit_depth, width): (splot_recon::BitDepth, usize), starts: [[i32; 2]; 2], (frame_w, frame_h): (usize, usize), output: BlendOut<'_>, output_stride: usize) -> splot_recon::Result<()> => {
        if output.len() == 0 { return Ok(()); }
        let (blend, stride, ref_starts) = (ImplicitMaskBlend::new(bit_depth, frame_w, frame_h), output_stride.max(1), starts.map(|[x, y]| (x >> 10, y >> 10)));
        match output {
            BlendOut::U8(o) => for (r, ((o, p0), p1)) in o.chunks_mut(stride).zip(pred0.chunks(width)).zip(pred1.chunks(width)).enumerate() { blend.row(backend, p0, p1, ref_starts.map(|(x, y)| (x, y + r as i32)), BlendOut::U8(&mut o[..width]))?; },
            BlendOut::U16(o) => for (r, ((o, p0), p1)) in o.chunks_mut(stride).zip(pred0.chunks(width)).zip(pred1.chunks(width)).enumerate() { blend.row(backend, p0, p1, ref_starts.map(|(x, y)| (x, y + r as i32)), BlendOut::U16(&mut o[..width]))?; },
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
