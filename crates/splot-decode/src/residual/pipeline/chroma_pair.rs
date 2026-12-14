// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Paired chroma residual reconstruction.

use splot_recon::{CurrentFrameSurface, IntraRectBlockSize, PlaneId, ReconSample};

use crate::bitstream::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, LumaCoeffBlock, TileBlockDecodedState,
    add_cctx_pair_residual_in_place_with, is_cctx_geometry_allowed, with_residual_scratch,
};
use crate::prediction::chroma::cfl::reconstruct_general_intra_chroma_cfl_pair_into;

use super::reconstruct_dispatch::ReconStep;
use super::{ResidualPlanePlan, ResidualReconstructionPlan};
use crate::tile::block_context::FrameTileCtx;

pub(super) fn cctx_allowed(plane: &ResidualPlanePlan, frame: FrameTileCtx) -> bool {
    if plane.plane_id != PlaneId::U {
        return false;
    }
    let (sub_x, sub_y) =
        crate::tile::block_context::plane_subsampling(frame.chroma(), plane.plane_id);
    let block = frame.plane_block(plane.rect, plane.tx, plane.plane_id);
    is_cctx_geometry_allowed(
        sub_x != 0 && sub_y != 0,
        block.width4() * 4,
        block.height4() * 4,
    )
}

fn same_uv_pair(u: &ResidualPlanePlan, v: &ResidualPlanePlan) -> bool {
    u.plane_id == PlaneId::U && v.plane_id == PlaneId::V && u.x == v.x && u.y == v.y && u.tx == v.tx
}

pub(super) fn reconstruct_chroma_pair_or_planes<T: ReconSample>(
    ctx: &mut ReconStep<'_, T>,
    block_decoded: &TileBlockDecodedState,
    (u_plane, u_coeffs): (&ResidualPlanePlan, CoeffBlock<'_>),
    v: Option<(&ResidualPlanePlan, CoeffBlock<'_>)>,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let cctx_type = u_coeffs.cctx_type().unwrap_or(0);
    let Some((v_plane, v_coeffs)) = v else {
        if cctx_type != 0 {
            return Err(GeneralIntraResidualError::InvalidReconstructionState {
                context: "CCTX paired V plane",
            });
        }
        return u_plane.reconstruct(ctx, block_decoded, u_coeffs, None);
    };
    if cctx_type == 0 {
        if reconstruct_cfl_pair(ctx, block_decoded, (u_plane, u_coeffs), (v_plane, v_coeffs))? {
            return Ok(());
        }
        u_plane.reconstruct(ctx, block_decoded, u_coeffs, None)?;
        return v_plane.reconstruct(ctx, block_decoded, v_coeffs, None);
    }
    if !same_uv_pair(u_plane, v_plane) {
        return Err(GeneralIntraResidualError::InvalidReconstructionState {
            context: "CCTX paired plane geometry",
        });
    }
    for (plane, coeffs) in [(u_plane, u_coeffs), (v_plane, v_coeffs)] {
        let empty = LumaCoeffBlock::empty(coeffs.plane_tx_type(), coeffs.lossless);
        plane.reconstruct(ctx, block_decoded, CoeffBlock::new(&empty, &[])?, None)?;
    }
    let size = IntraRectBlockSize::new(
        u8::try_from(u_plane.tx.width_log2()).unwrap_or(u8::MAX),
        u8::try_from(u_plane.tx.height_log2()).unwrap_or(u8::MAX),
    )?;
    with_residual_scratch(|scratch| {
        add_cctx_pair_residual_in_place_with(
            ctx.backend,
            &mut CurrentFrameSurface::Frame(ctx.workspace),
            scratch,
            [u_coeffs, v_coeffs],
            (u_plane.x as usize, u_plane.y as usize, size),
            ctx.qindex,
            cctx_type,
            false,
            ctx.frame.bit_depth(),
        )
    })
}

fn reconstruct_cfl_pair<T: ReconSample>(
    ctx: &mut ReconStep<'_, T>,
    block_decoded: &TileBlockDecodedState,
    (u_plane, u_coeffs): (&ResidualPlanePlan, CoeffBlock<'_>),
    (v_plane, v_coeffs): (&ResidualPlanePlan, CoeffBlock<'_>),
) -> core::result::Result<bool, GeneralIntraResidualError> {
    let (
        ResidualReconstructionPlan::ChromaCfl {
            params: u_params,
            cfl_ds_filter_index: u_filter,
            sb_mib: u_sb_mib,
        },
        ResidualReconstructionPlan::ChromaCfl {
            params: v_params,
            cfl_ds_filter_index: v_filter,
            sb_mib: v_sb_mib,
        },
    ) = (u_plane.reconstruction, v_plane.reconstruction)
    else {
        return Ok(false);
    };
    if !same_uv_pair(u_plane, v_plane)
        || u_params != v_params
        || u_filter != v_filter
        || u_sb_mib != v_sb_mib
    {
        return Ok(false);
    }
    let u_neighbours = u_plane.plane_neighbours(ctx.frame, block_decoded);
    let v_neighbours = v_plane.plane_neighbours(ctx.frame, block_decoded);
    reconstruct_general_intra_chroma_cfl_pair_into(
        ctx.backend,
        ctx.scratch,
        ctx.workspace,
        u_coeffs,
        v_coeffs,
        u_plane.x as usize,
        u_plane.y as usize,
        u_plane.tx.width_log2(),
        u_plane.tx.height_log2(),
        ctx.qindex,
        u_params,
        u_filter,
        usize::from(u_sb_mib),
        u_neighbours,
        v_neighbours,
        ctx.frame.bit_depth(),
    )?;
    Ok(true)
}
