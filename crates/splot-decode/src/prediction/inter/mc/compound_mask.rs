// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compound blocks that blend through a mask: wedge, difference weight, and implicit edge mask.

use splot_core::simd::SimdBackend;
use splot_core::span::ByteOffset;
use splot_recon::{
    BitDepth, CurrentFrameSurface, KernelSelection, PlaneId, PlaneRect, ReconError, ReconSample,
    blend_diff_weighted_i16_with, blend_diff_weighted_u8_with_kernels,
    blend_diff_weighted_wide_with_kernels, blend_mask_strided_i16_with, blend_mask_strided_u8_with,
    blend_mask_strided_wide_with, blend_mask_u8_with_kernels, blend_mask_wide_with_kernels,
    subpel_predict_block_compound_intermediate_into_with_kernels, wedge_mask_into_with_kernels,
    wedge_mask_strided,
};
#[cfg(test)]
use splot_recon::{blend_diff_weighted_wide_with, wedge_mask_into_with};

use super::super::mv_scaling::PlaneScaling;
use super::{
    CompoundBlend, CompoundMcBlock, McScratch, Pred0Scratch, compound_average_weights_are_uniform,
    grown, mc_planes, predict_compound_average_into, predict_plane_with_samples,
    translational_compound_plane, write_plane_with_samples,
};
use crate::Result;

mc_structs! {
    #[derive(Debug, Default)]
    pub(super) struct Scratch { pub(super) preds: [Vec<i16>; 2], wide: [Vec<i32>; 2], pub(super) mask: Vec<u8> }
    pub(super) struct PlaneLayout {
        pub(super) plane: PlaneId, pub(super) size: (usize, usize), pub(super) sub: (u32, u32),
        pub(super) chroma_sub: (u32, u32), pub(super) scalings: [PlaneScaling; 2], pub(super) frame: (usize, usize),
    }
}

impl Scratch {
    pub(super) const fn new() -> Self {
        Self {
            preds: [Vec::new(), Vec::new()],
            wide: [Vec::new(), Vec::new()],
            mask: Vec::new(),
        }
    }
}

#[derive(Clone, Copy)]
enum Preds<'a> {
    Narrow([&'a [i16]; 2]),
    Wide([&'a [i32]; 2]),
}

enum BlendOut<'a> {
    U8(&'a mut [u8]),
    U16(&'a mut [u16]),
}

mc_fns! {
    pub(super) fn predict[T: ReconSample](backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, T>, block: &CompoundMcBlock<'_, T>, offset: ByteOffset, mc: &mut McScratch) -> Result<bool> => {
        if block.warp_params.iter().any(Option::is_some) { return Ok(false); }
        predict_planes(backend, sink, block, offset, mc).map(|()| true)
    };

    fn fill_intermediates[T: ReconSample, P: splot_recon::CompoundPredictor + Copy + Default](
        backend: SimdBackend, kernels: KernelSelection, tr: &super::TranslationalCompoundPlane<'_, T>, bufs: &mut [Vec<P>; 2], len: usize,
    ) -> splot_recon::Result<()> => {
        for (pred, (view, params)) in bufs.iter_mut().zip(tr.plane.views.into_iter().zip(&tr.params)) {
            subpel_predict_block_compound_intermediate_into_with_kernels(backend, kernels, view, params, None, grown(pred, len), tr.plane.block_w)?;
        }
        Ok(())
    };

    fn predict_planes[T: ReconSample](backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, T>, block: &CompoundMcBlock<'_, T>, offset: ByteOffset, mc: &mut McScratch) -> Result<()> => {
        let (info, bit_depth, kernels) = (sink.info(), sink.info().bit_depth(), sink.kernels());
        let narrow = (T::u8_slice(&[]).is_some() && bit_depth == BitDepth::Eight)
            || (T::u16_slice(&[]).is_some() && bit_depth == BitDepth::Ten);
        let (storage, planes) = (info.storage_luma_size(), mc_planes(info.pixel_format()));
        let (scratch, samples, compound) = (&mut mc.mask, &mut mc.samples, &mut mc.compound_predictions[0]);
        for (plane, sx, sy) in planes {
            if plane != PlaneId::Y && !block.has_chroma { continue; }
            if plane != PlaneId::Y && block.sub8x8_chroma {
                predict_plane_with_samples(backend, sink, block.references[0], plane, block.rect, block.mvs[0], block.interp, (sx, sy), offset, samples)?;
                continue;
            }
            let tr = translational_compound_plane(info, block, plane, sx, sy, offset)?;
            let (w, h) = (tr.plane.block_w, tr.plane.block_h);
            let target = PlaneRect::new(tr.plane.plane_x, tr.plane.plane_y, w, h)?;
            let layout = PlaneLayout {
                plane, size: (w, h), sub: (sx, sy), chroma_sub: (planes[1].1, planes[1].2),
                scalings: tr.plane.scalings, frame: (storage.width().div_ceil(1 << sx), storage.height().div_ceil(1 << sy)),
            };
            if let CompoundBlend::Average { implicit_mask, cwp_weight } = block.blend
                && compound_average_weights_are_uniform(implicit_mask, cwp_weight, w, h, tr.plane.scalings, tr.plane.scalings, layout.frame)
            {
                write_plane_with_samples(backend, sink, plane, target, samples, |out, stride| {
                    let pred0 = if narrow { Pred0Scratch::Narrow(&mut scratch.preds[0]) } else { Pred0Scratch::Vec(compound) };
                    Ok(predict_compound_average_into(backend, kernels, tr.plane.views, &tr.params, cwp_weight, pred0, None, out, stride)?)
                })?;
                continue;
            }
            let len = w * h;
            let preds = if narrow { fill_intermediates(backend, kernels, &tr, &mut scratch.preds, len)?; Preds::Narrow([&scratch.preds[0][..len], &scratch.preds[1][..len]]) } else { fill_intermediates(backend, kernels, &tr, &mut scratch.wide, len)?; Preds::Wide([&scratch.wide[0][..len], &scratch.wide[1][..len]]) };
            let meta = (block.blend, (block.rect.luma_w, block.rect.luma_h), block.has_chroma && !block.sub8x8_chroma);
            write_plane_with_samples(backend, sink, plane, target, samples, |out, stride| Ok(blend_plane((backend, kernels), meta, &layout, preds, &mut scratch.mask, (blend_out(out, bit_depth)?, stride), (bit_depth, T::TYPE_NAME))?))?;
        }
        Ok(())
    };

    pub(super) fn blend_warp_plane[T: ReconSample]((backend, kernels): (SimdBackend, KernelSelection), block: &CompoundMcBlock<'_, T>, layout: &PlaneLayout, preds: [&[i32]; 2], mask: &mut Vec<u8>, (output, stride): (&mut [T], usize), bit_depth: BitDepth) -> splot_recon::Result<()> => {
        let meta = (block.blend, (block.rect.luma_w, block.rect.luma_h), block.has_chroma && !block.sub8x8_chroma);
        let out = blend_out(output, bit_depth)?;
        blend_plane((backend, kernels), meta, layout, Preds::Wide(preds), mask, (out, stride), (bit_depth, T::TYPE_NAME))
    };

    #[inline]
    fn blend_out['a, T: ReconSample](output: &'a mut [T], bit_depth: BitDepth) -> splot_recon::Result<BlendOut<'a>> =>
        if T::MAX_VALUE <= 255 { T::u8_slice_mut(output).map(BlendOut::U8) } else { T::u16_slice_mut(output).map(BlendOut::U16) }.ok_or_else(|| unsupported(T::TYPE_NAME, bit_depth));

    fn blend_plane((backend, kernels): (SimdBackend, KernelSelection), (blend, luma, has_chroma): (CompoundBlend, (usize, usize), bool), layout: &PlaneLayout, preds: Preds<'_>, mask: &mut Vec<u8>, (output, stride): (BlendOut<'_>, usize), (bit_depth, sample_type): (BitDepth, &'static str)) -> splot_recon::Result<()> => {
        let ((w, h), (sx, sy)) = (layout.size, layout.sub);
        let len = w * h;
        if matches!(output, BlendOut::U8(_)) && bit_depth != BitDepth::Eight { return Err(unsupported(sample_type, bit_depth)); }
        let strided_mask = match blend {
            CompoundBlend::DiffWeighted { inverse } if layout.plane == PlaneId::Y => {
                let cm = has_chroma.then(|| { let sub @ (cx, cy) = layout.chroma_sub; let cw = w >> cx; (grown(mask, cw * (h >> cy)), cw, sub) });
                match (preds, output) {
                    (Preds::Narrow(p), BlendOut::U8(o)) => blend_diff_weighted_u8_with_kernels(backend, kernels, o, stride, p, (w, h), inverse, cm),
                    (Preds::Narrow(p), BlendOut::U16(o)) => blend_diff_weighted_i16_with(backend, o, stride, p, (w, h), (inverse, bit_depth), cm),
                    (Preds::Wide(p), BlendOut::U8(o)) => blend_diff_weighted_wide_with_kernels(backend, kernels, o, stride, p, (w, h), (inverse, bit_depth), cm),
                    (Preds::Wide(p), BlendOut::U16(o)) => blend_diff_weighted_wide_with_kernels(backend, kernels, o, stride, p, (w, h), (inverse, bit_depth), cm),
                }
                return Ok(());
            }
            CompoundBlend::Wedge { index, sign } if layout.plane == PlaneId::Y => wedge_mask_strided(luma.0, luma.1, index.into(), sign)?,
            _ => {
                match blend {
                    CompoundBlend::Wedge { index, sign } if layout.plane != PlaneId::V => wedge_mask_into_with_kernels(backend, kernels, grown(mask, len), (w, h), luma, (index.into(), sign), (sx, sy))?,
                    CompoundBlend::Average { .. } if layout.plane != PlaneId::V => implicit_mask_map(grown(mask, len), w, layout.scalings, layout.frame),
                    _ => {}
                }
                (mask.get(..len).ok_or(ReconError::BufferLengthMismatch { expected: len, actual: mask.len() })?, w)
            }
        };
        match (preds, output) {
            (Preds::Narrow(p), BlendOut::U8(o)) if strided_mask.1 == w => blend_mask_u8_with_kernels(backend, kernels, o, stride, p, strided_mask.0, (w, h)),
            (Preds::Narrow(p), BlendOut::U8(o)) => blend_mask_strided_u8_with(backend, o, stride, p, strided_mask, (w, h)),
            (Preds::Narrow(p), BlendOut::U16(o)) => blend_mask_strided_i16_with(backend, o, stride, p, strided_mask, (w, h), bit_depth),
            (Preds::Wide(p), BlendOut::U8(o)) => blend_mask_strided_wide_with(backend, o, stride, p, strided_mask, (w, h), bit_depth),
            (Preds::Wide(p), BlendOut::U16(o)) if strided_mask.1 == w => blend_mask_wide_with_kernels(backend, kernels, o, stride, p, strided_mask.0, (w, h), bit_depth),
            (Preds::Wide(p), BlendOut::U16(o)) => blend_mask_strided_wide_with(backend, o, stride, p, strided_mask, (w, h), bit_depth),
        }
        Ok(())
    };

    const fn unsupported(sample_type: &'static str, bit_depth: BitDepth) -> ReconError => ReconError::SampleTypeUnsupportedBitDepth { sample_type, bit_depth };

    fn implicit_mask_map(mask: &mut [u8], w: usize, scalings: [PlaneScaling; 2], (frame_w, frame_h): (usize, usize)) => {
        let starts = scalings.map(|s| (s.start_x >> 10, s.start_y >> 10));
        let (w, rows) = (w.max(1), mask.len() / w.max(1));
        let inside = |row: usize| starts.map(|(_, y)| (0..frame_h as i32).contains(&(y + row as i32)));
        let mut row = 0;
        while row < rows {
            let band = inside(row);
            let end = (row + 1..rows).find(|&next| inside(next) != band).unwrap_or(rows);
            let [run0, run1] = [0, 1].map(|r| {
                let x = starts[r].0;
                (-x).clamp(0, w as i32) as usize..(frame_w as i32 - x).clamp(0, w as i32) as usize * usize::from(band[r])
            });
            let both = run0.start.max(run1.start)..run0.end.min(run1.end);
            let weights = &mut mask[row * w..(row + 1) * w];
            weights.fill(32);
            for (run, weight) in [(run0, 64), (run1, 0), (both, 32)] { weights.get_mut(run).unwrap_or_default().fill(weight); }
            let mut filled = row + 1;
            while filled < end {
                let count = (filled - row).min(end - filled);
                mask.copy_within(row * w..(row + count) * w, filled * w);
                filled += count;
            }
            row = end;
        }
    };
}

#[cfg(test)]
#[path = "compound_mask_tests.rs"]
mod tests;
