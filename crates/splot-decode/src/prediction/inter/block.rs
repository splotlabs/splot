// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::reference::buffer::RefSlots;
use std::sync::Arc;
pub(crate) use tile::TileWalkParams;
pub(crate) use tile::publish_tile_geometry;
pub(crate) use tile::{
    InterReconScratchPool, ParseProgress, ReconRowBuffers, TileParseState,
    invalid_inter_tile_scheduling_state,
};

use splot_core::headers::frame::InterpolationFilter as FrameInterpolationFilter;
use splot_core::headers::frame::{
    CoreSeqQuantView, FrameHeaderCore, FrameType, GlobalMotionRef, GmType, RESTRICTED_ORDER_HINT,
    TipFrameMode, TxMode, get_qindex,
};
use splot_core::headers::sequence::{ChromaFormatIdc, DrlReorder, SequenceHeader};
use splot_core::span::ByteOffset;
use splot_core::symbol::SymbolDecoder;
use splot_core::tables::conversion::{MAX_TX_SIZE_RECT, TX_HEIGHT, TX_WIDTH};
use splot_recon::PlaneId as ReconPlaneId;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, IDENTITY_WARP_PARAMS, InterIntraMode,
    InterpolationFilter as ReconInterpolationFilter, ReconSample,
};

use super::find_mv_stack::{
    BlockNeighbourContext, BlockPrecisionRecord, INTRABC_REF_FRAME, MotionMode, MvBlockContext,
    NON_INTER_FLAG_SYNTAX, NeighbourFlagSyntax, NeighbourGridMode, NeighbourMvGrid, TIP_REF_FRAME,
    TemporalMotionBlock, TemporalMotionField, TemporalMvContext, TemporalMvView,
    TemporalProjectionConfig, TipReferencePair, ZERO_NEIGHBOUR_MOTION_VALUES, block_neighbour_ctx,
    find_compound_mv_stack_upto, find_mode_ctx, find_mode_ctx_with_tip, find_mv_stack_upto,
    new_mv_ctx_from_neighbours, ref_count_ctx, warp_ctx_from_neighbours, warp_predicted_mv,
};
use super::read_mv::{
    MV_PRECISION_EIGHTH_PEL, MV_PRECISION_QUARTER_PEL, MvReadConfig, apply_inter_mvd_signs,
    mv_clamp_to_integer, read_newmv_amvd_block_mvd,
    read_newmv_block_mvd_magnitude_with_config as read_newmv_block_mvd_magnitude,
};
use super::{
    BawpSyntax, InterBlock, InterIntraPrediction, InterReferenceState, InterResidual,
    InterResidualBlock, MotionFieldHandle, MotionFieldLayout, MotionVector, PlacedInterBlock,
    ReferenceMetadata, SINGLE_MODE_GLOBALMV, SINGLE_MODE_NEARMV, SINGLE_MODE_NEWMV, SPEC_MODE_INFO,
    SegmentIdMapHandle, mc,
};
use crate::bitstream::tile_payload::{
    BlockSize, BlockSymbolTraceReadError, CoeffContextReset, DecodeBlockFrontier,
    DecodeTileWorkUnit, DecodedLeafPublication, FrameCdfSubset, FrameQmSegmentScope,
    FrameQuantizerSnapshot, FrameSegmentIdMap, GeneralIntraLeafMode, GeneralIntraMultiblockCursor,
    GeneralIntraMultiblockError, GeneralIntraTreeWalkError, LumaCoeffBlock, PlaneCoeffBlock,
    TileBlockDecodedState, TileBlockDecodedStateError, TileCdfSelector, TileCdfSubset,
    TileCoeffContextState, TileCoeffStateError, TilePartitionFrontierError,
    TilePartitionTraversalError, TilePartitionTraversalUnsupported, TileSegmentIdState,
    TileSegmentIdStateError, TransformToolResidualPolicy, current_segment_lossless,
    decode_general_intra_plane_coeffs, get_plane_residual_size, is_cctx_geometry_allowed,
    neg_deinterleave, read_lossless_tx_size, read_row, row_at,
};
use crate::filters::wienerns_lr::intrabc_records::{
    IntrabcBlockGeometry, IntrabcBlockPrelude, IntrabcUseSkip, TileIntrabcPreludeState,
    read_intrabc_use_and_skip, read_pending_intrabc_info,
};
use crate::filters::wienerns_lr::tx_records::{
    CdefState, DeltaQState, ccso::CcsoState, gdf::GdfState,
};
use crate::pipeline::effective_allow_screen_content_tools;
use crate::{DecodeHeaderStateError, DecodeOptions, DecodeReferenceStateError, Result};

const INTERP_FILTER_CTX_NO_NEIGHBOUR_BASE: usize = 3;
const INTERP_FILTER_CTX_SECOND_REF_INTER_OFFSET: usize = 4;
const SINGLE_REF_FRAME0: i8 = 0;
const SEG_LVL_SKIP: usize = 1;
const SEG_LVL_GLOBALMV: usize = 2;
const MI_SIZE: usize = 4;
const CHUNK_64_N4: usize = 16;
pub(super) const BLOCK_8X8: usize = 3;
const BLOCK_64X64: usize = 12;
const MAX_WARP_REF_CANDIDATES: usize = 4;
const WARP_DELTA_NUM_SYMBOLS_LOW: u8 = 8;
pub(crate) const WARPEDMODEL_PREC_BITS: u32 = 16;
const MI_SIZE_LOG2: u32 = 2;

fn global_motion_model(core: &FrameHeaderCore, logical_ref: i8) -> GlobalMotionRef {
    usize::try_from(logical_ref)
        .ok()
        .and_then(|index| {
            core.inter_tail
                .as_ref()?
                .global_motion
                .references
                .get(index)
        })
        .copied()
        .unwrap_or_else(GlobalMotionRef::identity)
}

fn global_motion_mv(
    core: &FrameHeaderCore,
    logical_ref: i8,
    block: &MvBlockContext,
    precision: u8,
) -> MotionVector {
    warp_predicted_mv(
        global_motion_model(core, logical_ref).gm_params,
        block,
        precision,
    )
}

pub(super) fn is_global_mv_candidate(
    core: &FrameHeaderCore,
    logical_ref: i8,
    n4w: usize,
    n4h: usize,
) -> bool {
    n4w >= 2 && n4h >= 2 && global_motion_model(core, logical_ref).gm_type != GmType::Identity
}

pub(super) fn global_motion_warp(
    core: &FrameHeaderCore,
    logical_ref: i8,
    force_integer_mv: bool,
    n4w: usize,
    n4h: usize,
) -> Option<[i32; 6]> {
    (!force_integer_mv && is_global_mv_candidate(core, logical_ref, n4w, n4h))
        .then(|| global_motion_model(core, logical_ref).gm_params)
}
pub(crate) const WARP_PARAM_REDUCE_BITS: u32 = 6;
const WARP_TRANS_INTEGER_BITS: u32 = 12;
const WARP_DELTA_STEP_BITS: u32 = 10;
pub(crate) const WARPEDMODEL_TRANS_CLAMP: i32 =
    1 << (WARPEDMODEL_PREC_BITS + WARP_TRANS_INTEGER_BITS - 1);
#[doc = "AV2 § 9.2 `Size_Group[BLOCK_SIZES]`."]
const SIZE_GROUP_LOOKUP: [u8; 29] = [
    0, 0, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 0, 0, 1, 1, 2, 2, 1, 1, 2, 2,
];
#[doc = "AV2 § 9.2 `Wedge_Bits[BLOCK_SIZES] != 0`."]
const WEDGE_USED_BY_BSIZE: [bool; 29] = [
    false, false, false, true, true, true, true, true, true, true, true, true, true, false, false,
    false, false, false, false, false, false, true, true, true, true, false, false, true, true,
];
const QUAD_WEDGE_ANGLES: u8 = 5;
const H_WEDGE_ANGLES: u8 = 10;

/// § 5.20.4 chroma subsampling as `(subsamplingX, subsamplingY)` in MI shifts.
pub(super) fn block_chroma_subsampling(chroma: ChromaFormatIdc) -> (u32, u32) {
    let (sub_x, sub_y) = chroma.subsampling();
    (u32::from(sub_x), u32::from(sub_y))
}
const WEDGE_0: u8 = 0;
const WEDGE_90: u8 = 5;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WarpInterMode {
    Warpmv,
    WarpNewmv,
}

pub(crate) struct InterFilterInputs {
    #[cfg(feature = "block-evidence")]
    pub(crate) stage_capture: Option<Arc<crate::block_evidence::BlockEvidenceState>>,
    pub(crate) records: crate::filters::wienerns_lr::FrameFilterRecords,
    pub(crate) cdef_grid: crate::filters::cdef::CdefUnitGrid,
    pub(crate) ccso_grid: Option<Arc<crate::filters::ccso::CcsoUnitGrid>>,
    pub(crate) gdf_grid: Option<crate::filters::gdf::GdfBlockGrid>,
    motion_field: TemporalMotionField,
}

pub(crate) struct InterBlockDecodeOutput<T: ReconSample> {
    pub(crate) workspace: CurrentFrameWorkspace<T>,
    pub(crate) frame_cdfs: Arc<FrameCdfSubset>,
    pub(crate) filter_inputs: InterFilterInputs,
    pub(crate) segment_ids: Arc<FrameSegmentIdMap>,
}

impl InterFilterInputs {
    /// Takes the walk-derived temporal motion field, leaving an empty one.
    pub(crate) fn take_motion_field(&mut self) -> TemporalMotionField {
        core::mem::replace(&mut self.motion_field, TemporalMotionField::empty())
    }
}

/// Record sets kept for frames in flight; a set beyond this many is freed.
const MAX_SPARE_FILTER_RECORDS: usize = 16;

#[derive(Default)]
pub(crate) struct InterDecodeScratch<T: ReconSample> {
    /// Held in an `Option` so taking it for a frame leaves nothing behind:
    /// `TileDecodeScratch`'s `Default` reserves a whole reconstruction scratch,
    /// which a placeholder would build and discard on every frame.
    tile: Option<tile::TileDecodeScratch<T>>,
    /// One record set per frame in flight, so none is dropped and rebuilt.
    frame_filter_records: Vec<crate::filters::wienerns_lr::FrameFilterRecords>,
    /// The payload plan's framing, work units and tile CDFs, kept across frames.
    pub(in crate::prediction::inter) payload: crate::bitstream::tile_payload::TilePayloadScratch,
    /// The fused walk's initial CDF cell, reset in place for each frame.
    pub(in crate::prediction::inter) initial_cdfs: Option<Arc<FrameCdfSubset>>,
    /// The TIP output walk's scratch, kept across frames.
    tip_output: tip::TipOutputScratch,
    /// The reusable storage this decode's retired work leaves behind.
    buffers: Option<Arc<crate::support::decode_buffers::DecodeBuffers>>,
}

impl<T: ReconSample> InterDecodeScratch<T> {
    pub(in crate::prediction::inter) fn with_scheduled_tile(
        mut self,
        tile: tile::TileDecodeScratch<T>,
    ) -> Self {
        self.buffers.clone_from(&tile.buffers);
        self.tile = Some(tile);
        self
    }

    /// Lends the recycled filter-record buffers to one frame's walk.
    pub(crate) fn take_frame_filter_records(
        &mut self,
    ) -> crate::filters::wienerns_lr::FrameFilterRecords {
        let mut records = self.frame_filter_records.pop().unwrap_or_default();
        records.buffers.clone_from(&self.buffers);
        records
    }

    pub(crate) fn buffers(&self) -> Option<&Arc<crate::support::decode_buffers::DecodeBuffers>> {
        self.buffers.as_ref()
    }

    pub(crate) fn pooled_planes(&self) -> splot_recon::FramePlaneSamples<T> {
        splot_recon::FramePlaneSamples::default()
            .with_pool(self.buffers.as_ref().map(|buffers| buffers.planes()))
    }

    /// The kernels this decode selected, for the workspaces it opens.
    pub(crate) fn kernels(&self) -> splot_recon::KernelSelection {
        crate::support::decode_buffers::DecodeBuffers::kernels_of(self.buffers.as_ref())
    }

    /// Names the pool this decode's workspaces retire into.
    pub(crate) fn set_decode_buffers(
        &mut self,
        buffers: &Arc<crate::support::decode_buffers::DecodeBuffers>,
    ) {
        self.buffers = Some(Arc::clone(buffers));
    }

    pub(crate) fn recycle_frame_filter_records(
        &mut self,
        records: crate::filters::wienerns_lr::FrameFilterRecords,
    ) {
        if self.frame_filter_records.len() < MAX_SPARE_FILTER_RECORDS {
            self.frame_filter_records.push(records);
        }
    }
}

/// A reconstruction command a row entry holds inline or in its row's slot list.
enum ReconCommandRef<'a> {
    GeneralIntra,
    Intrabc,
    Inter(&'a deferred_recon::InterReconCommand),
}

/// [`ReconCommandRef`] for a pass that consumes the command in place.
enum ReconCommandMut<'a> {
    GeneralIntra(&'a mut crate::pipeline::general_intra::GeneralIntraReconCommand),
    Intrabc(&'a mut intrabc::IntrabcReconCommand),
    Inter(&'a mut deferred_recon::InterReconCommand),
}

impl InterBlockSetup {
    /// The § 7.9 motion metadata the pre-parse derivation already settles.
    pub(crate) fn motion_field_metadata(
        &self,
    ) -> super::find_mv_stack::TemporalMotionFieldMetadata {
        self.motion_field.metadata()
    }

    /// Splits the derivation into the half the entropy pass consumes and the
    /// half the scheduled reconstruction needs, which it can use straight away.
    pub(crate) fn split(
        self,
    ) -> (
        InterParseSetup,
        TileWalkParams,
        TemporalPrelude,
        TemporalMotionField,
    ) {
        (
            InterParseSetup {
                params: self.params.clone(),
                filter_states: Some((self.cdef_state, self.gdf_state, self.ccso_state)),
                initial_frame_cdfs: self.initial_frame_cdfs,
            },
            self.params,
            self.prelude,
            self.motion_field,
        )
    }
}

/// The half of the pre-parse derivation the § 8.2 pass consumes.
pub(crate) struct InterParseSetup {
    pub(crate) params: TileWalkParams,
    pub(crate) filter_states: Option<(CdefState, GdfState, CcsoState)>,
    pub(crate) initial_frame_cdfs: Arc<FrameCdfSubset>,
}

/// The frame-level facts one inter walk derives from its header and tile plan
/// before any tile syntax is read.
///
/// Both the fused walk and the split parse pass derive exactly this, so the two
/// enter their tile phases from the same frame state.
pub(crate) struct InterBlockSetup {
    params: tile::TileWalkParams,
    prelude: TemporalPrelude,
    cdef_state: CdefState,
    gdf_state: GdfState,
    ccso_state: CcsoState,
    motion_field: TemporalMotionField,
    initial_frame_cdfs: Arc<FrameCdfSubset>,
}

/// The per-frame inputs of the entropy pass that neither the header nor the
/// sequence carries directly.
#[derive(Clone, Copy)]
pub(crate) struct InterBlockFacts {
    pub(crate) geometry: super::FrameDecodeGeometry,
    pub(crate) frame_interpolation_filter: FrameInterpolationFilter,
    pub(crate) num_total_refs: usize,
    pub(crate) reference_select: bool,
    pub(crate) num_same_ref_compound: u8,
    pub(crate) luma_use_tcq: bool,
    pub(crate) residual_use_ddt: bool,
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn derive_inter_block_setup(
    work_units: &[DecodeTileWorkUnit],
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    options: &DecodeOptions,
    facts: InterBlockFacts,
    ref_frame_idx: &[u32],
    reference: &ReferenceMetadata,
    deferred_motion: bool,
    cell_pool: Option<Arc<crate::support::decode_buffers::TemporalCellPool>>,
    products: &mut super::FrameProductWriters,
    cdef_grid_values: Vec<Option<usize>>,
) -> Result<InterBlockSetup> {
    let InterBlockFacts {
        geometry,
        frame_interpolation_filter,
        num_total_refs,
        reference_select,
        num_same_ref_compound,
        luma_use_tcq,
        residual_use_ddt,
    } = facts;
    let frame_is_intra = geometry.frame_is_intra();
    let bit_depth = geometry.info().bit_depth();
    let first_tile = work_units
        .first()
        .ok_or(DecodeHeaderStateError::InvalidInterTileConstructionState)?;
    let first_tile_offset = first_tile.tile_byte_span().start;
    let initial_frame_cdfs = first_tile.frame_cdfs();

    let max_drl_bits_minus_1 = if frame_is_intra {
        0
    } else {
        core.inter
            .as_ref()
            .and_then(|inter| inter.max_drl_bits_minus_1)
            .ok_or(crate::DecodeHeaderStateError::IncompleteInterFrameTools)?
    };

    let (mi_rows, mi_cols) = geometry.mi_dimensions();
    let current_order_hint = core.display_order_hint().unwrap_or(0);
    let sb_h4 = geometry.sb_h4();
    let temporal_config = temporal_projection_config(sequence, core, geometry);
    let derived_order_hints = super::find_mv_stack::reference_order_hints(
        ref_frame_idx,
        &reference.ref_valid,
        &reference.ref_order_hint,
    );
    let expected_tip_pair = derived_tip_reference_pair(core, &derived_order_hints);
    let motion_field = if deferred_motion {
        geometry.motion_field_header(&derived_order_hints)
    } else {
        geometry
            .new_motion_field(&derived_order_hints, cell_pool)
            .ok_or(inter_allocation!("inter temporal motion field"))?
    };
    let motion_layout = motion_field.layout();
    let cdef_state =
        CdefState::new_reusing(mi_rows, mi_cols, sequence, frame_is_intra, cdef_grid_values)?;
    let gdf_state = GdfState::new(mi_rows, mi_cols, sequence, core)?;
    let ccso_active = sequence
        .filter
        .as_ref()
        .is_some_and(|filter| filter.enable_ccso)
        && core
            .ccso_params
            .as_ref()
            .and_then(|ccso| ccso.ccso_frame_flag)
            .unwrap_or(false);
    let ccso_state = CcsoState::new(
        mi_rows,
        mi_cols,
        sequence,
        core,
        first_tile_offset,
        products.take_ccso_blocks(ccso_active)?,
    )?;
    let residual_tool_policy = TransformToolResidualPolicy::default();
    let enable_adaptive_mvd = sequence
        .inter
        .as_ref()
        .is_some_and(|inter| inter.enable_adaptive_mvd);
    let allow_bawp = core.inter_tail.as_ref().is_some_and(|tail| tail.allow_bawp);
    let allow_warpmv_mode = core
        .inter_tail
        .as_ref()
        .is_some_and(|tail| tail.allow_warpmv_mode);
    let frame_is_switch = core.frame_type == Some(FrameType::Switch);

    let params = tile::TileWalkParams {
        #[cfg(feature = "block-evidence")]
        block_evidence: products.block_evidence.as_ref().map(|evidence| {
            evidence.start_walk(
                geometry.info().visible_luma_rect(),
                sequence.general.chroma_format_idc.subsampling(),
            )
        }),
        filter_record_needs: crate::filters::wienerns_lr::FilterRecordNeeds::from_frame(core),
        limits: options.limits(),
        mi_rows,
        mi_cols,
        sb_h4,
        max_drl_bits_minus_1,
        frame_interpolation_filter,
        residual_tool_policy,
        num_total_refs,
        reference_select,
        num_same_ref_compound,
        luma_use_tcq,
        residual_use_ddt,
        bit_depth,
        enable_adaptive_mvd,
        allow_bawp,
        allow_warpmv_mode,
        allow_intrabc: crate::filters::wienerns_lr::intrabc_records::frame_allows_intrabc(core),
        allow_local_intrabc:
            crate::filters::wienerns_lr::intrabc_records::frame_allows_local_intrabc(core),
        frame_is_switch,
        current_order_hint,
        temporal_first_frame: frame_temporal_first(
            sequence,
            core,
            ref_frame_idx,
            reference,
            current_order_hint,
            num_total_refs,
        ),
        tip_ref_pair: expected_tip_pair.map(|pair| (pair.past_ref, pair.future_ref)),
        intra_tools: crate::pipeline::general_intra::GeneralIntraFrameTools::new(sequence, core),
        segment_skip: segment_feature_mask(core, SEG_LVL_SKIP),
        segment_globalmv: segment_feature_mask(core, SEG_LVL_GLOBALMV),
        skip_segment_ref: skip_segment_reference(
            current_order_hint,
            ref_frame_idx,
            &reference.ref_order_hint,
        ),
        seg_pre_skip: core
            .segmentation_params
            .as_ref()
            .is_some_and(|seg| seg.segmentation_enabled && seg.seg_id_pre_skip),
        skip_mode_present: core
            .inter_tail
            .as_ref()
            .is_some_and(|tail| tail.skip_mode_present),
        tip_frame_mode: core
            .inter
            .as_ref()
            .and_then(|inter| inter.tip_frame_mode)
            .unwrap_or(TipFrameMode::Disabled),
        force_integer_mv: effective_force_integer_mv(core),
        mv_config: inter_mv_read_config(core).ok(),
        mvd_sign_derive: inter_mv_read_config(core)
            .is_ok_and(|config| frame_mvd_sign_derivation_allowed(sequence, core, config)),
        per_block_mv_precision: use_per_block_mv_precision(sequence, core),
        ref_facts: compound_path::FrameRefFacts::new(
            core,
            reference,
            ref_frame_idx,
            num_total_refs,
        ),
        bru_modes: core
            .inter
            .as_ref()
            .is_some_and(|inter| inter.use_bru == Some(true))
            .then(|| crate::filters::bru::BruModeMap::new(mi_rows, mi_cols, sb_h4))
            .flatten()
            .map(Arc::new),
    };
    Ok(InterBlockSetup {
        params,
        prelude: TemporalPrelude {
            geometry,
            motion_layout,
            current_order_hint,
            config: temporal_config,
            expected_tip_pair,
        },
        cdef_state,
        gdf_state,
        ccso_state,
        motion_field,
        initial_frame_cdfs,
    })
}

/// Folds every completed tile's saved CDFs into the frame's end-of-walk
/// subset, which the entropy pass alone settles.
fn finish_frame_cdfs(
    initial: &Arc<FrameCdfSubset>,
    work_units: &mut [DecodeTileWorkUnit],
    products: &mut super::FrameProductWriters,
) -> Result<Arc<FrameCdfSubset>> {
    let output = products.frame_cdfs()?;
    if !work_units
        .iter_mut()
        .rev()
        .any(|tile| output.transfer_saved_tile(tile.cdf_mut()))
    {
        output.fold_frame_end(
            initial,
            work_units.iter().map(|tile| {
                (
                    tile.tile_num(),
                    tile.cdf().tile_cdfs(),
                    tile.cdf().save_policy(),
                )
            }),
        );
    }
    products.cdf_output()
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn decode_inter_blocks<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    scratch: &mut InterDecodeScratch<T>,
    mut tile_plan: crate::bitstream::tile_payload::DecodeTilePayloadPlan<'_>,
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    options: &DecodeOptions,
    facts: InterBlockFacts,
    ref_frame_idx: &[u32],
    reference: &InterReferenceState<T>,
    workspace: CurrentFrameWorkspace<T>,
    products: &mut super::FrameProductWriters,
) -> Result<InterBlockDecodeOutput<T>> {
    let (payload, extra_payloads, work_units) = tile_plan.payloads_and_work_units_mut();
    let mut records = scratch.take_frame_filter_records();
    let setup = derive_inter_block_setup(
        work_units,
        sequence,
        core,
        options,
        facts,
        ref_frame_idx,
        reference,
        false,
        scratch
            .buffers
            .as_ref()
            .map(|buffers| Arc::clone(buffers.temporal_cells())),
        products,
        core::mem::take(&mut records.cdef_grid_values),
    )?;
    records.bru_modes.clone_from(&setup.params.bru_modes);
    let InterBlockSetup {
        params,
        prelude,
        cdef_state,
        gdf_state,
        ccso_state,
        motion_field,
        initial_frame_cdfs,
    } = setup;
    let mut lease =
        crate::support::decode_buffers::DecodeBuffers::lend_temporal(scratch.buffers.as_deref());
    let temporal_context =
        prelude.run(backend, &mut lease.temporal, core, ref_frame_idx, reference)?;
    let mut tile_scratch = scratch.tile.take().unwrap_or_default();
    tile_scratch.buffers.clone_from(&scratch.buffers);
    let previous = final_segment_ids(
        core,
        super::previous_segment_handle(core, reference),
        params.mi_rows,
        params.mi_cols,
    );
    #[cfg(feature = "block-evidence")]
    let _capture_scope = products
        .block_evidence
        .as_ref()
        .and_then(crate::block_evidence::BlockEvidenceState::stage_capture)
        .map(crate::block_evidence::stages::ReconStageScope::install);
    if let Some(buffers) = scratch.buffers.as_ref() {
        products.set_segment_id_pool(Arc::clone(buffers.segment_id_cells()));
    }
    let segment_ids = if previous.is_some() {
        None
    } else {
        products.segment_ids(params.mi_rows, params.mi_cols, segmentation_enabled(core))?
    };
    let (tile_scratch, workspace, walked) = tile::decode_tiles(
        backend,
        tile_scratch,
        &mut records,
        payload,
        extra_payloads,
        work_units,
        &params,
        sequence,
        core,
        temporal_context,
        reference,
        ref_frame_idx,
        workspace,
        cdef_state,
        gdf_state,
        ccso_state,
        motion_field,
        segment_ids,
    )?;
    scratch.tile = Some(tile_scratch);
    validate_bru_regions(params.bru_modes.as_deref(), work_units)?;
    let frame_cdfs = finish_frame_cdfs(&initial_frame_cdfs, work_units, products)?;
    let mut ccso_state = walked.ccso_state;
    let reused = super::reused_ccso_grids(core, sequence, reference);
    ccso_state.load_reused_blocks(super::reused_ccso_sources(&reused))?;
    let ccso_grid = products.finish_ccso(ccso_state)?;
    let filter_inputs = InterFilterInputs {
        #[cfg(feature = "block-evidence")]
        stage_capture: products
            .block_evidence
            .as_ref()
            .and_then(crate::block_evidence::BlockEvidenceState::stage_capture),
        records,
        cdef_grid: walked.cdef_state.into_grid()?,
        ccso_grid,
        gdf_grid: walked.gdf_state.into_grid()?,
        motion_field: walked.motion_field,
    };
    if let Some(previous) = previous {
        products.inherit_segment_ids(previous)?;
    }
    let segment_ids = products.finish_segment_ids()?;
    tile_plan.retire_into(&mut scratch.payload);
    Ok(InterBlockDecodeOutput {
        workspace,
        frame_cdfs,
        filter_inputs,
        segment_ids,
    })
}

fn validate_bru_regions(
    modes: Option<&crate::filters::bru::BruModeMap>,
    work_units: &[crate::bitstream::tile_payload::DecodeTileWorkUnit],
) -> Result<()> {
    if let Some(modes) = modes {
        modes.validate_regions(|row, col| {
            let Some(tile) = work_units.iter().find(|tile| {
                let rows = tile.mi_row_range();
                let cols = tile.mi_col_range();
                (rows.start as usize..rows.end as usize).contains(&row)
                    && (cols.start as usize..cols.end as usize).contains(&col)
            }) else {
                return invalid_inter_tile_scheduling_state();
            };
            crate::pipeline::malformed_tile_payload(
                tile.tile_byte_span().start,
                "7.2",
                "The BRU superblock modes do not form a valid region.",
            )
        })?;
    }
    Ok(())
}

pub(crate) fn segmentation_enabled(core: &FrameHeaderCore) -> bool {
    core.segmentation_params
        .as_ref()
        .is_some_and(|seg| seg.segmentation_enabled)
}

fn final_segment_ids<'a>(
    core: &FrameHeaderCore,
    previous: Option<&'a SegmentIdMapHandle>,
    mi_rows: usize,
    mi_cols: usize,
) -> Option<&'a Arc<FrameSegmentIdMap>> {
    if core
        .segmentation_params
        .as_ref()
        .is_some_and(|seg| seg.segmentation_enabled && !seg.segmentation_update_map)
        && let Some(previous) = super::previous_segment_ids(previous, mi_rows, mi_cols)
    {
        return Some(previous);
    }
    None
}

#[cfg(test)]
pub(crate) fn frame_segment_id_map(mi_rows: usize, mi_cols: usize) -> Result<FrameSegmentIdMap> {
    FrameSegmentIdMap::new(mi_rows, mi_cols).map_err(|error| segment_map_error(&error))
}

pub(crate) fn segment_map_error(error: &TileSegmentIdStateError) -> crate::error::DecodeError {
    match error {
        TileSegmentIdStateError::EmptyDimensions { mi_rows, mi_cols } => {
            DecodeHeaderStateError::InvalidSegmentIdMapDimensions {
                mi_rows: *mi_rows,
                mi_cols: *mi_cols,
            }
            .into()
        }
        TileSegmentIdStateError::ArithmeticOverflow {
            operation,
            left,
            right,
        } => DecodeHeaderStateError::SegmentIdMapSizeOverflow {
            operation,
            left: *left,
            right: *right,
        }
        .into(),
        TileSegmentIdStateError::Allocation { .. } => {
            inter_allocation!("inter frame segment id map")
        }
    }
}

/// The § 7.9 projection settings of frame `core` of `sequence` with `geometry`.
fn temporal_projection_config(
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    geometry: super::FrameDecodeGeometry,
) -> TemporalProjectionConfig {
    let step = tip::tmvp_projection_step(core);
    let tools = sequence.inter.as_ref();
    let size = geometry.info().coded_luma_size();
    TemporalProjectionConfig {
        frame_size: (size.width(), size.height()),
        step,
        unit_size8: tip::tmvp_unit_size8(step, geometry.sb_h4()),
        enable_tip: tools.is_some_and(|tools| tools.enable_tip),
        enable_trajectory: tools.is_some_and(|tools| tools.enable_mv_traj),
        reduced: tools.is_some_and(|tools| tools.reduced_ref_frame_mvs_mode),
        bru_ref: core
            .inter
            .as_ref()
            .filter(|inter| inter.use_bru == Some(true))
            .and_then(|inter| usize::try_from(inter.bru_ref?).ok()),
    }
}

/// The frame-level inputs of the AV2 § 7.9 temporal prelude, captured so the
/// prelude can run after the entropy pass instead of before it.
#[derive(Clone, Copy)]
pub(crate) struct TemporalPrelude {
    geometry: super::FrameDecodeGeometry,
    motion_layout: MotionFieldLayout,
    current_order_hint: u32,
    config: TemporalProjectionConfig,
    expected_tip_pair: Option<TipReferencePair>,
}

impl TemporalPrelude {
    fn run<'a>(
        &self,
        backend: splot_core::simd::SimdBackend,
        temporal_context: &'a mut TemporalMvContext,
        core: &FrameHeaderCore,
        ref_frame_idx: &[u32],
        reference: &ReferenceMetadata,
    ) -> Result<&'a mut TemporalMvContext> {
        frame_temporal_context(
            backend,
            temporal_context,
            core,
            self.geometry.sb_h4(),
            self.geometry.mi_dimensions(),
            self.current_order_hint,
            self.config,
            ref_frame_idx,
            reference,
            self.expected_tip_pair,
        )
    }

    fn begin_scheduled(
        &self,
        temporal_context: &mut TemporalMvContext,
        core: &FrameHeaderCore,
        ref_frame_idx: &[u32],
        reference: &ReferenceMetadata,
    ) -> Result<super::find_mv_stack::TemporalBandPlan> {
        let (metadata, layouts) =
            scheduled_motion_field_inputs(&reference.ref_motion_fields, ref_frame_idx)?;
        let inter = match core.inter.as_ref() {
            None if self.geometry.frame_is_intra() => None,
            None => return Err(DecodeHeaderStateError::MissingInterControlRegion.into()),
            inter => inter,
        };
        let tip_mode = inter.map_or(Ok(TipFrameMode::Disabled), |inter| {
            inter
                .tip_frame_mode
                .ok_or(DecodeHeaderStateError::IncompleteInterFrameTools)
        })?;
        let tip_active = tip_mode != TipFrameMode::Disabled;
        let fill_tip_holes = match inter {
            Some(inter) if tip_active => inter
                .allow_tip_hole_fill
                .ok_or(DecodeHeaderStateError::IncompleteInterFrameTools)?,
            _ => false,
        };
        if tip_active && self.expected_tip_pair.is_none() {
            return Err(DecodeHeaderStateError::InvalidInterTemporalMotionState.into());
        }
        let target_layout = self.motion_layout;
        temporal_context
            .begin_banded_refresh(
                target_layout,
                self.current_order_hint,
                self.config,
                ref_frame_idx,
                &reference.ref_valid,
                &reference.ref_order_hint,
                &metadata,
                &layouts,
                self.expected_tip_pair,
                tip_active,
                fill_tip_holes,
            )
            .ok_or(DecodeHeaderStateError::InvalidInterTileSchedulingState.into())
    }
}

type ScheduledMotionFieldInputs = (
    RefSlots<Option<super::find_mv_stack::TemporalMotionFieldMetadata>>,
    RefSlots<Option<MotionFieldLayout>>,
);

fn scheduled_motion_field_inputs(
    fields: &[Option<MotionFieldHandle>],
    selected: &[u32],
) -> Result<ScheduledMotionFieldInputs> {
    for &slot in selected {
        if fields
            .get(slot as usize)
            .and_then(Option::as_ref)
            .and_then(MotionFieldHandle::metadata)
            .is_none()
        {
            return Err(DecodeReferenceStateError::MissingMotionFieldPublication.into());
        }
    }
    let metadata = fields
        .iter()
        .map(|f| f.as_ref().and_then(MotionFieldHandle::metadata).cloned());
    let layouts = fields
        .iter()
        .map(|f| f.as_ref().map(MotionFieldHandle::layout));
    RefSlots::from_iter_checked(metadata)
        .zip(RefSlots::from_iter_checked(layouts))
        .ok_or(DecodeReferenceStateError::MissingMotionFieldPublication.into())
}

/// Runs the AV2 § 7.9 temporal prelude: reference motion-field projection and
/// the § 7.11.3 TIP motion field.
///
/// The driver derives the TIP reference pair once and passes that exact pair to
/// both the entropy pass and this prelude.
#[expect(clippy::too_many_arguments)]
fn frame_temporal_context<'a>(
    backend: splot_core::simd::SimdBackend,
    temporal_context: &'a mut TemporalMvContext,
    core: &FrameHeaderCore,
    sb_h4: usize,
    dimensions: (usize, usize),
    current_order_hint: u32,
    temporal_config: TemporalProjectionConfig,
    ref_frame_idx: &[u32],
    reference: &ReferenceMetadata,
    expected_tip_pair: Option<TipReferencePair>,
) -> Result<&'a mut TemporalMvContext> {
    let ref_motion_fields = reference.resolve_motion_fields(ref_frame_idx)?;
    temporal_context.refresh_from_references(
        backend,
        dimensions,
        current_order_hint,
        temporal_config,
        ref_frame_idx,
        &reference.ref_valid,
        &reference.ref_order_hint,
        &ref_motion_fields,
    )?;
    tip::prepare_motion_field(backend, temporal_context, core, sb_h4, expected_tip_pair)?;
    Ok(temporal_context)
}
/// AV2 § 7.12.2 TIP reference pair as the entropy pass sees it.
///
/// [`tip::prepare_motion_field`] leaves the projected field's pair set exactly
/// when the frame enables TIP and the reference order hints admit a pair, and
/// that derivation reads no motion field, so the driver can settle it before
/// the temporal prelude runs.
fn derived_tip_reference_pair(
    core: &FrameHeaderCore,
    ref_order_hints: &[Option<u32>],
) -> Option<super::find_mv_stack::TipReferencePair> {
    let inter = core.inter.as_ref()?;
    if inter.tip_frame_mode == Some(TipFrameMode::Disabled) {
        return None;
    }
    super::find_mv_stack::tip_reference_pair_from_hints(
        core.display_order_hint().unwrap_or(0),
        ref_order_hints,
    )
}

pub(super) use crate::tile::frame_superblock_h4;

#[expect(clippy::too_many_arguments)]
fn read_segment_id(
    work_unit: &mut DecodeTileWorkUnit,
    symbols: &mut SymbolDecoder<'_>,
    segment_id_state: &TileSegmentIdState,
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    frontier: &DecodeBlockFrontier,
    skip_flag: bool,
    tile_offset: ByteOffset,
) -> Result<u8> {
    let Some(seg) = core
        .segmentation_params
        .as_ref()
        .filter(|s| s.segmentation_enabled)
    else {
        return Ok(0);
    };
    let (r, c) = (frontier.r, frontier.c);
    let (avail_u, avail_l) = tile_neighbour_availability(
        r,
        c,
        work_unit.mi_row_range().start as usize,
        work_unit.mi_col_range().start as usize,
    );
    let (pred, ctx) = segment_id_state.predictor_and_ctx(r, c, avail_u, avail_l);
    let has_lossless = core
        .lossless_info
        .as_ref()
        .is_some_and(|l| l.has_lossless_segment);
    if skip_flag && !has_lossless {
        return Ok(pred);
    }
    let enable_ext_seg = sequence.segment.as_ref().is_some_and(|s| s.enable_ext_seg);
    let cdfs = work_unit.cdf_mut().tile_cdfs_mut();
    let seg_id_ext_flag = if enable_ext_seg {
        cdfs.read_block_symbol_trace(TileCdfSelector::SegIdExtFlag { ctx }, symbols)
            .map_err(|error| symbol_read_error(error, tile_offset))?
            .get()
    } else {
        0
    };
    let ext = seg_id_ext_flag != 0;
    let raw = cdfs
        .read_block_symbol_trace(TileCdfSelector::SegmentId { ctx, ext }, symbols)
        .map_err(|error| symbol_read_error(error, tile_offset))?
        .get();
    let coded = i32::from(raw) + if ext { 8 } else { 0 };
    let segment_id = neg_deinterleave(
        coded,
        i32::from(pred),
        i32::from(seg.last_active_seg_id) + 1,
    );
    validate_segment_id(segment_id, seg.last_active_seg_id, tile_offset)
}

/// [`read_enabled_segment_id`], zero without a call when segmentation is off.
#[expect(
    clippy::too_many_arguments,
    clippy::inline_always,
    reason = "measured: per block"
)]
#[inline(always)]
fn read_inter_segment_id(
    work_unit: &mut DecodeTileWorkUnit,
    symbols: &mut SymbolDecoder<'_>,
    segment_id_state: &mut TileSegmentIdState,
    previous_segment_ids: Option<&FrameSegmentIdMap>,
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    frontier: &DecodeBlockFrontier,
    n4w: usize,
    n4h: usize,
    pre_skip: bool,
    skip_flag: bool,
    tile_offset: ByteOffset,
) -> Result<u8> {
    if !core
        .segmentation_params
        .as_ref()
        .is_some_and(|seg| seg.segmentation_enabled)
    {
        return Ok(0);
    }
    read_enabled_segment_id(
        work_unit,
        symbols,
        segment_id_state,
        previous_segment_ids,
        sequence,
        core,
        frontier,
        n4w,
        n4h,
        pre_skip,
        skip_flag,
        tile_offset,
    )
}

#[expect(clippy::too_many_arguments)]
#[inline(never)]
fn read_enabled_segment_id(
    work_unit: &mut DecodeTileWorkUnit,
    symbols: &mut SymbolDecoder<'_>,
    segment_id_state: &mut TileSegmentIdState,
    previous_segment_ids: Option<&FrameSegmentIdMap>,
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    frontier: &DecodeBlockFrontier,
    n4w: usize,
    n4h: usize,
    pre_skip: bool,
    skip_flag: bool,
    tile_offset: ByteOffset,
) -> Result<u8> {
    let Some(seg) = core
        .segmentation_params
        .as_ref()
        .filter(|seg| seg.segmentation_enabled)
    else {
        return Ok(0);
    };
    let predicted_segment_id =
        || previous_segment_ids.map_or(0, |map| map.block_min(frontier.r, frontier.c, n4w, n4h));
    if !seg.segmentation_update_map {
        return Ok(predicted_segment_id());
    }
    if pre_skip && !seg.seg_id_pre_skip {
        return Ok(0);
    }
    if !pre_skip && skip_flag {
        segment_id_state.record_predicted(frontier.r, frontier.c, n4w, n4h, false);
        return read_segment_id(
            work_unit,
            symbols,
            segment_id_state,
            sequence,
            core,
            frontier,
            true,
            tile_offset,
        );
    }
    if !seg.segmentation_temporal_update {
        return read_segment_id(
            work_unit,
            symbols,
            segment_id_state,
            sequence,
            core,
            frontier,
            false,
            tile_offset,
        );
    }
    let ctx = segment_id_state.predicted_context(frontier.r, frontier.c);
    let predicted = work_unit
        .cdf_mut()
        .tile_cdfs_mut()
        .read_block_symbol_trace(TileCdfSelector::SegmentIdPredicted { ctx }, symbols)
        .map_err(|error| symbol_read_error(error, tile_offset))?
        .get()
        != 0;
    let segment_id = if predicted {
        predicted_segment_id()
    } else {
        read_segment_id(
            work_unit,
            symbols,
            segment_id_state,
            sequence,
            core,
            frontier,
            false,
            tile_offset,
        )?
    };
    segment_id_state.record_predicted(frontier.r, frontier.c, n4w, n4h, predicted);
    Ok(segment_id)
}

/// Bit `s` set: segment feature `feature` is enabled for segment `s`.
fn segment_feature_mask(core: &FrameHeaderCore, feature: usize) -> u16 {
    let Some(seg) = core.segmentation_params.as_ref() else {
        return 0;
    };
    (0..splot_core::segment::MAX_SEGMENTS).fold(0, |mask, segment| {
        let enabled = seg
            .features
            .get(segment)
            .and_then(|features| features.get(feature))
            .is_some_and(|feature| feature.enabled);
        mask | u16::from(enabled) << segment
    })
}

const fn segment_has(mask: u16, segment_id: u8) -> bool {
    match mask.checked_shr(segment_id as u32) {
        Some(bits) => bits & 1 != 0,
        None => false,
    }
}

fn skip_segment_reference(
    current_order_hint: u32,
    ref_frame_idx: &[u32],
    ref_order_hint: &[u32],
) -> i8 {
    let mut closest_past = None;
    for (logical, &slot) in ref_frame_idx.iter().enumerate() {
        let Some(&hint) = ref_order_hint.get(slot as usize) else {
            continue;
        };
        if hint == RESTRICTED_ORDER_HINT {
            continue;
        }
        let distance = super::get_relative_dist(
            i32::try_from(current_order_hint).unwrap_or(i32::MAX),
            i32::try_from(hint).unwrap_or(i32::MAX),
        );
        if distance == 0 {
            return i8::try_from(logical).unwrap_or(SINGLE_REF_FRAME0);
        }
        if distance > 0 && closest_past.is_none_or(|(_, best)| distance < best) {
            closest_past = Some((logical, distance));
        }
    }
    closest_past
        .and_then(|(logical, _)| i8::try_from(logical).ok())
        .unwrap_or(SINGLE_REF_FRAME0)
}

fn validate_segment_id(segment_id: i32, last_active: u8, tile_offset: ByteOffset) -> Result<u8> {
    u8::try_from(segment_id)
        .ok()
        .filter(|&id| id <= last_active)
        .ok_or_else(|| {
            crate::pipeline::malformed_tile_payload(
                tile_offset,
                "6.19.5.8",
                SegmentIdOutOfRange {
                    segment_id,
                    last_active,
                },
            )
        })
}

#[derive(Debug, thiserror::Error)]
#[error("postprocessed segment id {segment_id} is outside 0..={last_active}")]
struct SegmentIdOutOfRange {
    segment_id: i32,
    last_active: u8,
}

/// § 5.11.4 `AvailU` / `AvailL`: `is_inside` bounds the up and left neighbour
/// to the current tile, and the block's own position keeps the far edges slack.
pub(super) const fn tile_neighbour_availability(
    r: usize,
    c: usize,
    tile_mi_row_start: usize,
    tile_mi_col_start: usize,
) -> (bool, bool) {
    (r > tile_mi_row_start, c > tile_mi_col_start)
}

fn segment_block_qindex(
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    segment_id: usize,
    current_qindex: u32,
) -> u32 {
    let Some(seg) = core
        .segmentation_params
        .as_ref()
        .filter(|s| s.segmentation_enabled)
    else {
        return current_qindex;
    };
    let Some(tq) = sequence.transform_quant_entropy.as_ref() else {
        return current_qindex;
    };
    let quant = CoreSeqQuantView::from_sequence_configs(&sequence.general, tq);
    get_qindex(&quant, current_qindex, seg, segment_id)
}

/// AV2 § 6.4 `drl_reorder` mode this sequence signals.
pub(super) fn sequence_drl_reorder(sequence: &SequenceHeader) -> DrlReorder {
    sequence
        .inter
        .as_ref()
        .map_or(DrlReorder::Disabled, |inter| inter.drl_reorder)
}

/// Whether AV2 § 6.8 `use_ref_frame_mvs` admits temporal § 7.12 candidates.
pub(super) fn frame_uses_temporal_mvs(core: &FrameHeaderCore) -> bool {
    core.inter
        .as_ref()
        .and_then(|inter| inter.use_ref_frame_mvs)
        == Some(true)
}

/// Whether the frame orders temporal candidates first: DRL reordering is not
/// `Always`, temporal MVs are on and every reference lies on one side.
fn frame_temporal_first(
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    ref_frame_idx: &[u32],
    reference: &ReferenceMetadata,
    current_order_hint: u32,
    num_total_refs: usize,
) -> bool {
    let hints = (0..num_total_refs).filter_map(|list_ref| {
        ref_frame_idx
            .get(list_ref)
            .and_then(|&slot| reference.ref_order_hint.get(slot as usize))
            .copied()
    });
    sequence_drl_reorder(sequence) != DrlReorder::Always
        && frame_uses_temporal_mvs(core)
        && references_on_one_side(hints, current_order_hint)
}

/// Whether `NumPastRefs` or `NumFutureRefs` (§ 7) is zero: no two of the
/// unrestricted references lie on opposite sides of the current frame.
fn references_on_one_side(hints: impl Iterator<Item = u32>, current_order_hint: u32) -> bool {
    let mut has_past = false;
    let mut has_future = false;
    for hint in hints.filter(|&hint| hint != RESTRICTED_ORDER_HINT) {
        let dist = super::get_relative_dist(
            current_order_hint as i32,
            i32::try_from(hint).unwrap_or(i32::MAX),
        );
        has_past |= dist > 0;
        has_future |= dist < 0;
    }
    !has_past || !has_future
}

/// The tile parse state and frame facts every [`decode_block`] call of a
/// superblock row reads or updates, borrowed once for the row so a leaf call
/// passes one pointer instead of each piece.
pub(super) struct BlockDecodeContext<'a> {
    pub(super) sink: InterLeafSink<'a>,
    pub(super) previous_segment_ids: Option<&'a FrameSegmentIdMap>,
    pub(super) gdf_state: &'a mut GdfState,
    pub(super) cdef_state: &'a mut CdefState,
    pub(super) ccso_state: &'a mut CcsoState,
    pub(super) delta_q_state: &'a mut DeltaQState,
    pub(super) segment_id_state: &'a mut TileSegmentIdState,
    entries: &'a mut Vec<tile::ReconRowEntry>,
    #[cfg(feature = "block-evidence")]
    evidence_parent: Option<crate::bitstream::tile_payload::TilePartitionCall>,
    sb_mask: usize,
    pub(super) arena: &'a mut crate::residual::pipeline::ResidualPlaneArena,
}

/// The part of a [`BlockDecodeContext`] that [`finish_inter_leaf`] and the
/// compound paths read or update, lent down by one pointer.
pub(super) struct InterLeafSink<'a> {
    pub(super) sequence: &'a SequenceHeader,
    pub(super) core: &'a FrameHeaderCore,
    pub(super) params: &'a tile::TileWalkParams,
    pub(super) tile_offset: ByteOffset,
    pub(super) coeff_ctx: &'a mut TileCoeffContextState,
    pub(super) luma_tx_types: &'a mut InterLumaTxTypeMap,
    pub(super) residual_blocks: &'a mut Vec<InterResidualBlock>,
    pub(super) residual_arena: &'a mut Vec<i32>,
    pub(super) intrabc_state: &'a mut TileIntrabcPreludeState,
    pub(super) mv_grid: &'a mut NeighbourMvGrid,
    filter_records: &'a mut tile::TileFilterRecords,
    slots: &'a mut Vec<tile::LeafSlot>,
    pub(super) sb_has_intrabc: bool,
}

/// Decodes one leaf and stores its record as the row's next entry.
fn decode_block(
    work_unit: &mut DecodeTileWorkUnit,
    symbols: &mut SymbolDecoder<'_>,
    frontier: &DecodeBlockFrontier,
    context: &mut BlockDecodeContext<'_>,
    neighbours: crate::bitstream::tile_payload::LeafNeighbours<'_>,
) -> Result<GeneralIntraLeafMode> {
    let BlockDecodeContext {
        ref mut sink,
        previous_segment_ids,
        ref mut gdf_state,
        ref mut cdef_state,
        ref mut ccso_state,
        ref mut delta_q_state,
        ref mut segment_id_state,
        ref mut entries,
        #[cfg(feature = "block-evidence")]
        evidence_parent,
        sb_mask,
        ref mut arena,
    } = *context;
    let InterLeafSink {
        sequence,
        core,
        params,
        tile_offset,
        ..
    } = *sink;
    let mut store = |leaf, state| {
        entries.push(tile::ReconRowEntry::new(
            DecodedLeafPublication::from_frontier(frontier, sb_mask),
            state,
        ));
        leaf
    };
    let (avail_up, avail_left) = tile_neighbour_availability(
        frontier.r,
        frontier.c,
        work_unit.mi_row_range().start as usize,
        work_unit.mi_col_range().start as usize,
    );
    let n4w = frontier
        .b_size
        .num_4x4_wide()
        .map_err(|_| crate::DecodeHeaderStateError::InvalidBlockGeometry)?;
    let n4h = frontier
        .b_size
        .num_4x4_high()
        .map_err(|_| crate::DecodeHeaderStateError::InvalidBlockGeometry)?;
    let mi_row = frontier.r;
    let mi_col = frontier.c;
    let mut block_ctx = MvBlockContext {
        mi_row,
        mi_col,
        bw4: n4w,
        bh4: n4h,
        sb_h4: params.sb_h4,
        ref_frame0: SINGLE_REF_FRAME0,
        ref_frame1: None,
        mi_rows: params.mi_rows,
        mi_cols: params.mi_cols,
    };

    let comp_ref_allowed = is_comp_ref_allowed(n4w, n4h);
    let general_intra = leaf_uses_general_intra(
        core.frame_is_intra == Some(true),
        frontier.is_luma_part(),
        frontier.is_chroma_part(),
    );
    let neighbour_ctx = (!general_intra).then(|| block_neighbour_ctx(sink.mv_grid, &block_ctx));
    let seg_pre_skip = params.seg_pre_skip;
    let mut segment_id = if frontier.is_chroma_part() {
        segment_id_state.cell(frontier.r, frontier.c).unwrap_or(0)
    } else {
        0
    };
    if !frontier.is_chroma_part() && seg_pre_skip {
        segment_id = read_inter_segment_id(
            work_unit,
            symbols,
            segment_id_state,
            previous_segment_ids,
            sequence,
            core,
            frontier,
            n4w,
            n4h,
            true,
            false,
            tile_offset,
        )?;
    }
    let segment_skips = segment_has(params.segment_skip, segment_id);
    let segment_globalmv = segment_has(params.segment_globalmv, segment_id);
    let skip_mode = if segment_skips || segment_globalmv {
        0
    } else {
        read_skip_mode_syntax(
            work_unit.cdf_mut().tile_cdfs_mut(),
            symbols,
            params.skip_mode_present,
            frontier,
            comp_ref_allowed,
            neighbour_ctx
                .as_ref()
                .map_or(0, BlockNeighbourContext::skip_mode_ctx),
        )
    };

    let is_inter = if general_intra {
        0
    } else if skip_mode == 1 || segment_globalmv || frontier.shared_mixed_chroma_ref_forces_inter()
    {
        1
    } else {
        let rows = work_unit
            .cdf_mut()
            .tile_cdfs_mut()
            .block_rows_mut()
            .is_inter();
        let ctx = neighbour_ctx
            .as_ref()
            .map_or(0, BlockNeighbourContext::is_inter_ctx);
        read_row(symbols, row_at(rows, ctx)) as u8
    };
    if is_inter == 0 {
        let InterLeafSink {
            ref mut coeff_ctx,
            ref mut luma_tx_types,
            ref mut residual_blocks,
            ref mut residual_arena,
            ref mut intrabc_state,
            ref mut mv_grid,
            ref mut filter_records,
            ref mut slots,
            ref mut sb_has_intrabc,
            ..
        } = *sink;
        let mut prelude = IntrabcBlockPrelude::from_use_skip(IntrabcUseSkip::default());
        let mut pending_intrabc = None;
        if !frontier.is_chroma_part() {
            let use_skip = if params.allow_intrabc {
                read_intrabc_use_and_skip(
                    work_unit.cdf_mut().tile_cdfs_mut(),
                    symbols,
                    intrabc_state,
                    neighbour_ctx
                        .as_ref()
                        .map(|ctx| (ctx.intrabc_ctx(), ctx.skip_ctx())),
                    core,
                    IntrabcBlockGeometry::from_frontier(frontier, n4w, n4h),
                    tile_offset,
                )?
            } else {
                IntrabcUseSkip::default()
            };
            if !seg_pre_skip {
                segment_id = read_inter_segment_id(
                    work_unit,
                    symbols,
                    segment_id_state,
                    previous_segment_ids,
                    sequence,
                    core,
                    frontier,
                    n4w,
                    n4h,
                    false,
                    use_skip.skip_flag,
                    tile_offset,
                )?;
            }
            gdf_state.read_for_block(work_unit, symbols, frontier, tile_offset)?;
            cdef_state.read_for_block(
                work_unit,
                symbols,
                core,
                frontier,
                n4w,
                n4h,
                use_skip.skip_flag,
                tile_offset,
            )?;
            ccso_state.read_for_block(work_unit, symbols, frontier, tile_offset)?;
            delta_q_state.read_for_block(
                work_unit,
                symbols,
                frontier,
                use_skip.skip_flag,
                tile_offset,
            )?;
            let geometry = IntrabcBlockGeometry::from_frontier(frontier, n4w, n4h);
            if use_skip.use_intrabc {
                let info = read_pending_intrabc_info(
                    work_unit.cdf_mut().tile_cdfs_mut(),
                    symbols,
                    intrabc_state,
                    sequence,
                    core,
                    geometry,
                    tile_offset,
                )?;
                prelude =
                    IntrabcBlockPrelude::from_use_skip(use_skip).with_morph_pred(info.morph_pred());
                pending_intrabc = Some(info);
            } else {
                prelude = IntrabcBlockPrelude::from_use_skip(use_skip);
            }
        }
        if !frontier.is_chroma_part() {
            segment_id_state.record_block(frontier.r, frontier.c, n4w, n4h, segment_id);
        }
        if let Some(info) = pending_intrabc {
            let block_qindex = segment_block_qindex(
                sequence,
                core,
                usize::from(segment_id),
                delta_q_state.qindex_u32(),
            );
            let lossless = work_unit
                .coeff_frame_facts()
                .lossless_for_segment(usize::from(segment_id))
                .unwrap_or(false);
            let residual = if prelude.skip_flag {
                reset_inter_skip_coeff_contexts(
                    coeff_ctx,
                    frontier,
                    n4w,
                    n4h,
                    block_chroma_subsampling(sequence.general.chroma_format_idc),
                )?;
                None
            } else {
                let _segment_scope = FrameQmSegmentScope::install(usize::from(segment_id));
                Some(read_inter_residual(
                    work_unit,
                    symbols,
                    coeff_ctx,
                    luma_tx_types,
                    residual_blocks,
                    residual_arena,
                    sequence,
                    core,
                    frontier,
                    n4w,
                    n4h,
                    params.mi_rows,
                    params.mi_cols,
                    lossless,
                    params.residual_tool_policy,
                    tile_offset,
                )?)
            };
            filter_records.defer_inter_leaf(
                frontier,
                residual.as_ref(),
                None,
                block_qindex,
                lossless,
            );
            mv_grid.record_flags(
                mi_row,
                mi_col,
                n4w,
                n4h,
                non_inter_flag_syntax(Some(prelude.skip_flag), frame_mv_precision(core)?),
            );
            intrabc_state.record_block(frontier.r, frontier.c, n4w, n4h, prelude)?;
            *sb_has_intrabc = true;
            let (sub_x, sub_y) = sequence.general.chroma_format_idc.subsampling();
            return Ok(store(
                GeneralIntraLeafMode::no_luma_mode().mark_intrabc(),
                pending_intrabc_leaf(
                    slots,
                    PendingIntrabcBlock {
                        frontier: *frontier,
                        n4w,
                        n4h,
                        mi_rows: params.mi_rows,
                        mi_cols: params.mi_cols,
                        info,
                        residual,
                        segment_id,
                        qindex: block_qindex,
                        luma_use_tcq: params.luma_use_tcq,
                        bit_depth: params.bit_depth,
                        subsampling: (u32::from(sub_x), u32::from(sub_y)),
                        avail_up,
                        avail_left,
                    },
                ),
            ));
        }
        let block_qindex = segment_block_qindex(
            sequence,
            core,
            usize::from(segment_id),
            delta_q_state.qindex_u32(),
        );
        #[cfg(feature = "block-evidence")]
        let evidence = params.block_evidence.as_ref().and_then(|evidence| {
            let tile = evidence.tile(work_unit.tile_num() as usize)?;
            tile.wants_blocks()
                .then_some(crate::block_evidence::BlockIntraEvidence {
                    tile,
                    frontier,
                    parent: evidence_parent,
                })
        });
        let (leaf, command) = crate::pipeline::general_intra::decode_one_general_intra_block(
            &mut crate::pipeline::general_intra::GeneralIntraLeafParse {
                work_unit,
                symbols,
                coeff_ctx,
                filter_record_needs: filter_records.needs,
                deblock_blocks: &mut filter_records.deblock_blocks,
                chroma_deblock_blocks: &mut filter_records.chroma_deblock_blocks,
                tx_skip_records: &mut filter_records.tx_skip_records,
                arena,
                coeffs_arena: residual_arena,
                qindex: block_qindex,
                segment_id,
                luma_use_tcq: params.luma_use_tcq,
                policy: params.residual_tool_policy,
                tile_offset,
            },
            frontier,
            &params.intra_tools,
            neighbours,
            #[cfg(feature = "block-evidence")]
            evidence.as_ref(),
        )?;
        let luma_tree = !frontier.is_chroma_part();
        if luma_tree {
            mv_grid.record_flags(
                mi_row,
                mi_col,
                n4w,
                n4h,
                non_inter_flag_syntax(None, frame_mv_precision(core)?),
            );
            if params.allow_intrabc {
                intrabc_state.record_block(frontier.r, frontier.c, n4w, n4h, prelude)?;
            }
        }
        return Ok(store(leaf, EntryState::Intra(command)));
    }
    let Some(neighbour_ctx) = neighbour_ctx else {
        return Err(crate::DecodeHeaderStateError::InvalidInterPartitionState.into());
    };
    if params.num_total_refs == 0 {
        return Err(crate::pipeline::malformed_tile_payload(
            tile_offset,
            SPEC_MODE_INFO,
            DecodeReferenceStateError::ReferenceListIndexOutOfRange {
                index: 0,
                list_len: 0,
            },
        ));
    }
    let skip = if segment_skips {
        1
    } else {
        let rows = work_unit.cdf_mut().tile_cdfs_mut().block_rows_mut().skip();
        let ctx = inter_skip_txfm_ctx(neighbour_ctx.skip_ctx(), skip_mode == 1);
        read_row(symbols, row_at(rows, ctx)) as u8
    };
    if !frontier.is_chroma_part() && !seg_pre_skip {
        segment_id = read_inter_segment_id(
            work_unit,
            symbols,
            segment_id_state,
            previous_segment_ids,
            sequence,
            core,
            frontier,
            n4w,
            n4h,
            false,
            skip == 1,
            tile_offset,
        )?;
        segment_id_state.record_block(frontier.r, frontier.c, n4w, n4h, segment_id);
    } else if !frontier.is_chroma_part() {
        segment_id_state.record_block(frontier.r, frontier.c, n4w, n4h, segment_id);
    }
    let _segment_scope = FrameQmSegmentScope::install(usize::from(segment_id));

    gdf_state.read_for_block(work_unit, symbols, frontier, tile_offset)?;
    cdef_state.read_for_block(
        work_unit,
        symbols,
        core,
        frontier,
        n4w,
        n4h,
        skip == 1,
        tile_offset,
    )?;
    ccso_state.read_for_block(work_unit, symbols, frontier, tile_offset)?;
    delta_q_state.read_for_block(work_unit, symbols, frontier, skip == 1, tile_offset)?;
    let block_qindex = segment_block_qindex(
        sequence,
        core,
        usize::from(segment_id),
        delta_q_state.qindex_u32(),
    );
    if skip_mode == 1 {
        return compound_path::decode_skip_mode_inter_block(
            work_unit,
            symbols,
            sink,
            frontier,
            &mut block_ctx,
            &neighbour_ctx,
            (skip, segment_id, block_qindex),
        )
        .map(|index| {
            store(
                GeneralIntraLeafMode::no_luma_mode(),
                EntryState::Slot(index),
            )
        });
    }
    let cdfs = work_unit.cdf_mut().tile_cdfs_mut();
    let tip_frame_mode = params.tip_frame_mode;
    let segment_forces_globalmv = segment_skips || segment_globalmv;
    let tip_ref = if segment_forces_globalmv {
        false
    } else {
        tip::read_reference(
            cdfs,
            symbols,
            tip_frame_mode,
            frontier,
            &neighbour_ctx,
            (n4w, n4h),
        )
    };
    let uses_compound = if !segment_forces_globalmv
        && !tip_ref
        && params.reference_select
        && is_comp_ref_allowed(n4w, n4h)
    {
        compound_path::read_reference_mode(cdfs, symbols, &neighbour_ctx, &params.ref_facts)
    } else {
        false
    };
    if uses_compound {
        return compound_path::decode_compound_inter_block(
            work_unit,
            symbols,
            sink,
            frontier,
            &mut block_ctx,
            &neighbour_ctx,
            (skip, segment_id, block_qindex),
            n4w,
            n4h,
        )
        .map(|index| {
            store(
                GeneralIntraLeafMode::no_luma_mode(),
                EntryState::Slot(index),
            )
        });
    }

    let ref_frame0: i8 = if segment_forces_globalmv {
        params.skip_segment_ref
    } else if tip_ref {
        TIP_REF_FRAME
    } else if params.num_total_refs >= 2 {
        let counts = neighbour_ctx.ref_counts();
        super::single_ref::read_single_ref(cdfs, symbols, params.num_total_refs, |ref_idx| {
            ref_count_ctx(counts, params.num_total_refs, ref_idx)
        }) as i8
    } else {
        SINGLE_REF_FRAME0
    };
    block_ctx.ref_frame0 = ref_frame0;
    let new_mv_context = new_mv_ctx_from_neighbours(&block_ctx, None, &neighbour_ctx);
    let warp_mode =
        (!tip_ref && !segment_forces_globalmv && params.allow_warpmv_mode && n4w >= 2 && n4h >= 2)
            .then(|| warp_ctx_from_neighbours(sink.mv_grid, &block_ctx, &neighbour_ctx))
            .and_then(|mode_ctx| {
                read_warp_inter_mode_syntax(
                    cdfs,
                    symbols,
                    params.force_integer_mv,
                    mode_ctx.warp_mv_count,
                )
                .map(|warp_mode| (warp_mode, mode_ctx))
            });
    if let Some((warp_mode, mode_ctx)) = warp_mode {
        let derive_wrl = n4w >= 2 && n4h >= 2;
        let use_temporal_first =
            params.temporal_first_frame && params.ref_facts.temporal_near(ref_frame0);
        let mv_config = params.mv_config(core)?;
        let motion_mode = if warp_mode == WarpInterMode::WarpNewmv {
            read_warp_newmv_motion_mode_syntax(
                cdfs,
                symbols,
                core,
                &neighbour_ctx,
                mode_ctx.warp_sample_found,
            )
        } else {
            MotionMode::DeltaWarp
        };
        let warp = match (warp_mode, motion_mode) {
            (WarpInterMode::WarpNewmv, MotionMode::ExtendWarp | MotionMode::LocalWarp) => {
                read_warp_extend_syntax(
                    cdfs,
                    symbols,
                    sequence,
                    core,
                    &neighbour_ctx,
                    mv_config,
                    motion_mode,
                    new_mv_context,
                    params.max_drl_bits_minus_1,
                    tile_offset,
                )?
            }
            (WarpInterMode::WarpNewmv, _) => read_warp_newmv_delta_syntax(
                cdfs,
                symbols,
                sequence,
                core,
                &neighbour_ctx,
                mv_config,
                frontier.b_size.index(),
                new_mv_context,
                params.max_drl_bits_minus_1,
                tile_offset,
            )?,
            (WarpInterMode::Warpmv, _) => {
                read_warpmv_delta_syntax(cdfs, symbols, mv_config, tile_offset)?
            }
        };
        let warp_interintra_mode = if warp_mode == WarpInterMode::Warpmv {
            read_warp_inter_intra_syntax(cdfs, symbols, frontier.b_size, n4w, n4h, tile_offset)?
        } else {
            None
        };
        return finish_inter_leaf(
            work_unit,
            symbols,
            sink,
            frontier,
            InterBlockSyntax {
                motion: InterMotionSyntax::Warp(WarpMotionSyntax {
                    source: warp.source,
                    ref_mv_idx: warp.ref_mv_idx as u8,
                    ref_warp_idx: warp.ref_warp_idx as u8,
                    mvd: warp.mvd,
                    extend_delta: mode_ctx.extend_delta,
                    derive_wrl,
                    use_temporal_first,
                }),
                interp: ReconInterpolationFilter::EightTap,
                precision: warp.precision,
                skip: skip == 1,
                use_amvd: false,
                tip_size_16x16: false,
                blend: mc::CompoundBlend::default(),
            },
            deferred_recon::ParsedInterBlock {
                ref_frame0,
                interintra: warp_interintra_mode,
                ..Default::default()
            },
            None,
            (n4w, n4h),
            (skip, segment_id, block_qindex),
        )
        .map(|index| {
            store(
                GeneralIntraLeafMode::no_luma_mode(),
                EntryState::Slot(index),
            )
        });
    }

    let single_mode = if segment_forces_globalmv {
        SINGLE_MODE_GLOBALMV
    } else if tip_ref {
        if read_row(symbols, cdfs.block_rows_mut().tip_pred_mode()) == 0 {
            SINGLE_MODE_NEARMV
        } else {
            SINGLE_MODE_NEWMV
        }
    } else {
        read_row(
            symbols,
            row_at(cdfs.block_rows_mut().single_mode(), new_mv_context),
        ) as u8
    };
    let use_amvd = read_use_amvd_syntax(
        cdfs,
        symbols,
        params.enable_adaptive_mvd,
        single_mode,
        neighbour_ctx.amvd_ctx(ref_frame0),
    );
    let reference_scaled = if tip_ref {
        false
    } else {
        params.ref_facts.scaled_or_restricted(ref_frame0)?
    };
    let bawp = if tip_ref {
        BawpSyntax::default()
    } else {
        read_bawp_syntax(
            cdfs,
            symbols,
            BawpParseInput {
                allow_bawp: params.allow_bawp,
                reference_scaled,
                frame_is_switch: params.frame_is_switch,
                single_mode,
                use_amvd,
                n4w,
                n4h,
                has_chroma: frontier.has_chroma,
                avail_up,
                avail_left,
            },
            tile_offset,
        )?
    };
    let bawp = params.ref_facts.bawp_with_ref_distance(bawp, ref_frame0);
    let interintra = if tip_ref || segment_forces_globalmv {
        None
    } else if !bawp.enabled {
        read_inter_intra_syntax(cdfs, symbols, core, frontier.b_size, n4w, n4h, tile_offset)?
    } else {
        None
    };
    let use_temporal_first =
        !tip_ref && params.temporal_first_frame && params.ref_facts.temporal_near(ref_frame0);

    let ref_mv_idx = if single_mode == SINGLE_MODE_NEARMV || single_mode == SINGLE_MODE_NEWMV {
        if tip_ref {
            read_tip_drl_idx(cdfs, symbols, params.max_drl_bits_minus_1, tile_offset)?
        } else {
            read_drl_idx(cdfs, symbols, new_mv_context, params.max_drl_bits_minus_1)
        }
    } else {
        0
    };
    let frame_mv_config = params.mv_config(core)?;
    let precision = read_block_mv_precision_syntax(
        cdfs,
        symbols,
        params.per_block_mv_precision,
        &neighbour_ctx,
        frame_mv_config.precision(),
        single_mode == SINGLE_MODE_NEWMV,
        use_amvd,
    )?;

    let mvd = if single_mode == SINGLE_MODE_NEWMV {
        let config = MvReadConfig::inter(precision.mv_precision);
        if use_amvd {
            let magnitude = read_newmv_amvd_block_mvd(cdfs, symbols, tile_offset)?;
            apply_inter_mvd_signs(magnitude, symbols, tile_offset, config, false, 1)?
        } else {
            let magnitude = read_newmv_block_mvd_magnitude(cdfs, symbols, tile_offset, config)?;
            apply_inter_mvd_signs(
                magnitude,
                symbols,
                tile_offset,
                config,
                mvd_sign_derivation_block_scope_allowed(
                    if interintra.is_some() {
                        MotionMode::InterIntra
                    } else {
                        MotionMode::Simple
                    },
                    false,
                    None,
                ) && inter_mvd_sign_derivation_allowed(
                    params.mvd_sign_derive,
                    single_mode,
                    use_amvd,
                    config,
                ),
                1,
            )?
        }
    } else {
        MotionVector::ZERO
    };
    let interp = if tip_ref {
        ReconInterpolationFilter::EightTapSharp
    } else {
        let interp_ctx = neighbour_ctx.interp_filter_ctx(ref_frame0, false);
        resolve_interp_filter(
            cdfs,
            symbols,
            params.frame_interpolation_filter,
            single_inter_needs_interp_filter(n4w, n4h, single_mode),
            interp_ctx,
        )?
    };
    let tip_uses_16x16_units = tip_ref
        && tip::reference_uses_16x16_units(
            n4w,
            n4h,
            sequence
                .inter
                .as_ref()
                .is_some_and(|tools| tools.enable_tip_refinemv),
        );
    finish_inter_leaf(
        work_unit,
        symbols,
        sink,
        frontier,
        InterBlockSyntax {
            motion: InterMotionSyntax::Single(SingleMotionSyntax {
                mode: single_mode,
                tip_ref,
                ref_mv_idx: ref_mv_idx as u8,
                mvd,
                use_temporal_first,
            }),
            interp,
            precision,
            skip: skip == 1,
            use_amvd,
            tip_size_16x16: tip_ref && tip_uses_16x16_units,
            blend: mc::CompoundBlend::default(),
        },
        deferred_recon::ParsedInterBlock {
            ref_frame0,
            bawp,
            interintra,
            ..Default::default()
        },
        tip_ref.then_some(crate::filters::deblock::DeblockSubPuSize::square(
            if tip_uses_16x16_units { 16 } else { 8 },
        )),
        (n4w, n4h),
        (skip, segment_id, block_qindex),
    )
    .map(|index| {
        store(
            GeneralIntraLeafMode::no_luma_mode(),
            EntryState::Slot(index),
        )
    })
}

/// An encoder candidate's block before § 7.12 resolution writes its motion.
const fn parsed_inter_block(
    ref_frame0: i8,
    ref_frame1: Option<i8>,
    interp: ReconInterpolationFilter,
) -> InterBlock {
    InterBlock {
        ref_frame0,
        ref_frame1,
        mv: MotionVector::ZERO,
        mv1: MotionVector::ZERO,
        interp,
        warp_params: [None, None],
        bawp: BawpSyntax {
            enabled: false,
            explicit: false,
            explicit_scale_positive: false,
            list_index: 0,
            ref_dist_gt4: false,
            chroma: false,
            avail_up: false,
            avail_left: false,
        },
        interintra: None,
        compound_blend: mc::CompoundBlend::average_with_implicit_mask(false),
        optflow_distances: None,
        residual: None,
    }
}

/// The part every inter leaf shares once its mode info is read: the residual,
/// the filter, IntraBC and neighbour-flag records, then the leaf's command,
/// written once into its row slot.
#[expect(clippy::too_many_arguments)]
fn finish_inter_leaf(
    work_unit: &mut DecodeTileWorkUnit,
    symbols: &mut SymbolDecoder<'_>,
    sink: &mut InterLeafSink<'_>,
    frontier: &DecodeBlockFrontier,
    syntax: InterBlockSyntax,
    mut block: deferred_recon::ParsedInterBlock,
    sub_pu_size: Option<crate::filters::deblock::DeblockSubPuSize>,
    (n4w, n4h): (usize, usize),
    (skip, segment_id, block_qindex): (u8, u8, u32),
) -> Result<u32> {
    let InterLeafSink {
        sequence,
        core,
        params,
        tile_offset,
        ref mut coeff_ctx,
        ref mut luma_tx_types,
        ref mut residual_blocks,
        ref mut residual_arena,
        ref mut intrabc_state,
        ref mut mv_grid,
        ref mut filter_records,
        ref mut slots,
        sb_has_intrabc: _,
    } = *sink;
    let lossless = work_unit
        .coeff_frame_facts()
        .lossless_for_segment(usize::from(segment_id))
        .unwrap_or(false);
    let residual = if skip == 0 {
        Some(read_inter_residual(
            work_unit,
            symbols,
            coeff_ctx,
            luma_tx_types,
            residual_blocks,
            residual_arena,
            sequence,
            core,
            frontier,
            n4w,
            n4h,
            params.mi_rows,
            params.mi_cols,
            lossless,
            params.residual_tool_policy,
            tile_offset,
        )?)
    } else {
        reset_inter_skip_coeff_contexts(
            coeff_ctx,
            frontier,
            n4w,
            n4h,
            block_chroma_subsampling(sequence.general.chroma_format_idc),
        )?;
        None
    };
    filter_records.defer_inter_leaf(
        frontier,
        residual.as_ref(),
        sub_pu_size,
        block_qindex,
        lossless,
    );
    if params.allow_intrabc {
        intrabc_state.record_block(
            frontier.r,
            frontier.c,
            n4w,
            n4h,
            IntrabcBlockPrelude::from_use_skip(IntrabcUseSkip {
                use_intrabc: false,
                skip_flag: skip == 1,
            })
            .mark_inter(),
        )?;
    }
    let flags = syntax.flag_syntax(block.ref_frame0);
    block.residual = residual;
    let placed = placed_inter_block_at(
        frontier,
        (
            work_unit.mi_row_range().start as usize,
            work_unit.mi_col_range().start as usize,
        ),
        (n4w, n4h),
        sequence.general.chroma_format_idc != ChromaFormatIdc::Monochrome,
        block,
    )?;
    let leaf = mv_grid.record_flags(frontier.r, frontier.c, n4w, n4h, flags);
    let index = slots.len() as u32;
    slots.extend(core::iter::once_with(|| {
        tile::LeafSlot::PendingInter(deferred_recon::PendingInterCommand {
            placed,
            syntax,
            segment_id,
            qindex: block_qindex,
            leaf,
        })
    }));
    Ok(index)
}

/// The neighbour flags of a non-inter leaf, or of an IntraBC leaf with its
/// skip flag.
pub(super) fn non_inter_flag_syntax(
    intrabc_skip: Option<bool>,
    frame_precision: u8,
) -> NeighbourFlagSyntax {
    let mut syntax = NeighbourFlagSyntax {
        interp_filter: interp_filter_no_neighbour_ctx(false) as u8,
        precision: BlockPrecisionRecord::explicit(frame_precision),
        ..NON_INTER_FLAG_SYNTAX
    };
    if let Some(skip) = intrabc_skip {
        syntax.is_inter = true;
        syntax.ref_frame0 = INTRABC_REF_FRAME;
        syntax.skip = skip;
    }
    syntax
}

const fn inter_skip_txfm_ctx(neighbour_skip_ctx: usize, skip_mode: bool) -> usize {
    neighbour_skip_ctx + if skip_mode { 3 } else { 0 }
}

pub(crate) fn is_comp_ref_allowed(n4w: usize, n4h: usize) -> bool {
    n4w.min(n4h) >= 2 || (n4w == 1 && n4h >= 4) || (n4h == 1 && n4w >= 4)
}

const fn leaf_uses_general_intra(
    frame_is_intra: bool,
    is_luma_part: bool,
    is_chroma_part: bool,
) -> bool {
    frame_is_intra || is_luma_part || is_chroma_part
}

fn sequence_enables_ibp(sequence: &SequenceHeader) -> bool {
    sequence
        .intra
        .as_ref()
        .is_some_and(|intra| intra.enable_ibp)
}

mod bru;
mod compound_path;
pub(super) use compound_path::FrameRefFacts;
mod deferred_recon;
pub(super) mod encoder_leaf;
mod filter_records;
mod frame_parse;
pub(crate) use frame_parse::{InterFrameParse, InterFrameParser, PendingFilterAttach};
pub(in crate::prediction::inter) use frame_parse::{
    PausedTile, TileParseStep, prepare_scheduled_recon,
};
pub(crate) use tile::{ScheduledTileRecon, ScheduledTileWorkspace};
mod bawp_syntax;
mod interintra;
pub(super) use bawp_syntax::{
    BawpParseInput, bawp_signal_allowed, explicit_bawp_context, read_bawp_syntax,
};
mod intrabc;
pub(crate) use intrabc::global_intrabc_enabled;
mod pixel_commit;
mod prediction;
mod residual;
pub(crate) use residual::inter_residual_units;
mod resolve;
mod row_gate;
pub(crate) use row_gate::{RowReferenceBounds, bounds_satisfied};
mod syntax;
mod temporal;
mod tile;
pub(super) mod tip;
pub(crate) use tip::{TipOutputStages, TipSpares, deblock_output as deblock_tip_output};
mod warp;

use self::interintra::predict_interintra_planes;
use self::prediction::placed_inter_block_at;
use self::resolve::{
    CompoundJointMvProjection, CompoundMotionSyntax, InterBlockSyntax, InterMotionSyntax,
    MvResolutionState, PendingIntrabcBlock, SingleMotionSyntax, WarpDeltaSyntax, WarpModelSource,
    WarpMotionSyntax, pending_intrabc_leaf, resolve_parsed_leaves,
};
use self::syntax::{
    effective_force_integer_mv, interp_filter_symbol, lowered_pred_mv,
    read_block_mv_precision_syntax, read_drl_idx, read_drl_idx_from, read_skip_drl_idx,
    read_skip_mode_syntax, read_tip_drl_idx, read_use_amvd_syntax, resolve_interp_filter,
    use_per_block_mv_precision,
};
pub(crate) use self::syntax::{frame_mv_precision, interp_filter_no_neighbour_ctx};
use self::tile::EntryState;
#[cfg(test)]
pub(super) use self::tip::tip_allowed_for_block_indices;
use self::warp::{
    frame_mvd_sign_derivation_allowed, inter_mv_read_config, inter_mvd_sign_derivation_allowed,
    local_warp_estimation, mvd_sign_derivation_block_scope_allowed, read_warp_extend_syntax,
    read_warp_inter_intra_syntax, read_warp_inter_mode_syntax, read_warp_newmv_delta_syntax,
    read_warp_newmv_motion_mode_syntax, read_warpmv_delta_syntax, read_wedge_mode_syntax,
};

use self::residual::{InterLumaTxTypeMap, read_inter_residual, reset_inter_skip_coeff_contexts};

fn read_inter_intra_syntax(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    core: &FrameHeaderCore,
    b_size: BlockSize,
    n4w: usize,
    n4h: usize,
    tile_offset: ByteOffset,
) -> Result<Option<InterIntraPrediction>> {
    let frame_enables_interintra = core
        .inter
        .as_ref()
        .and_then(|inter| inter.frame_enabled_motion_modes)
        .is_some_and(|modes| modes[splot_core::headers::frame::INTERINTRA]);
    read_inter_intra_syntax_enabled(
        cdfs,
        symbols,
        frame_enables_interintra,
        b_size,
        n4w,
        n4h,
        tile_offset,
    )
}

fn read_inter_intra_syntax_enabled(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    frame_enables_interintra: bool,
    b_size: BlockSize,
    n4w: usize,
    n4h: usize,
    tile_offset: ByteOffset,
) -> Result<Option<InterIntraPrediction>> {
    let b_size = b_size.index();
    if !frame_enables_interintra || b_size < BLOCK_8X8 || n4w.max(n4h) > CHUNK_64_N4 {
        return Ok(None);
    }
    let bsize_group = usize::from(SIZE_GROUP_LOOKUP[b_size]);
    if read_row(
        symbols,
        row_at(cdfs.block_rows_mut().inter_intra(), bsize_group),
    ) == 0
    {
        return Ok(None);
    }

    warp::read_active_inter_intra_tail(cdfs, symbols, bsize_group, b_size, tile_offset)
}

fn single_inter_needs_interp_filter(n4w: usize, n4h: usize, single_mode: u8) -> bool {
    !(n4w >= 2 && n4h >= 2 && single_mode == SINGLE_MODE_GLOBALMV)
}

fn symbol_read_error(
    error: BlockSymbolTraceReadError,
    tile_offset: ByteOffset,
) -> crate::error::DecodeError {
    match error {
        BlockSymbolTraceReadError::Cdf(_)
        | BlockSymbolTraceReadError::Symbol(splot_core::Error::InvalidSymbolCdf { .. }) => {
            crate::DecodeHeaderStateError::InvalidInterBlockModeState.into()
        }
        BlockSymbolTraceReadError::Symbol(error) => {
            crate::pipeline::malformed_tile_payload(tile_offset, SPEC_MODE_INFO, error)
        }
    }
}

fn map_inter_multiblock_error(
    error: GeneralIntraMultiblockError<crate::error::DecodeError>,
    tile_offset: ByteOffset,
) -> crate::error::DecodeError {
    match error {
        GeneralIntraMultiblockError::Walk(GeneralIntraTreeWalkError::Leaf(error)) => error,
        GeneralIntraMultiblockError::Setup(TilePartitionFrontierError::Traversal(error))
        | GeneralIntraMultiblockError::Walk(GeneralIntraTreeWalkError::Traversal(error)) => {
            map_inter_partition_traversal_error(error, tile_offset)
        }
        GeneralIntraMultiblockError::Setup(
            TilePartitionFrontierError::MissingFact { .. }
            | TilePartitionFrontierError::MiSizeState(_)
            | TilePartitionFrontierError::UnexpectedFrontier { .. },
        )
        | GeneralIntraMultiblockError::Walk(GeneralIntraTreeWalkError::MiSize(_)) => {
            crate::DecodeHeaderStateError::InvalidInterPartitionState.into()
        }
    }
}

fn map_inter_partition_traversal_error(
    error: TilePartitionTraversalError,
    tile_offset: ByteOffset,
) -> crate::error::DecodeError {
    match error {
        TilePartitionTraversalError::Allocation(_) => {
            inter_allocation!("inter partition traversal state")
        }
        TilePartitionTraversalError::Limit(source) => crate::error::DecodeError::Limit { source },
        TilePartitionTraversalError::Decision(error) if error.is_source_read_failure() => {
            crate::pipeline::malformed_tile_payload(tile_offset, "5.20.3.2", error)
        }
        TilePartitionTraversalError::Unsupported(
            TilePartitionTraversalUnsupported::ReadLoopRestoration,
        ) => crate::pipeline::unsupported_feature_at(
            "inter_partition_loop_restoration",
            tile_offset,
            "inter partition traversal does not support this loop-restoration syntax",
            "5.20.10.4",
        ),
        TilePartitionTraversalError::MissingSdpLumaModeState { r, c } => {
            crate::DecodeHeaderStateError::MissingSdpLumaModeState {
                mi_row: r,
                mi_col: c,
            }
            .into()
        }
        TilePartitionTraversalError::Symbol(splot_core::Error::InvalidSymbolCdf { .. })
        | TilePartitionTraversalError::LoopRestorationSymbol(
            splot_core::Error::InvalidSymbolCdf { .. },
        )
        | TilePartitionTraversalError::BlockDecoded(_)
        | TilePartitionTraversalError::IntraFactsState(_)
        | TilePartitionTraversalError::Size(_)
        | TilePartitionTraversalError::Allowed(_)
        | TilePartitionTraversalError::Decision(_)
        | TilePartitionTraversalError::Cdf(_)
        | TilePartitionTraversalError::CoordinateUnderflow { .. }
        | TilePartitionTraversalError::CoordinateOverflow { .. }
        | TilePartitionTraversalError::CoordinateOffsetOverflow { .. }
        | TilePartitionTraversalError::InvalidLoopRestorationUnitSize { .. }
        | TilePartitionTraversalError::InvalidPartitionSubsize { .. }
        | TilePartitionTraversalError::InvalidRegionType { .. }
        | TilePartitionTraversalError::TooManyChildCalls
        | TilePartitionTraversalError::MissingIntraLumaModeState { .. } => {
            crate::DecodeHeaderStateError::InvalidInterPartitionState.into()
        }
        TilePartitionTraversalError::Symbol(error) => {
            crate::pipeline::malformed_tile_payload(tile_offset, "5.20.3.1", error)
        }
        TilePartitionTraversalError::LoopRestorationSymbol(error) => {
            crate::pipeline::malformed_tile_payload(tile_offset, "5.20.10.5", error)
        }
    }
}

#[cfg(test)]
#[path = "block_tests.rs"]
mod tests;
