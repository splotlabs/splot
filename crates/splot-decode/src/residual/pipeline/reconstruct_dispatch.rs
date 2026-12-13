// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Residual reconstruction kernel dispatch.

use splot_core::simd::SimdBackend;
use splot_recon::{CurrentFrameWorkspace, IntraCardinalDirection, PlaneId, ReconSample};

use crate::bitstream::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, LumaTransformTypeContext, TileBlockDecodedState,
};
use crate::pipeline::reconstruct::{
    IbpSecondary, IntraEdgeAvailability as EdgeAvail, IntraTarget, OneSidedEdgeFilter, OneSidedMrl,
    reconstruct_cardinal_block, reconstruct_cardinal_mrl_luma_block, reconstruct_dc_block,
    reconstruct_general_intra_chroma_block_into, reconstruct_general_intra_chroma_cfl_block_into,
    reconstruct_luma_dip_block, reconstruct_luma_palette_block, reconstruct_middle_block,
    reconstruct_middle_luma_mrl_block, reconstruct_one_sided_block,
    reconstruct_one_sided_ibp_luma_block, reconstruct_paeth_block, reconstruct_smooth_block,
};
use crate::tile::block_context::{FrameTileCtx, NeighbourAvailability};

use super::{LumaMrlPlan, RectLumaPlan, ResidualPlanePlan, ResidualReconstructionPlan};

const MI_SIZE: usize = 4;

pub(super) struct ReconStep<'a, T: ReconSample> {
    pub(super) backend: SimdBackend,
    pub(super) frame: FrameTileCtx,
    pub(super) scratch: &'a mut crate::pipeline::general_intra::GeneralIntraReconScratch<T>,
    pub(super) workspace: &'a mut CurrentFrameWorkspace<T>,
    pub(super) qindex: u32,
    pub(super) intra_edge: crate::prediction::intra_edge::IntraEdgeCtx,
    pub(super) luma_context: LumaTransformTypeContext,
}

impl ResidualPlanePlan {
    pub(super) fn unit_directional_replan(
        &self,
        luma_context: LumaTransformTypeContext,
    ) -> ResidualReconstructionPlan {
        let (unit_w, unit_h) = (
            1usize << self.tx.width_log2(),
            1usize << self.tx.height_log2(),
        );
        if let ResidualReconstructionPlan::ChromaDirectional {
            mode,
            angle_delta_uv,
            dpcm,
        } = self.reconstruction
        {
            let Some(base) = mode.directional_base_angle() else {
                return ResidualReconstructionPlan::Chroma { mode, dpcm };
            };
            let nominal = base + i32::from(angle_delta_uv) * 3;
            let Ok(p_angle) = u16::try_from(
                crate::pipeline::general_intra::wide_angle_mapped_p_angle(unit_w, unit_h, nominal),
            ) else {
                return ResidualReconstructionPlan::Chroma { mode, dpcm };
            };
            return match p_angle {
                1..=89 | 181..=270 => ResidualReconstructionPlan::ChromaOneSided(p_angle, dpcm),
                91..=179 => ResidualReconstructionPlan::ChromaMiddle(p_angle, dpcm),
                _ => ResidualReconstructionPlan::Chroma { mode, dpcm },
            };
        }
        let ResidualReconstructionPlan::Luma(RectLumaPlan::Directional {
            p_angle: orig_angle,
            mrl,
            use_tcq,
        }) = self.reconstruction
        else {
            return self.reconstruction;
        };
        if self.plane_id != PlaneId::Y || orig_angle == 90 || orig_angle == 180 {
            return self.reconstruction;
        }
        let Some(base) = luma_context.y_mode().mode_to_angle() else {
            return self.reconstruction;
        };
        let Some(&mrl_delta) = crate::pipeline::general_intra::MRL_INDEX_TO_DELTA
            .get(usize::from(luma_context.mrl_index()))
        else {
            return self.reconstruction;
        };
        let nominal = i32::from(base) + i32::from(luma_context.angle_delta_y()) * 3 + mrl_delta;
        let Ok(p_angle) = u16::try_from(crate::pipeline::general_intra::wide_angle_mapped_p_angle(
            unit_w, unit_h, nominal,
        )) else {
            return self.reconstruction;
        };
        if p_angle == 90 || p_angle == 180 {
            return self.reconstruction;
        }
        let mrl = mrl.map(|m| LumaMrlPlan {
            secondary_mrl: m.secondary_mrl && !(unit_w == MI_SIZE && unit_h == MI_SIZE),
            ..m
        });
        ResidualReconstructionPlan::Luma(RectLumaPlan::Directional {
            p_angle,
            mrl,
            use_tcq,
        })
    }

    fn tile_edges(&self, frame: FrameTileCtx) -> NeighbourAvailability {
        frame
            .neighbours(self.rect, self.tx, self.plane_id)
            .without_corners()
    }

    fn luma_corner_neighbours(
        &self,
        frame: FrameTileCtx,
        block_decoded: &TileBlockDecodedState,
    ) -> NeighbourAvailability {
        if self.zero_corners {
            self.tile_edges(frame)
        } else {
            frame.neighbours_from_block_decoded(self.rect, self.tx, PlaneId::Y, block_decoded)
        }
    }

    pub(super) fn plane_neighbours(
        &self,
        frame: FrameTileCtx,
        block_decoded: &TileBlockDecodedState,
    ) -> NeighbourAvailability {
        frame.neighbours_from_block_decoded(self.rect, self.tx, self.plane_id, block_decoded)
    }

    pub(super) fn reconstruct<T: ReconSample>(
        &self,
        ctx: &mut ReconStep<'_, T>,
        block_decoded: &TileBlockDecodedState,
        coeffs: CoeffBlock<'_>,
        palette_color_map: Option<&[u8]>,
    ) -> core::result::Result<(), GeneralIntraResidualError> {
        let (x, y) = (self.x as usize, self.y as usize);
        let (lw, lh) = (self.tx.width_log2(), self.tx.height_log2());
        let (width, height) = (1u32 << lw, 1u32 << lh);
        let apply_ibp = ctx.intra_edge.enable_ibp && !(width == 4 && height == 4);
        let bit_depth = ctx.workspace.info().bit_depth();
        let make_target = |plane_id: PlaneId| {
            IntraTarget::from_log2(plane_id, (x, y), (lw, lh), ctx.qindex, bit_depth)
        };
        let luma_target =
            |use_tcq, luma_ctx| make_target(PlaneId::Y).map(|t| t.with_luma(use_tcq, luma_ctx));
        let mrl_of = |m: LumaMrlPlan| OneSidedMrl {
            mrl_index: usize::from(m.mrl_index),
            above_mrl_index: usize::from(m.above_mrl_index),
            secondary_mrl: m.secondary_mrl,
        };
        let avail = |n: NeighbourAvailability| EdgeAvail::new(n.has_above(), n.has_left());
        let edge_filter_for =
            |ie, plane, p_angle: u16, role, edges, ws: &CurrentFrameWorkspace<T>| {
                crate::prediction::intra_edge::unit_edge_filter_for_plane(
                    ie,
                    ws,
                    plane,
                    i32::from(p_angle),
                    role,
                    edges,
                    x,
                    y,
                    width,
                    height,
                )
            };
        let middle_filters_for = |ie, plane, p_angle: u16, edges, ws: &CurrentFrameWorkspace<T>| {
            crate::prediction::intra_edge::unit_middle_edge_filters(
                ie,
                ws,
                plane,
                i32::from(p_angle),
                apply_ibp,
                edges,
                x,
                y,
                width,
                height,
            )
        };
        let plan = if self.tx_partitioned
            || matches!(
                self.reconstruction,
                ResidualReconstructionPlan::ChromaDirectional { .. }
            ) {
            self.unit_directional_replan(ctx.luma_context)
        } else {
            self.reconstruction
        };
        match plan {
            ResidualReconstructionPlan::Luma(RectLumaPlan::Palette { palette, use_tcq }) => {
                let color_map = palette_color_map.ok_or(
                    GeneralIntraResidualError::InvalidReconstructionState {
                        context: "luma palette color map",
                    },
                )?;
                reconstruct_luma_palette_block(
                    ctx.backend,
                    ctx.workspace,
                    coeffs,
                    luma_target(use_tcq, Some(ctx.luma_context))?,
                    palette,
                    color_map,
                )
            }
            ResidualReconstructionPlan::Luma(RectLumaPlan::Smooth { mode, use_tcq }) => {
                let n = self.luma_corner_neighbours(ctx.frame, block_decoded);
                reconstruct_smooth_block(
                    ctx.backend,
                    ctx.workspace,
                    coeffs,
                    luma_target(use_tcq, Some(ctx.luma_context))?,
                    mode,
                    (n.num_above_right(), n.num_below_left()),
                    avail(n),
                )
            }
            ResidualReconstructionPlan::Luma(RectLumaPlan::Dip {
                mode,
                transpose,
                use_tcq,
            }) => {
                let n = self.luma_corner_neighbours(ctx.frame, block_decoded);
                reconstruct_luma_dip_block(
                    ctx.backend,
                    ctx.workspace,
                    coeffs,
                    luma_target(use_tcq, Some(ctx.luma_context))?,
                    mode,
                    transpose,
                    (n.num_above_right(), n.num_below_left()),
                    avail(n),
                )
            }
            ResidualReconstructionPlan::Luma(RectLumaPlan::Directional {
                p_angle,
                mrl,
                use_tcq,
            }) => {
                let target = luma_target(use_tcq, Some(ctx.luma_context))?;
                if p_angle == 90 || p_angle == 180 {
                    let direction = if p_angle == 90 {
                        IntraCardinalDirection::Vertical
                    } else {
                        IntraCardinalDirection::Horizontal
                    };
                    let edges = avail(self.tile_edges(ctx.frame));
                    return match mrl {
                        Some(m) => reconstruct_cardinal_mrl_luma_block(
                            ctx.backend,
                            ctx.workspace,
                            coeffs,
                            target,
                            direction,
                            mrl_of(m),
                            edges,
                        ),
                        None => reconstruct_cardinal_block(
                            ctx.backend,
                            ctx.workspace,
                            coeffs,
                            target,
                            direction,
                            edges,
                        ),
                    };
                }
                if (91..=179).contains(&p_angle) {
                    let edges = avail(self.tile_edges(ctx.frame));
                    return if let Some(m) = mrl {
                        reconstruct_middle_luma_mrl_block(
                            ctx.backend,
                            ctx.workspace,
                            coeffs,
                            target,
                            p_angle,
                            mrl_of(m),
                            m.is_sb_boundary,
                            edges,
                        )
                    } else {
                        let filters = middle_filters_for(
                            ctx.intra_edge,
                            PlaneId::Y,
                            p_angle,
                            edges,
                            ctx.workspace,
                        )?;
                        reconstruct_middle_block(
                            ctx.backend,
                            ctx.workspace,
                            coeffs,
                            target,
                            p_angle,
                            edges,
                            filters,
                        )
                    };
                }
                let n = self.luma_corner_neighbours(ctx.frame, block_decoded);
                let edges = avail(n);
                let zone1 = p_angle < 90;
                let (primary_far, secondary_far) = if zone1 {
                    (n.num_above_right(), n.num_below_left())
                } else {
                    (n.num_below_left(), n.num_above_right())
                };
                if let Some(m) = mrl {
                    return reconstruct_one_sided_block(
                        ctx.backend,
                        ctx.workspace,
                        coeffs,
                        target,
                        p_angle,
                        zone1,
                        primary_far,
                        mrl_of(m),
                        edges,
                        OneSidedEdgeFilter::default(),
                    );
                }
                let edge_filter = edge_filter_for(
                    ctx.intra_edge,
                    PlaneId::Y,
                    p_angle,
                    crate::prediction::intra_edge::UnitEdgeRole::Primary { apply_ibp },
                    edges,
                    ctx.workspace,
                )?;
                if apply_ibp && ctx.luma_context.angle_delta_y() % 2 == 0 {
                    let secondary_filter = edge_filter_for(
                        ctx.intra_edge,
                        PlaneId::Y,
                        p_angle,
                        crate::prediction::intra_edge::UnitEdgeRole::IbpSecondary,
                        edges,
                        ctx.workspace,
                    )?;
                    reconstruct_one_sided_ibp_luma_block(
                        ctx.backend,
                        ctx.workspace,
                        coeffs,
                        target,
                        p_angle,
                        primary_far,
                        edge_filter,
                        IbpSecondary {
                            second_angle: if zone1 { p_angle + 180 } else { p_angle - 180 },
                            edge_filter: secondary_filter,
                            num4_far: secondary_far,
                        },
                        edges,
                    )
                } else {
                    reconstruct_one_sided_block(
                        ctx.backend,
                        ctx.workspace,
                        coeffs,
                        target,
                        p_angle,
                        zone1,
                        primary_far,
                        OneSidedMrl::default(),
                        edges,
                        edge_filter,
                    )
                }
            }
            ResidualReconstructionPlan::Luma(RectLumaPlan::Paeth { use_tcq }) => {
                reconstruct_paeth_block(
                    ctx.backend,
                    ctx.workspace,
                    coeffs,
                    luma_target(use_tcq, None)?,
                    avail(self.tile_edges(ctx.frame)),
                )
            }
            ResidualReconstructionPlan::ChromaOneSided(p_angle, dpcm) => {
                let n = self.plane_neighbours(ctx.frame, block_decoded);
                let edges = avail(n);
                let edge_filter = edge_filter_for(
                    ctx.intra_edge.chroma(),
                    self.plane_id,
                    p_angle,
                    crate::prediction::intra_edge::UnitEdgeRole::Primary { apply_ibp },
                    edges,
                    ctx.workspace,
                )?;
                let target = make_target(self.plane_id)?.with_dpcm(dpcm);
                let above = p_angle < 90;
                reconstruct_one_sided_block(
                    ctx.backend,
                    ctx.workspace,
                    coeffs,
                    target,
                    p_angle,
                    above,
                    if above {
                        n.num_above_right()
                    } else {
                        n.num_below_left()
                    },
                    OneSidedMrl::default(),
                    edges,
                    edge_filter,
                )
            }
            ResidualReconstructionPlan::ChromaMiddle(p_angle, dpcm) => {
                let edges = avail(self.tile_edges(ctx.frame));
                let filters = middle_filters_for(
                    ctx.intra_edge.chroma(),
                    self.plane_id,
                    p_angle,
                    edges,
                    ctx.workspace,
                )?;
                let target = make_target(self.plane_id)?.with_dpcm(dpcm);
                reconstruct_middle_block(
                    ctx.backend,
                    ctx.workspace,
                    coeffs,
                    target,
                    p_angle,
                    edges,
                    filters,
                )
            }
            ResidualReconstructionPlan::Chroma { mode, dpcm } => {
                let n = self.plane_neighbours(ctx.frame, block_decoded);
                let target = make_target(self.plane_id)?.with_dpcm(dpcm);
                reconstruct_general_intra_chroma_block_into(
                    ctx.backend,
                    ctx.workspace,
                    coeffs,
                    target,
                    mode,
                    (n.num_above_right(), n.num_below_left()),
                    apply_ibp,
                    avail(n),
                )
            }
            ResidualReconstructionPlan::ChromaDirectional { .. } => {
                Err(GeneralIntraResidualError::InvalidReconstructionState {
                    context: "directional chroma dispatch",
                })
            }
            ResidualReconstructionPlan::ChromaCfl {
                params,
                cfl_ds_filter_index,
                sb_mib,
            } => {
                let n = self.plane_neighbours(ctx.frame, block_decoded);
                reconstruct_general_intra_chroma_cfl_block_into(
                    ctx.backend,
                    ctx.scratch,
                    ctx.workspace,
                    coeffs,
                    self.plane_id,
                    x,
                    y,
                    lw,
                    lh,
                    ctx.qindex,
                    params,
                    cfl_ds_filter_index,
                    usize::from(sb_mib),
                    n,
                    ctx.frame.bit_depth(),
                )
            }
            ResidualReconstructionPlan::Rect { use_tcq }
            | ResidualReconstructionPlan::Luma(RectLumaPlan::Dc { use_tcq }) => {
                let target = make_target(self.plane_id)?.with_luma(
                    use_tcq,
                    (self.plane_id == PlaneId::Y).then_some(ctx.luma_context),
                );
                reconstruct_dc_block(
                    ctx.backend,
                    ctx.workspace,
                    coeffs,
                    target,
                    apply_ibp,
                    avail(self.tile_edges(ctx.frame)),
                )
            }
        }
    }
}
