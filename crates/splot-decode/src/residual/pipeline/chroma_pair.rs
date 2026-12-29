// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Paired chroma residual reconstruction.

use splot_recon::{CurrentFrameSurface, PlaneId, ReconSample};

use crate::bitstream::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, TileBlockDecodedState,
    add_cctx_pair_residual_in_place_with, is_cctx_geometry_allowed,
};
use crate::tile::block_context::{FrameTileCtx, TxShape, plane_subsampling};

use super::ResidualPlanePlan;
use super::reconstruct_dispatch::ReconStep;

pub(super) fn cctx_allowed(frame: FrameTileCtx, tx: TxShape) -> bool {
    let (sx, sy) = plane_subsampling(frame.chroma(), PlaneId::U);
    is_cctx_geometry_allowed(sx != 0 && sy != 0, tx.width4() * 4, tx.height4() * 4)
}

/// Predicts the U and V blocks of one chroma plan and adds their residuals.
pub(crate) fn reconstruct_chroma_pair<T: ReconSample>(
    ctx: &mut ReconStep<'_, T>,
    block_decoded: &TileBlockDecodedState,
    plan: &ResidualPlanePlan,
    [u, v]: [CoeffBlock<'_>; 2],
) -> core::result::Result<(), GeneralIntraResidualError> {
    let cctx = u.cctx_type().unwrap_or(0) != 0;
    let own = if cctx { [CoeffBlock::EMPTY; 2] } else { [u, v] };
    let own = [(PlaneId::U, own[0]), (PlaneId::V, own[1])];
    plan.reconstruct(ctx, block_decoded, &own, None)?;
    if cctx {
        add_cctx_residual(ctx, plan, [u, v])?;
    }
    Ok(())
}

/// Adds the residuals of the cross-chroma pair `[u, v]` to the U and V samples of `plan`, which
/// hold their predictions.
pub(crate) fn add_cctx_residual<T: ReconSample>(
    ctx: &mut ReconStep<'_, T>,
    plan: &ResidualPlanePlan,
    [u, v]: [CoeffBlock<'_>; 2],
) -> core::result::Result<(), GeneralIntraResidualError> {
    let size = plan.tx.rect_size()?;
    let (scratch, quantizer) = ctx.scratch.residual.split_mut();
    add_cctx_pair_residual_in_place_with(
        ctx.backend,
        &mut CurrentFrameSurface::Frame(ctx.workspace),
        scratch,
        quantizer,
        [u, v],
        (plan.x as usize, plan.y as usize, size),
        ctx.qindex,
        u.cctx_type().unwrap_or(0),
        false,
        ctx.frame.bit_depth(),
    )
}
