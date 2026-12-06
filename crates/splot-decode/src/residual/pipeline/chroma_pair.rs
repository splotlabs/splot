// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Paired chroma residual reconstruction.

use splot_core::simd::SimdBackend;
use splot_recon::{
    CurrentFrameSurface, CurrentFrameWorkspace, IntraRectBlockSize, PlaneId, ReconSample,
};

use crate::bitstream::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, LumaCoeffBlock, LumaTransformTypeContext,
    TileBlockDecodedState, add_cctx_pair_residual_in_place_with, is_cctx_geometry_allowed,
    with_residual_scratch,
};
use crate::prediction::chroma::cfl::reconstruct_general_intra_chroma_cfl_pair_into;

use super::{ResidualPlanePlan, ResidualReconstructionPlan};
use crate::tile::block_context::FrameTileCtx;

pub(super) fn can_hold_for_cctx_pair(
    plane: &ResidualPlanePlan,
    segment_lossless: Option<bool>,
) -> bool {
    plane.plane_id == PlaneId::U && !plane.defer_reconstruction && segment_lossless == Some(false)
}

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

#[expect(clippy::too_many_arguments)]
pub(super) fn reconstruct_chroma_pair_or_planes<T: ReconSample>(
    backend: SimdBackend,
    frame: FrameTileCtx,
    scratch: &mut crate::pipeline::general_intra::GeneralIntraReconScratch<T>,
    workspace: &mut CurrentFrameWorkspace<T>,
    block_decoded: &TileBlockDecodedState,
    u: (&ResidualPlanePlan, CoeffBlock<'_>),
    v: Option<(&ResidualPlanePlan, CoeffBlock<'_>)>,
    qindex: u32,
    intra_edge: crate::prediction::intra_edge::IntraEdgeCtx,
    luma_context: LumaTransformTypeContext,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let (u_plane, u_coeffs) = u;
    let cctx_type = u_coeffs.cctx_type().unwrap_or(0);
    let Some((v_plane, v_coeffs)) = v else {
        if cctx_type != 0 {
            return Err(GeneralIntraResidualError::InvalidReconstructionState {
                context: "CCTX paired V plane",
            });
        }
        return u_plane.reconstruct(
            backend,
            frame,
            scratch,
            workspace,
            u_coeffs,
            block_decoded,
            None,
            qindex,
            intra_edge,
            luma_context,
        );
    };
    if cctx_type == 0 {
        if reconstruct_cfl_pair(
            backend,
            frame,
            scratch,
            workspace,
            block_decoded,
            (u_plane, u_coeffs),
            (v_plane, v_coeffs),
            qindex,
        )? {
            return Ok(());
        }
        u_plane.reconstruct(
            backend,
            frame,
            scratch,
            workspace,
            u_coeffs,
            block_decoded,
            None,
            qindex,
            intra_edge,
            luma_context,
        )?;
        return v_plane.reconstruct(
            backend,
            frame,
            scratch,
            workspace,
            v_coeffs,
            block_decoded,
            None,
            qindex,
            intra_edge,
            luma_context,
        );
    }
    reconstruct_chroma_cctx_pair(
        backend,
        frame,
        scratch,
        workspace,
        block_decoded,
        (u_plane, u_coeffs),
        (v_plane, v_coeffs),
        qindex,
        cctx_type,
        intra_edge,
        luma_context,
    )
}

#[expect(clippy::too_many_arguments)]
fn reconstruct_cfl_pair<T: ReconSample>(
    backend: SimdBackend,
    frame: FrameTileCtx,
    scratch: &mut crate::pipeline::general_intra::GeneralIntraReconScratch<T>,
    workspace: &mut CurrentFrameWorkspace<T>,
    block_decoded: &TileBlockDecodedState,
    u: (&ResidualPlanePlan, CoeffBlock<'_>),
    v: (&ResidualPlanePlan, CoeffBlock<'_>),
    qindex: u32,
) -> core::result::Result<bool, GeneralIntraResidualError> {
    let (u_plane, u_coeffs) = u;
    let (v_plane, v_coeffs) = v;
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
    if u_plane.plane_id != PlaneId::U
        || v_plane.plane_id != PlaneId::V
        || u_plane.x != v_plane.x
        || u_plane.y != v_plane.y
        || u_plane.tx != v_plane.tx
        || u_params != v_params
        || u_filter != v_filter
        || u_sb_mib != v_sb_mib
    {
        return Ok(false);
    }

    let u_neighbours = u_plane.plane_neighbours(frame, block_decoded);
    let v_neighbours = v_plane.plane_neighbours(frame, block_decoded);
    reconstruct_general_intra_chroma_cfl_pair_into(
        backend,
        scratch,
        workspace,
        u_coeffs,
        v_coeffs,
        u_plane.x as usize,
        u_plane.y as usize,
        u_plane.tx.width_log2(),
        u_plane.tx.height_log2(),
        qindex,
        u_params,
        u_filter,
        usize::from(u_sb_mib),
        u_neighbours,
        v_neighbours,
        frame.bit_depth(),
    )?;
    Ok(true)
}

#[expect(clippy::too_many_arguments)]
fn reconstruct_chroma_cctx_pair<T: ReconSample>(
    backend: SimdBackend,
    frame: FrameTileCtx,
    scratch: &mut crate::pipeline::general_intra::GeneralIntraReconScratch<T>,
    workspace: &mut CurrentFrameWorkspace<T>,
    block_decoded: &TileBlockDecodedState,
    u: (&ResidualPlanePlan, CoeffBlock<'_>),
    v: (&ResidualPlanePlan, CoeffBlock<'_>),
    qindex: u32,
    cctx_type: usize,
    intra_edge: crate::prediction::intra_edge::IntraEdgeCtx,
    luma_context: LumaTransformTypeContext,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let (u_plane, u_coeffs) = u;
    let (v_plane, v_coeffs) = v;
    if u_plane.plane_id != PlaneId::U
        || v_plane.plane_id != PlaneId::V
        || u_plane.x != v_plane.x
        || u_plane.y != v_plane.y
        || u_plane.tx != v_plane.tx
    {
        return Err(GeneralIntraResidualError::InvalidReconstructionState {
            context: "CCTX paired plane geometry",
        });
    }
    let u_prediction_block = prediction_only_coeff_block(u_coeffs);
    u_plane.reconstruct(
        backend,
        frame,
        scratch,
        workspace,
        CoeffBlock::new(&u_prediction_block, &[])?,
        block_decoded,
        None,
        qindex,
        intra_edge,
        luma_context,
    )?;
    let v_prediction_block = prediction_only_coeff_block(v_coeffs);
    v_plane.reconstruct(
        backend,
        frame,
        scratch,
        workspace,
        CoeffBlock::new(&v_prediction_block, &[])?,
        block_decoded,
        None,
        qindex,
        intra_edge,
        luma_context,
    )?;
    let log2 = |log2: u32| u8::try_from(log2).unwrap_or(u8::MAX);
    let size = IntraRectBlockSize::new(
        log2(u_plane.tx.width_log2()),
        log2(u_plane.tx.height_log2()),
    )?;
    with_residual_scratch(|scratch| {
        add_cctx_pair_residual_in_place_with(
            backend,
            &mut CurrentFrameSurface::Frame(workspace),
            scratch,
            [u_coeffs, v_coeffs],
            (u_plane.x as usize, u_plane.y as usize, size),
            qindex,
            cctx_type,
            false,
            frame.bit_depth(),
        )
    })
}

fn prediction_only_coeff_block(coeffs: CoeffBlock<'_>) -> LumaCoeffBlock {
    LumaCoeffBlock::empty(coeffs.plane_tx_type(), coeffs.lossless)
}
