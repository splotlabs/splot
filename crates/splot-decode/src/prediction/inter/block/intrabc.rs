// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::{FrameHeaderCore, IntrabcParams};
use splot_core::span::ByteOffset;
use splot_recon::{
    BitDepth, CurrentFrameSurface, CurrentFrameWorkspace, PlaneId, PlaneRect, ReconSample,
};

use crate::bitstream::tile_payload::{DecodeBlockFrontier, FrameQmSegmentScope};
use crate::filters::wienerns_lr::intrabc_records::{
    IntrabcBlockGeometry, IntrabcInfo, IntrabcPredictionGeometry,
    derive_intrabc_luma_prediction_geometry,
};
use crate::prediction::inter::mv_scaling::{PlaneScaling, derive_plane_scaling};
use crate::prediction::inter::{InterResidual, InterResidualBlock, MotionVector, mc};
use crate::{Result, prediction::inter::add_inter_residual_to_workspace};

pub struct IntrabcReconPrediction {
    luma_target: PlaneRect,
    luma_source: IntrabcLumaSource,
    chroma: Option<IntrabcChromaPrediction>,
    morph_mv: Option<MotionVector>,
    /// § 7.13.3.25 `AvailU` / `AvailL`, which `is_inside` scopes to the current tile.
    morph_avail: (bool, bool),
}

enum IntrabcLumaSource {
    Copy(PlaneRect),
    Subpel(PlaneScaling),
}

#[derive(Clone, Copy)]
struct IntrabcChromaPrediction {
    target: PlaneRect,
    scaling: PlaneScaling,
}

impl IntrabcReconPrediction {
    #[expect(clippy::too_many_arguments)]
    pub fn derive(
        core: &FrameHeaderCore,
        frontier: &DecodeBlockFrontier,
        morph_avail: (bool, bool),
        n4w: usize,
        n4h: usize,
        info: IntrabcInfo,
        (sub_x, sub_y): (u32, u32),
        tile_offset: ByteOffset,
    ) -> Result<Self> {
        let chroma_mi = frontier.has_chroma.then(|| {
            let chroma = frontier.chroma_ref_geometry();
            (chroma.row(), chroma.col())
        });
        let luma = derive_intrabc_luma_prediction_geometry(
            core,
            IntrabcBlockGeometry::from_frontier(frontier, n4w, n4h),
            chroma_mi,
            info,
            tile_offset,
        )?;
        let chroma = if frontier.has_chroma {
            Self::derive_chroma(core, frontier, info, luma, sub_x, sub_y, tile_offset)?
        } else {
            None
        };
        let morph_mv = info.morph_pred.then_some(MotionVector {
            row: info.block_mv.row,
            col: info.block_mv.col,
        });
        Ok(Self {
            luma_target: luma.target,
            luma_source: if luma.fractional {
                IntrabcLumaSource::Subpel(luma.scaling)
            } else {
                IntrabcLumaSource::Copy(luma.source)
            },
            chroma,
            morph_mv,
            morph_avail,
        })
    }

    #[cfg(feature = "block-evidence")]
    pub(super) const fn direct_luma_source(&self) -> Option<PlaneRect> {
        match self.luma_source {
            IntrabcLumaSource::Copy(source) => Some(source),
            IntrabcLumaSource::Subpel(_) => None,
        }
    }

    fn derive_chroma(
        core: &FrameHeaderCore,
        frontier: &DecodeBlockFrontier,
        info: IntrabcInfo,
        luma_prediction: IntrabcPredictionGeometry,
        sub_x: u32,
        sub_y: u32,
        tile_offset: ByteOffset,
    ) -> Result<Option<IntrabcChromaPrediction>> {
        let prediction = if frontier.chroma_offset {
            let chroma_ref = frontier.chroma_ref_geometry();
            derive_intrabc_luma_prediction_geometry(
                core,
                IntrabcBlockGeometry::from_chroma_ref(
                    chroma_ref.row(),
                    chroma_ref.col(),
                    chroma_ref.size(),
                ),
                None,
                info,
                tile_offset,
            )?
        } else {
            luma_prediction
        };
        let luma = prediction.target;
        let frame_size = core
            .frame_size
            .ok_or(crate::DecodeHeaderStateError::MissingFrameSize)?;
        let (cx, cy) = (luma.x() >> sub_x, luma.y() >> sub_y);
        let (cw, ch) = (luma.width() >> sub_x, luma.height() >> sub_y);
        if cw == 0 || ch == 0 {
            return Ok(None);
        }
        let mut scaling = derive_plane_scaling(
            cx as i32,
            cy as i32,
            info.block_mv.row,
            info.block_mv.col,
            sub_x,
            sub_y,
            frame_size.width as i32,
            frame_size.height as i32,
            frame_size.width as i32,
            frame_size.height as i32,
        );
        scaling.last_x = prediction.scaling.last_x >> sub_x;
        scaling.last_y = prediction.scaling.last_y >> sub_y;
        let target = PlaneRect::new(cx, cy, cw, ch)?;
        Ok(Some(IntrabcChromaPrediction { target, scaling }))
    }
}

pub struct IntrabcReconCommand {
    prediction: IntrabcReconPrediction,
    residual: Option<InterResidual>,
    segment_id: u8,
    qindex: u32,
    luma_use_tcq: bool,
    bit_depth: BitDepth,
}

impl IntrabcReconCommand {
    pub fn new(
        prediction: IntrabcReconPrediction,
        residual: Option<InterResidual>,
        segment_id: u8,
        qindex: u32,
        luma_use_tcq: bool,
        bit_depth: BitDepth,
    ) -> Self {
        Self {
            prediction,
            residual,
            segment_id,
            qindex,
            luma_use_tcq,
            bit_depth,
        }
    }

    pub fn reconstruct_u16(
        &self,
        backend: splot_core::simd::SimdBackend,
        residual_blocks: &[InterResidualBlock],
        residual_coeffs: &[i32],
        workspace: &mut CurrentFrameWorkspace<u16>,
    ) -> Result<()> {
        self.reconstruct(backend, residual_blocks, residual_coeffs, workspace)
    }

    pub(crate) fn reconstruct<T: ReconSample>(
        &self,
        backend: splot_core::simd::SimdBackend,
        residual_blocks: &[InterResidualBlock],
        residual_coeffs: &[i32],
        workspace: &mut CurrentFrameWorkspace<T>,
    ) -> Result<()> {
        let prediction = &self.prediction;
        match prediction.luma_source {
            IntrabcLumaSource::Subpel(scaling) => mc::intrabc_predict_subpel_plane_into(
                backend,
                workspace,
                PlaneId::Y,
                prediction.luma_target,
                scaling,
            )?,
            IntrabcLumaSource::Copy(source) => {
                mc::intrabc_copy_plane_into(workspace, PlaneId::Y, source, prediction.luma_target)?;
            }
        }
        if let Some(mv) = prediction.morph_mv {
            crate::prediction::inter::bawp::apply_intrabc_morph_pred(
                backend,
                workspace,
                prediction.luma_target,
                prediction.morph_avail,
                mv,
            )?;
        }
        if let Some(chroma) = prediction.chroma {
            for plane in [PlaneId::U, PlaneId::V] {
                mc::intrabc_predict_subpel_plane_into(
                    backend,
                    workspace,
                    plane,
                    chroma.target,
                    chroma.scaling,
                )?;
            }
        }
        if let Some(residual) = self.residual.as_ref() {
            let _segment_scope = FrameQmSegmentScope::install(usize::from(self.segment_id));
            add_inter_residual_to_workspace(
                backend,
                &mut CurrentFrameSurface::Frame(workspace),
                residual,
                residual_blocks,
                residual_coeffs,
                self.qindex,
                self.luma_use_tcq,
                false,
                self.bit_depth,
            )?;
        }
        Ok(())
    }
}

pub(crate) fn global_intrabc_enabled(params: Option<IntrabcParams>) -> bool {
    params.is_some_and(|params| params.allow_global_intrabc == Some(true))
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
