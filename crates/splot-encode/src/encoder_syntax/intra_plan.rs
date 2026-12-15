// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Encoder-side per-transform-unit residual plan over the decoder's `ResidualPlanePlan`.

use splot_core::simd::SimdBackend;
use splot_recon::{CurrentFrameWorkspace, PlaneId};

use splot_decode::codec_shared::pipeline::general_intra::GeneralIntraReconScratch;
use splot_decode::codec_shared::prediction::intra_edge::IntraEdgeCtx;
use splot_decode::codec_shared::residual::pipeline::{
    MAX_RESIDUAL_PLANES, ReconStep, ResidualPlanError, ResidualPlanInput, ResidualPlanePlan,
    reconstruct_chroma_pair,
};
use splot_decode::codec_shared::tile::block_context::{BlockCtx, FrameTileCtx};
use splot_decode::codec_shared::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, IntraIstSyntax, LumaCoeffBlock,
    LumaTransformTypeContext, LumaTxPartition, PositionedLumaCoeffBlock, TileBlockDecodedState,
    luma_partition_record_fills_block, luma_transform_record_starts_in_frame,
    luma_transform_records_for_partition,
};

const TX_4X4: usize = 0;

#[derive(Debug, Eq, PartialEq)]
pub(super) struct GeneralIntraResidualPlan {
    planes: Vec<ResidualPlanePlan>,
    frame: FrameTileCtx,
}

impl GeneralIntraResidualPlan {
    fn take(
        spare: Option<Self>,
        capacity: usize,
        frame: FrameTileCtx,
    ) -> core::result::Result<Self, std::collections::TryReserveError> {
        let mut planes = spare.map(|plan| plan.planes).unwrap_or_default();
        planes.clear();
        planes.try_reserve(capacity)?;
        Ok(Self { planes, frame })
    }

    pub(super) fn collect(
        spare: Option<Self>,
        block_ctx: BlockCtx,
        input: ResidualPlanInput,
    ) -> Result<Self, ResidualPlanError> {
        let mut plan = Self::take(spare, MAX_RESIDUAL_PLANES, block_ctx.frame()).map_err(|_| {
            ResidualPlanError::Allocation {
                plane: match input {
                    ResidualPlanInput::Rect { .. } => PlaneId::Y,
                    ResidualPlanInput::Chroma { .. } => PlaneId::U,
                },
            }
        })?;
        input.for_each_plan(block_ctx, &mut |mut plane| {
            plan.planes.push(plane);
            if plane.plane_id == PlaneId::U {
                plane.plane_id = PlaneId::V;
                plan.planes.push(plane);
            }
            Ok::<(), ResidualPlanError>(())
        })?;
        Ok(plan)
    }

    pub(super) fn transform_blocks(
        &self,
    ) -> impl Iterator<Item = (usize, usize, usize, usize, bool)> + '_ {
        self.planes.iter().map(|plane| {
            (
                plane.plane_id.index(),
                plane.x as usize,
                plane.y as usize,
                usize::from(plane.tx_size),
                plane.tx_fills_residual_block(),
            )
        })
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn reconstruct_unit(
        &self,
        backend: SimdBackend,
        index: usize,
        quant: &[i32],
        eob: usize,
        (plane_tx_type, use_tcq, intra_ist): (usize, bool, Option<IntraIstSyntax>),
        palette_map: Option<&[u8]>,
        scratch: &mut GeneralIntraReconScratch<u16>,
        workspace: &mut CurrentFrameWorkspace<u16>,
        block_decoded: &TileBlockDecodedState,
        (qindex, lossless): (u32, bool),
        intra_edge: IntraEdgeCtx,
        luma_context: LumaTransformTypeContext,
    ) -> core::result::Result<(), GeneralIntraResidualError> {
        let (plane, coeffs) = self.unit_coeffs(
            (index, quant, eob),
            LumaCoeffBlock {
                intra_ist,
                use_tcq,
                ..LumaCoeffBlock::empty(plane_tx_type, lossless)
            },
        )?;
        let mut ctx = ReconStep {
            backend,
            frame: self.frame,
            scratch,
            workspace,
            qindex,
            intra_edge,
            luma_context,
        };
        plane.reconstruct(
            &mut ctx,
            block_decoded,
            &[(plane.plane_id, CoeffBlock::new(&coeffs, quant)?)],
            palette_map,
        )
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn reconstruct_cctx_pair(
        &self,
        backend: SimdBackend,
        [u, v]: [(usize, &[i32], usize); 2],
        (plane_tx_type, cctx_type): (usize, usize),
        scratch: &mut GeneralIntraReconScratch<u16>,
        workspace: &mut CurrentFrameWorkspace<u16>,
        block_decoded: &TileBlockDecodedState,
        qindex: u32,
        intra_edge: IntraEdgeCtx,
        luma_context: LumaTransformTypeContext,
    ) -> core::result::Result<(), GeneralIntraResidualError> {
        let block = |unit, cctx_type| {
            self.unit_coeffs(
                unit,
                LumaCoeffBlock {
                    cctx_type,
                    ..LumaCoeffBlock::empty(plane_tx_type, false)
                },
            )
        };
        let (u_plane, u_coeffs) = block(u, Some(cctx_type as u8))?;
        let (v_plane, v_coeffs) = block(v, None)?;
        if (u_plane.plane_id, v_plane.plane_id) != (PlaneId::U, PlaneId::V)
            || (u_plane.x, u_plane.y, u_plane.tx) != (v_plane.x, v_plane.y, v_plane.tx)
        {
            return Err(GeneralIntraResidualError::InvalidReconstructionState {
                context: "CCTX paired plane geometry",
            });
        }
        let mut ctx = ReconStep {
            backend,
            frame: self.frame,
            scratch,
            workspace,
            qindex,
            intra_edge,
            luma_context,
        };
        reconstruct_chroma_pair(
            &mut ctx,
            block_decoded,
            &u_plane,
            [
                CoeffBlock::new(&u_coeffs, u.1)?,
                CoeffBlock::new(&v_coeffs, v.1)?,
            ],
        )
    }

    pub(super) fn partition_luma(
        &mut self,
        tx_size: usize,
        partition: LumaTxPartition,
    ) -> core::result::Result<(), GeneralIntraResidualError> {
        let luma = self.unit(0)?;
        if luma.plane_id != PlaneId::Y {
            return Err(GeneralIntraResidualError::InvalidReconstructionState {
                context: "luma transform partition plane",
            });
        }
        let (luma_x, luma_y) = (luma.x as usize, luma.y as usize);
        let records = luma_transform_records_for_partition(luma_x, luma_y, tx_size, partition)?;
        let count = records.len();
        let (frame_width, frame_height) = (
            self.frame.frame_mi_cols() * 4,
            self.frame.frame_mi_rows() * 4,
        );
        let mut units = [luma; 5];
        let mut unit_count = 0usize;
        for record in records {
            if !luma_transform_record_starts_in_frame(&record, frame_width, frame_height) {
                continue;
            }
            let mut unit = luma.transform_unit_plan(
                self.frame,
                &PositionedLumaCoeffBlock::new(
                    record.x,
                    record.y,
                    record.tx_size,
                    record.middle,
                    LumaCoeffBlock::empty(0, false),
                )?,
            )?;
            let fills = luma_partition_record_fills_block(
                luma.tx_fills_residual_block(),
                count,
                record,
                luma_x,
                luma_y,
            );
            let slot = units.get_mut(unit_count).ok_or(
                GeneralIntraResidualError::InvalidReconstructionState {
                    context: "luma transform partition unit count",
                },
            )?;
            if !fills {
                unit.residual_width4 = luma.residual_width4;
                unit.residual_height4 = luma.residual_height4;
            }
            *slot = unit;
            unit_count += 1;
        }
        self.planes
            .splice(0..1, units[..unit_count].iter().copied());
        Ok(())
    }

    pub(super) fn split_lossless_units(
        &mut self,
    ) -> core::result::Result<(), GeneralIntraResidualError> {
        let mut units = Vec::with_capacity(self.planes.len());
        for plane in &self.planes {
            if plane.lossless_transform_unit_tx_size(Some(true)) != Some(TX_4X4) {
                units.push(*plane);
                continue;
            }
            for y4 in 0..plane.tx.height4() {
                for x4 in 0..plane.tx.width4() {
                    let (x, y) = (plane.x as usize + x4 * 4, plane.y as usize + y4 * 4);
                    if plane.lossless_unit_starts_in_frame(self.frame, x, y) {
                        let empty = LumaCoeffBlock::empty(0, false);
                        let block = PositionedLumaCoeffBlock::new(x, y, TX_4X4, false, empty)?;
                        let mut unit = plane.transform_unit_plan(self.frame, &block)?;
                        unit.residual_width4 = plane.residual_width4;
                        unit.residual_height4 = plane.residual_height4;
                        units.push(unit);
                    }
                }
            }
        }
        self.planes.clear();
        self.planes.extend(units);
        Ok(())
    }

    pub(super) fn publish_lossless_unit(
        &self,
        index: usize,
        block_decoded: &mut TileBlockDecodedState,
    ) -> core::result::Result<(), GeneralIntraResidualError> {
        let unit = self.unit(index)?;
        let sb_mask = block_decoded.sb_size4().saturating_sub(1);
        block_decoded.set_block(
            unit.plane_id.index(),
            unit.rect.row4() & sb_mask,
            unit.rect.col4() & sb_mask,
            unit.tx.width4(),
            unit.tx.height4(),
        );
        Ok(())
    }

    pub(super) fn publish_unit(
        &self,
        index: usize,
        block_decoded: &mut TileBlockDecodedState,
    ) -> core::result::Result<(), GeneralIntraResidualError> {
        self.unit(index)?.publish_luma_transform(block_decoded);
        Ok(())
    }

    fn unit(
        &self,
        index: usize,
    ) -> core::result::Result<ResidualPlanePlan, GeneralIntraResidualError> {
        self.planes.get(index).copied().ok_or(
            GeneralIntraResidualError::InvalidReconstructionState {
                context: "planned transform block index",
            },
        )
    }

    fn unit_coeffs(
        &self,
        (index, quant, eob): (usize, &[i32], usize),
        mut coeffs: LumaCoeffBlock,
    ) -> core::result::Result<(ResidualPlanePlan, LumaCoeffBlock), GeneralIntraResidualError> {
        let plane = self.unit(index)?;
        let nonzero = if eob == 0 {
            0
        } else {
            quant
                .iter()
                .rposition(|&q| q != 0)
                .map_or(0, |last| last + 1)
        };
        coeffs.eob = eob as u16;
        coeffs.quant_start = 0;
        coeffs.quant_len = nonzero as u16;
        coeffs.zero_tail = (quant.len() - nonzero) as u16;
        plane.apply_reconstruction_tx_type(&mut coeffs);
        Ok((plane, coeffs))
    }
}
