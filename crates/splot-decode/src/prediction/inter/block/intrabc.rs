// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::{FrameHeaderCore, IntrabcParams};
use splot_core::span::ByteOffset;
use splot_recon::{
    BitDepth, CurrentFrameSurface, CurrentFrameWorkspace, PlaneId, PlaneRect, ReconSample,
};

use crate::Result;
use crate::bitstream::tile_payload::DecodeBlockFrontier;
use crate::filters::wienerns_lr::intrabc_records::{
    IntrabcBlockGeometry, IntrabcInfo, IntrabcPredictionGeometry,
    derive_intrabc_luma_prediction_geometry,
};
use crate::prediction::inter::mv_scaling::{PlaneScaling, derive_plane_scaling};
use crate::prediction::inter::{
    InterResidual, InterResidualBlock, MotionVector, add_inter_residual_to_workspace_with, mc,
};

inter_structs! {
    pub struct IntrabcReconPrediction { luma_target: CopyRect, luma_source: IntrabcLumaSource, chroma: Option<IntrabcChromaPrediction>, morph_mv: Option<MotionVector>, morph_avail: (bool, bool) }
    #[derive(Clone, Copy)] struct IntrabcChromaPrediction { target: CopyRect, scaling: PlaneScaling }
    pub struct IntrabcReconCommand { prediction: IntrabcReconPrediction, residual: Option<InterResidual>, segment_id: u8, qindex: u32, luma_use_tcq: bool, bit_depth: BitDepth }
}

#[derive(Clone, Copy)]
struct CopyRect([u16; 4]);

impl CopyRect {
    fn new(rect: PlaneRect) -> Result<Self> {
        let [x, y, w, h] = [rect.x(), rect.y(), rect.width(), rect.height()].map(|v| {
            u16::try_from(v).map_err(|_| crate::DecodeHeaderStateError::InvalidInterPartitionState)
        });
        Ok(Self([x?, y?, w?, h?]))
    }

    fn rect(self) -> splot_recon::Result<PlaneRect> {
        let [x, y, w, h] = self.0.map(usize::from);
        PlaneRect::new(x, y, w, h)
    }
}

enum IntrabcLumaSource {
    Copy(CopyRect),
    Subpel(PlaneScaling),
}

impl IntrabcReconPrediction {
    inter_fns! {
        pub fn derive(core: &FrameHeaderCore, frontier: &DecodeBlockFrontier, morph_avail: (bool, bool), n4w: usize, n4h: usize, info: IntrabcInfo, (sub_x, sub_y): (u32, u32), tile_offset: ByteOffset) -> Result<Self> => {
            let chroma_mi = frontier.has_chroma.then(|| { let c = frontier.chroma_ref_geometry(); (c.row(), c.col()) });
            let luma = derive_intrabc_luma_prediction_geometry(core, IntrabcBlockGeometry::from_frontier(frontier, n4w, n4h), chroma_mi, info, tile_offset)?;
            let chroma = if frontier.has_chroma { Self::derive_chroma(core, frontier, info, luma, sub_x, sub_y, tile_offset)? } else { None };
            Ok(Self {
                luma_target: CopyRect::new(luma.target)?,
                luma_source: if luma.fractional { IntrabcLumaSource::Subpel(luma.scaling) } else { IntrabcLumaSource::Copy(CopyRect::new(luma.source)?) },
                chroma, morph_mv: info.morph_pred.then_some(MotionVector { row: info.block_mv.row, col: info.block_mv.col }), morph_avail,
            })
        };
        #[cfg(feature = "block-evidence")]
        pub(super) fn direct_luma_source(&self) -> Result<Option<PlaneRect>> => match self.luma_source {
            IntrabcLumaSource::Copy(source) => Ok(Some(source.rect()?)), IntrabcLumaSource::Subpel(_) => Ok(None),
        };
        fn derive_chroma(core: &FrameHeaderCore, frontier: &DecodeBlockFrontier, info: IntrabcInfo, luma_prediction: IntrabcPredictionGeometry, sub_x: u32, sub_y: u32, tile_offset: ByteOffset) -> Result<Option<IntrabcChromaPrediction>> => {
            let prediction = if frontier.chroma_offset {
                let cr = frontier.chroma_ref_geometry();
                derive_intrabc_luma_prediction_geometry(core, IntrabcBlockGeometry::from_chroma_ref(cr.row(), cr.col(), cr.size()), None, info, tile_offset)?
            } else { luma_prediction };
            let luma = prediction.target;
            let fs = core.frame_size.ok_or(crate::DecodeHeaderStateError::MissingFrameSize)?;
            let ((cx, cy), (cw, ch)) = ((luma.x() >> sub_x, luma.y() >> sub_y), (luma.width() >> sub_x, luma.height() >> sub_y));
            if cw == 0 || ch == 0 { return Ok(None); }
            let (fw, fh) = (fs.width as i32, fs.height as i32);
            let mut scaling = derive_plane_scaling(cx as i32, cy as i32, info.block_mv.row, info.block_mv.col, sub_x, sub_y, fw, fh, fw, fh);
            scaling.last_x = prediction.scaling.last_x >> sub_x;
            scaling.last_y = prediction.scaling.last_y >> sub_y;
            Ok(Some(IntrabcChromaPrediction { target: CopyRect::new(PlaneRect::new(cx, cy, cw, ch)?)?, scaling }))
        };
    }
}

impl IntrabcReconCommand {
    inter_fns! {
        pub fn new(prediction: IntrabcReconPrediction, residual: Option<InterResidual>, segment_id: u8, qindex: u32, luma_use_tcq: bool, bit_depth: BitDepth) -> Self => Self { prediction, residual, segment_id, qindex, luma_use_tcq, bit_depth };
        pub(crate) fn reconstruct[T: ReconSample](&self, backend: splot_core::simd::SimdBackend, residual_blocks: &[InterResidualBlock], residual_coeffs: &[i32], workspace: &mut CurrentFrameWorkspace<T>, mc_scratch: &mut mc::McScratch, res_ws: &mut crate::pipeline::general_intra::ResidualWorkspace) -> Result<()> => {
            let p = &self.prediction;
            let target = p.luma_target.rect()?;
            match p.luma_source {
                IntrabcLumaSource::Subpel(scaling) => mc::intrabc_predict_subpel_plane_into(backend, workspace, PlaneId::Y, target, scaling, mc_scratch)?,
                IntrabcLumaSource::Copy(source) => mc::intrabc_copy_plane_into(workspace, PlaneId::Y, source.rect()?, target)?,
            }
            if let Some(mv) = p.morph_mv { crate::prediction::inter::bawp::apply_intrabc_morph_pred(backend, workspace, target, p.morph_avail, mv)?; }
            if let Some(chroma) = p.chroma {
                let target = chroma.target.rect()?;
                for plane in [PlaneId::U, PlaneId::V] { mc::intrabc_predict_subpel_plane_into(backend, workspace, plane, target, chroma.scaling, mc_scratch)?; }
            }
            #[cfg(feature = "block-evidence")]
            for (plane, target) in [(PlaneId::Y, Some(p.luma_target)), (PlaneId::U, p.chroma.map(|c| c.target)), (PlaneId::V, p.chroma.map(|c| c.target))] {
                let rect = target.and_then(|t| t.rect().ok());
                crate::block_evidence::stages::predicted_block(&CurrentFrameSurface::Frame(workspace), plane, rect, self.residual.as_ref().is_some_and(|r| r.has_plane(residual_blocks, plane)));
            }
            if let Some(residual) = self.residual.as_ref() {
                let (res_scratch, quantizer) = res_ws.split_mut();
                quantizer.set_segment(usize::from(self.segment_id));
                add_inter_residual_to_workspace_with(backend, &mut CurrentFrameSurface::Frame(workspace), res_scratch, quantizer, residual, residual_blocks, residual_coeffs, self.qindex, self.luma_use_tcq, false, self.bit_depth)?;
            }
            Ok(())
        };
    }
}

inter_fns! {
    pub(crate) fn global_intrabc_enabled(params: Option<IntrabcParams>) -> bool => params.is_some_and(|p| p.allow_global_intrabc == Some(true));
}

#[cfg(test)]
mod tests {
    use splot_core::headers::frame::IntrabcParams;

    use super::{IntrabcReconCommand, global_intrabc_enabled};

    #[test]
    fn recon_command_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<IntrabcReconCommand>();
    }

    #[test]
    fn global_intrabc_enabled_follows_only_the_global_flag() {
        let params = |global, local| IntrabcParams {
            allow_intrabc: true,
            allow_global_intrabc: global,
            allow_local_intrabc: local,
            change_bvp_drl: None,
            max_bvp_drl_bits_minus_1: None,
        };

        assert!(!global_intrabc_enabled(None));
        for global in [None, Some(false), Some(true)] {
            for local in [None, Some(false), Some(true)] {
                assert_eq!(
                    global_intrabc_enabled(Some(params(global, local))),
                    global == Some(true),
                    "global={global:?}, local={local:?}"
                );
            }
        }
    }
}
