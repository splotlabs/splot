// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The decoder's intra reconstruction of the transform units of a tile.

use super::{Result, TileSamples, rule};
use splot_decode::codec_shared::CodecSample;
use splot_decode::codec_shared::prediction::intra_edge::IntraEdgeCtx;
use splot_decode::codec_shared::residual::pipeline::{ReconStep, ResidualPlanePlan};
use splot_decode::codec_shared::tile::block_context::FrameTileCtx;
use splot_decode::codec_shared::tile_payload::{
    CoeffBlock, LumaTransformTypeContext, TileBlockDecodedState,
};

/// The `qindex` of a leaf and the facts of its neighbours.
pub(in crate::encoder_syntax) type LeafContext = (u32, IntraEdgeCtx, LumaTransformTypeContext);

impl<T: CodecSample> TileSamples<T> {
    fn step(
        &mut self,
        (frame, (qindex, intra_edge, luma_context)): (FrameTileCtx, LeafContext),
    ) -> Result<ReconStep<'_, T>> {
        let workspace = self.workspace.workspace_mut()?;
        Ok(ReconStep {
            backend: self.backend,
            frame,
            scratch: &mut self.scratch,
            workspace,
            qindex,
            intra_edge,
            luma_context,
        })
    }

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
        let mut step = self.step(context)?;
        T::reconstruct_intra_block(plan, &mut step, block_decoded, block, palette_map)
            .map_err(rule("intra reconstruction"))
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
        let mut step = self.step(context)?;
        T::reconstruct_intra_chroma_pair(plan, &mut step, block_decoded, pair)
            .map_err(rule("CCTX reconstruction"))
    }
}
