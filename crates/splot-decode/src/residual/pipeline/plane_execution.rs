// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared residual-plane parsing and reconstruction.

use core::{num::NonZeroU32, ops::Range};

use splot_core::symbol::SymbolDecoder;
use splot_recon::{BitDepth, CurrentFrameWorkspace, PlaneId, ReconSample};

use crate::bitstream::tile_payload::{
    CoeffBlock, DecodeTileWorkUnit, GeneralIntraResidualError, LumaCoeffBlock,
    LumaTransformPartitionContext, LumaTransformTypeContext, LumaTxPartition, PlaneCoeffBlock,
    PositionedLumaCoeffBlock, TileBlockDecodedState, TileCoeffContextState,
    TransformToolResidualPolicy, current_segment_lossless, decode_general_intra_plane_coeffs,
    luma_partition_record_fills_block, luma_transform_record_starts_in_frame,
    luma_transform_records_for_partition, read_intra_luma_tx_partition,
};
#[cfg(feature = "block-evidence")]
use crate::block_evidence::DecodedTransformUnit;
use crate::pipeline::general_intra::inherited_chroma_angle_delta;

use super::reconstruct_dispatch::ReconStep;
use super::{
    DCT_DCT, DeblockRecorder, RectLumaPlan, ResidualPlanError, ResidualPlanInput,
    ResidualPlanePlan, ResidualReconstructionPlan, TX_4X4, chroma_pair,
};
use crate::tile::block_context::{BlockCtx, BlockRect, FrameTileCtx, TxShape};
use splot_core::headers::sequence::ChromaFormatIdc;

pub(crate) struct ParsedGeneralIntraResidual {
    start: u32,
    count: u8,
    pair_chroma: bool,
}

pub(crate) struct ResidualPlaneArena {
    planes: Vec<ParsedResidualPlane>,
    units: Vec<ParsedTransformUnit>,
    pub(super) palette_maps: Vec<u8>,
    pub(crate) frame: FrameTileCtx,
}

impl Default for ResidualPlaneArena {
    fn default() -> Self {
        Self::new()
    }
}

impl ResidualPlaneArena {
    pub(crate) const fn new() -> Self {
        Self {
            planes: Vec::new(),
            units: Vec::new(),
            palette_maps: Vec::new(),
            frame: FrameTileCtx::new(0, 0, BitDepth::Eight, ChromaFormatIdc::Yuv420),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.planes.clear();
        self.units.clear();
        self.palette_maps.clear();
    }
}

pub(crate) struct ParsedResidualPlane {
    pub(super) plane: ResidualPlanePlan,
    pub(super) kind: ParsedResidualPlaneKind,
}

pub(super) enum ParsedResidualPlaneKind {
    Single {
        coeffs: LumaCoeffBlock,
        palette_color_map: Option<NonZeroU32>,
    },
    Lossless(Range<u32>),
    PartitionedLuma(Range<u32>),
}

pub(super) struct ParsedTransformUnit {
    pub(super) block: PositionedLumaCoeffBlock,
    pub(super) palette_color_map: Option<NonZeroU32>,
}

fn record_plane_unit_deblock(
    deblock: &mut DeblockRecorder<'_>,
    plane_id: PlaneId,
    (x, y): (usize, usize),
    (w4, h4): (usize, usize),
    tx_size: usize,
    eob: usize,
) {
    if plane_id == PlaneId::Y {
        deblock.record_luma_unit(y / 4, x / 4, w4, h4, tx_size, eob);
    } else {
        deblock.record_chroma_unit(plane_id, x, y, tx_size);
    }
}

fn unit_range(start: usize, end: usize) -> Result<Range<u32>, GeneralIntraResidualError> {
    let idx = |i| {
        u32::try_from(i).map_err(|_| GeneralIntraResidualError::InvalidReconstructionState {
            context: "residual transform unit range",
        })
    };
    Ok(idx(start)?..idx(end)?)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ResidualParseError {
    #[error(transparent)]
    Plan(#[from] ResidualPlanError),
    #[error(transparent)]
    Plane(#[from] GeneralIntraResidualError),
}

impl ResidualPlaneArena {
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn parse(
        &mut self,
        block_ctx: BlockCtx,
        input: ResidualPlanInput,
        work_unit: &mut DecodeTileWorkUnit,
        symbols: &mut SymbolDecoder<'_>,
        coeff_ctx: &mut TileCoeffContextState,
        uv_mode: usize,
        luma_transform_type_context: LumaTransformTypeContext,
        luma_tx_partition_context: Option<LumaTransformPartitionContext>,
        luma_palette_map: Option<NonZeroU32>,
        transform_tool_residual_policy: TransformToolResidualPolicy,
        deblock: &mut DeblockRecorder<'_>,
        coeffs_arena: &mut Vec<i32>,
    ) -> Result<ParsedGeneralIntraResidual, ResidualParseError> {
        let start =
            u32::try_from(self.planes.len()).map_err(|_| ResidualPlanError::InvalidGeometry)?;
        let mut u_nonzero = false;
        let segment_lossless = current_segment_lossless(work_unit);
        let Self {
            planes,
            units,
            palette_maps,
            frame,
        } = self;
        let frame = *frame;
        let mut parse = |plane: ResidualPlanePlan| -> Result<(), ResidualParseError> {
            let eob_u_nonzero = plane.plane_id == PlaneId::V && u_nonzero;
            let plane_palette_map = (plane.plane_id == PlaneId::Y)
                .then_some(luma_palette_map)
                .flatten();
            let kind = plane.parse(
                frame,
                work_unit,
                symbols,
                coeff_ctx,
                uv_mode,
                luma_transform_type_context,
                luma_tx_partition_context,
                plane_palette_map,
                transform_tool_residual_policy,
                segment_lossless,
                eob_u_nonzero,
                deblock,
                coeffs_arena,
                units,
                palette_maps,
            )?;
            let parsed = ParsedResidualPlane { plane, kind };
            if plane.plane_id == PlaneId::U {
                u_nonzero = parsed.u_nonzero(units);
            }
            planes.push(parsed);
            Ok(())
        };
        input.for_each_plane(block_ctx, &mut parse)?;
        Ok(ParsedGeneralIntraResidual {
            start,
            count: u8::try_from(self.planes.len() - start as usize)
                .map_err(|_| ResidualPlanError::InvalidGeometry)?,
            pair_chroma: segment_lossless == Some(false),
        })
    }
}

impl ResidualReconstructionPlan {
    pub(super) fn for_luma_transform_row(mut self, is_parent_row: bool) -> Self {
        if !is_parent_row
            && let Self::Luma(RectLumaPlan::Directional { mrl: Some(mrl), .. }) = &mut self
        {
            mrl.above_mrl_index = mrl.mrl_index;
            mrl.is_sb_boundary = false;
        }
        self
    }
}

impl ResidualPlanePlan {
    pub fn apply_reconstruction_tx_type(&self, coeffs: &mut LumaCoeffBlock) {
        if let Some(tx_type) = self.reconstruction_tx_type {
            coeffs.plane_tx_type = tx_type;
        }
    }

    pub fn lossless_transform_unit_tx_size(&self, segment_lossless: Option<bool>) -> Option<usize> {
        let tx_size = usize::from(self.tx_size);
        if segment_lossless != Some(true) || (!self.fsc_mode && tx_size == TX_4X4) {
            return None;
        }
        if !self.fsc_mode {
            return Some(TX_4X4);
        }
        let (log2_width, log2_height) = tx_size_log2(tx_size).ok()?;
        let unit_width4 = (1usize << log2_width) >> 2;
        let unit_height4 = (1usize << log2_height) >> 2;
        (unit_width4 < self.tx.width4() || unit_height4 < self.tx.height4()).then_some(tx_size)
    }

    pub fn lossless_unit_starts_in_frame(&self, frame: FrameTileCtx, x: usize, y: usize) -> bool {
        let (sub_x, sub_y) =
            crate::tile::block_context::plane_subsampling(frame.chroma(), self.plane_id);
        x < ((frame.frame_mi_cols() * 4) >> sub_x) && y < ((frame.frame_mi_rows() * 4) >> sub_y)
    }

    pub fn transform_unit_plan(
        &self,
        frame: FrameTileCtx,
        block: &PositionedLumaCoeffBlock,
    ) -> core::result::Result<ResidualPlanePlan, GeneralIntraResidualError> {
        let mut reconstruction = self.reconstruction;
        if block.y != self.y
            && let ResidualReconstructionPlan::Luma(RectLumaPlan::Directional {
                mrl: Some(mrl),
                ..
            }) = &mut reconstruction
        {
            mrl.above_mrl_index = mrl.mrl_index;
            mrl.is_sb_boundary = false;
        }
        let tx = TxShape::from_tx_size(usize::from(block.tx_size)).ok_or(
            GeneralIntraResidualError::TransformPartitionGeometry {
                table: "Tx_Width_Log2",
                index: usize::from(block.tx_size),
            },
        )?;
        let (width4, height4) = (tx.width4(), tx.height4());
        let (sub_x, sub_y) =
            crate::tile::block_context::plane_subsampling(frame.chroma(), self.plane_id);
        let rect = BlockRect::new(
            (block.y as usize >> 2) << sub_y,
            (block.x as usize >> 2) << sub_x,
            width4 << sub_x,
            height4 << sub_y,
        );
        Ok(ResidualPlanePlan {
            rect,
            tx_size: block.tx_size,
            x: block.x,
            y: block.y,
            tx,
            residual_width4: width4 as u16,
            residual_height4: height4 as u16,
            zero_corners: block.middle,
            tx_partitioned: true,
            reconstruction,
            ..*self
        })
    }

    pub const fn tx_fills_residual_block(&self) -> bool {
        self.tx.width4() == self.residual_width4 as usize
            && self.tx.height4() == self.residual_height4 as usize
    }

    #[expect(clippy::too_many_arguments)]
    fn parse(
        &self,
        frame: FrameTileCtx,
        work_unit: &mut DecodeTileWorkUnit,
        symbols: &mut SymbolDecoder<'_>,
        coeff_ctx: &mut TileCoeffContextState,
        uv_mode: usize,
        luma_transform_type_context: LumaTransformTypeContext,
        luma_tx_partition_context: Option<LumaTransformPartitionContext>,
        palette_color_map: Option<NonZeroU32>,
        transform_tool_residual_policy: TransformToolResidualPolicy,
        segment_lossless: Option<bool>,
        eob_u_nonzero: bool,
        deblock: &mut DeblockRecorder<'_>,
        coeffs_arena: &mut Vec<i32>,
        units: &mut Vec<ParsedTransformUnit>,
        palette_maps: &mut Vec<u8>,
    ) -> core::result::Result<ParsedResidualPlaneKind, GeneralIntraResidualError> {
        let tx_partition_context = (self.plane_id == PlaneId::Y)
            .then_some(luma_tx_partition_context)
            .flatten();
        let policy = if self.plane_id == PlaneId::Y {
            TransformToolResidualPolicy {
                luma: Some(luma_transform_type_context),
            }
        } else {
            transform_tool_residual_policy
        };
        let angle_delta_uv = if self.plane_id == PlaneId::Y {
            0
        } else {
            i32::from(inherited_chroma_angle_delta(
                uv_mode,
                luma_transform_type_context.y_mode(),
                luma_transform_type_context.angle_delta_y(),
            ))
        };
        let coeff_block = PlaneCoeffBlock {
            plane: self.plane_id.index(),
            tx_size: usize::from(self.tx_size),
            x: self.x as usize,
            y: self.y as usize,
            tx_fills_block: self.tx_fills_residual_block(),
            eob_u_nonzero,
            uv_mode,
            angle_delta_uv,
            chroma_inter_tx_type: DCT_DCT,
            is_inter: false,
            fsc_mode: self.fsc_mode,
            txb_skip_fsc_mode: self.txb_skip_fsc_mode,
            cctx_allowed: chroma_pair::cctx_allowed(self, frame),
            policy,
            segment_lossless,
        };
        if let Some(unit_tx_size) = self.lossless_transform_unit_tx_size(segment_lossless) {
            return self.parse_lossless_transform_units(
                frame,
                unit_tx_size,
                work_unit,
                symbols,
                coeff_ctx,
                &coeff_block,
                palette_color_map,
                deblock,
                coeffs_arena,
                units,
                palette_maps,
            );
        }
        if let Some(context) = tx_partition_context {
            let partition =
                read_intra_luma_tx_partition(work_unit, symbols, context, self.fsc_mode)?;
            let max_tx_size = context.max_tx_size();
            if partition != LumaTxPartition::None || max_tx_size != coeff_block.tx_size {
                return self.parse_partitioned_luma(
                    frame,
                    work_unit,
                    symbols,
                    coeff_ctx,
                    max_tx_size,
                    partition,
                    &coeff_block,
                    palette_color_map,
                    deblock,
                    coeffs_arena,
                    units,
                    palette_maps,
                );
            }
        }
        let mut coeffs = decode_general_intra_plane_coeffs(
            work_unit,
            symbols,
            coeff_ctx,
            coeffs_arena,
            &coeff_block,
        )?;
        self.apply_reconstruction_tx_type(&mut coeffs);
        record_plane_unit_deblock(
            deblock,
            self.plane_id,
            (self.x as usize, self.y as usize),
            (self.tx.width4(), self.tx.height4()),
            usize::from(self.tx_size),
            coeffs.eob(),
        );
        Ok(ParsedResidualPlaneKind::Single {
            coeffs,
            palette_color_map,
        })
    }

    #[expect(clippy::too_many_arguments)]
    #[inline(never)]
    fn parse_lossless_transform_units(
        &self,
        frame: FrameTileCtx,
        unit_tx_size: usize,
        work_unit: &mut DecodeTileWorkUnit,
        symbols: &mut SymbolDecoder<'_>,
        coeff_ctx: &mut TileCoeffContextState,
        coeff_block: &PlaneCoeffBlock,
        palette_color_map: Option<NonZeroU32>,
        deblock: &mut DeblockRecorder<'_>,
        coeffs_arena: &mut Vec<i32>,
        units: &mut Vec<ParsedTransformUnit>,
        palette_maps: &mut Vec<u8>,
    ) -> core::result::Result<ParsedResidualPlaneKind, GeneralIntraResidualError> {
        let (log2_width, log2_height) = tx_size_log2(unit_tx_size)?;
        let unit_width4 = (1usize << log2_width) >> 2;
        let unit_height4 = (1usize << log2_height) >> 2;
        let start = units.len();
        for y4 in (0..self.tx.height4()).step_by(unit_height4) {
            for x4 in (0..self.tx.width4()).step_by(unit_width4) {
                let x = self.x as usize + x4 * 4;
                let y = self.y as usize + y4 * 4;
                if !self.lossless_unit_starts_in_frame(frame, x, y) {
                    continue;
                }
                let mut coeffs = decode_general_intra_plane_coeffs(
                    work_unit,
                    symbols,
                    coeff_ctx,
                    coeffs_arena,
                    &PlaneCoeffBlock {
                        tx_size: unit_tx_size,
                        x,
                        y,
                        tx_fills_block: false,
                        ..*coeff_block
                    },
                )?;
                self.apply_reconstruction_tx_type(&mut coeffs);
                let block = PositionedLumaCoeffBlock::new(x, y, unit_tx_size, false, coeffs)?;
                let unit = self.transform_unit_plan(frame, &block)?;
                let unit_palette_color_map =
                    self.palette_color_map_for_unit(palette_maps, palette_color_map, &block)?;
                record_plane_unit_deblock(
                    deblock,
                    unit.plane_id,
                    (x, y),
                    (unit_width4, unit_height4),
                    unit_tx_size,
                    block.coeffs.eob(),
                );
                units.push(ParsedTransformUnit {
                    block,
                    palette_color_map: unit_palette_color_map,
                });
            }
        }
        Ok(ParsedResidualPlaneKind::Lossless(unit_range(
            start,
            units.len(),
        )?))
    }

    #[expect(clippy::too_many_arguments)]
    #[inline(never)]
    fn parse_partitioned_luma(
        &self,
        frame: FrameTileCtx,
        work_unit: &mut DecodeTileWorkUnit,
        symbols: &mut SymbolDecoder<'_>,
        coeff_ctx: &mut TileCoeffContextState,
        max_tx_size: usize,
        partition: LumaTxPartition,
        coeff_block: &PlaneCoeffBlock,
        palette_color_map: Option<NonZeroU32>,
        deblock: &mut DeblockRecorder<'_>,
        coeffs_arena: &mut Vec<i32>,
        units: &mut Vec<ParsedTransformUnit>,
        palette_maps: &mut Vec<u8>,
    ) -> core::result::Result<ParsedResidualPlaneKind, GeneralIntraResidualError> {
        let records = luma_transform_records_for_partition(
            coeff_block.x,
            coeff_block.y,
            max_tx_size,
            partition,
        )?;
        let record_count = records.len();
        let start = units.len();
        let frame_width = frame.frame_mi_cols().saturating_mul(4);
        let frame_height = frame.frame_mi_rows().saturating_mul(4);
        for record in records {
            if !luma_transform_record_starts_in_frame(&record, frame_width, frame_height) {
                continue;
            }
            let coeffs = decode_general_intra_plane_coeffs(
                work_unit,
                symbols,
                coeff_ctx,
                coeffs_arena,
                &PlaneCoeffBlock {
                    tx_size: record.tx_size,
                    x: record.x,
                    y: record.y,
                    tx_fills_block: luma_partition_record_fills_block(
                        coeff_block.tx_fills_block,
                        record_count,
                        record,
                        coeff_block.x,
                        coeff_block.y,
                    ),
                    txb_skip_fsc_mode: self.fsc_mode,
                    eob_u_nonzero: false,
                    cctx_allowed: false,
                    ..*coeff_block
                },
            )?;
            let block = PositionedLumaCoeffBlock::new(
                record.x,
                record.y,
                record.tx_size,
                record.middle,
                coeffs,
            )?;
            self.retain_luma_unit(block, palette_color_map, deblock, units, palette_maps)?;
        }
        Ok(ParsedResidualPlaneKind::PartitionedLuma(unit_range(
            start,
            units.len(),
        )?))
    }

    pub(super) fn retain_luma_unit(
        &self,
        block: PositionedLumaCoeffBlock,
        palette_color_map: Option<NonZeroU32>,
        deblock: &mut DeblockRecorder<'_>,
        units: &mut Vec<ParsedTransformUnit>,
        palette_maps: &mut Vec<u8>,
    ) -> core::result::Result<(), GeneralIntraResidualError> {
        let unit_palette_color_map =
            self.palette_color_map_for_unit(palette_maps, palette_color_map, &block)?;
        let (lw, lh) = tx_size_log2(usize::from(block.tx_size))?;
        record_plane_unit_deblock(
            deblock,
            PlaneId::Y,
            (block.x as usize, block.y as usize),
            (((1usize << lw) >> 2).max(1), ((1usize << lh) >> 2).max(1)),
            usize::from(block.tx_size),
            block.coeffs.eob(),
        );
        units.push(ParsedTransformUnit {
            block,
            palette_color_map: unit_palette_color_map,
        });
        Ok(())
    }
}

impl ParsedGeneralIntraResidual {
    fn range(&self) -> Range<usize> {
        let start = self.start as usize;
        start..start + usize::from(self.count)
    }

    #[cfg(feature = "block-evidence")]
    pub(crate) fn visit_transform_units(
        &self,
        arena: &ResidualPlaneArena,
        mut visit: impl FnMut(DecodedTransformUnit<'_>),
    ) {
        let mut cctx_u = None;
        for plane in &arena.planes[self.range()] {
            let plane_id = plane.plane.plane_id;
            match &plane.kind {
                ParsedResidualPlaneKind::Single { coeffs, .. } => {
                    if plane_id == PlaneId::U {
                        cctx_u = Some(coeffs);
                    }
                    visit(DecodedTransformUnit {
                        plane: plane_id,
                        x: plane.plane.x as usize,
                        y: plane.plane.y as usize,
                        tx_size: plane.plane.tx_size,
                        coeffs,
                        cctx_u: if plane_id == PlaneId::Y { None } else { cctx_u },
                    });
                }
                ParsedResidualPlaneKind::Lossless(units)
                | ParsedResidualPlaneKind::PartitionedLuma(units) => {
                    for unit in &arena.units[units.start as usize..units.end as usize] {
                        visit(DecodedTransformUnit {
                            plane: plane_id,
                            x: unit.block.x as usize,
                            y: unit.block.y as usize,
                            tx_size: unit.block.tx_size,
                            coeffs: &unit.block.coeffs,
                            cctx_u: None,
                        });
                    }
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn reconstruct<T: ReconSample>(
        &self,
        backend: splot_core::simd::SimdBackend,
        arena: &mut ResidualPlaneArena,
        coeffs_arena: &[i32],
        scratch: &mut crate::pipeline::general_intra::GeneralIntraReconScratch<T>,
        workspace: &mut CurrentFrameWorkspace<T>,
        block_decoded: &mut TileBlockDecodedState,
        qindex: u32,
        intra_edge: crate::prediction::intra_edge::IntraEdgeCtx,
        luma_context: LumaTransformTypeContext,
    ) -> core::result::Result<(), GeneralIntraResidualError> {
        let ResidualPlaneArena {
            planes,
            units,
            palette_maps,
            frame,
        } = arena;
        let frame = *frame;
        let planes = planes.get(self.range()).unwrap_or_default();
        let mut ctx = ReconStep {
            backend,
            frame,
            scratch,
            workspace,
            qindex,
            intra_edge,
            luma_context,
        };
        let mut deferred = false;
        for after_luma in [false, true] {
            let mut pending = planes.iter().peekable();
            while let Some(plane) = pending.next() {
                if plane.plane.defer_reconstruction != after_luma {
                    deferred = true;
                    continue;
                }
                if (self.pair_chroma || after_luma) && plane.plane.plane_id != PlaneId::Y {
                    if plane.plane.plane_id != PlaneId::U {
                        return Err(GeneralIntraResidualError::InvalidReconstructionState {
                            context: "CCTX pending U plane",
                        });
                    }
                    let v = pending
                        .next_if(|next| {
                            next.plane.plane_id == PlaneId::V
                                && next.plane.defer_reconstruction == after_luma
                        })
                        .map(|v| -> core::result::Result<_, GeneralIntraResidualError> {
                            let (vp, vc) = v.chroma_pair_parts()?;
                            Ok((vp, CoeffBlock::new(vc, coeffs_arena)?))
                        })
                        .transpose()?;
                    let (up, uc) = plane.chroma_pair_parts()?;
                    chroma_pair::reconstruct_chroma_pair_or_planes(
                        &mut ctx,
                        block_decoded,
                        (up, CoeffBlock::new(uc, coeffs_arena)?),
                        v,
                    )?;
                } else {
                    plane.reconstruct(
                        &mut ctx,
                        block_decoded,
                        coeffs_arena,
                        units,
                        palette_maps,
                    )?;
                }
            }
            if !deferred {
                break;
            }
        }
        Ok(())
    }
}

impl ResidualPlanePlan {
    pub fn publish_luma_transform(&self, block_decoded: &mut TileBlockDecodedState) {
        if self.plane_id == PlaneId::Y {
            block_decoded.set_luma_transform(
                self.x as usize,
                self.y as usize,
                self.tx.width4(),
                self.tx.height4(),
            );
        }
    }
}

pub(crate) fn tx_size_log2(
    tx_size: usize,
) -> core::result::Result<(u32, u32), GeneralIntraResidualError> {
    TxShape::from_tx_size(tx_size)
        .map(|s| (s.width_log2(), s.height_log2()))
        .ok_or(GeneralIntraResidualError::TransformPartitionGeometry {
            table: "Tx_Width_Log2",
            index: tx_size,
        })
}

impl ParsedResidualPlane {
    pub(super) fn u_nonzero(&self, arena: &[ParsedTransformUnit]) -> bool {
        match &self.kind {
            ParsedResidualPlaneKind::Single { coeffs, .. } => coeffs.eob != 0,
            ParsedResidualPlaneKind::Lossless(units) => arena
                .get(units.start as usize..units.end as usize)
                .and_then(|units| units.last())
                .is_some_and(|unit| unit.block.coeffs.eob != 0),
            ParsedResidualPlaneKind::PartitionedLuma(units) => arena
                .get(units.start as usize..units.end as usize)
                .unwrap_or_default()
                .iter()
                .any(|unit| unit.block.coeffs.eob != 0),
        }
    }

    pub(super) fn reconstruct<T: ReconSample>(
        &self,
        ctx: &mut ReconStep<'_, T>,
        block_decoded: &mut TileBlockDecodedState,
        coeffs_arena: &[i32],
        arena: &[ParsedTransformUnit],
        palette_maps: &[u8],
    ) -> core::result::Result<(), GeneralIntraResidualError> {
        let Self { plane, kind, .. } = self;
        match kind {
            ParsedResidualPlaneKind::Single {
                coeffs,
                palette_color_map,
            } => {
                let palette_color_map =
                    plane.palette_color_map(palette_maps, *palette_color_map)?;
                plane.reconstruct(
                    ctx,
                    block_decoded,
                    CoeffBlock::new(coeffs, coeffs_arena)?,
                    palette_color_map,
                )?;
                plane.publish_luma_transform(block_decoded);
                Ok(())
            }
            ParsedResidualPlaneKind::Lossless(units)
            | ParsedResidualPlaneKind::PartitionedLuma(units) => {
                let Some(units) = arena.get(units.start as usize..units.end as usize) else {
                    return Err(GeneralIntraResidualError::InvalidReconstructionState {
                        context: "residual transform unit range",
                    });
                };
                let sb_mask = block_decoded.sb_size4().saturating_sub(1);
                for unit in units {
                    let plan = plane.transform_unit_plan(ctx.frame, &unit.block)?;
                    let palette_color_map =
                        plan.palette_color_map(palette_maps, unit.palette_color_map)?;
                    plan.reconstruct(
                        ctx,
                        block_decoded,
                        CoeffBlock::new(&unit.block.coeffs, coeffs_arena)?,
                        palette_color_map,
                    )?;
                    block_decoded.set_block(
                        plan.plane_id.index(),
                        plan.rect.row4() & sb_mask,
                        plan.rect.col4() & sb_mask,
                        plan.tx.width4(),
                        plan.tx.height4(),
                    );
                }
                Ok(())
            }
        }
    }

    fn chroma_pair_parts(
        &self,
    ) -> core::result::Result<(&ResidualPlanePlan, &LumaCoeffBlock), GeneralIntraResidualError>
    {
        match &self.kind {
            ParsedResidualPlaneKind::Single {
                coeffs,
                palette_color_map: None,
            } => Ok((&self.plane, coeffs)),
            _ => Err(GeneralIntraResidualError::InvalidReconstructionState {
                context: "CCTX chroma plane kind",
            }),
        }
    }
}
