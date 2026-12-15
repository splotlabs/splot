// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::{CurrentFrameWorkspace, IntraPredictionScratch, PlaneId, ReconSample};

use super::*;
use crate::DecodeHeaderStateError as Hse;
use crate::bitstream::tile_payload::{
    self as tp, BlockSize, BlockSymbolTraceReadError as BstErr, CoeffParseErrorClass,
    GeneralIntraBlockModes, GeneralIntraChromaBlockMode, GeneralIntraChromaModeContext,
    GeneralIntraChromaToolConfig, GeneralIntraLeafMode, IntraYMode, IntraYModeClass,
    LumaTransformPartitionContext, LumaTransformTypeContext, TileCoeffStateError,
    TransformToolResidualPolicy, classify_coeff_parse_error, read_lossless_luma_tx_size,
};
#[cfg(feature = "block-evidence")]
use crate::block_evidence::{
    BlockChromaPrediction, BlockIntraEvidence, BlockIntraPrediction, BlockLumaPrediction,
};
use crate::filters::{deblock, wienerns_lr};
use crate::prediction::intra_edge::IntraEdgeCtx;
use crate::residual::pipeline::{
    DeblockRecorder, LumaMrlPlan, ParsedGeneralIntraResidual, RectChromaPlan, RectLumaPlan,
    ResidualParseError, ResidualPlanError, ResidualPlanInput, ResidualPlaneArena,
};
use crate::tile::block_context::{BlockCtx, BlockRect, FrameTileCtx, TxShape, plane_subsampling};

const MI_SIZE: usize = 4;
const ANGLE_STEP: i32 = 3;
pub(crate) const MRL_INDEX_TO_DELTA: [i32; 4] = [0, 1, -1, 0];
const WAIP_WH_RATIO_THRESHOLDS: [(usize, i32); 4] = [(2, 61), (4, 73), (8, 82), (16, 86)];
const MAX_INTRA_BLOCK_SAMPLES: usize = 128 * 128;
const MAX_INTRA_EDGE_SAMPLES: usize = 128 + 32;

gen_structs! {
    /// Reusable scratch buffers for general intra block reconstruction.
    pub struct GeneralIntraReconScratch[T: ReconSample] {
        intra_prediction: IntraPredictionScratch<T>, pub(crate) cfl_luma_ac: Vec<i16>,
        pub(crate) cfl_prediction: Vec<T>, pub(crate) mhccp_chroma: [Vec<u16>; 2],
        pub(crate) residual: Box<tp::ResidualScratch>,
    }
}

impl<T: ReconSample> Default for GeneralIntraReconScratch<T> {
    def_fns! {
        fn default() -> Self => Self {
            intra_prediction: IntraPredictionScratch::with_capacity(MAX_INTRA_BLOCK_SAMPLES),
            cfl_luma_ac: Vec::with_capacity(MAX_INTRA_BLOCK_SAMPLES),
            cfl_prediction: Vec::with_capacity(MAX_INTRA_BLOCK_SAMPLES),
            mhccp_chroma: core::array::from_fn(|_| Vec::with_capacity(MAX_INTRA_EDGE_SAMPLES)),
            residual: tp::ResidualScratch::boxed(),
        };
    }
}

pub_structs! {
    pub(crate) struct GeneralIntraReconCommand {
        residual: ParsedGeneralIntraResidual, qindex: u32, intra_edge: IntraEdgeCtx,
        luma_transform_type_context: LumaTransformTypeContext, segment_id: u8,
    }
    #[derive(Clone, Copy)]
    pub(crate) struct GeneralIntraFrameTools {
        chroma_tools: GeneralIntraChromaToolConfig, frame_is_intra: bool, enable_ibp: bool,
        enable_intra_edge_filter: bool, cfl_ds_filter_index: u8, sb_mib: usize, tx_mode: Option<TxMode>,
    }
    pub(crate) struct GeneralIntraLeafParse<'a, 'p> {
        pub(crate) work_unit: &'a mut tp::DecodeTileWorkUnit, pub(crate) symbols: &'a mut SymbolDecoder<'p>,
        pub(crate) coeff_ctx: &'a mut tp::TileCoeffContextState,
        pub(crate) filter_record_needs: wienerns_lr::FilterRecordNeeds,
        pub(crate) deblock_blocks: &'a mut Vec<deblock::DeblockBlock>,
        pub(crate) chroma_deblock_blocks: &'a mut deblock::ChromaDeblockRecords,
        pub(crate) tx_skip_records: &'a mut Vec<wienerns_lr::WienerNsLrTxSkipTransformRecord>,
        pub(crate) arena: &'a mut ResidualPlaneArena, pub(crate) coeffs_arena: &'a mut Vec<i32>,
        pub(crate) qindex: u32, pub(crate) segment_id: u8, pub(crate) luma_use_tcq: bool,
        pub(crate) policy: TransformToolResidualPolicy, pub(crate) tile_offset: ByteOffset,
    }
    struct LeafResidualFacts<'a> {
        block_ctx: &'a BlockCtx, intra_edge: IntraEdgeCtx, lossless: bool, uv_mode: usize,
        luma_tx_type: LumaTransformTypeContext, luma_tx_part: Option<LumaTransformPartitionContext>,
        luma_palette_map: Option<core::num::NonZeroU32>,
    }
}

impl GeneralIntraReconCommand {
    def_fns! {
        #[cfg(feature = "block-evidence")] pub(crate) const fn segment_id(&self) -> u8 => self.segment_id;
        #[cfg(feature = "block-evidence")] pub(crate) const fn qindex(&self) -> u32 => self.qindex;

        #[expect(clippy::too_many_arguments)]
        pub(crate) fn reconstruct[T: ReconSample](&self, be: splot_core::simd::SimdBackend, arena: &mut ResidualPlaneArena, coeffs_arena: &[i32], scratch: &mut GeneralIntraReconScratch<T>, ws: &mut CurrentFrameWorkspace<T>, block_decoded: &mut tp::TileBlockDecodedState, using_qmatrix: bool, tile_offset: ByteOffset) -> Result<()> => {
            let _qm_seg = if !using_qmatrix {
                None
            } else if scratch.residual.quantizer_cache_active() {
                scratch.residual.set_segment_id(usize::from(self.segment_id));
                None
            } else {
                Some(tp::FrameQmSegmentScope::install(usize::from(self.segment_id)))
            };
            self.residual.reconstruct(be, arena, coeffs_arena, scratch, ws, block_decoded, self.qindex, self.intra_edge, self.luma_transform_type_context)
                .map_err(|err| general_intra_residual_error(err, tile_offset))
        };

        #[cfg(feature = "block-evidence")]
        pub(crate) fn record_transforms(&self, arena: &ResidualPlaneArena, evidence: crate::block_evidence::BlockEvidenceTile<'_>, frontier: &tp::DecodeBlockFrontier, ctx: &crate::block_evidence::TransformCoefficientContext<'_>) => {
            self.residual.visit_transform_units(arena, |unit| evidence.record_transform(frontier, &unit, ctx));
        };
    }
}

impl GeneralIntraFrameTools {
    def_fns! {
        pub(crate) fn new(seq: &SequenceHeader, core: &FrameHeaderCore) -> Self => {
            let frame_is_intra = core.frame_is_intra == Some(true);
            let intra = seq.intra.as_ref();
            Self {
                chroma_tools: general_intra_chroma_tools(seq, core), frame_is_intra,
                enable_ibp: intra.is_some_and(|cfg| cfg.enable_ibp),
                enable_intra_edge_filter: intra.is_some_and(|cfg| cfg.enable_intra_edge_filter),
                cfl_ds_filter_index: sequence_cfl_ds_filter_index(seq),
                sb_mib: seq.partition.as_ref().map_or(16, |part| crate::tile::frame_superblock_h4(part.seq_sb_size(), frame_is_intra)),
                tx_mode: core.intra_tail.as_ref().map(|t| t.tx_mode).or_else(|| core.inter_tail.as_ref().map(|t| t.tx_mode)),
            }
        };
    }
}

def_fns! {
    pub(crate) fn swap_general_intra_scratch[T: ReconSample](scratch: &mut GeneralIntraReconScratch<T>, ws: &mut CurrentFrameWorkspace<T>) => {
        ws.swap_intra_prediction_scratch(&mut scratch.intra_prediction);
    };

    /// Derive general intra chroma tool configuration from sequence and frame headers.
    pub fn general_intra_chroma_tools(seq: &SequenceHeader, core: &FrameHeaderCore) -> GeneralIntraChromaToolConfig => {
        let (sub_x, sub_y) = plane_subsampling(seq.general.chroma_format_idc, PlaneId::U);
        seq.intra.as_ref().map_or(GeneralIntraChromaToolConfig::disabled(), |intra| {
            GeneralIntraChromaToolConfig::new(intra.enable_cfl_intra, intra.enable_mhccp)
                .with_enable_mrls(intra.enable_mrls).with_enable_dip(intra.enable_dip)
        })
        .with_chroma_subsampling(sub_x, sub_y)
        .with_enable_idtx_intra(seq.transform_quant_entropy.is_some_and(|tq| tq.enable_idtx_intra))
        .with_allow_screen_content_tools(effective_allow_screen_content_tools(core))
    };

    /// Return the sequence CfL downsampling filter index (0 when absent).
    pub fn sequence_cfl_ds_filter_index(seq: &SequenceHeader) -> u8 =>
        seq.intra.as_ref().map_or(0, |intra| intra.cfl_ds_filter_index);

    #[inline(never)]
    pub(crate) fn decode_one_general_intra_block(
        leaf: &mut GeneralIntraLeafParse<'_, '_>,
        frontier: &tp::DecodeBlockFrontier,
        tools: &GeneralIntraFrameTools,
        neighbours: tp::LeafNeighbours<'_>,
        #[cfg(feature = "block-evidence")] evidence: Option<&BlockIntraEvidence<'_>>,
    ) -> Result<(GeneralIntraLeafMode, GeneralIntraReconCommand)> => {
        let edges = neighbours.edges;
        let (block_ctx, chroma_geom) = general_intra_block_ctx(frontier, leaf.arena.frame);
        let (n4w, n4h) = (block_ctx.block().width4(), block_ctx.block().height4());
        let intra_nb = edges.intra_neighbours(frontier.r, frontier.c, n4w, n4h);
        let (above_smooth, left_smooth) = intra_nb.smoothness();
        let chroma_ref = frontier.chroma_ref_geometry();
        let uv_edges = edges.uv_edges(chroma_ref.row(), chroma_ref.col());
        let (chroma_above_smooth, chroma_left_smooth) = uv_edges.smoothness();
        let intra_edge = IntraEdgeCtx {
            enable_ibp: tools.enable_ibp, enable_intra_edge_filter: tools.enable_intra_edge_filter,
            above_smooth, left_smooth, chroma_above_smooth, chroma_left_smooth,
        };
        let lossless = leaf.work_unit.coeff_frame_facts().lossless_for_segment(usize::from(leaf.segment_id)).unwrap_or(false);
        let chroma_tools = tools.chroma_tools.with_lossless(lossless);
        let off = leaf.tile_offset;

        if let tp::DecodeBlockPart::ChromaPart { y_mode, angle_delta_y } = frontier.part() {
            let chroma = tp::decode_general_intra_chroma_block_mode(
                leaf.work_unit, leaf.symbols, chroma_tools,
                GeneralIntraChromaModeContext::sdp_chroma_part(frontier.cfl_allowed_in_sdp(), uv_edges.cfl_ctx()),
                y_mode, frontier.b_size, n4w, n4h,
            ).map_err(|err| general_intra_block_mode_error(err, off))?;
            let chroma_plan = chroma_plan_for_parts(chroma, y_mode, angle_delta_y, tools.cfl_ds_filter_index, tools.sb_mib);
            let lossless_luma_fsc = lossless && neighbours.collocated.uses_fsc_at(frontier.r, frontier.c);
            let cmd = parse_general_intra_residual_plan(
                leaf,
                ResidualPlanInput::Chroma { chroma_plan, lossless_luma_fsc },
                &LeafResidualFacts {
                    block_ctx: &block_ctx, intra_edge, lossless, uv_mode: chroma.coeff_uv_mode(),
                    luma_tx_type: LumaTransformTypeContext::new(y_mode, angle_delta_y),
                    luma_tx_part: None, luma_palette_map: None,
                },
            )?;
            #[cfg(feature = "block-evidence")]
            if let Some(ev) = evidence {
                ev.record(BlockIntraPrediction { luma: None, chroma: Some(BlockChromaPrediction::from_plan(chroma_plan, chroma.coeff_uv_mode() == y_mode.value())) }, cmd.segment_id(), cmd.qindex());
            }
            return Ok((GeneralIntraLeafMode::chroma(chroma.uv_bits()), cmd));
        }

        let modes = tp::decode_general_intra_block_modes_with_fsc_context(
            leaf.work_unit, leaf.symbols, chroma_tools, edges, intra_nb,
            tools.frame_is_intra || !frontier.is_mixed_region(), uv_edges.cfl_ctx(),
            frontier.b_size, frontier.r, frontier.c, n4w, n4h,
            (!frontier.is_luma_part()).then_some(chroma_geom).flatten(),
            u32::from(block_ctx.frame().bit_depth().bits()),
        ).map_err(|err| general_intra_block_mode_error(err, off))?;
        let luma_palette_map = modes.palette_y().map(|pal| leaf.arena.read_palette_color_map(block_ctx.block(), pal, leaf.work_unit, leaf.symbols).map_err(|err| general_intra_residual_error(err, off))).transpose()?;
        let luma_lossless_tx_size = (lossless && modes.uses_active_fsc()).then(|| read_lossless_luma_tx_size(leaf.work_unit, leaf.symbols, frontier.b_size, true, true).map_err(|err| general_intra_block_mode_error(err, off))).transpose()?;
        let luma_plan = rect_luma_plan(&modes, &block_ctx, leaf.luma_use_tcq, tools.sb_mib)?;
        let chroma_plan = rect_chroma_plan(&modes, tools.cfl_ds_filter_index, tools.sb_mib);
        let cmd = parse_general_intra_residual_plan(
            leaf,
            ResidualPlanInput::Rect { luma_plan, chroma_plan, luma_fsc_mode: modes.uses_active_fsc(), luma_lossless_tx_size, lossless },
            &LeafResidualFacts {
                block_ctx: &block_ctx, intra_edge, lossless, uv_mode: modes.coeff_uv_mode(),
                luma_tx_type: luma_transform_type_context(&modes),
                luma_tx_part: luma_tx_partition_context(tools.tx_mode, frontier.b_size, lossless),
                luma_palette_map,
            },
        )?;
        #[cfg(feature = "block-evidence")]
        if let Some(ev) = evidence {
            ev.record(BlockIntraPrediction { luma: Some(BlockLumaPrediction::from_plan(luma_plan, &modes)), chroma: chroma_plan.map(|plan| BlockChromaPrediction::from_plan(plan, modes.coeff_uv_mode() == modes.y_mode.value())) }, cmd.segment_id(), cmd.qindex());
        }
        let leaf_mode = GeneralIntraLeafMode::luma(modes.intra_joint_mode, modes.y_mode, modes.angle_delta_y, modes.fsc_mode, modes.mrl)
            .with_palette_y(modes.palette_y()).with_use_dip(modes.use_dip).with_uv(modes.uv_bits());
        Ok((leaf_mode, cmd))
    };

    /// The block context of `frontier` and, with chroma, its chroma 4x4 extent.
    #[inline]
    pub fn general_intra_block_ctx(frontier: &tp::DecodeBlockFrontier, frame: FrameTileCtx) -> (BlockCtx, Option<(usize, usize)>) => {
        let shape = TxShape::from_av2_block_size(frontier.b_size);
        let ctx = BlockCtx::from_frame(BlockRect::new(frontier.r, frontier.c, shape.width4(), shape.height4()), shape, frame);
        if !frontier.has_chroma { return (ctx, None); }
        let cref = frontier.chroma_ref_geometry();
        let cshape = TxShape::from_av2_block_size(cref.size());
        let (cw, ch) = (cshape.width4(), cshape.height4());
        (ctx.with_chroma_ref(BlockRect::new(cref.row(), cref.col(), cw, ch), cshape), Some((cw, ch)))
    };

    /// Build the luma transform-type context for a parsed general intra block.
    pub fn luma_transform_type_context(modes: &GeneralIntraBlockModes) -> LumaTransformTypeContext =>
        LumaTransformTypeContext::with_mrl_indices(modes.y_mode, modes.angle_delta_y, modes.mrl.index() as u8, modes.luma_dpcm_direction());

    /// Build the luma transform-partition context when `TxMode::Select` is active on a lossy block.
    pub fn luma_tx_partition_context(tx_mode: Option<TxMode>, block_size: BlockSize, lossless: bool) -> Option<LumaTransformPartitionContext> =>
        (tx_mode == Some(TxMode::Select) && !lossless).then(|| LumaTransformPartitionContext::new(block_size));

    /// Derive the rectangular luma prediction plan from parsed intra modes.
    #[inline]
    pub fn rect_luma_plan(modes: &GeneralIntraBlockModes, block_ctx: &BlockCtx, use_tcq: bool, sb_mib: usize) -> core::result::Result<RectLumaPlan, Hse> => {
        let inv = || Hse::InvalidGeneralIntraModeState;
        if let Some(palette) = modes.palette_y() { return Ok(RectLumaPlan::Palette { palette, use_tcq }); }
        if modes.uses_active_dip() { return Ok(RectLumaPlan::Dip { mode: modes.dip_mode, transpose: modes.dip_transpose != 0, use_tcq }); }
        let nominal = match modes.y_mode.class() {
            IntraYModeClass::Dc if !modes.uses_active_mrl() => return Ok(RectLumaPlan::Dc { use_tcq }),
            IntraYModeClass::Paeth if !modes.uses_active_mrl() => return Ok(RectLumaPlan::Paeth { use_tcq }),
            IntraYModeClass::Smooth(mode) if !modes.uses_active_mrl() => return Ok(RectLumaPlan::Smooth { mode, use_tcq }),
            IntraYModeClass::Directional { base_angle } => base_angle,
            _ => return Err(inv()),
        };
        let blk = block_ctx.block();
        let (wid, hgt) = (blk.width4().checked_mul(MI_SIZE).ok_or_else(inv)?, blk.height4().checked_mul(MI_SIZE).ok_or_else(inv)?);
        let (mrl_delta, mrl) = if modes.uses_active_mrl() {
            let mrl_index = u8::try_from(modes.mrl.index()).map_err(|_| inv())?;
            let is_sb_boundary = sb_mib != 0 && blk.row4().is_multiple_of(sb_mib);
            (MRL_INDEX_TO_DELTA[usize::from(mrl_index)], Some(LumaMrlPlan {
                mrl_index, above_mrl_index: if is_sb_boundary { 0 } else { mrl_index }, is_sb_boundary,
                secondary_mrl: modes.mrl.is_secondary() && !(wid == MI_SIZE && hgt == MI_SIZE),
            }))
        } else { (0, None) };
        let angle = i32::from(nominal).checked_add(i32::from(modes.angle_delta_y) * ANGLE_STEP + mrl_delta).ok_or_else(inv)?;
        let p_angle = u16::try_from(wide_angle_mapped_p_angle(wid, hgt, angle)).ok().filter(|&val| (1..=269).contains(&val)).ok_or_else(inv)?;
        Ok(RectLumaPlan::Directional { p_angle, mrl, use_tcq })
    };

    /// Derive the rectangular chroma prediction plan from parsed intra modes.
    pub fn rect_chroma_plan(modes: &GeneralIntraBlockModes, cfl_ds_filter_index: u8, sb_mib: usize) -> Option<RectChromaPlan> =>
        modes.chroma().map(|ch| chroma_plan_for_parts(ch, modes.y_mode, modes.angle_delta_y, cfl_ds_filter_index, sb_mib));

    /// Inherit the luma angle delta when chroma copies the luma directional mode.
    pub const fn inherited_chroma_angle_delta(uv_mode: usize, y_mode: IntraYMode, angle_delta_y: i8) -> i8 =>
        if uv_mode == y_mode.value() { angle_delta_y } else { 0 };

    fn chroma_plan_for_parts(chroma: GeneralIntraChromaBlockMode, y_mode: IntraYMode, angle_delta_y: i8, cfl_ds_filter_index: u8, sb_mib: usize) -> RectChromaPlan => match chroma {
        GeneralIntraChromaBlockMode::Prediction { mode, coeff_uv_mode, dpcm } if mode.directional_base_angle().is_some() =>
            RectChromaPlan::Directional { mode, angle_delta_uv: inherited_chroma_angle_delta(usize::from(coeff_uv_mode), y_mode, angle_delta_y), dpcm },
        GeneralIntraChromaBlockMode::Prediction { mode, dpcm, .. } => RectChromaPlan::Mode(mode, dpcm),
        GeneralIntraChromaBlockMode::Cfl(params) => RectChromaPlan::Cfl { params, cfl_ds_filter_index, sb_mib },
    };

    pub(crate) fn wide_angle_mapped_p_angle(wid: usize, hgt: usize, p_angle: i32) -> i32 =>
        if WAIP_WH_RATIO_THRESHOLDS.iter().any(|&(sc, th)| hgt == wid.saturating_mul(sc) && p_angle < th) { 180 + p_angle }
        else if WAIP_WH_RATIO_THRESHOLDS.iter().any(|&(sc, th)| wid == hgt.saturating_mul(sc) && p_angle > 270 - th) { p_angle - 180 }
        else { p_angle };

    fn parse_general_intra_residual_plan(leaf: &mut GeneralIntraLeafParse<'_, '_>, plan: ResidualPlanInput, facts: &LeafResidualFacts<'_>) -> Result<GeneralIntraReconCommand> => {
        let blk = facts.block_ctx.block();
        let mut deblock = DeblockRecorder {
            needs: leaf.filter_record_needs, blocks: leaf.deblock_blocks, chroma_blocks: leaf.chroma_deblock_blocks,
            tx_skip_records: leaf.tx_skip_records, block_r: blk.row4(), block_c: blk.col4(),
            chroma_subsampling: plane_subsampling(facts.block_ctx.chroma(), PlaneId::U),
            qindex: leaf.qindex as u16, lossless: facts.lossless,
        };
        let segment_lossless = leaf.work_unit.coeff_frame_facts().lossless_for_segment(usize::from(leaf.segment_id));
        let residual = leaf.arena.parse(
            *facts.block_ctx, plan, leaf.work_unit, leaf.symbols, leaf.coeff_ctx,
            facts.uv_mode, facts.luma_tx_type, facts.luma_tx_part, facts.luma_palette_map,
            leaf.policy, segment_lossless, &mut deblock, leaf.coeffs_arena,
        ).map_err(|err| match err {
            ResidualParseError::Plan(err) => general_intra_residual_plan_error(err),
            ResidualParseError::Plane(err) => general_intra_residual_error(err, leaf.tile_offset),
        })?;
        Ok(GeneralIntraReconCommand { residual, qindex: leaf.qindex, intra_edge: facts.intra_edge, luma_transform_type_context: facts.luma_tx_type, segment_id: leaf.segment_id })
    };

    fn ws_alloc_err(plane: PlaneId, context: &'static str) -> DecodeError =>
        splot_recon::ReconError::WorkspaceAllocationFailed { plane, context }.into();
    fn is_entropy_state_err(err: &splot_core::Error) -> bool =>
        matches!(err, splot_core::Error::InvalidSymbolCdf { .. } | splot_core::Error::InvalidSymbolDecoderState { .. });
    fn general_intra_residual_plan_error(err: ResidualPlanError) -> DecodeError => match err {
        ResidualPlanError::InvalidGeometry => Hse::InvalidBlockGeometry.into(),
        ResidualPlanError::Allocation { plane } => ws_alloc_err(plane, "general-intra residual plan"),
    };

    fn general_intra_residual_error(err: GeneralIntraResidualError, off: ByteOffset) -> DecodeError => {
        use GeneralIntraResidualError as E;
        match err {
            E::CoeffSpanOutOfRange => Hse::InvalidInterResidualReconstruction.into(),
            err @ (E::NonZeroStart { .. } | E::StagedNonZeroPass { .. } | E::StagedFscPass { .. }) => general_intra_coeff_error(&err, off, GENERAL_INTRA_RESIDUAL_SPEC_SECTION),
            err @ E::TransformTypeRead { .. } => general_intra_coeff_error(&err, off, "5.20.8.2"),
            err @ (E::TransformPartitionRead { .. } | E::TransformPartitionGeometry { .. }) => general_intra_coeff_error(&err, off, "5.20.6.3"),
            E::InvalidTransformPartitionDimensions { .. } => malformed_tile_payload(off, "6.19.6.3", err),
            E::CoeffContextState { source: TileCoeffStateError::Allocation(_) } => ws_alloc_err(PlaneId::Y, "general-intra coefficient context state"),
            E::CoeffContextState { .. } => Hse::InvalidGeneralIntraCoefficientContextState.into(),
            ref err @ E::PaletteSymbolRead { source: BstErr::Symbol(ref src) } if !is_entropy_state_err(src) => malformed_tile_payload(off, "5.20.8.4", err),
            E::PaletteLiteral { source: splot_core::Error::UnexpectedEof { .. }, .. } => malformed_tile_payload(off, "5.20.8.4", err),
            E::PaletteSymbolRead { .. } | E::PaletteLiteral { .. } => Hse::InvalidGeneralIntraPaletteEntropyState.into(),
            E::PaletteInvalidIdentityRow => malformed_tile_payload(off, "6.19.8.3", err),
            E::PaletteColorIndex { .. } => Hse::InvalidGeneralIntraPaletteColorState.into(),
            E::Reconstruct { source: err @ splot_recon::ReconError::WorkspaceAllocationFailed { .. } } => err.into(),
            E::InvalidReconstructionState { .. } | E::QuantLength { .. } | E::PredictionLength { .. } | E::Reconstruct { .. } => Hse::InvalidGeneralIntraReconstructionState.into(),
            E::InvalidDirectionalEdgeState => Hse::InvalidGeneralIntraDirectionalEdgeState.into(),
        }
    };

    fn general_intra_coeff_error(err: &(dyn std::error::Error + 'static), off: ByteOffset, spec: &'static str) -> DecodeError => match classify_coeff_parse_error(err, spec) {
        CoeffParseErrorClass::Allocation => ws_alloc_err(PlaneId::Y, "general-intra coefficient parse state"),
        CoeffParseErrorClass::Malformed { spec_section } => malformed_tile_payload(off, spec_section, err),
        CoeffParseErrorClass::EntropyState => Hse::InvalidGeneralIntraCoefficientEntropyState.into(),
        CoeffParseErrorClass::CoefficientState => Hse::InvalidGeneralIntraCoefficientState.into(),
    };

    fn general_intra_block_mode_error(err: GeneralIntraBlockModeError, off: ByteOffset) -> DecodeError => {
        use GeneralIntraBlockModeError as E;
        match err {
            ref err @ E::SymbolRead { source: BstErr::Symbol(ref src), .. } if !is_entropy_state_err(src) => malformed_tile_payload(off, GENERAL_INTRA_MODE_SPEC_SECTION, err),
            E::Literal { source: splot_core::Error::UnexpectedEof { .. }, .. } | E::InvalidUvMode { .. } => malformed_tile_payload(off, GENERAL_INTRA_MODE_SPEC_SECTION, err),
            E::InvalidCflMhDirection { .. } => Hse::InvalidGeneralIntraMhccpDirection.into(),
            _ => Hse::InvalidGeneralIntraModeState.into(),
        }
    };
}

#[cfg(test)]
#[path = "general_intra_unit_tests.rs"]
mod tests;
