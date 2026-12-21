// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::simd::SimdBackend;
use splot_core::span::ByteOffset;
use splot_recon::{
    CurrentFrameSurface, PlaneId, PlaneRect, ReconSample, UnscaledPut, subpel_compound_block_with,
};

use super::{
    CWP_EQUAL, CompoundBlend, CompoundMcBlock, McScratch, Pred0Scratch, ceil_shift,
    compound_average_weights_are_uniform, luma_view, mc_planes, predict_compound_average_into,
    unscaled_put,
};
use crate::Result;

mc_fns! {
    pub(super) fn predict_translational_direct[T: ReconSample](backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, T>, block: &CompoundMcBlock<'_, T>, offset: ByteOffset, mc: &mut McScratch) -> Result<bool> => {
        let CompoundBlend::Average { implicit_mask, cwp_weight } = block.blend else { return Ok(false); };
        if block.sub8x8_chroma || block.warp_params.iter().any(Option::is_some) { return Ok(false); }
        let scaled = block.references.iter().any(|r| r.scaling(PlaneId::Y).is_scaled());
        let done = if scaled {
            [false; 2]
        } else {
            match predict_unscaled(backend, sink, block, (implicit_mask, cwp_weight), offset)? {
                Some(done) => done,
                None => return Ok(false),
            }
        };
        if done[0] && (done[1] || !block.has_chroma) { return Ok(true); }
        predict_planes(backend, sink, block, (implicit_mask, cwp_weight), done, offset, mc)
    };

    fn predict_unscaled[T: ReconSample](backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, T>, block: &CompoundMcBlock<'_, T>, (implicit_mask, cwp_weight): (bool, i16), offset: ByteOffset) -> Result<Option<[bool; 2]>> => {
        let (info, refs) = (sink.info(), block.references);
        let frame = info.storage_luma_size();
        let puts = |plane: PlaneId, sub: (u32, u32)| -> Option<[UnscaledPut; 2]> {
            Some([unscaled_put(block.rect, plane, sub, block.mvs[0], refs[0])?, unscaled_put(block.rect, plane, sub, block.mvs[1], refs[1])?])
        };
        let uniform = |puts: &[UnscaledPut; 2], (sx, sy): (u32, u32)| {
            if !implicit_mask || cwp_weight != CWP_EQUAL { return true; }
            let (lx, ly) = (ceil_shift(frame.width(), sx) as i32 - 1, ceil_shift(frame.height(), sy) as i32 - 1);
            puts.iter().all(|p| {
                let ([x, y], (w, h)) = (p.start, (p.rect.width() as i32, p.rect.height() as i32));
                x >> 10 >= 0 && y >> 10 >= 0 && (x + ((w - 1) << 10)) >> 10 <= lx && (y + ((h - 1) << 10)) >> 10 <= ly
            })
        };
        let [_, (_, sx, sy), _] = mc_planes(info.pixel_format());
        let (Some(luma), chroma) = (puts(PlaneId::Y, (0, 0)), block.has_chroma.then(|| puts(PlaneId::U, (sx, sy))).flatten()) else {
            return Ok(Some([false; 2]));
        };
        if !uniform(&luma, (0, 0)) || chroma.is_some_and(|p| !uniform(&p, (sx, sy))) { return Ok(None); }
        let views = [luma_view(refs[0], luma[0], offset)?, luma_view(refs[1], luma[1], offset)?];
        let cviews = |p| Some([refs[0].settled_plane_view(p)?, refs[1].settled_plane_view(p)?]);
        let chroma = chroma.and_then(|p| Some(([cviews(PlaneId::U)?, cviews(PlaneId::V)?], p)));
        Ok(Some(subpel_compound_block_with(backend, sink, block.interp, cwp_weight, (views, luma), chroma)))
    };

    fn predict_planes[T: ReconSample](backend: SimdBackend, sink: &mut CurrentFrameSurface<'_, '_, T>, block: &CompoundMcBlock<'_, T>, (implicit_mask, cwp_weight): (bool, i16), done: [bool; 2], offset: ByteOffset, mc: &mut McScratch) -> Result<bool> => {
        let (storage, bit_depth) = (sink.info().storage_luma_size(), sink.info().bit_depth());
        let (mut candidates, mut count, narrow) = ([None, None, None], 0, T::u16_slice(&[]).is_some() && bit_depth == splot_recon::BitDepth::Ten);
        for (plane, sx, sy) in mc_planes(sink.info().pixel_format()) {
            if done[usize::from(plane != PlaneId::Y)] || (plane != PlaneId::Y && !block.has_chroma) { continue; }
            let (px, py, bw, bh) = block.rect.plane_rect(plane, sx, sy);
            let scalings = [0, 1].map(|r| block.references[r].scaling(plane).with_mv(px as i32, py as i32, block.mvs[r].row, block.mvs[r].col, sx, sy));
            let frame = (storage.width().div_ceil(1 << sx), storage.height().div_ceil(1 << sy));
            if !compound_average_weights_are_uniform(implicit_mask, cwp_weight, bw, bh, scalings, scalings, frame) { return Ok(false); }
            candidates[count] = Some((plane, PlaneRect::new(px, py, bw, bh)?, scalings));
            count += 1;
        }
        if candidates.iter().flatten().any(|(p, t, _)| sink.rect_mut(*p, *t).is_none()) { return Ok(false); }
        let kernels = sink.kernels();
        for (plane, target, scalings) in candidates.into_iter().flatten() {
            let (views, params) = (super::compound_plane_views(block, plane, scalings, target.height(), offset)?, scalings.map(|s| s.subpel_params(block.interp, target.width(), target.height(), bit_depth)));
            let Some((out, stride)) = sink.rect_mut(plane, target) else { return Ok(false); };
            let pred0 = if narrow { Pred0Scratch::Narrow(&mut mc.mask.preds[0]) } else { Pred0Scratch::Vec(&mut mc.compound_predictions[0]) };
            predict_compound_average_into(backend, kernels, views, &params, cwp_weight, pred0, None, out, stride)?;
        }
        Ok(true)
    };
}
