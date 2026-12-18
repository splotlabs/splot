// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Paired chroma residual reconstruction.

use splot_recon::{CurrentFrameSurface, PlaneId, ReconSample};

use crate::bitstream::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, LumaCoeffBlock, TileBlockDecodedState,
    add_cctx_pair_residual_in_place_with, is_cctx_geometry_allowed, with_residual_scratch,
};
use crate::tile::block_context::{FrameTileCtx, TxShape, plane_subsampling};

use super::ResidualPlanePlan;
use super::reconstruct_dispatch::ReconStep;

pub(super) fn cctx_allowed(frame: FrameTileCtx, tx: TxShape) -> bool {
    let (sx, sy) = plane_subsampling(frame.chroma(), PlaneId::U);
    is_cctx_geometry_allowed(sx != 0 && sy != 0, tx.width4() * 4, tx.height4() * 4)
}

/// Predicts the U and V blocks of one chroma plan and adds their residuals.
pub fn reconstruct_chroma_pair<T: ReconSample>(
    ctx: &mut ReconStep<'_, T>,
    block_decoded: &TileBlockDecodedState,
    plan: &ResidualPlanePlan,
    [u, v]: [CoeffBlock<'_>; 2],
) -> core::result::Result<(), GeneralIntraResidualError> {
    let cctx_type = u.cctx_type().unwrap_or(0);
    if cctx_type == 0 {
        return plan.reconstruct(
            ctx,
            block_decoded,
            &[(PlaneId::U, u), (PlaneId::V, v)],
            None,
        );
    }
    let empty = [u, v].map(|block| LumaCoeffBlock::empty(block.plane_tx_type(), block.lossless()));
    let blocks = [
        (PlaneId::U, CoeffBlock::new(&empty[0], &[])?),
        (PlaneId::V, CoeffBlock::new(&empty[1], &[])?),
    ];
    plan.reconstruct(ctx, block_decoded, &blocks, None)?;
    let size = plan.tx.rect_size()?;
    with_residual_scratch(|scratch| {
        add_cctx_pair_residual_in_place_with(
            ctx.backend,
            &mut CurrentFrameSurface::Frame(ctx.workspace),
            scratch,
            [u, v],
            (plan.x as usize, plan.y as usize, size),
            ctx.qindex,
            cctx_type,
            false,
            ctx.frame.bit_depth(),
        )
    })
}
