// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! §7.13.2.7 intra edge-filter derivation for the per-unit residual pipeline.

use splot_recon::{CurrentFrameWorkspace, PlaneId, ReconSample};

use crate::bitstream::tile_payload::GeneralIntraResidualError;
use crate::pipeline::reconstruct::{
    IntraEdgeAvailability, OneSidedEdgeFilter, TwoSidedMiddleEdgeFilters,
};

pub_structs! {
    /// Intra edge-filter flags for a coding block.
    #[derive(Clone, Copy)]
    pub struct IntraEdgeCtx {
        pub enable_ibp: bool, pub enable_intra_edge_filter: bool,
        pub above_smooth: bool, pub left_smooth: bool,
        pub chroma_above_smooth: bool, pub chroma_left_smooth: bool,
    }
    struct EdgeSpec { above: bool, filter_type: bool, angle_delta: i32, need_far: bool, corner_applies: bool }
}

impl IntraEdgeCtx {
    pred_fns! {
        pub(crate) const fn chroma(self) -> Self => Self {
            above_smooth: self.chroma_above_smooth, left_smooth: self.chroma_left_smooth, ..self
        };
    }
}

pub_enums! {
    #[derive(Clone, Copy)]
    pub(crate) enum UnitEdgeRole { Primary { apply_ibp: bool }, IbpSecondary }
}

pred_fns! {
    fn one_sided_edge_spec(above_smooth: bool, left_smooth: bool, p_angle: i32, role: UnitEdgeRole) -> EdgeSpec => {
        let zone1 = p_angle < 90;
        let apply_ibp = matches!(role, UnitEdgeRole::Primary { apply_ibp: true } | UnitEdgeRole::IbpSecondary);
        let (mut angle_above, mut angle_left) = (p_angle - 90, p_angle - 180);
        let (ft_a, ft_l, need_r, need_b) = if apply_ibp {
            if angle_above > 90 { angle_above -= 180; }
            if angle_left < -90 { angle_left += 180; }
            (above_smooth, left_smooth, zone1 || p_angle > 180, !zone1 || p_angle < 90)
        } else {
            let ored = above_smooth || left_smooth;
            (ored, ored, zone1, !zone1)
        };
        let above = zone1 ^ matches!(role, UnitEdgeRole::IbpSecondary);
        let (filter_type, angle_delta, need_far) = if above { (ft_a, angle_above, need_r) } else { (ft_l, angle_left, need_b) };
        EdgeSpec { above, filter_type, angle_delta, need_far, corner_applies: apply_ibp }
    };

    fn assemble_unit_edge_filter[T: ReconSample](workspace: &CurrentFrameWorkspace<T>, plane_id: PlaneId, spec: &EdgeSpec, x: usize, y: usize, w: u32, h: u32) -> core::result::Result<OneSidedEdgeFilter, GeneralIntraResidualError> => {
        let (primary, secondary) = if spec.above { (w, h) } else { (h, w) };
        let strength = crate::filters::wienerns_lr::recon::intra_edge_filter_strength(primary, secondary, u8::from(spec.filter_type), spec.angle_delta);
        let storage = workspace.plane(plane_id)?.storage_size();
        let (origin, max_axis) = if spec.above { (x, storage.width()) } else { (y, storage.height()) };
        let in_block = max_axis.saturating_sub(origin).min(primary as usize);
        let num_px = in_block.checked_add(if spec.need_far { secondary as usize } else { 0 }).and_then(|v| v.checked_add(1)).ok_or(GeneralIntraResidualError::InvalidReconstructionState { context: "directional edge sample count" })?;
        let corner_opposite = if spec.corner_applies && (w + h) >= 24 {
            let (sx, sy) = if spec.above { (x.saturating_sub(1), y) } else { (x, y.saturating_sub(1)) };
            Some(workspace.reconstructed_sample(plane_id, sx, sy)?.to_u16())
        } else { None };
        Ok(OneSidedEdgeFilter { strength, num_px, corner_opposite })
    };

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn unit_edge_filter_for_plane[T: ReconSample](ctx: IntraEdgeCtx, workspace: &CurrentFrameWorkspace<T>, plane_id: PlaneId, p_angle: i32, role: UnitEdgeRole, edges: IntraEdgeAvailability, x: usize, y: usize, w: u32, h: u32) -> core::result::Result<OneSidedEdgeFilter, GeneralIntraResidualError> => {
        if !ctx.enable_intra_edge_filter { return Ok(OneSidedEdgeFilter::default()); }
        let mut spec = one_sided_edge_spec(ctx.above_smooth, ctx.left_smooth, p_angle, role);
        if !edges.read_edge_available(spec.above) { return Ok(OneSidedEdgeFilter::default()); }
        spec.corner_applies = spec.corner_applies && edges.above && edges.left;
        assemble_unit_edge_filter(workspace, plane_id, &spec, x, y, w, h)
    };

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn unit_middle_edge_filters[T: ReconSample](ctx: IntraEdgeCtx, workspace: &CurrentFrameWorkspace<T>, plane_id: PlaneId, p_angle: i32, apply_ibp: bool, edges: IntraEdgeAvailability, x: usize, y: usize, w: u32, h: u32) -> core::result::Result<TwoSidedMiddleEdgeFilters, GeneralIntraResidualError> => {
        if !ctx.enable_intra_edge_filter {
            return Ok(TwoSidedMiddleEdgeFilters { above: OneSidedEdgeFilter::default(), left: OneSidedEdgeFilter::default() });
        }
        let ored = ctx.above_smooth || ctx.left_smooth;
        let (ft_a, ft_l) = if apply_ibp { (ctx.above_smooth, ctx.left_smooth) } else { (ored, ored) };
        let corner_applies = edges.above && edges.left;
        let side = |avail, above, filter_type, angle_delta| if avail {
            assemble_unit_edge_filter(workspace, plane_id, &EdgeSpec { above, filter_type, angle_delta, need_far: false, corner_applies }, x, y, w, h)
        } else { Ok(OneSidedEdgeFilter::default()) };
        Ok(TwoSidedMiddleEdgeFilters { above: side(edges.above, true, ft_a, p_angle - 90)?, left: side(edges.left, false, ft_l, p_angle - 180)? })
    };
}

#[cfg(test)]
#[path = "intra_edge_tests.rs"]
mod tests;
