// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The decoder's intra reconstruction of the transform units of a tile.

use splot_decode::codec_shared::prediction::intra_edge::IntraEdgeCtx;
use splot_decode::codec_shared::residual::pipeline::{ReconStep, ResidualPlanePlan};
use splot_decode::codec_shared::tile::block_context::FrameTileCtx;
use splot_decode::codec_shared::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, LumaTransformTypeContext, TileBlockDecodedState,
};
use splot_recon::ReconSample;

use super::{CodedSample, TileSamples};

type Result<T> = core::result::Result<T, GeneralIntraResidualError>;

/// The `qindex` of a leaf and the facts of its neighbours.
pub(in crate::encoder_syntax) type LeafContext = (u32, IntraEdgeCtx, LumaTransformTypeContext);

impl<T: ReconSample> TileSamples<T> {
    fn step(
        &mut self,
        (frame, (qindex, intra_edge, luma_context)): (FrameTileCtx, LeafContext),
    ) -> ReconStep<'_, T> {
        ReconStep {
            backend: self.backend,
            frame,
            scratch: &mut self.scratch,
            workspace: &mut self.workspace,
            qindex,
            intra_edge,
            luma_context,
        }
    }
}

/// The decoder has these entry points for one sample type only.
impl TileSamples<CodedSample> {
    /// Predicts the transform unit of `plan`, a palette one from
    /// `palette_map`, and adds the residual of `block`.
    pub(in crate::encoder_syntax) fn reconstruct_unit(
        &mut self,
        plan: &ResidualPlanePlan,
        context: (FrameTileCtx, LeafContext),
        block_decoded: &TileBlockDecodedState,
        block: CoeffBlock<'_>,
        palette_map: Option<&[u8]>,
    ) -> Result<()> {
        plan.reconstruct_u16(&mut self.step(context), block_decoded, block, palette_map)
    }

    /// Predicts both chroma transform units of `plan` and adds the residual
    /// of `pair`, whose U block names the CCTX rotation.
    pub(in crate::encoder_syntax) fn reconstruct_chroma_pair(
        &mut self,
        plan: &ResidualPlanePlan,
        context: (FrameTileCtx, LeafContext),
        block_decoded: &TileBlockDecodedState,
        pair: [CoeffBlock<'_>; 2],
    ) -> Result<()> {
        plan.reconstruct_chroma_pair_u16(&mut self.step(context), block_decoded, pair)
    }
}
