// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared residual-plane parsing and reconstruction.

use core::{num::NonZeroU32, ops::Range};

use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::symbol::SymbolDecoder;
use splot_recon::{BitDepth, CurrentFrameWorkspace, PlaneId, ReconSample};

use crate::bitstream::tile_payload::{
    CoeffBlock, DecodeTileWorkUnit, GeneralIntraResidualError, LumaCoeffBlock,
    LumaTransformPartitionContext, LumaTransformTypeContext, LumaTxPartition, PlaneCoeffBlock,
    PositionedLumaCoeffBlock, TileBlockDecodedState, TileCoeffContextState, coeff_block_site,
    decode_general_intra_plane_coeffs, luma_partition_record_fills_block,
    luma_transform_record_starts_in_frame, luma_transform_records_for_partition,
    read_intra_luma_tx_partition,
};
#[cfg(feature = "block-evidence")]
use crate::block_evidence::DecodedTransformUnit;
use crate::pipeline::general_intra::inherited_chroma_angle_delta;
use crate::tile::block_context::{BlockCtx, BlockRect, FrameTileCtx, TxShape};

use super::reconstruct_dispatch::ReconStep;
use super::{
    CHROMA_PLANES, DCT_DCT, DeblockRecorder, RectLumaPlan, ResidualPlanError, ResidualPlanInput,
    ResidualPlanePlan, ResidualReconstructionPlan, TX_4X4, chroma_pair,
};

pub_structs! {
    pub(crate) struct ParsedGeneralIntraResidual { start: u32, count: u8 }
    pub(crate) struct ResidualPlaneArena {
        planes: Vec<ParsedResidualPlane>, units: Vec<ParsedTransformUnit>,
        pub(super) palette_maps: Vec<u8>, pub(crate) frame: FrameTileCtx,
    }
    pub(crate) struct ParsedResidualPlane { pub(super) plane: ResidualPlanePlan, pub(super) kind: ParsedResidualPlaneKind }
    pub(super) struct ParsedTransformUnit { pub(super) block: PositionedLumaCoeffBlock, pub(super) palette_color_map: Option<NonZeroU32> }
    pub(crate) struct LeafResidualFacts {
        pub(crate) block_ctx: BlockCtx, pub(crate) segment_lossless: Option<bool>, pub(crate) uv_mode: usize,
        pub(crate) luma_tx_type: LumaTransformTypeContext, pub(crate) luma_tx_part: Option<LumaTransformPartitionContext>,
        pub(crate) luma_palette_map: Option<NonZeroU32>,
    }
    struct ParseEnv<'a, 'b, 'c> {
        frame: FrameTileCtx, work_unit: &'a mut DecodeTileWorkUnit, symbols: &'a mut SymbolDecoder<'b>,
        coeff_ctx: &'a mut TileCoeffContextState, deblock: &'a mut DeblockRecorder<'c>,
        coeffs_arena: &'a mut Vec<i32>, units: &'a mut Vec<ParsedTransformUnit>, palette_maps: &'a mut Vec<u8>,
    }
}

pub_enums! {
    pub(super) enum ParsedResidualPlaneKind {
        Luma { coeffs: LumaCoeffBlock, palette_color_map: Option<NonZeroU32> },
        /// The U and V blocks of one chroma plan.
        ChromaPair([LumaCoeffBlock; 2]),
        /// Lossless units of a luma plan, or of a chroma plan with all U units before the V units.
        Lossless(Range<u32>),
        PartitionedLuma(Range<u32>),
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ResidualParseError {
    #[error(transparent)]
    Plan(#[from] ResidualPlanError),
    #[error(transparent)]
    Plane(#[from] GeneralIntraResidualError),
}

macro_rules! pe_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis const fn $n($($a)*) -> $t { $b } pe_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t { $b } pe_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident($($a:tt)*) => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n($($a)*) $b pe_fns! { $($r)* } };
}

impl Default for ResidualPlaneArena {
    fn default() -> Self {
        Self::new()
    }
}

impl ResidualPlaneArena {
    pe_fns! {
        pub(crate) const fn new() -> Self => Self { planes: Vec::new(), units: Vec::new(), palette_maps: Vec::new(), frame: FrameTileCtx::new(0, 0, BitDepth::Eight, ChromaFormatIdc::Yuv420) };
        pub(crate) fn clear(&mut self) => { self.planes.clear(); self.units.clear(); self.palette_maps.clear(); };
        #[expect(clippy::too_many_arguments)]
        pub(crate) fn parse(
            &mut self, leaf: &LeafResidualFacts, input: ResidualPlanInput, work_unit: &mut DecodeTileWorkUnit,
            symbols: &mut SymbolDecoder<'_>, coeff_ctx: &mut TileCoeffContextState,
            deblock: &mut DeblockRecorder<'_>, coeffs_arena: &mut Vec<i32>,
        ) -> Result<ParsedGeneralIntraResidual, ResidualParseError> => {
            let start = u32::try_from(self.planes.len()).map_err(|_| ResidualPlanError::InvalidGeometry)?;
            let Self { planes, units, palette_maps, frame } = self;
            let mut env = ParseEnv { frame: *frame, work_unit, symbols, coeff_ctx, deblock, coeffs_arena, units, palette_maps };
            input.for_each_plan(leaf.block_ctx, &mut |plane| -> Result<(), ResidualParseError> {
                let kind = if plane.plane_id == PlaneId::Y { plane.parse_luma(&mut env, leaf)? } else { plane.parse_chroma(&mut env, leaf)? };
                planes.push(ParsedResidualPlane { plane, kind });
                Ok(())
            })?;
            Ok(ParsedGeneralIntraResidual { start, count: u8::try_from(self.planes.len() - start as usize).map_err(|_| ResidualPlanError::InvalidGeometry)? })
        };
    }
}

impl ResidualReconstructionPlan {
    pe_fns! {
        pub(super) fn for_luma_transform_row(mut self, is_parent_row: bool) -> Self => {
            if !is_parent_row && let Self::Luma(RectLumaPlan::Directional { mrl: Some(mrl), .. }) = &mut self {
                mrl.above_mrl_index = mrl.mrl_index;
                mrl.is_sb_boundary = false;
            }
            self
        };
    }
}

impl ResidualPlanePlan {
    pub_getters! {
        "Overrides reconstructed transform type when fixed by the plan."
        fn apply_reconstruction_tx_type(&self, coeffs: &mut LumaCoeffBlock) => { if let Some(tx_type) = self.reconstruction_tx_type { coeffs.plane_tx_type = tx_type; } };
        "Returns the lossless sub-unit transform size when a plane splits into lossless units."
        fn lossless_transform_unit_tx_size(&self, segment_lossless: Option<bool>) -> Option<usize> => {
            let tx_size = usize::from(self.tx_size);
            if segment_lossless != Some(true) || (!self.fsc_mode && tx_size == TX_4X4) { return None; }
            if !self.fsc_mode { return Some(TX_4X4); }
            let (lw, lh) = tx_size_log2(tx_size).ok()?;
            (((1usize << lw) >> 2) < self.tx.width4() || ((1usize << lh) >> 2) < self.tx.height4()).then_some(tx_size)
        };
        "Returns whether a lossless transform unit origin lies inside the coded frame."
        fn lossless_unit_starts_in_frame(&self, frame: FrameTileCtx, x: usize, y: usize) -> bool => {
            let (sx, sy) = crate::tile::block_context::plane_subsampling(frame.chroma(), self.plane_id);
            x < ((frame.frame_mi_cols() * 4) >> sx) && y < ((frame.frame_mi_rows() * 4) >> sy)
        };
        "Builds a per-transform-unit residual plan derived from this plane plan."
        fn transform_unit_plan(&self, frame: FrameTileCtx, block: &PositionedLumaCoeffBlock) -> core::result::Result<ResidualPlanePlan, GeneralIntraResidualError> => {
            let tx = TxShape::from_tx_size(usize::from(block.tx_size)).ok_or(GeneralIntraResidualError::TransformPartitionGeometry { table: "Tx_Width_Log2", index: usize::from(block.tx_size) })?;
            let (w4, h4) = (tx.width4(), tx.height4());
            let (sx, sy) = crate::tile::block_context::plane_subsampling(frame.chroma(), self.plane_id);
            let rect = BlockRect::new((block.y as usize >> 2) << sy, (block.x as usize >> 2) << sx, w4 << sx, h4 << sy);
            Ok(ResidualPlanePlan {
                rect, tx_size: block.tx_size, x: block.x, y: block.y, tx, residual_width4: w4 as u16, residual_height4: h4 as u16,
                zero_corners: block.middle, tx_partitioned: true, reconstruction: self.reconstruction.for_luma_transform_row(block.y == self.y), ..*self
            })
        };
        "Returns whether the transform shape fills the residual block."
        const fn tx_fills_residual_block(&self) -> bool => self.tx.width4() == self.residual_width4 as usize && self.tx.height4() == self.residual_height4 as usize;
        "Marks this luma transform region as decoded in `block_decoded`."
        fn publish_luma_transform(&self, block_decoded: &mut TileBlockDecodedState) => {
            if self.plane_id == PlaneId::Y { block_decoded.set_luma_transform(self.x as usize, self.y as usize, self.tx.width4(), self.tx.height4()); }
        };
    }

    pe_fns! {
        /// The transform units of each plane of this plan: luma, or the U half and then the V half.
        pub(super) fn units_by_plane['a](&self, units: &'a [ParsedTransformUnit]) -> impl Iterator<Item = (PlaneId, &'a [ParsedTransformUnit])> => {
            let planes: &[PlaneId] = if self.plane_id == PlaneId::Y { &[PlaneId::Y] } else { &CHROMA_PLANES };
            planes.iter().copied().zip(units.chunks((units.len() / planes.len()).max(1)))
        };
        #[inline]
        fn coeff_block(&self, leaf: &LeafResidualFacts, plane: PlaneId) -> PlaneCoeffBlock => PlaneCoeffBlock {
            plane: plane.index(), tx_size: usize::from(self.tx_size), x: self.x as usize, y: self.y as usize,
            tx_fills_block: self.tx_fills_residual_block(), eob_u_nonzero: false, uv_mode: leaf.uv_mode, angle_delta_uv: 0,
            chroma_inter_tx_type: DCT_DCT, is_inter: false, fsc_mode: self.fsc_mode, txb_skip_fsc_mode: self.txb_skip_fsc_mode,
            cctx_allowed: false, luma_context: None, segment_lossless: leaf.segment_lossless,
        };
        fn parse_luma(&self, env: &mut ParseEnv<'_, '_, '_>, leaf: &LeafResidualFacts) -> core::result::Result<ParsedResidualPlaneKind, GeneralIntraResidualError> => {
            let coeff_block = PlaneCoeffBlock { luma_context: Some(leaf.luma_tx_type), ..self.coeff_block(leaf, PlaneId::Y) };
            let palette_color_map = leaf.luma_palette_map;
            if let Some(unit_tx_size) = self.lossless_transform_unit_tx_size(leaf.segment_lossless) {
                let start = env.units.len();
                self.parse_lossless_transform_units(env, unit_tx_size, &coeff_block, palette_color_map)?;
                return Ok(ParsedResidualPlaneKind::Lossless(unit_range(start, env.units.len())?));
            }
            if let Some(ctx) = leaf.luma_tx_part {
                let part = read_intra_luma_tx_partition(env.work_unit, env.symbols, ctx, self.fsc_mode)?;
                let max_tx = ctx.max_tx_size();
                if part != LumaTxPartition::None || max_tx != coeff_block.tx_size {
                    return self.parse_partitioned_luma(env, max_tx, part, &coeff_block, palette_color_map);
                }
            }
            let site = coeff_block_site(&coeff_block, env.coeff_ctx)?;
            let coeffs = decode_general_intra_plane_coeffs(env.work_unit, env.symbols, env.coeff_ctx, env.coeffs_arena, &coeff_block, &site)?;
            env.deblock.record_luma_unit(coeff_block.y / 4, coeff_block.x / 4, self.tx.width4(), self.tx.height4(), coeff_block.tx_size, coeffs.eob());
            Ok(ParsedResidualPlaneKind::Luma { coeffs, palette_color_map })
        };
        fn parse_chroma(&self, env: &mut ParseEnv<'_, '_, '_>, leaf: &LeafResidualFacts) -> core::result::Result<ParsedResidualPlaneKind, GeneralIntraResidualError> => {
            let mut block = PlaneCoeffBlock {
                angle_delta_uv: i32::from(inherited_chroma_angle_delta(leaf.uv_mode, leaf.luma_tx_type.y_mode(), leaf.luma_tx_type.angle_delta_y())),
                cctx_allowed: chroma_pair::cctx_allowed(env.frame, self.tx), ..self.coeff_block(leaf, PlaneId::U)
            };
            if let Some(unit_tx_size) = self.lossless_transform_unit_tx_size(leaf.segment_lossless) {
                let start = env.units.len();
                for plane_id in CHROMA_PLANES {
                    let first = env.units.len();
                    block.plane = plane_id.index();
                    ResidualPlanePlan { plane_id, ..*self }.parse_lossless_transform_units(env, unit_tx_size, &block, None)?;
                    block.eob_u_nonzero = env.units[first..].last().is_some_and(|unit| unit.block.coeffs.eob != 0);
                }
                return Ok(ParsedResidualPlaneKind::Lossless(unit_range(start, env.units.len())?));
            }
            let mut site = coeff_block_site(&block, env.coeff_ctx)?;
            let mut pair = [const { LumaCoeffBlock::empty(DCT_DCT, false) }; 2];
            for (coeffs, plane) in pair.iter_mut().zip(CHROMA_PLANES) {
                (block.plane, site.lines.plane) = (plane.index(), plane.index());
                *coeffs = decode_general_intra_plane_coeffs(env.work_unit, env.symbols, env.coeff_ctx, env.coeffs_arena, &block, &site)?;
                self.apply_reconstruction_tx_type(coeffs);
                block.eob_u_nonzero = coeffs.eob != 0;
            }
            env.deblock.record_chroma_unit(PlaneId::U, block.x, block.y, block.tx_size);
            Ok(ParsedResidualPlaneKind::ChromaPair(pair))
        };
        #[inline(never)]
        fn parse_lossless_transform_units(&self, env: &mut ParseEnv<'_, '_, '_>, unit_tx_size: usize, coeff_block: &PlaneCoeffBlock, palette_color_map: Option<NonZeroU32>) -> core::result::Result<(), GeneralIntraResidualError> => {
            let (lw, lh) = tx_size_log2(unit_tx_size)?;
            let (uw4, uh4) = ((1usize << lw) >> 2, (1usize << lh) >> 2);
            for y4 in (0..self.tx.height4()).step_by(uh4) {
                for x4 in (0..self.tx.width4()).step_by(uw4) {
                    let (x, y) = (self.x as usize + x4 * 4, self.y as usize + y4 * 4);
                    if !self.lossless_unit_starts_in_frame(env.frame, x, y) { continue; }
                    let block = PlaneCoeffBlock { tx_size: unit_tx_size, x, y, tx_fills_block: false, ..*coeff_block };
                    let site = coeff_block_site(&block, env.coeff_ctx)?;
                    let mut coeffs = decode_general_intra_plane_coeffs(env.work_unit, env.symbols, env.coeff_ctx, env.coeffs_arena, &block, &site)?;
                    self.apply_reconstruction_tx_type(&mut coeffs);
                    let block = PositionedLumaCoeffBlock::new(x, y, unit_tx_size, false, coeffs)?;
                    let unit = self.transform_unit_plan(env.frame, &block)?;
                    let unit_pal = self.palette_color_map_for_unit(env.palette_maps, palette_color_map, &block)?;
                    record_plane_unit_deblock(env.deblock, unit.plane_id, (x, y), (uw4, uh4), unit_tx_size, block.coeffs.eob());
                    env.units.push(ParsedTransformUnit { block, palette_color_map: unit_pal });
                }
            }
            Ok(())
        };
        #[inline(never)]
        fn parse_partitioned_luma(&self, env: &mut ParseEnv<'_, '_, '_>, max_tx_size: usize, partition: LumaTxPartition, coeff_block: &PlaneCoeffBlock, palette_color_map: Option<NonZeroU32>) -> core::result::Result<ParsedResidualPlaneKind, GeneralIntraResidualError> => {
            let records = luma_transform_records_for_partition(coeff_block.x, coeff_block.y, max_tx_size, partition)?;
            let ((count, start), (fw, fh)) = ((records.len(), env.units.len()), (env.frame.frame_mi_cols().saturating_mul(4), env.frame.frame_mi_rows().saturating_mul(4)));
            for rec in records {
                if !luma_transform_record_starts_in_frame(&rec, fw, fh) { continue; }
                let block = PlaneCoeffBlock {
                    tx_size: rec.tx_size, x: rec.x, y: rec.y,
                    tx_fills_block: luma_partition_record_fills_block(coeff_block.tx_fills_block, count, rec, coeff_block.x, coeff_block.y),
                    txb_skip_fsc_mode: self.fsc_mode, ..*coeff_block
                };
                let site = coeff_block_site(&block, env.coeff_ctx)?;
                let coeffs = decode_general_intra_plane_coeffs(env.work_unit, env.symbols, env.coeff_ctx, env.coeffs_arena, &block, &site)?;
                let block = PositionedLumaCoeffBlock::new(rec.x, rec.y, rec.tx_size, rec.middle, coeffs)?;
                self.retain_luma_unit(block, palette_color_map, env.deblock, env.units, env.palette_maps)?;
            }
            Ok(ParsedResidualPlaneKind::PartitionedLuma(unit_range(start, env.units.len())?))
        };
        pub(super) fn retain_luma_unit(&self, block: PositionedLumaCoeffBlock, palette_color_map: Option<NonZeroU32>, deblock: &mut DeblockRecorder<'_>, units: &mut Vec<ParsedTransformUnit>, palette_maps: &mut Vec<u8>) -> core::result::Result<(), GeneralIntraResidualError> => {
            let unit_pal = self.palette_color_map_for_unit(palette_maps, palette_color_map, &block)?;
            let (lw, lh) = tx_size_log2(usize::from(block.tx_size))?;
            record_plane_unit_deblock(deblock, PlaneId::Y, (block.x as usize, block.y as usize), (((1usize << lw) >> 2).max(1), ((1usize << lh) >> 2).max(1)), usize::from(block.tx_size), block.coeffs.eob());
            units.push(ParsedTransformUnit { block, palette_color_map: unit_pal });
            Ok(())
        };
    }
}

impl ParsedGeneralIntraResidual {
    pe_fns! {
        fn range(&self) -> Range<usize> => { let s = self.start as usize; s..s + usize::from(self.count) };
        #[cfg(feature = "block-evidence")]
        pub(crate) fn visit_transform_units(&self, arena: &ResidualPlaneArena, mut visit: impl FnMut(DecodedTransformUnit<'_>)) => {
            for ParsedResidualPlane { plane, kind } in &arena.planes[self.range()] {
                let mut block = |plane_id, coeffs, cctx_u| visit(DecodedTransformUnit { plane: plane_id, x: plane.x as usize, y: plane.y as usize, tx_size: plane.tx_size, coeffs, cctx_u });
                match kind {
                    ParsedResidualPlaneKind::Luma { coeffs, .. } => block(PlaneId::Y, coeffs, None),
                    ParsedResidualPlaneKind::ChromaPair([u, v]) => { block(PlaneId::U, u, Some(u)); block(PlaneId::V, v, Some(u)); }
                    ParsedResidualPlaneKind::Lossless(units) | ParsedResidualPlaneKind::PartitionedLuma(units) => {
                        for (plane_id, units) in plane.units_by_plane(&arena.units[units.start as usize..units.end as usize]) {
                            for unit in units {
                                visit(DecodedTransformUnit { plane: plane_id, x: unit.block.x as usize, y: unit.block.y as usize, tx_size: unit.block.tx_size, coeffs: &unit.block.coeffs, cctx_u: None });
                            }
                        }
                    }
                }
            }
        };
        #[expect(clippy::too_many_arguments)]
        pub(crate) fn reconstruct[T: ReconSample](
            &self, backend: splot_core::simd::SimdBackend, arena: &mut ResidualPlaneArena, coeffs_arena: &[i32],
            scratch: &mut crate::pipeline::general_intra::GeneralIntraReconScratch<T>,
            workspace: &mut CurrentFrameWorkspace<T>, block_decoded: &mut TileBlockDecodedState,
            qindex: u32, intra_edge: crate::prediction::intra_edge::IntraEdgeCtx, luma_context: LumaTransformTypeContext,
        ) -> core::result::Result<(), GeneralIntraResidualError> => {
            let ResidualPlaneArena { planes, units, palette_maps, frame } = arena;
            let planes = planes.get(self.range()).unwrap_or_default();
            let mut ctx = ReconStep { backend, frame: *frame, scratch, workspace, qindex, intra_edge, luma_context };
            let mut deferred = false;
            for after_luma in [false, true] {
                for plane in planes {
                    if plane.plane.defer_reconstruction != after_luma { deferred = true; continue; }
                    plane.reconstruct(&mut ctx, block_decoded, coeffs_arena, units, palette_maps)?;
                }
                if !deferred { break; }
            }
            Ok(())
        };
    }
}

impl ParsedResidualPlane {
    pe_fns! {
        pub(super) fn reconstruct[T: ReconSample](&self, ctx: &mut ReconStep<'_, T>, block_decoded: &mut TileBlockDecodedState, coeffs_arena: &[i32], arena: &[ParsedTransformUnit], palette_maps: &[u8]) -> core::result::Result<(), GeneralIntraResidualError> => {
            let Self { plane, kind } = self;
            match kind {
                ParsedResidualPlaneKind::Luma { coeffs, palette_color_map } => {
                    let pal = plane.palette_color_map(palette_maps, *palette_color_map)?;
                    plane.reconstruct(ctx, block_decoded, &[(PlaneId::Y, CoeffBlock::new(coeffs, coeffs_arena)?)], pal)?;
                    plane.publish_luma_transform(block_decoded);
                    Ok(())
                }
                ParsedResidualPlaneKind::ChromaPair([u, v]) =>
                    chroma_pair::reconstruct_chroma_pair(ctx, block_decoded, plane, [CoeffBlock::new(u, coeffs_arena)?, CoeffBlock::new(v, coeffs_arena)?]),
                ParsedResidualPlaneKind::Lossless(u) | ParsedResidualPlaneKind::PartitionedLuma(u) => {
                    let Some(units) = arena.get(u.start as usize..u.end as usize) else {
                        return Err(GeneralIntraResidualError::InvalidReconstructionState { context: "residual transform unit range" });
                    };
                    let sb_mask = block_decoded.sb_size4().saturating_sub(1);
                    for (plane_id, units) in plane.units_by_plane(units) {
                        for unit in units {
                            let plan = ResidualPlanePlan { plane_id, ..plane.transform_unit_plan(ctx.frame, &unit.block)? };
                            let pal = plan.palette_color_map(palette_maps, unit.palette_color_map)?;
                            plan.reconstruct(ctx, block_decoded, &[(plane_id, CoeffBlock::new(&unit.block.coeffs, coeffs_arena)?)], pal)?;
                            block_decoded.set_block(plane_id.index(), plan.rect.row4() & sb_mask, plan.rect.col4() & sb_mask, plan.tx.width4(), plan.tx.height4());
                        }
                    }
                    Ok(())
                }
            }
        };
    }
}

pe_fns! {
    fn record_plane_unit_deblock(deblock: &mut DeblockRecorder<'_>, plane_id: PlaneId, (x, y): (usize, usize), (w4, h4): (usize, usize), tx_size: usize, eob: usize) => {
        if plane_id == PlaneId::Y { deblock.record_luma_unit(y / 4, x / 4, w4, h4, tx_size, eob); } else { deblock.record_chroma_unit(plane_id, x, y, tx_size); }
    };
    fn unit_range(start: usize, end: usize) -> Result<Range<u32>, GeneralIntraResidualError> => {
        let idx = |i| u32::try_from(i).map_err(|_| GeneralIntraResidualError::InvalidReconstructionState { context: "residual transform unit range" });
        Ok(idx(start)?..idx(end)?)
    };
    pub(crate) fn tx_size_log2(tx_size: usize) -> core::result::Result<(u32, u32), GeneralIntraResidualError> => {
        TxShape::from_tx_size(tx_size).map(|s| (s.width_log2(), s.height_log2())).ok_or(GeneralIntraResidualError::TransformPartitionGeometry { table: "Tx_Width_Log2", index: tx_size })
    };
}
