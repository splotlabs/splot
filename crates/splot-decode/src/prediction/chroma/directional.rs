// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Chroma intra mode dispatch over AV2 § 7.13.2.1 prediction edges.

use splot_core::simd::SimdBackend;
use splot_recon::{
    CurrentFrameWorkspace, IntraCardinalDirection, IntraRectBlockSize, IntraSmoothMode, ReconSample,
};

use crate::bitstream::tile_payload::{CoeffBlock, GeneralIntraResidualError, SupportedChromaMode};
use crate::pipeline::reconstruct::*;

#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_general_intra_chroma_block_into<T: ReconSample>(
    backend: SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    block: CoeffBlock<'_>,
    target: IntraTarget,
    mode: SupportedChromaMode,
    (num4_above_right, num4_below_left): (usize, usize),
    ibp_dc: bool,
    availability: IntraEdgeAvailability,
) -> core::result::Result<(), GeneralIntraResidualError> {
    let base_target = target.with_dpcm(None);
    match mode {
        SupportedChromaMode::Dc => {
            reconstruct_dc_block(backend, workspace, block, base_target, ibp_dc, availability)
        }
        SupportedChromaMode::Smooth
        | SupportedChromaMode::SmoothVertical
        | SupportedChromaMode::SmoothHorizontal => reconstruct_smooth_block(
            backend,
            workspace,
            block,
            base_target,
            match mode {
                SupportedChromaMode::SmoothVertical => IntraSmoothMode::SmoothVertical,
                SupportedChromaMode::SmoothHorizontal => IntraSmoothMode::SmoothHorizontal,
                _ => IntraSmoothMode::Smooth,
            },
            (num4_above_right, num4_below_left),
            availability,
        ),
        SupportedChromaMode::Paeth => {
            reconstruct_paeth_block(backend, workspace, block, base_target, availability)
        }
        SupportedChromaMode::D135Follow
        | SupportedChromaMode::D135
        | SupportedChromaMode::D113Follow
        | SupportedChromaMode::D113
        | SupportedChromaMode::D157Follow
        | SupportedChromaMode::D157 => {
            let side = target.size.log2_width();
            let square = IntraTarget {
                size: IntraRectBlockSize::new(side, side)?,
                ..base_target
            };
            let p_angle = match mode {
                SupportedChromaMode::D113Follow | SupportedChromaMode::D113 => 113,
                SupportedChromaMode::D157Follow | SupportedChromaMode::D157 => 157,
                _ => 135,
            };
            reconstruct_middle_block(
                backend,
                workspace,
                block,
                square,
                p_angle,
                availability,
                TwoSidedMiddleEdgeFilters::default(),
            )
        }
        SupportedChromaMode::VerticalFollow
        | SupportedChromaMode::Vertical
        | SupportedChromaMode::HorizontalFollow
        | SupportedChromaMode::Horizontal => reconstruct_cardinal_block(
            backend,
            workspace,
            block,
            target,
            if matches!(
                mode,
                SupportedChromaMode::VerticalFollow | SupportedChromaMode::Vertical
            ) {
                IntraCardinalDirection::Vertical
            } else {
                IntraCardinalDirection::Horizontal
            },
            availability,
        ),
        SupportedChromaMode::D45Follow
        | SupportedChromaMode::D45
        | SupportedChromaMode::D67Follow
        | SupportedChromaMode::D67
        | SupportedChromaMode::D203Follow
        | SupportedChromaMode::D203 => {
            let (p_angle, from_above, extend, avail) = match mode {
                SupportedChromaMode::D45Follow | SupportedChromaMode::D45 => {
                    (45, true, num4_above_right, availability)
                }
                SupportedChromaMode::D67Follow | SupportedChromaMode::D67 => {
                    (67, true, num4_above_right, availability)
                }
                _ => (
                    203,
                    false,
                    num4_below_left,
                    IntraEdgeAvailability::new(false, availability.left),
                ),
            };
            reconstruct_one_sided_block(
                backend,
                workspace,
                block,
                target,
                p_angle,
                from_above,
                extend,
                OneSidedMrl::default(),
                avail,
                OneSidedEdgeFilter::default(),
            )
        }
    }
}
