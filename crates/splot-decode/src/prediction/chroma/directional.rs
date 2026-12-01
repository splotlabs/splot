// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Chroma intra mode dispatch over AV2 § 7.13.2.1 prediction edges.
//!
//! Feature tracking: `DECODE-GENERAL-INTRA-FRAME-FRONTIER`.

use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DpcmDirection, IntraCardinalDirection, IntraRectBlockSize,
    IntraSmoothFrameRequest, IntraSmoothMode, PlaneId, ReconSample,
};

use crate::bitstream::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, SupportedChromaMode, SupportedDirectionalLumaMode,
};

use crate::pipeline::reconstruct::*;

#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_general_intra_chroma_block_into<T: ReconSample>(
    backend: SimdBackend,
    scratch: &mut crate::pipeline::general_intra::GeneralIntraReconScratch<T>,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    plane_id: PlaneId,
    x: usize,
    y: usize,
    log2_width: u32,
    log2_height: u32,
    qindex: u32,
    mode: SupportedChromaMode,
    dpcm: Option<DpcmDirection>,
    num4_above_right: usize,
    num4_below_left: usize,
    ibp_dc: bool,
    availability: IntraEdgeAvailability,
    bit_depth: BitDepth,
) -> core::result::Result<(), GeneralIntraResidualError> {
    match mode {
        SupportedChromaMode::Dc => reconstruct_general_intra_block_rect_into(
            backend,
            workspace,
            block,
            plane_id,
            x,
            y,
            log2_width,
            log2_height,
            qindex,
            false,
            ibp_dc,
            None,
            availability,
        ),
        SupportedChromaMode::Smooth
        | SupportedChromaMode::SmoothVertical
        | SupportedChromaMode::SmoothHorizontal => reconstruct_general_intra_chroma_smooth_into(
            backend,
            workspace,
            block,
            plane_id,
            x,
            y,
            log2_width,
            log2_height,
            qindex,
            match mode {
                SupportedChromaMode::SmoothVertical => IntraSmoothMode::SmoothVertical,
                SupportedChromaMode::SmoothHorizontal => IntraSmoothMode::SmoothHorizontal,
                _ => IntraSmoothMode::Smooth,
            },
            num4_above_right,
            num4_below_left,
            availability,
            bit_depth,
        ),
        SupportedChromaMode::Paeth => reconstruct_general_intra_luma_paeth_neighbour_block_into(
            backend,
            scratch,
            workspace,
            block,
            plane_id,
            x,
            y,
            log2_width,
            log2_height,
            qindex,
            false,
            availability,
        ),
        SupportedChromaMode::D135Follow | SupportedChromaMode::D135 => {
            reconstruct_general_intra_directional_neighbour_block_into(
                backend,
                workspace,
                block,
                SupportedDirectionalLumaMode::D135,
                plane_id,
                x,
                y,
                log2_width,
                qindex,
                false,
                None,
                availability,
            )
        }
        SupportedChromaMode::D113Follow | SupportedChromaMode::D113 => {
            reconstruct_general_intra_directional_neighbour_block_into(
                backend,
                workspace,
                block,
                SupportedDirectionalLumaMode::D113,
                plane_id,
                x,
                y,
                log2_width,
                qindex,
                false,
                None,
                availability,
            )
        }
        SupportedChromaMode::D157Follow | SupportedChromaMode::D157 => {
            reconstruct_general_intra_directional_neighbour_block_into(
                backend,
                workspace,
                block,
                SupportedDirectionalLumaMode::D157,
                plane_id,
                x,
                y,
                log2_width,
                qindex,
                false,
                None,
                availability,
            )
        }
        SupportedChromaMode::VerticalFollow | SupportedChromaMode::Vertical => {
            reconstruct_general_intra_cardinal_neighbour_block_into(
                backend,
                workspace,
                block,
                IntraCardinalDirection::Vertical,
                plane_id,
                x,
                y,
                log2_width,
                log2_height,
                qindex,
                false,
                None,
                dpcm,
                availability,
            )
        }
        SupportedChromaMode::HorizontalFollow | SupportedChromaMode::Horizontal => {
            reconstruct_general_intra_cardinal_neighbour_block_into(
                backend,
                workspace,
                block,
                IntraCardinalDirection::Horizontal,
                plane_id,
                x,
                y,
                log2_width,
                log2_height,
                qindex,
                false,
                None,
                dpcm,
                availability,
            )
        }
        SupportedChromaMode::D45Follow
        | SupportedChromaMode::D45
        | SupportedChromaMode::D67Follow
        | SupportedChromaMode::D67 => reconstruct_general_intra_one_sided_neighbour_block_into(
            backend,
            workspace,
            block,
            if matches!(
                mode,
                SupportedChromaMode::D45Follow | SupportedChromaMode::D45
            ) {
                45
            } else {
                67
            },
            plane_id,
            x,
            y,
            log2_width,
            log2_height,
            qindex,
            num4_above_right,
            OneSidedAboveMrl::default(),
            false,
            None,
            dpcm,
            availability,
            OneSidedEdgeFilter::default(),
        ),
        SupportedChromaMode::D203Follow | SupportedChromaMode::D203 => {
            reconstruct_general_intra_one_sided_left_neighbour_block_into(
                backend,
                workspace,
                block,
                203,
                plane_id,
                x,
                y,
                log2_width,
                log2_height,
                qindex,
                num4_below_left,
                false, // have_above: unchanged chroma §7.13.2.1 corner `CurrFrame[y][x-1]`
                0,     // mrl_index: chroma follow uses the immediate reference line
                0,     // above_mrl_index: chroma does not use MRL
                false,
                None,
                dpcm,
                availability,
                OneSidedEdgeFilter::default(),
            )
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn reconstruct_general_intra_chroma_smooth_into<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    plane_id: PlaneId,
    x: usize,
    y: usize,
    log2_width: u32,
    log2_height: u32,
    qindex: u32,
    smooth_mode: IntraSmoothMode,
    num4_above_right: usize,
    num4_below_left: usize,
    availability: IntraEdgeAvailability,
    bit_depth: BitDepth,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let log2_w = u8::try_from(log2_width).unwrap_or(u8::MAX);
    let log2_h = u8::try_from(log2_height).unwrap_or(u8::MAX);
    let request = IntraSmoothFrameRequest {
        size: IntraRectBlockSize::new(log2_w, log2_h)?,
        mode: smooth_mode,
        above: availability.above,
        left: availability.left,
        above_right: num4_above_right > 0,
        below_left: num4_below_left > 0,
        bit_depth,
    };
    if reconstruct_smooth_in_frame(
        backend, workspace, block, plane_id, x, y, request, qindex, false, None,
    )? {
        return Ok(());
    }
    let (available_left_samples, available_above_samples) = availability.available_sample_limits();
    reconstruct_general_intra_smooth_over_available_edges_into(
        backend,
        workspace,
        block,
        plane_id,
        x,
        y,
        log2_width,
        log2_height,
        qindex,
        smooth_mode,
        available_left_samples,
        available_above_samples,
        num4_above_right,
        num4_below_left,
        false,
        None,
    )
}
