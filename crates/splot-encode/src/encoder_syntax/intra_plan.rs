// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Encoder-side per-transform-unit residual plan over the decoder's `ResidualPlanePlan`.

use splot_core::simd::SimdBackend;
use splot_recon::{CurrentFrameWorkspace, PlaneId};

use splot_decode::codec_shared::CodecSample;
use splot_decode::codec_shared::pipeline::general_intra::GeneralIntraReconScratch;
use splot_decode::codec_shared::prediction::intra_edge::IntraEdgeCtx;
use splot_decode::codec_shared::residual::pipeline::{
    ReconStep, ResidualPlanError, ResidualPlanInput, ResidualPlanePlan,
};
use splot_decode::codec_shared::tile::block_context::{BlockCtx, FrameTileCtx};
use splot_decode::codec_shared::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, IntraIstSyntax, LumaCoeffBlock,
    LumaTransformTypeContext, LumaTxPartition, PositionedLumaCoeffBlock, TileBlockDecodedState,
    TransformTool, luma_partition_record_fills_block, luma_transform_record_starts_in_frame,
    luma_transform_records_for_partition,
};

const TX_4X4: usize = 0;
/// Transform units of the largest block: three planes of its sixteen 64x64 chunks.
const MAX_RESIDUAL_PLANES: usize = 16 * 3;

/// Why a block has no residual plan.
#[derive(Debug, thiserror::Error)]
pub(super) enum CollectPlanError {
    #[error(transparent)]
    Plan(#[from] ResidualPlanError),
    #[error("failed to allocate general-intra residual plan storage for the {plane:?} plane")]
    Allocation { plane: PlaneId },
}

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
    ) -> Result<Self, CollectPlanError> {
        let mut plan = Self::take(spare, MAX_RESIDUAL_PLANES, block_ctx.frame()).map_err(|_| {
            CollectPlanError::Allocation {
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

    #[expect(clippy::too_many_arguments, reason = "borrows the state in parts")]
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
            LumaCoeffBlock::new(
                plane_tx_type,
                lossless,
                use_tcq,
                false,
                intra_ist.map_or(TransformTool::None, TransformTool::Ist),
            ),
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
        CodecSample::reconstruct_intra_block(
            &plane,
            &mut ctx,
            block_decoded,
            CoeffBlock::new(&coeffs, quant)?,
            palette_map,
        )
    }

    #[expect(clippy::too_many_arguments, reason = "borrows the state in parts")]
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
        let block = |unit, tool| {
            self.unit_coeffs(
                unit,
                LumaCoeffBlock {
                    tool,
                    ..LumaCoeffBlock::empty(plane_tx_type, false)
                },
            )
        };
        let (u_plane, u_coeffs) = block(u, TransformTool::Cctx(cctx_type as u8))?;
        let (_, v_coeffs) = block(v, TransformTool::None)?;
        let mut ctx = ReconStep {
            backend,
            frame: self.frame,
            scratch,
            workspace,
            qindex,
            intra_edge,
            luma_context,
        };
        CodecSample::reconstruct_intra_chroma_pair(
            &u_plane,
            &mut ctx,
            block_decoded,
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
            let mut unit = luma.transform_unit_plan(&PositionedLumaCoeffBlock::new(
                record.x,
                record.y,
                record.tx_size,
                record.middle,
                LumaCoeffBlock::empty(0, false),
            )?)?;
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
            if fills {
                unit.residual = unit.tx;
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
            let (cols, rows) = plane.lossless_unit_ranges(self.frame);
            for y in rows.step_by(4) {
                for x in cols.clone().step_by(4) {
                    let empty = LumaCoeffBlock::empty(0, false);
                    let block = PositionedLumaCoeffBlock::new(x, y, TX_4X4, false, empty)?;
                    units.push(plane.transform_unit_plan(&block)?);
                }
            }
        }
        self.planes.clear();
        self.planes.extend(units);
        Ok(())
    }

    pub(super) fn publish_unit(
        &self,
        index: usize,
        block_decoded: &mut TileBlockDecodedState,
    ) -> core::result::Result<(), GeneralIntraResidualError> {
        self.unit(index)?.publish_transform(block_decoded);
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
        let coded = if eob == 0 {
            0
        } else {
            quant
                .iter()
                .rposition(|&q| q != 0)
                .map_or(0, |last| (last + 1).next_multiple_of(32).min(quant.len()))
        };
        coeffs.eob = eob as u16;
        coeffs.quant_start = 0;
        coeffs.quant_len = coded as u16;
        coeffs.zero_tail = (quant.len() - coded) as u16;
        plane.apply_reconstruction_tx_type(&mut coeffs);
        Ok((plane, coeffs))
    }
}
