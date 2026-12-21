// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Residual reconstruction kernel dispatch.

use splot_core::simd::SimdBackend;
use splot_recon::{CurrentFrameWorkspace, IntraCardinalDirection, PlaneId, ReconSample};

use crate::bitstream::tile_payload::{
    BlockTarget, CoeffBlock, GeneralIntraResidualError, LumaTransformTypeContext,
    TileBlockDecodedState,
};
use crate::pipeline::general_intra::{MRL_INDEX_TO_DELTA, wide_angle_mapped_p_angle};
use crate::pipeline::reconstruct::{
    IbpSecondary, IntraEdgeAvailability as EdgeAvail, OneSidedEdgeFilter, OneSidedMrl,
    commit_intra_prediction, reconstruct_cardinal_block, reconstruct_cardinal_mrl_luma_block,
    reconstruct_dc_block, reconstruct_general_intra_chroma_block_into,
    reconstruct_general_intra_chroma_cfl_into, reconstruct_luma_dip_block,
    reconstruct_middle_block, reconstruct_middle_luma_mrl_block, reconstruct_one_sided_block,
    reconstruct_one_sided_ibp_luma_block, reconstruct_paeth_block, reconstruct_smooth_block,
    with_palette_prediction,
};
use crate::prediction::intra_edge::{
    IntraEdgeCtx, UnitEdgeRole, unit_edge_filter_for_plane, unit_middle_edge_filters,
};
use crate::tile::block_context::{FrameTileCtx, NeighbourAvailability};

use super::{
    LumaMrlPlan, RectLumaPlan as Luma, ResidualPlanePlan, ResidualReconstructionPlan as Plan,
};

const MI_SIZE: usize = 4;

pub struct ReconStep<'a, T: ReconSample> {
    pub backend: SimdBackend,
    pub frame: FrameTileCtx,
    pub scratch: &'a mut crate::pipeline::general_intra::GeneralIntraReconScratch<T>,
    pub workspace: &'a mut CurrentFrameWorkspace<T>,
    pub qindex: u32,
    pub intra_edge: IntraEdgeCtx,
    pub luma_context: LumaTransformTypeContext,
}

macro_rules! rd_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t { $b }
        rd_fns! { $($r)* }
    };
}

impl ResidualPlanePlan {
    rd_fns! {
        pub(super) fn unit_directional_replan(&self, luma_context: LumaTransformTypeContext) -> Plan => {
            let (uw, uh) = (1usize << self.tx.width_log2(), 1usize << self.tx.height_log2());
            if let Plan::ChromaDirectional { mode, angle_delta_uv, dpcm } = self.reconstruction {
                let Some(base) = mode.directional_base_angle() else { return Plan::Chroma { mode, dpcm }; };
                let Ok(ang) = u16::try_from(wide_angle_mapped_p_angle(uw, uh, base + i32::from(angle_delta_uv) * 3)) else { return Plan::Chroma { mode, dpcm }; };
                return match ang {
                    1..=89 | 181..=270 => Plan::ChromaOneSided(ang, dpcm),
                    91..=179 => Plan::ChromaMiddle(ang, dpcm),
                    _ => Plan::Chroma { mode, dpcm },
                };
            }
            let Plan::Luma(Luma::Directional { p_angle: orig, mrl, use_tcq }) = self.reconstruction else { return self.reconstruction; };
            if self.plane_id != PlaneId::Y || orig == 90 || orig == 180 { return self.reconstruction; }
            let Some(base) = luma_context.y_mode().mode_to_angle() else { return self.reconstruction; };
            let Some(&delta) = MRL_INDEX_TO_DELTA.get(usize::from(luma_context.mrl_index())) else { return self.reconstruction; };
            let nominal = i32::from(base) + i32::from(luma_context.angle_delta_y()) * 3 + delta;
            let Ok(p_angle) = u16::try_from(wide_angle_mapped_p_angle(uw, uh, nominal)) else { return self.reconstruction; };
            if p_angle == 90 || p_angle == 180 { return self.reconstruction; }
            let mrl = mrl.map(|mp| LumaMrlPlan { secondary_mrl: mp.secondary_mrl && !(uw == MI_SIZE && uh == MI_SIZE), ..mp });
            Plan::Luma(Luma::Directional { p_angle, mrl, use_tcq })
        };
        #[inline] fn tile_edges(&self, frame: FrameTileCtx) -> NeighbourAvailability => frame.neighbours((self.x.into(), self.y.into()), self.tx, self.plane_id, None).without_corners();
        #[inline] fn luma_corner_neighbours(&self, frame: FrameTileCtx, block_decoded: &TileBlockDecodedState) -> NeighbourAvailability => {
            if self.zero_corners { self.tile_edges(frame) } else { frame.neighbours((self.x.into(), self.y.into()), self.tx, PlaneId::Y, Some(block_decoded)) }
        };
        #[inline] pub(super) fn plane_neighbours(&self, frame: FrameTileCtx, block_decoded: &TileBlockDecodedState) -> NeighbourAvailability => {
            frame.neighbours((self.x.into(), self.y.into()), self.tx, self.plane_id, Some(block_decoded))
        };
        pub fn reconstruct_u16(&self, ctx: &mut ReconStep<'_, u16>, block_decoded: &TileBlockDecodedState, block: CoeffBlock<'_>, palette_color_map: Option<&[u8]>) -> core::result::Result<(), GeneralIntraResidualError> => { ctx.scratch.residual.quantizer.refresh_from_tls(); self.reconstruct(ctx, block_decoded, &[(self.plane_id, block)], palette_color_map) };
        pub fn reconstruct_chroma_pair_u16(&self, ctx: &mut ReconStep<'_, u16>, block_decoded: &TileBlockDecodedState, pair: [CoeffBlock<'_>; 2]) -> core::result::Result<(), GeneralIntraResidualError> => { ctx.scratch.residual.quantizer.refresh_from_tls(); super::chroma_pair::reconstruct_chroma_pair(ctx, block_decoded, self, pair) };
        /// Reconstructs `blocks`: the luma block, or the chroma blocks that share this plan.
        pub fn reconstruct[T: ReconSample](&self, ctx: &mut ReconStep<'_, T>, block_decoded: &TileBlockDecodedState, blocks: &[(PlaneId, CoeffBlock<'_>)], palette_color_map: Option<&[u8]>) -> core::result::Result<(), GeneralIntraResidualError> => {
            let Some((_, coeffs)) = blocks.first() else { return Ok(()); };
            let size = self.tx.rect_size()?;
            let (px, py) = (self.x as usize, self.y as usize);
            let apply_ibp = ctx.intra_edge.enable_ibp && !(size.log2_width() == 2 && size.log2_height() == 2);
            let bit_depth = ctx.workspace.info().bit_depth();
            let base_tgt = |plane_id| BlockTarget { plane_id, x: px, y: py, size, qindex: ctx.qindex, use_tcq: false, use_ddt: false, luma_context: None, dpcm: None, bit_depth };
            let luma_tgt = |use_tcq, luma_context| BlockTarget { use_tcq, luma_context, ..base_tgt(PlaneId::Y) };
            let mrl_of = |mp: LumaMrlPlan| OneSidedMrl { mrl_index: usize::from(mp.mrl_index), above_mrl_index: usize::from(mp.above_mrl_index), secondary_mrl: mp.secondary_mrl };
            let avail = |nb: NeighbourAvailability| EdgeAvail::new(nb.has_above(), nb.has_left());
            let edge_f = |ie, pid, ang: u16, role, edges, ws: &CurrentFrameWorkspace<T>| unit_edge_filter_for_plane(ie, ws, pid, i32::from(ang), role, edges, px, py, size.width() as u32, size.height() as u32);
            let mid_f = |ie, pid, ang: u16, edges, ws: &CurrentFrameWorkspace<T>| unit_middle_edge_filters(ie, ws, pid, i32::from(ang), apply_ibp, edges, px, py, size.width() as u32, size.height() as u32);
            let plan = if (self.tx_partitioned && matches!(self.reconstruction, Plan::Luma(Luma::Directional { .. }))) || matches!(self.reconstruction, Plan::ChromaDirectional { .. }) { self.unit_directional_replan(ctx.luma_context) } else { self.reconstruction };
            let (be, ws, sc) = (ctx.backend, &mut *ctx.workspace, &mut *ctx.scratch);
            match plan {
                Plan::Luma(Luma::Palette { palette, use_tcq }) => {
                    let map = palette_color_map.ok_or(GeneralIntraResidualError::InvalidReconstructionState { context: "luma palette color map" })?;
                    let tg = luma_tgt(use_tcq, Some(ctx.luma_context));
                    let expected = size.sample_count();
                    if map.len() != expected { return Err(GeneralIntraResidualError::PredictionLength { expected, actual: map.len() }); }
                    with_palette_prediction(be, ws, sc, palette, map, |ws, res, pred| commit_intra_prediction(be, ws, res, *coeffs, pred, tg))
                }
                Plan::Luma(Luma::Smooth { mode, use_tcq }) => {
                    let nb = self.luma_corner_neighbours(ctx.frame, block_decoded);
                    reconstruct_smooth_block(be, ws, sc, *coeffs, luma_tgt(use_tcq, Some(ctx.luma_context)), mode, (nb.num_above_right(), nb.num_below_left()), avail(nb))
                }
                Plan::Luma(Luma::Dip { mode, transpose, use_tcq }) => {
                    let nb = self.luma_corner_neighbours(ctx.frame, block_decoded);
                    reconstruct_luma_dip_block(be, ws, sc, *coeffs, luma_tgt(use_tcq, Some(ctx.luma_context)), mode, transpose, (nb.num_above_right(), nb.num_below_left()), avail(nb))
                }
                Plan::Luma(Luma::Directional { p_angle, mrl, use_tcq }) => {
                    let tgt = luma_tgt(use_tcq, Some(ctx.luma_context));
                    if p_angle == 90 || p_angle == 180 {
                        let dir = if p_angle == 90 { IntraCardinalDirection::Vertical } else { IntraCardinalDirection::Horizontal };
                        let edges = avail(self.tile_edges(ctx.frame));
                        return match mrl {
                            Some(mp) => reconstruct_cardinal_mrl_luma_block(be, ws, sc, *coeffs, tgt, dir, mrl_of(mp), edges),
                            None => reconstruct_cardinal_block(be, ws, sc, *coeffs, tgt, dir, edges),
                        };
                    }
                    if (91..=179).contains(&p_angle) {
                        let edges = avail(self.tile_edges(ctx.frame));
                        return if let Some(mp) = mrl {
                            reconstruct_middle_luma_mrl_block(be, ws, sc, *coeffs, tgt, p_angle, mrl_of(mp), mp.is_sb_boundary, edges)
                        } else {
                            let filters = mid_f(ctx.intra_edge, PlaneId::Y, p_angle, edges, ws)?;
                            reconstruct_middle_block(be, ws, sc, *coeffs, tgt, p_angle, edges, filters)
                        };
                    }
                    let nb = self.luma_corner_neighbours(ctx.frame, block_decoded);
                    let (edges, zone1) = (avail(nb), p_angle < 90);
                    let (pfar, sfar) = if zone1 { (nb.num_above_right(), nb.num_below_left()) } else { (nb.num_below_left(), nb.num_above_right()) };
                    if let Some(mp) = mrl { return reconstruct_one_sided_block(be, ws, sc, *coeffs, tgt, p_angle, zone1, pfar, mrl_of(mp), edges, OneSidedEdgeFilter::default()); }
                    let ef = edge_f(ctx.intra_edge, PlaneId::Y, p_angle, UnitEdgeRole::Primary { apply_ibp }, edges, ws)?;
                    if apply_ibp && ctx.luma_context.angle_delta_y() % 2 == 0 {
                        let sf = edge_f(ctx.intra_edge, PlaneId::Y, p_angle, UnitEdgeRole::IbpSecondary, edges, ws)?;
                        let second_angle = if zone1 { p_angle + 180 } else { p_angle - 180 };
                        reconstruct_one_sided_ibp_luma_block(be, ws, sc, *coeffs, tgt, p_angle, pfar, ef, IbpSecondary { second_angle, edge_filter: sf, num4_far: sfar }, edges)
                    } else {
                        reconstruct_one_sided_block(be, ws, sc, *coeffs, tgt, p_angle, zone1, pfar, OneSidedMrl::default(), edges, ef)
                    }
                }
                Plan::Luma(Luma::Paeth { use_tcq }) => reconstruct_paeth_block(be, ws, sc, *coeffs, luma_tgt(use_tcq, None), avail(self.tile_edges(ctx.frame))),
                Plan::ChromaOneSided(p_angle, dpcm) => {
                    let nb = self.plane_neighbours(ctx.frame, block_decoded);
                    let (edges, above) = (avail(nb), p_angle < 90);
                    let far = if above { nb.num_above_right() } else { nb.num_below_left() };
                    for &(pid, coeffs) in blocks {
                        let ef = edge_f(ctx.intra_edge.chroma(), pid, p_angle, UnitEdgeRole::Primary { apply_ibp }, edges, ws)?;
                        reconstruct_one_sided_block(be, ws, sc, coeffs, BlockTarget { dpcm, ..base_tgt(pid) }, p_angle, above, far, OneSidedMrl::default(), edges, ef)?;
                    }
                    Ok(())
                }
                Plan::ChromaMiddle(p_angle, dpcm) => {
                    let edges = avail(self.tile_edges(ctx.frame));
                    for &(pid, coeffs) in blocks {
                        let filters = mid_f(ctx.intra_edge.chroma(), pid, p_angle, edges, ws)?;
                        reconstruct_middle_block(be, ws, sc, coeffs, BlockTarget { dpcm, ..base_tgt(pid) }, p_angle, edges, filters)?;
                    }
                    Ok(())
                }
                Plan::Chroma { mode, dpcm } => {
                    let nb = self.plane_neighbours(ctx.frame, block_decoded);
                    let (far, edges) = ((nb.num_above_right(), nb.num_below_left()), avail(nb));
                    for &(pid, coeffs) in blocks {
                        reconstruct_general_intra_chroma_block_into(be, ws, sc, coeffs, base_tgt(pid), dpcm, mode, far, apply_ibp, edges)?;
                    }
                    Ok(())
                }
                Plan::ChromaDirectional { .. } => Err(GeneralIntraResidualError::InvalidReconstructionState { context: "directional chroma dispatch" }),
                Plan::ChromaCfl { params, cfl_ds_filter_index, sb_mib } => {
                    let nb = self.plane_neighbours(ctx.frame, block_decoded);
                    reconstruct_general_intra_chroma_cfl_into(be, ctx.scratch, ws, blocks, px, py, size, ctx.qindex, params, cfl_ds_filter_index, usize::from(sb_mib), nb, bit_depth)
                }
                Plan::Rect { use_tcq } | Plan::Luma(Luma::Dc { use_tcq }) => {
                    let edges = avail(self.tile_edges(ctx.frame));
                    for &(pid, coeffs) in blocks {
                        let tgt = BlockTarget { use_tcq, luma_context: (pid == PlaneId::Y).then_some(ctx.luma_context), ..base_tgt(pid) };
                        reconstruct_dc_block(be, ws, sc, coeffs, tgt, apply_ibp, edges)?;
                    }
                    Ok(())
                }
            }
        };
    }
}
