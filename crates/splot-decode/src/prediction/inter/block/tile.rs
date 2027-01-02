// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Tile-local block decode and reconstruction.

use std::ops::Range;

use parking_lot::Mutex;
use splot_recon::{CurrentFrameSurface, PlaneId, ReconError};

use super::super::MotionFieldHandle;
use super::*;
use crate::prediction::TileGridConstructionError;
use crate::support::decode_buffers::DecodeBuffers;
use crate::tile::block_context::FrameTileCtx;

mod admission;
#[cfg(feature = "block-evidence")]
mod evidence;
pub use admission::{ScheduledTileRecon, ScheduledTileWorkspace};
pub(super) use admission::{prepare_scheduled_tile, project_temporal_band};

type TileFilters = (CdefState, GdfState, CcsoState);

pub(super) enum EntryState {
    Intra(crate::pipeline::general_intra::GeneralIntraReconCommand),
    Inter(u32, prediction::InterPlacement),
    Intrabc(u32),
    OutOfFrame,
    Spent,
}

pub(super) enum LeafSlot {
    PendingIntrabc(u32),
    PendingInter(deferred_recon::PendingInterBlock),
    Inter(deferred_recon::ResolvedInter),
    Intrabc(u32),
}

#[derive(Default)]
enum GeometryState {
    #[default]
    Unpublished,
    Spare(Arc<TileGeometry>),
    Published(Arc<TileGeometry>),
}

inter_structs! {
    pub(super) struct TileDecodeOutput {
        pub(super) cdef_state: CdefState, pub(super) gdf_state: GdfState,
        pub(super) ccso_state: CcsoState, pub(super) motion_field: TemporalMotionField,
    }
    #[derive(Default)]
    pub(super) struct TileFilterRecords {
        pub(super) needs: crate::filters::wienerns_lr::FilterRecordNeeds,
        pub(super) deblock_blocks: Vec<crate::filters::deblock::DeblockBlock>,
        pub(super) chroma_deblock_blocks: crate::filters::deblock::ChromaDeblockRecords,
        pub(super) tx_skip_records: Vec<crate::filters::wienerns_lr::WienerNsLrTxSkipTransformRecord>,
    }
    #[derive(Clone)]
    pub(crate) struct TileWalkParams {
        #[cfg(feature = "block-evidence")]
        pub(super) block_evidence: Option<crate::block_evidence::BlockEvidenceRecorder>,
        pub(super) filter_record_needs: crate::filters::wienerns_lr::FilterRecordNeeds,
        pub(super) limits: crate::DecodeLimits,
        pub(super) mi_rows: usize, pub(super) mi_cols: usize, pub(super) sb_h4: usize,
        pub(super) max_drl_bits_minus_1: u32,
        pub(super) frame_interpolation_filter: FrameInterpolationFilter,
        pub(super) num_total_refs: usize, pub(super) reference_select: bool,
        pub(super) num_same_ref_compound: u8, pub(super) luma_use_tcq: bool,
        pub(super) residual_use_ddt: bool, pub(super) bit_depth: BitDepth,
        pub(super) enable_adaptive_mvd: bool, pub(super) allow_bawp: bool,
        pub(super) allow_warpmv_mode: bool, pub(super) allow_intrabc: bool,
        pub(super) allow_local_intrabc: bool, pub(super) frame_is_switch: bool,
        pub(super) temporal_first_frame: bool,
        pub(super) tip_ref_pair: Option<(i8, i8)>,
        pub(super) intra_tools: crate::pipeline::general_intra::GeneralIntraFrameTools,
        pub(super) segment_skip: u16, pub(super) segment_globalmv: u16,
        pub(super) skip_segment_ref: i8, pub(super) seg_pre_skip: bool,
        pub(super) skip_mode_present: bool, pub(super) tip_frame_mode: TipFrameMode,
        pub(super) force_integer_mv: bool, pub(super) record_motion: bool,
        pub(super) mv_config: Option<super::super::read_mv::MvReadConfig>,
        pub(super) mvd_sign_derive: bool, pub(super) per_block_mv_precision: bool,
        pub(super) ref_facts: super::compound_path::FrameRefFacts,
        pub(crate) bru_modes: Option<Arc<crate::filters::bru::BruModeMap>>,
    }
    pub(super) struct TileDecodeContext['a, T: ReconSample] {
        sequence: &'a SequenceHeader, core: &'a FrameHeaderCore,
        reference: &'a InterReferenceState<T>, ref_frame_idx: &'a [u32], params: &'a TileWalkParams,
    }
    #[derive(Clone, Copy)]
    pub(super) struct TileParseContext['a] {
        sequence: &'a SequenceHeader, core: &'a FrameHeaderCore,
        params: &'a TileWalkParams, previous_segment_ids: Option<&'a FrameSegmentIdMap>,
    }
    pub(super) struct TileParser {
        walk: Option<GeneralIntraPartitionTreeCursor>,
        coeff_ctx: TileCoeffContextState, luma_tx_types: InterLumaTxTypeMap,
        delta_q_state: DeltaQState, mv_grid: NeighbourMvGrid, frame: FrameTileCtx,
        filter_records: TileFilterRecords,
        output: TileParserOutput, parser_ordinal: usize, numbering: Option<UnitNumbering>, tile: usize,
        flushed_cdef: usize, flushed_gdf: usize, flushed_ccso: usize,
    }
    #[derive(Clone, Copy)]
    struct UnitNumbering {
        sb_row0: usize, sb_col0: usize, tile_sb_cols: usize,
        frame_sb_cols: usize, tile_sbs: usize, trailing: Option<usize>,
    }
    struct TileParserOutput {
        cdef_state: CdefState, gdf_state: GdfState, ccso_state: CcsoState,
        segment_id_state: TileSegmentIdState,
        traversal: crate::bitstream::tile_payload::TileTraversalStorage,
    }
    #[derive(Default)]
    struct TileResolveState {
        ref_mv_bank: Option<super::super::find_mv_stack::RefMvBank>,
        warp_param_bank: super::super::find_mv_stack::WarpParamBank,
        ibc_local: crate::filters::wienerns_lr::intrabc_mv_valid::TileLocalIbcSlot,
    }
    pub(super) struct ReconRowEntry { pub(super) publication: DecodedLeafPublication, pub(super) state: EntryState }
    #[derive(Clone)]
    pub(super) struct ReconSuperblock {
        pub(super) origin: [usize; 2], pub(super) entries: Range<usize>,
        pub(super) allow_extra_ibc_range: bool, pub(super) bru_inactive: bool,
    }
    struct ScheduledRow[T: ReconSample] {
        row: ReconRow, surface: Option<splot_recon::OwnedFrameRect<T>>, surface_written: bool, motion_folded: bool,
    }
    #[cfg_attr(test, derive(Default))]
    pub(crate) struct InterReconScratchPool[T: ReconSample] {
        workers: Vec<Mutex<deferred_recon::InterReconScratch<T>>>,
        surfaces: Mutex<Vec<splot_recon::OwnedFrameRect<T>>>,
    }
    #[derive(Default)]
    pub(crate) struct TileParsePool {
        states: Vec<TileParseState>,
        finished: Vec<(crate::bitstream::tile_payload::TileTraversalStorage, Option<TileFilters>)>,
    }
    #[derive(Default)]
    pub(super) struct TileParseState {
        luma_tx_types: InterLumaTxTypeMap, mv_grid: NeighbourMvGrid,
        coeff_ctx: TileCoeffContextState, filter_records: TileFilterRecords,
        traversal: crate::bitstream::tile_payload::TileTraversalStorage,
        pub(super) spent_filters: Option<TileFilters>,
    }
    #[derive(Default)]
    struct TileParseScratch {
        parse: TileParseState, row_buffers: ReconRow, superblocks: Vec<ReconSuperblock>,
        temporal: Vec<TemporalMotionBlock>, resolve_state: Option<Box<TileResolveState>>,
    }
    #[derive(Default)]
    pub(in crate::prediction::inter) struct TileDecodeScratch[T: ReconSample] {
        parse: TileParseScratch, ordered: Box<deferred_recon::InterReconScratch<T>>,
    }
    pub(in crate::prediction::inter) struct ParsedTile { unit_count: usize, output: TileParserOutput }
    pub(crate) struct TileGeometry {
        pub(super) mi_rows: Range<usize>, pub(super) mi_cols: Range<usize>,
        pub(super) unit_count: usize, pub(super) tiles: Vec<GeometryTile>,
    }
    pub(super) struct GeometryTile {
        pub(super) tile_offset: ByteOffset, pub(super) mi_rows: Range<usize>, pub(super) mi_cols: Range<usize>,
    }
    #[derive(Default)]
    struct ParsedRows { slots: Vec<Option<ReconRow>>, prefix: usize }
    #[derive(Default)]
    pub(crate) struct ParseProgress {
        pub(in crate::prediction::inter) jobs: Mutex<Vec<Option<super::frame_parse::TileJobSlot>>>,
        buffers: Option<Arc<DecodeBuffers>>, finished: splot_parallel::WatermarkCell,
        rows: Mutex<ParsedRows>, geometry: Mutex<GeometryState>,
        pub(in crate::prediction::inter::block) next_batch: Mutex<usize>,
        publication: Mutex<crate::filters::wienerns_lr::FrameFilterRecords>,
        stream: Mutex<Option<Arc<crate::filters::wienerns_lr::recon::StreamingFilterState>>>,
    }
    #[derive(Default)]
    pub(crate) struct ReconRow {
        #[cfg(test)]
        owner: std::sync::Weak<DecodeBuffers>,
        pub(super) ordinal: usize, pub(super) tile: usize,
        pub(super) superblock: Option<ReconSuperblock>,
        pub(super) residual_coeffs: Vec<i32>, pub(super) entries: Vec<ReconRowEntry>,
        pub(super) slots: Vec<LeafSlot>, pub(super) warps: Vec<super::super::WarpParams>,
        pub(super) intrabc_pending: Vec<PendingIntrabcBlock>, pub(super) intrabc_resolved: Vec<intrabc::IntrabcReconCommand>,
        pub(super) residual_blocks: Vec<InterResidualBlock>,
        pub(super) residual_planes: crate::residual::pipeline::ResidualPlaneArena,
        pub(super) has_intrabc: bool, pub(super) has_inter: bool, precompute_error: Option<(usize, crate::DecodeError)>,
    }
}

impl TileWalkParams {
    inter_fns! {
        pub(super) fn frame_mv_precision(&self) -> u8 => self.mv_config.map_or(0, super::super::read_mv::MvReadConfig::precision);
        pub(super) fn mv_config(&self, core: &FrameHeaderCore) -> Result<super::super::read_mv::MvReadConfig> =>
            self.mv_config.map_or_else(|| super::inter_mv_read_config(core), Ok);
        pub(super) fn parse_context['a](&'a self, sequence: &'a SequenceHeader, core: &'a FrameHeaderCore, previous_segment_ids: Option<&'a SegmentIdMapHandle>) -> TileParseContext<'a> => TileParseContext {
            sequence, core, params: self,
            previous_segment_ids: super::super::previous_segment_ids(previous_segment_ids, self.mi_rows, self.mi_cols).map(Arc::as_ref),
        };
        pub(super) fn context['a, T: ReconSample](&'a self, sequence: &'a SequenceHeader, core: &'a FrameHeaderCore, reference: &'a InterReferenceState<T>, ref_frame_idx: &'a [u32]) -> TileDecodeContext<'a, T> =>
            TileDecodeContext { sequence, core, reference, ref_frame_idx, params: self };
    }
}

impl<'a, T: ReconSample> TileDecodeContext<'a, T> {
    inter_fns! {
        fn recon(&self, tile_offset: ByteOffset, temporal: &'a TemporalMvContext) -> deferred_recon::ReconShared<'a, T> => deferred_recon::ReconShared::new(
            tile_offset, temporal, self.reference, (self.ref_frame_idx, &self.params.ref_facts),
            self.sequence, self.core, self.params.luma_use_tcq, self.params.residual_use_ddt, self.params.bit_depth,
        );
    }
}

impl<'payload> crate::bitstream::tile_payload::LeafDecoder<'payload>
    for super::BlockDecodeContext<'_>
{
    type Command = ();
    type Error = crate::DecodeError;

    fn decode_leaf(
        &mut self,
        work_unit: &mut DecodeTileWorkUnit,
        symbols: &mut SymbolDecoder<'payload>,
        frontier: &DecodeBlockFrontier,
        neighbours: crate::bitstream::tile_payload::LeafNeighbours<'_>,
        leaf_mode: &mut crate::bitstream::tile_payload::GeneralIntraLeafMode,
    ) -> Result<()> {
        #[cfg(test)]
        crate::prediction::inter::find_mv_stack::neighbour_state_tests::observe_leaf(
            frontier,
            &neighbours,
            self.sink.mv_grid,
            self.sink.params.sb_h4,
            self.sink.core.frame_is_intra == Some(true),
        );
        #[cfg(feature = "block-evidence")]
        let entropy = self
            .evidence(work_unit.tile_num() as usize)
            .and_then(|evidence| evidence.start_entropy(frontier));
        let mut parse_leaf = |work_unit: &mut DecodeTileWorkUnit,
                              symbols: &mut SymbolDecoder<'_>| {
            if frontier.bru_active() {
                decode_block(work_unit, symbols, frontier, self, neighbours, leaf_mode)
            } else {
                super::bru::decode_bru_leaf(work_unit, symbols, frontier, self)
            }
        };
        #[cfg(feature = "block-evidence")]
        let leaf = if let Some((scope, observer)) = entropy {
            if let crate::block_evidence::BlockEntropyScope::Transform(transform) = scope {
                work_unit.entropy_transform = Some(transform);
            }
            let leaf = symbols.with_entropy_observer(&observer, |symbols| {
                symbols.set_entropy_observation_active(work_unit.entropy_transform.is_none());
                parse_leaf(work_unit, symbols)
            });
            work_unit.entropy_transform = None;
            if let Some(evidence) = self.evidence(work_unit.tile_num() as usize) {
                evidence.finish_entropy(scope, work_unit.tile_size(), observer);
            }
            leaf
        } else {
            parse_leaf(work_unit, symbols)
        };
        #[cfg(not(feature = "block-evidence"))]
        let leaf = parse_leaf(work_unit, symbols);
        leaf?;
        #[cfg(feature = "block-evidence")]
        if let Some(evidence) = self.evidence(work_unit.tile_num() as usize) {
            evidence::observe_leaf(evidence, self, frontier);
        }
        Ok(())
    }

    #[cfg(feature = "block-evidence")]
    fn evidence(&self, tile: usize) -> Option<crate::block_evidence::BlockEvidenceTile<'_>> {
        self.sink
            .params
            .block_evidence
            .as_ref()
            .and_then(|evidence| evidence.tile(tile))
    }

    #[cfg(feature = "block-evidence")]
    fn set_evidence_parent(
        &mut self,
        parent: Option<crate::bitstream::tile_payload::TilePartitionCall>,
    ) {
        self.evidence_parent = parent;
    }

    #[inline]
    fn wants_out_of_frame_partitions(&self) -> bool {
        self.sink.params.allow_local_intrabc
    }

    fn on_out_of_frame_partition(&mut self, publication: DecodedLeafPublication) {
        if self.sink.params.allow_local_intrabc {
            self.sink
                .entries
                .push(ReconRowEntry::new(publication, EntryState::OutOfFrame));
        }
    }
}

impl UnitNumbering {
    inter_fns! {
        fn ordinal(self, unit: usize) -> usize => if unit >= self.tile_sbs { self.trailing.unwrap_or(usize::MAX) }
            else { (self.sb_row0 + unit / self.tile_sb_cols) * self.frame_sb_cols + self.sb_col0 + unit % self.tile_sb_cols };
    }
}

impl TileParser {
    inter_fns! {
        fn at_row_start(&self) -> bool => self.walk.as_ref().is_none_or(GeneralIntraPartitionTreeCursor::at_row_start);
        pub(super) fn is_exhausted(&self) -> bool => self.walk.as_ref().is_none_or(GeneralIntraPartitionTreeCursor::is_exhausted);
        fn new(
            tile: &mut DecodeTileWorkUnit, context: &TileParseContext<'_>,
            cdef_state: CdefState, gdf_state: GdfState, ccso_state: CcsoState,
            mut parse: TileParseState, grid_mode: NeighbourGridMode,
        ) -> Result<Self> => {
            let tile_offset = tile.tile_byte_span().start;
            let chroma = context.sequence.general.chroma_format_idc;
            let tile_rows = tile.mi_row_range().start as usize..(tile.mi_row_range().end as usize).min(context.params.mi_rows);
            let tile_cols = tile.mi_col_range().start as usize..(tile.mi_col_range().end as usize).min(context.params.mi_cols);
            parse.coeff_ctx.reset_for_tile_chroma(tile_rows.clone(), tile_cols.clone(), chroma).map_err(|e| inter_tile_coeff_context_error(&e))?;
            let delta_q_state = DeltaQState::new(context.sequence, context.core)?;
            let segment_id_state = if let Some(seg) = context.core.segmentation_params.as_ref().filter(|s| s.segmentation_enabled) {
                let prediction_rows = (seg.segmentation_update_map && seg.segmentation_temporal_update).then_some(context.params.sb_h4);
                TileSegmentIdState::new_for_tile(tile_rows.clone(), tile_cols.clone(), prediction_rows).map_err(|e| inter_tile_segment_id_error(&e))?
            } else { TileSegmentIdState::disabled() };
            if frame_uses_mv_grid(context.core, context.params) {
                parse.mv_grid.reset_for_tile(tile_rows.clone(), tile_cols.clone(), context.params.sb_h4, grid_mode).map_err(|e| inter_tile_grid_error(&e, "inter parser MV grid"))?;
            }
            parse.filter_records.needs = context.params.filter_record_needs; parse.filter_records.clear();
            let walk = GeneralIntraPartitionTreeCursor::for_tile(tile, context.sequence, context.core, context.params.limits, core::mem::take(&mut parse.traversal))
                .map_err(|e| map_inter_frontier_error(e, tile_offset))?;
            Ok(Self {
                walk: Some(walk), coeff_ctx: parse.coeff_ctx, luma_tx_types: parse.luma_tx_types,
                delta_q_state, mv_grid: parse.mv_grid,
                frame: FrameTileCtx::new(context.params.mi_cols, context.params.mi_rows, context.params.bit_depth, chroma)
                    .with_tile_bounds(tile_rows.start, tile_cols.start, tile_cols.end),
                filter_records: parse.filter_records,
                output: TileParserOutput { cdef_state, gdf_state, ccso_state, segment_id_state, traversal: crate::bitstream::tile_payload::TileTraversalStorage::default() },
                parser_ordinal: 0, numbering: None, tile: tile.tile_num() as usize,
                flushed_cdef: 0, flushed_gdf: 0, flushed_ccso: 0,
            })
        };
        pub(super) fn fill_next_unit(&mut self, symbols: &mut SymbolDecoder<'_>, tile: &mut DecodeTileWorkUnit, context: &TileParseContext<'_>, recon_row: &mut ReconRow, mut sync_superblocks: Option<&mut Vec<ReconSuperblock>>) -> Result<bool> => {
            let tile_offset = tile.tile_byte_span().start;
            recon_row.ordinal = self.numbering.map_or(self.parser_ordinal, |n| n.ordinal(self.parser_ordinal));
            recon_row.tile = self.tile;
            recon_row.superblock = None;
            recon_row.has_intrabc = false;
            recon_row.has_inter = false;
            recon_row.precompute_error = None;
            self.parser_ordinal = self.parser_ordinal.saturating_add(1);
            recon_row.residual_planes.frame = self.frame;
            let walk = self.walk.as_mut().ok_or(DecodeHeaderStateError::InvalidInterTileTraversalState)?;
            let mut block_context = super::BlockDecodeContext {
                sink: super::InterLeafSink {
                    sequence: context.sequence, core: context.core, params: context.params, tile_offset,
                    coeff_ctx: &mut self.coeff_ctx, luma_tx_types: &mut self.luma_tx_types,
                    residual_blocks: &mut recon_row.residual_blocks, residual_arena: &mut recon_row.residual_coeffs,
                    mv_grid: &mut self.mv_grid, filter_records: &mut self.filter_records, slots: &mut recon_row.slots, intrabc_pending: &mut recon_row.intrabc_pending, entries: &mut recon_row.entries, sb_mask: walk.sb_mask(),
                    sb_has_intrabc: false, sb_has_inter: false,
                },
                previous_segment_ids: context.previous_segment_ids,
                gdf_state: &mut self.output.gdf_state, cdef_state: &mut self.output.cdef_state,
                ccso_state: &mut self.output.ccso_state, delta_q_state: &mut self.delta_q_state,
                segment_id_state: &mut self.output.segment_id_state,
                #[cfg(feature = "block-evidence")] evidence_parent: None,
                arena: &mut recon_row.residual_planes,
            };
            let mut on_published = |_: DecodedLeafPublication, ()| {};
            let more = loop {
                block_context.sink.sb_has_intrabc = false;
                block_context.sink.sb_has_inter = false;
                let first = block_context.sink.entries.len();
                let Some(origin) = walk.decode_next_superblock(tile, symbols, &mut block_context, &mut on_published)
                    .map_err(|e| map_inter_tree_walk_error(e, tile_offset))? else { break false; };
                if let Some(sb) = ReconSuperblock::new(origin, first..block_context.sink.entries.len(), walk.allow_extra_ibc_range(), walk.bru_mode() == crate::bitstream::tile_payload::BRU_INACTIVE) {
                    if block_context.sink.sb_has_intrabc { recon_row.has_intrabc = true; }
                    if block_context.sink.sb_has_inter { recon_row.has_inter = true; }
                    if let Some(sbs) = sync_superblocks.as_deref_mut() { sbs.push(sb); } else { recon_row.superblock = Some(sb); }
                }
                if let Some(modes) = &context.params.bru_modes { modes.set(origin[0], origin[1], walk.bru_mode()); }
                if sync_superblocks.is_none() || walk.at_row_start() { break true; }
            };
            if walk.window_violated() || (frame_uses_mv_grid(context.core, context.params) && self.mv_grid.window_violated()) { return Err(invalid_inter_tile_scheduling_state()); }
            if !more {
                let walk = self.walk.take().ok_or(DecodeHeaderStateError::InvalidInterTileTraversalState)?;
                self.output.traversal = walk.into_storage();
                finish_tile_symbols(symbols.clone(), tile_offset)?;
            }
            Ok(!more)
        };
        fn into_output(self) -> (TileParserOutput, TileParseState) => (
            self.output,
            TileParseState { mv_grid: self.mv_grid, coeff_ctx: self.coeff_ctx, luma_tx_types: self.luma_tx_types, filter_records: self.filter_records, traversal: crate::bitstream::tile_payload::TileTraversalStorage::default(), spent_filters: None },
        );
        pub(super) fn scheduled(
            tile: &mut DecodeTileWorkUnit, context: &TileParseContext<'_>,
            cdef_state: CdefState, gdf_state: GdfState, ccso_state: CcsoState,
            parse: TileParseState, parse_progress: &ParseProgress, (index, tiles): (usize, usize),
        ) -> Result<Self> => {
            let unit_count = parse_progress.geometry().ok_or_else(invalid_inter_tile_scheduling_state)?.unit_count;
            let mut parser = Self::new(tile, context, cdef_state, gdf_state, ccso_state, parse, NeighbourGridMode::Edges)?;
            let sb_h4 = context.params.sb_h4;
            let rows = tile.mi_row_range().start as usize..tile.mi_row_range().end as usize;
            let cols = tile.mi_col_range().start as usize..tile.mi_col_range().end as usize;
            let tile_sb_cols = cols.end.min(context.params.mi_cols).saturating_sub(cols.start).div_ceil(sb_h4);
            parser.numbering = Some(UnitNumbering {
                sb_row0: rows.start / sb_h4, sb_col0: cols.start / sb_h4, tile_sb_cols: tile_sb_cols.max(1),
                frame_sb_cols: context.params.mi_cols.div_ceil(sb_h4),
                tile_sbs: tile_unit_capacity(&rows, &cols, context.params.mi_rows, context.params.mi_cols, sb_h4) - 1,
                trailing: (index + 1 == tiles).then(|| unit_count.saturating_sub(1)),
            });
            parser.tile = index;
            Ok(parser)
        };
        pub(super) fn parse_scheduled_unit(&mut self, symbols: &mut SymbolDecoder<'_>, tile: &mut DecodeTileWorkUnit, context: &TileParseContext<'_>, parse_progress: &ParseProgress) -> Result<bool> => {
            let mut row = parse_progress.take_row_buffers();
            let last = self.fill_next_unit(symbols, tile, context, &mut row, None)?;
            if self.at_row_start() {
                if let Some(stream) = parse_progress.stream() { self.publish_stream_sb_row(tile, context, &stream)?; }
                if !self.filter_records.is_empty() { self.filter_records.publish_into(&mut parse_progress.publication.lock()); }
            }
            if last && self.numbering.is_some_and(|n| n.trailing.is_none()) {
                if row.superblock.is_some() { return Err(invalid_inter_tile_scheduling_state()); }
                parse_progress.return_row_buffers(row);
            } else { parse_progress.publish_row(row)?; }
            Ok(last)
        };
        fn publish_stream_sb_row(&mut self, tile: &DecodeTileWorkUnit, context: &TileParseContext<'_>, stream: &crate::filters::wienerns_lr::recon::StreamingFilterState) -> Result<()> => {
            let parsed_mi_end = self.walk.as_ref().map_or_else(|| (tile.mi_row_range().end as usize).min(context.params.mi_rows), GeneralIntraPartitionTreeCursor::next_sb_row);
            let (mut lr_blocks, mut lr_filters) = (Vec::new(), Vec::new());
            if let Some(walk) = self.walk.as_mut() { walk.drain_lr_records(&mut lr_blocks, &mut lr_filters); }
            else { core::mem::swap(&mut lr_blocks, &mut self.output.traversal.active_source_blocks); core::mem::swap(&mut lr_filters, &mut self.output.traversal.unit_filters); }
            if self.filter_records.is_empty() && lr_blocks.is_empty() && lr_filters.is_empty()
                && self.output.cdef_state.stream_unit_range(parsed_mi_end) <= self.flushed_cdef
                && self.output.gdf_state.stream_unit_range(parsed_mi_end) <= self.flushed_gdf
                && self.output.ccso_state.stream_unit_range(parsed_mi_end) <= self.flushed_ccso
            {
                return Ok(());
            }
            stream.publish_sb_row_states(&self.filter_records.deblock_blocks, &self.filter_records.chroma_deblock_blocks, &self.filter_records.tx_skip_records, (&self.output.cdef_state, &mut self.flushed_cdef), (&self.output.gdf_state, &mut self.flushed_gdf), (&self.output.ccso_state, &mut self.flushed_ccso), parsed_mi_end, lr_blocks, lr_filters)
        };
        pub(super) fn finish_scheduled(self, parse_progress: &ParseProgress) -> Result<ParsedTile> => {
            if self.walk.is_some() { return Err(invalid_inter_tile_scheduling_state()); }
            parse_progress.geometry().ok_or_else(invalid_inter_tile_scheduling_state)?;
            debug_assert!(self.filter_records.is_empty());
            let unit_count = self.parser_ordinal;
            let (output, state) = self.into_output();
            if let Some(mut pool) = parse_progress.parse_states() { pool.states.push(state); }
            Ok(ParsedTile { unit_count, output })
        };
    }
}

impl TileResolveState {
    inter_fns! {
        fn reset_for_tile(&mut self, sequence: &SequenceHeader, core: &FrameHeaderCore, tile_rows: Range<usize>, tile_cols: Range<usize>, sb_h4: usize) => {
            if sequence.inter.enable_refmvbank {
                self.ref_mv_bank.get_or_insert_with(super::super::find_mv_stack::RefMvBank::new).reset();
            } else { self.ref_mv_bank = None; }
            self.warp_param_bank.reset();
            self.ibc_local.reset_for_tile(sequence, core, tile_rows, tile_cols, sb_h4);
        };
        fn resolve_unit(
            &mut self, grid: &mut NeighbourMvGrid, (sequence, core, params): (&SequenceHeader, &FrameHeaderCore, &TileWalkParams),
            temporal_context: &TemporalMvView<'_>, sync_superblocks: &[ReconSuperblock], row: &mut ReconRow, tile_offset: ByteOffset,
        ) -> Result<()> => {
            let single = sync_superblocks.is_empty().then(|| row.superblock.clone()).flatten();
            let superblocks = if sync_superblocks.is_empty() { single.as_slice() } else { sync_superblocks };
            if superblocks.is_empty() { return Ok(()); }
            let uses_grid = frame_uses_mv_grid(core, params);
            if core.frame_is_intra == Some(true) && !params.allow_intrabc && row.slots.is_empty() {
                if superblocks.iter().any(|sb| row.entries.get(sb.entries.clone()).is_none()) { return Err(invalid_inter_tile_scheduling_state()); }
                if uses_grid { grid.resolve_new_intra_leaves(); }
            } else {
                let ibc_local = if params.allow_local_intrabc { self.ibc_local.ensure_active()? } else { None };
                resolve_parsed_leaves(superblocks, row, &mut MvResolutionState {
                    #[cfg(feature = "block-evidence")]
                    evidence: params.block_evidence.as_ref().and_then(|e| e.tile(row.tile)).filter(|e| e.wants_blocks()),
                    grid, ref_mv_bank: &mut self.ref_mv_bank, warp_param_bank: &mut self.warp_param_bank,
                    ibc_local, core, temporal: frame_uses_temporal_mvs(core).then_some(temporal_context),
                    order_hints: temporal_context.order_hint_mv_context(), drl_reorder: sequence_drl_reorder(sequence),
                    max_drl_bits_minus_1: params.max_drl_bits_minus_1, frame_precision: params.frame_mv_precision(),
                    tile_offset, sb_h4: params.sb_h4, mi_rows: params.mi_rows, mi_cols: params.mi_cols,
                })?;
            }
            if uses_grid && grid.window_violated() { return Err(invalid_inter_tile_scheduling_state()); }
            Ok(())
        };
    }
}

impl ReconRowEntry {
    inter_fns! {
        pub(super) fn new(publication: DecodedLeafPublication, state: EntryState) -> Self => Self { publication, state };
        const fn slot_index(&self) -> Option<usize> => match self.state {
            EntryState::Inter(index, _) | EntryState::Intrabc(index) => Some(index as usize),
            EntryState::Intra(_) | EntryState::OutOfFrame | EntryState::Spent => None,
        };
        pub(super) fn slot['a](&self, slots: &'a [LeafSlot]) -> Option<&'a LeafSlot> => slots.get(self.slot_index()?);
        #[cfg_attr(not(debug_assertions), inline(always))]
        pub(super) fn inter['a](&self, slots: &'a [LeafSlot]) -> Option<(&'a deferred_recon::ResolvedInter, prediction::InterPlacement)> => {
            let EntryState::Inter(index, placement) = self.state else { return None; };
            let LeafSlot::Inter(resolved) = slots.get(index as usize)? else { return None; };
            Some((resolved, placement))
        };
        pub(super) fn slot_mut['a](&self, slots: &'a mut [LeafSlot]) -> Option<&'a mut LeafSlot> => slots.get_mut(self.slot_index()?);
        pub(super) fn temporal_clear_record(&self, origin: [usize; 2]) -> Option<TemporalMotionBlock> => {
            if !matches!(self.state, EntryState::Intra(_) | EntryState::Intrabc(_)) { return None; }
            let (mi_row, mi_col, n4w, n4h) = self.publication.luma_tree_block(origin)?;
            if (mi_row | mi_col | n4w | n4h) & 1 == 0 { return None; }
            Some(TemporalMotionBlock::clear([mi_row, mi_col, n4w, n4h]))
        };
    }
}

impl ReconSuperblock {
    inter_fns! {
        fn new(origin: [usize; 2], entries: Range<usize>, allow_extra_ibc_range: bool, bru_inactive: bool) -> Option<Self> =>
            (!entries.is_empty()).then_some(Self { origin, entries, allow_extra_ibc_range, bru_inactive });
    }
}

impl ReconRow {
    #[cfg(test)]
    pub(crate) fn with_owner(mut self, owner: std::sync::Weak<DecodeBuffers>) -> Self {
        self.owner = owner;
        self
    }

    #[cfg(test)]
    pub(crate) fn reserve_for_test(&mut self, coefficients: usize) {
        self.residual_coeffs.reserve_exact(coefficients);
    }

    inter_fns! {
        pub(super) fn replay_flags(&mut self, grid: &mut NeighbourMvGrid, frame_precision: u8) -> Result<()> => {
            let Some(sb) = &self.superblock else { return Ok(()); };
            let entries = self.entries.get(sb.entries.clone()).ok_or_else(invalid_inter_tile_scheduling_state)?;
            for entry in entries {
                let Some((r, c, n4w, n4h)) = entry.publication.luma_tree_block(sb.origin) else { continue; };
                let (syntax, stored) = match entry.slot_mut(&mut self.slots) {
                    Some(LeafSlot::PendingInter(cmd)) => (cmd.syntax.flag_syntax(cmd.block.ref_frame0), Some(&mut cmd.leaf)),
                    Some(LeafSlot::PendingIntrabc(idx)) => (non_inter_flag_syntax(self.intrabc_pending.get(*idx as usize).map(|b| (b.residual.is_none(), b.info.morph_pred())), frame_precision), None),
                    None if matches!(entry.state, EntryState::Intra(_)) => (non_inter_flag_syntax(None, frame_precision), None),
                    _ => continue,
                };
                let leaf = grid.record_flags(r, c, n4w, n4h, syntax);
                if let Some(stored) = stored { *stored = leaf; }
            }
            Ok(())
        };
        pub(super) fn take_precompute_error(&mut self) -> Option<(usize, crate::DecodeError)> => self.precompute_error.take();
        pub(super) fn clear_decoded(&mut self) => {
            self.superblock = None; self.residual_planes.clear(); self.entries.clear();
            self.slots.clear(); self.warps.clear(); self.intrabc_pending.clear();
            self.intrabc_resolved.clear(); self.residual_blocks.clear(); self.residual_coeffs.clear();
        };
        pub(super) fn reserve_unit(&mut self, coefficients: usize) -> Result<()> => {
            self.residual_coeffs.try_reserve_exact(coefficients.saturating_sub(self.residual_coeffs.len())).map_err(|_| inter_allocation!("superblock row lists"))?;
            let blocks = coefficients / 16;
            let _ = self.entries.try_reserve_exact(blocks.saturating_sub(self.entries.len()));
            let _ = self.slots.try_reserve_exact(blocks.saturating_sub(self.slots.len()));
            let _ = self.residual_blocks.try_reserve_exact(blocks.saturating_sub(self.residual_blocks.len()));
            Ok(())
        };
    }
}

impl<T: ReconSample> InterReconScratchPool<T> {
    inter_fns! {
        pub(crate) fn new(workers: usize) -> Self => Self {
            workers: (0..workers.max(1)).map(|_| Mutex::default()).collect(),
            surfaces: Mutex::default(),
        };
        fn with_scratch[R](&self, worker: usize, f: impl FnOnce(&mut deferred_recon::InterReconScratch<T>) -> R) -> Result<R> => {
            let slot = worker.checked_rem(self.workers.len()).and_then(|i| self.workers.get(i)).ok_or_else(invalid_inter_tile_scheduling_state)?;
            Ok(f(&mut slot.lock()))
        };
    }
}

impl ParsedTile {
    inter_fns! {
        pub(super) fn finish_single_tile_filter_state(
            mut self, parse_progress: &ParseProgress,
            frame_filter_records: &mut crate::filters::wienerns_lr::FrameFilterRecords,
            segment_ids: Option<&mut FrameSegmentIdMap>,
        ) -> Result<(usize, CdefState, GdfState, CcsoState)> => {
            if let Some(segment_ids) = segment_ids { segment_ids.merge_tile(&self.output.segment_id_state); }
            append_lr_records(frame_filter_records, &mut self.output.traversal)?;
            parse_progress.recycle_traversal(self.output.traversal, None);
            let TileParserOutput { cdef_state, gdf_state, ccso_state, .. } = self.output;
            Ok((self.unit_count, cdef_state, gdf_state, ccso_state))
        };
        pub(super) fn merge_scheduled_tile(
            self, tile: &DecodeTileWorkUnit, parse_progress: &ParseProgress,
            (cdef, gdf, ccso): &mut (CdefState, GdfState, CcsoState),
            frame_filter_records: &mut crate::filters::wienerns_lr::FrameFilterRecords,
        ) -> Result<(usize, TileSegmentIdState)> => {
            let mut output = self.output;
            merge_tile_filter_state(
                cdef, gdf, ccso, &output,
                tile.mi_row_range().start as usize..tile.mi_row_range().end as usize,
                tile.mi_col_range().start as usize..tile.mi_col_range().end as usize,
            )?;
            append_lr_records(frame_filter_records, &mut output.traversal)?;
            let TileParserOutput { cdef_state, gdf_state, ccso_state, segment_id_state, traversal } = output;
            parse_progress.recycle_traversal(traversal, Some((cdef_state, gdf_state, ccso_state)));
            Ok((self.unit_count, segment_id_state))
        };
    }
}

impl ParseProgress {
    inter_fns! {
        pub(crate) fn reset(&mut self, buffers: &Arc<DecodeBuffers>) -> bool => {
            self.jobs.get_mut().clear();
            let rows = self.rows.get_mut();
            rows.slots.clear();
            rows.prefix = 0;
            let geometry = self.geometry.get_mut();
            let reusable = match geometry {
                GeometryState::Unpublished => true,
                GeometryState::Spare(g) | GeometryState::Published(g) => Arc::get_mut(g).is_some(),
            };
            if !reusable { return false; }
            *geometry = match core::mem::take(geometry) {
                GeometryState::Published(g) | GeometryState::Spare(g) => GeometryState::Spare(g),
                GeometryState::Unpublished => GeometryState::Unpublished,
            };
            self.finished.reset();
            *self.next_batch.get_mut() = 0;
            self.publication.get_mut().clear();
            *self.stream.get_mut() = None;
            self.buffers = Some(Arc::clone(buffers));
            true
        };
        pub(super) fn publish_row(&self, row: ReconRow) -> Result<()> => {
            let finished = {
                let mut rows = self.rows.lock();
                let ParsedRows { slots, prefix } = &mut *rows;
                let ordinal = row.ordinal;
                match slots.get_mut(ordinal) {
                    Some(slot @ None) if ordinal >= *prefix => *slot = Some(row),
                    _ => return Err(invalid_inter_tile_scheduling_state()),
                }
                while slots.get(*prefix).is_some_and(Option::is_some) { *prefix += 1; }
                *prefix
            };
            self.finished.publish(finished);
            Ok(())
        };
        #[cfg(test)] pub(super) fn take_row(&self, index: usize) -> Option<ReconRow> => self.rows.lock().slots.get_mut(index).and_then(Option::take);
        pub(super) fn take_rows(&self, mut index: usize, limit: usize, mut push: impl FnMut(ReconRow)) => {
            let mut rows = self.rows.lock();
            for _ in 0..limit {
                let Some(row) = rows.slots.get_mut(index).and_then(Option::take) else { break };
                push(row); index += 1;
            }
        };
        pub(in crate::prediction::inter) fn set_stream(&self, stream: Option<Arc<crate::filters::wienerns_lr::recon::StreamingFilterState>>) => {
            *self.stream.lock() = stream;
        };
        pub(in crate::prediction::inter) fn stream(&self) -> Option<Arc<crate::filters::wienerns_lr::recon::StreamingFilterState>> => self.stream.lock().clone();
        pub(in crate::prediction::inter) fn arm_publication_records(&self, mi_rows: usize, mi_cols: usize, core: &FrameHeaderCore, chroma: ChromaFormatIdc, cells: &mut Vec<u8>) -> Result<()> => {
            let mut records = self.publication.lock();
            if core.lossless_info.as_ref().is_some_and(|l| l.has_lossless_segment) && cells.capacity() > records.lossless_cells.capacity() { records.lossless_cells = core::mem::take(cells); }
            records.arm_frame(mi_rows, mi_cols, core, chroma, false)
        };
        pub(super) fn take_deblock_records(&self, deblock: &mut crate::filters::deblock::FrameDeblock) =>
            deblock.append_records(&mut self.publication.lock());
        pub(in crate::prediction::inter) fn finish_tx_records(&self, target: &mut crate::filters::wienerns_lr::FrameFilterRecords) => {
            let records = &mut *self.publication.lock();
            debug_assert!(target.tx_skip_records.is_empty());
            core::mem::swap(&mut target.tx_skip_records, &mut records.tx_skip_records);
        };
        pub(super) fn reserve(&self, capacity: usize) -> Result<()> => {
            let mut rows = self.rows.lock();
            rows.slots.clear();
            rows.prefix = 0;
            rows.slots.try_reserve_exact(capacity).map_err(|_| inter_allocation!("inter parsed rows"))?;
            rows.slots.resize_with(capacity, || None);
            Ok(())
        };
        pub(super) fn publish_geometry(&self, fill: impl FnOnce(&mut TileGeometry) -> Result<()>) -> Result<()> => {
            let mut published = self.geometry.lock();
            let mut geometry = match core::mem::take(&mut *published) {
                GeometryState::Unpublished => Arc::new(TileGeometry { mi_rows: 0..0, mi_cols: 0..0, unit_count: 0, tiles: Vec::new() }),
                GeometryState::Spare(o) => o,
                GeometryState::Published(o) => { *published = GeometryState::Published(o); return Err(invalid_inter_tile_scheduling_state()); }
            };
            let filled = Arc::get_mut(&mut geometry).ok_or_else(invalid_inter_tile_scheduling_state).and_then(fill);
            *published = if filled.is_ok() { GeometryState::Published(geometry) } else { GeometryState::Spare(geometry) };
            filled
        };
        pub(super) fn geometry(&self) -> Option<Arc<TileGeometry>> => match &*self.geometry.lock() {
            GeometryState::Published(g) => Some(Arc::clone(g)),
            GeometryState::Unpublished | GeometryState::Spare(_) => None,
        };
        pub(crate) fn fail(&self) => {
            self.rows.lock().slots.clear();
            self.finished.publish(splot_parallel::WatermarkCell::FAILED);
        };
        pub(super) fn is_failed(&self) -> bool => self.finished.current() == splot_parallel::WatermarkCell::FAILED;
        fn take_row_buffers(&self) -> ReconRow => self.buffers.as_ref().map(DecodeBuffers::checkout_unit_buffers).unwrap_or_default();
        pub(super) fn return_row_buffers(&self, buffers: ReconRow) => {
            if let Some(shared) = &self.buffers { shared.give_unit_buffers(buffers); }
        };
        pub(super) fn take_parse_state(&self) -> TileParseState => {
            let Some(mut pool) = self.parse_states() else { return TileParseState::default(); };
            let mut state = pool.states.pop().unwrap_or_default();
            if let Some((traversal, filters)) = pool.finished.pop() {
                state.traversal = traversal;
                state.spent_filters = filters;
            }
            state
        };
        fn recycle_traversal(&self, traversal: crate::bitstream::tile_payload::TileTraversalStorage, filters: Option<TileFilters>) => {
            if let Some(mut pool) = self.parse_states() { pool.finished.push((traversal, filters)); }
        };
        fn parse_states(&self) -> Option<parking_lot::MutexGuard<'_, TileParsePool>> => self.buffers.as_deref().map(|s| s.parse_states.lock());
        pub(crate) fn cell(&self) -> &splot_parallel::WatermarkCell => &self.finished;
    }

    #[cfg(test)]
    pub(super) fn finish_records(
        &self,
        target: &mut crate::filters::wienerns_lr::FrameFilterRecords,
    ) {
        let records = &mut *self.publication.lock();
        debug_assert!(target.tx_skip_records.is_empty());
        debug_assert!(target.deblock_blocks.is_empty() && target.chroma_deblock_blocks.is_empty());
        core::mem::swap(&mut target.tx_skip_records, &mut records.tx_skip_records);
        target.lossless_grid = records.lossless_grid.take();
        if !records.deblock_blocks.is_empty() || !records.chroma_deblock_blocks.is_empty() {
            core::mem::swap(&mut target.deblock_blocks, &mut records.deblock_blocks);
            core::mem::swap(
                &mut target.chroma_deblock_blocks,
                &mut records.chroma_deblock_blocks,
            );
        }
    }
}

#[cfg(debug_assertions)]
fn poison_reused_surface<T: ReconSample>(surface: &mut splot_recon::OwnedFrameRect<T>) {
    surface.fill(T::try_from_u16(u8::MAX.into()).unwrap_or_default());
}

#[cfg(not(debug_assertions))]
#[inline(always)]
fn poison_reused_surface<T: ReconSample>(_surface: &mut splot_recon::OwnedFrameRect<T>) {}

inter_fns! {
    fn merge_tile_filter_state(
        cdef_state: &mut CdefState, gdf_state: &mut GdfState, ccso_state: &mut CcsoState,
        tile: &TileParserOutput, mi_rows: Range<usize>, mi_cols: Range<usize>,
    ) -> Result<()> => {
        cdef_state.merge_tile(&tile.cdef_state, mi_rows.clone(), mi_cols.clone())?;
        gdf_state.merge_tile(&tile.gdf_state, mi_rows.clone(), mi_cols.clone())?;
        ccso_state.merge_tile(&tile.ccso_state, mi_rows, mi_cols)
    };
    fn append_lr_records(
        frame: &mut crate::filters::wienerns_lr::FrameFilterRecords,
        tile: &mut crate::bitstream::tile_payload::TileTraversalStorage,
    ) -> Result<()> => {
        let (blocks, filters) = (&mut frame.lr_source_blocks, &mut frame.lr_unit_filters);
        let (tile_blocks, tile_filters) = (&mut tile.active_source_blocks, &mut tile.unit_filters);
        let invalid = || DecodeHeaderStateError::InvalidLoopRestorationFilterState;
        let filter_base = u32::try_from(filters.len()).map_err(|_| invalid())?;
        for index in tile_blocks.iter().filter_map(|b| b.unit_filter_index) {
            if index as usize >= tile_filters.len() || filter_base.checked_add(index).is_none() { return Err(invalid().into()); }
        }
        if blocks.is_empty() && filters.is_empty() {
            core::mem::swap(blocks, tile_blocks);
            core::mem::swap(filters, tile_filters);
            return Ok(());
        }
        blocks.try_reserve_exact(tile_blocks.len()).map_err(|_| inter_allocation!("inter LR source-block records"))?;
        filters.try_reserve_exact(tile_filters.len()).map_err(|_| inter_allocation!("inter LR unit-filter records"))?;
        blocks.extend(tile_blocks.drain(..).map(|mut b| { if let Some(i) = &mut b.unit_filter_index { *i += filter_base; } b }));
        filters.append(tile_filters);
        Ok(())
    };
    fn inter_tile_coeff_context_error(e: &TileCoeffStateError) -> crate::DecodeError => if matches!(e.kind(), crate::bitstream::tile_payload::TileCoeffStateErrorKind::Allocation(_)) { inter_allocation!("inter coefficient context state") } else { DecodeHeaderStateError::InvalidInterTileConstructionState.into() };
    fn inter_tile_segment_id_error(e: &TileSegmentIdStateError) -> crate::DecodeError => if matches!(e, TileSegmentIdStateError::Allocation { .. }) { inter_allocation!("inter segment id state") } else { DecodeHeaderStateError::InvalidInterTileConstructionState.into() };
    fn inter_tile_block_decoded_error(_: &TileBlockDecodedStateError) -> crate::DecodeError => DecodeHeaderStateError::InvalidInterTileConstructionState.into();
    fn inter_tile_grid_error(error: &TileGridConstructionError, allocation_context: &'static str) -> crate::DecodeError => match error {
        TileGridConstructionError::Allocation => splot_recon::ReconError::WorkspaceAllocationFailed { plane: PlaneId::Y, context: allocation_context }.into(),
        TileGridConstructionError::EmptyDimensions | TileGridConstructionError::ReversedDimensions | TileGridConstructionError::AreaOverflow =>
            DecodeHeaderStateError::InvalidInterTileConstructionState.into(),
    };
    pub(super) fn tile_symbols['p](tile: &DecodeTileWorkUnit, tile_bytes: &'p [u8]) -> Result<SymbolDecoder<'p>> =>
        crate::bitstream::tile_payload::symbol_decoder_for_work_unit(tile, tile_bytes).map_err(|e| map_inter_partition_traversal_error(e, tile.tile_byte_span().start));
    fn finish_tile_symbols(symbols: SymbolDecoder<'_>, tile_offset: ByteOffset) -> Result<()> =>
        symbols.exit_symbol().map(|_| ()).map_err(|e| crate::pipeline::malformed_tile_payload(tile_offset, "8.2.4", e));
    fn superblock_coefficient_capacity(sb_h4: usize, chroma: ChromaFormatIdc) -> Result<usize> => {
        let side = sb_h4.checked_mul(4).ok_or(DecodeHeaderStateError::InvalidBlockGeometry)?;
        let luma = side.checked_mul(side).ok_or(DecodeHeaderStateError::InvalidBlockGeometry)?;
        let (sx, sy) = chroma.subsampling();
        let chroma = if chroma == ChromaFormatIdc::Monochrome { 0 } else {
            (luma >> (usize::from(sx) + usize::from(sy))).checked_mul(2).ok_or(DecodeHeaderStateError::InvalidBlockGeometry)?
        };
        luma.checked_add(chroma).ok_or_else(|| DecodeHeaderStateError::InvalidBlockGeometry.into())
    };
    #[cfg(test)] pub(super) fn frame_uses_mv_grid(core: &FrameHeaderCore, params: &TileWalkParams) -> bool => { !matches!(core.frame_is_intra, Some(true)) || params.allow_intrabc || crate::prediction::inter::find_mv_stack::neighbour_state_tests::is_recording() };
    #[cfg(not(test))] pub(super) const fn frame_uses_mv_grid(core: &FrameHeaderCore, params: &TileWalkParams) -> bool => !matches!(core.frame_is_intra, Some(true)) || params.allow_intrabc;
    fn precompute_recon_row[T: ReconSample](
        backend: splot_core::simd::SimdBackend, row: &mut ReconRow, surface: &mut CurrentFrameSurface<'_, T>,
        (scratch, motion_blocks): (&mut deferred_recon::InterReconScratch<T>, &mut Vec<TemporalMotionBlock>),
        block_decoded: &TileBlockDecodedState, params: &TileWalkParams, shared: &deferred_recon::ReconShared<'_, T>,
    ) -> bool => {
        let ReconRow { superblock, residual_coeffs, entries, slots, warps, residual_blocks, precompute_error, .. } = row;
        let Some(superblock) = superblock.as_mut() else { return false; };
        let info = surface.info();
        let TileWalkParams { sb_h4, record_motion, .. } = *params;
        let entry_start = superblock.entries.start;
        let Some(entries) = entries.get_mut(superblock.entries.clone()) else { return false; };
        let (mut skipped_any, mut surface_written) = (false, false);
        for (offset, entry) in entries.iter_mut().enumerate() {
            let Some((resolved, placement)) = entry.inter(slots) else {
                if record_motion && let Some(clear) = entry.temporal_clear_record(superblock.origin) { motion_blocks.push(clear); }
                skipped_any = true;
                continue;
            };
            let command = &deferred_recon::InterReconCommand::from_resolved(resolved, warps, placement, entry.publication.tree_block(superblock.origin));
            let placed = &command.placed.geom;
            let safe = !command.placed.block.reads_current_frame()
                && (!skipped_any || (placed.luma_w() >= 8 && placed.luma_h() >= 8
                    && [placed.chroma_luma_x(), placed.chroma_luma_y(), placed.chroma_luma_w(), placed.chroma_luma_h()]
                        == [placed.luma_x(), placed.luma_y(), placed.luma_w(), placed.luma_h()]));
            debug_assert!(!safe || command.prepass_write_is_contained(superblock.origin, sb_h4, info, residual_blocks), "a superblock's leaves write only inside it");
            let start = motion_blocks.len();
            let result = if safe {
                surface_written = true;
                entry.state = EntryState::Spent;
                scratch.reconstruct(backend, command, surface, block_decoded, record_motion.then_some(&mut *motion_blocks), residual_blocks, residual_coeffs, shared)
            } else {
                skipped_any = true;
                if !record_motion { continue; }
                scratch.predict(backend, command, surface, None, Some(&mut *motion_blocks), shared)
            };
            if let Err(error) = result {
                motion_blocks.truncate(start);
                precompute_error.get_or_insert((entry_start + offset, error));
                break;
            }
        }
        if !skipped_any { superblock.entries.end = entry_start; }
        surface_written
    };
    pub(super) fn tile_filter_states(
        (cdef, gdf, ccso): (&CdefState, &GdfState, &CcsoState), tile: &DecodeTileWorkUnit, spent: Option<TileFilters>,
    ) -> Result<TileFilters> => {
        let rows = tile.mi_row_range().start as usize..tile.mi_row_range().end as usize;
        let cols = tile.mi_col_range().start as usize..tile.mi_col_range().end as usize;
        let (sc, sg, scc) = spent.map_or((None, None, None), |(c, g, cc)| (Some(c), Some(g), Some(cc)));
        Ok((cdef.try_for_tile(rows.clone(), cols.clone(), sc)?, gdf.for_tile(rows.clone(), cols.clone(), sg)?, ccso.try_for_tile(rows, cols, scc)?))
    };
    fn tile_unit_capacity(mi_rows: &Range<usize>, mi_cols: &Range<usize>, frame_mi_rows: usize, frame_mi_cols: usize, sb_h4: usize) -> usize =>
        mi_rows.end.min(frame_mi_rows).saturating_sub(mi_rows.start).div_ceil(sb_h4)
            * mi_cols.end.min(frame_mi_cols).saturating_sub(mi_cols.start).div_ceil(sb_h4) + 1;
    pub(crate) fn publish_tile_geometry(tiles: &[DecodeTileWorkUnit], params: &TileWalkParams, parse_progress: &ParseProgress) -> Result<()> => {
        let (frame_rows, frame_cols) = (0..params.mi_rows, 0..params.mi_cols);
        let capacity = tile_unit_capacity(&frame_rows, &frame_cols, params.mi_rows, params.mi_cols, params.sb_h4);
        parse_progress.reserve(capacity)?;
        parse_progress.publish_geometry(|geometry| {
            geometry.tiles.clear();
            geometry.tiles.try_reserve(tiles.len()).map_err(|_| inter_allocation!("inter frame tile geometry"))?;
            let mut units = 1;
            for tile in tiles {
                let mi_rows = tile.mi_row_range().start as usize..tile.mi_row_range().end as usize;
                let mi_cols = tile.mi_col_range().start as usize..tile.mi_col_range().end as usize;
                if mi_rows.start % params.sb_h4 != 0 || mi_cols.start % params.sb_h4 != 0 { return Err(invalid_inter_tile_scheduling_state()); }
                units += tile_unit_capacity(&mi_rows, &mi_cols, params.mi_rows, params.mi_cols, params.sb_h4) - 1;
                geometry.tiles.push(GeometryTile { tile_offset: tile.tile_byte_span().start, mi_rows, mi_cols });
            }
            if units != capacity { return Err(invalid_inter_tile_scheduling_state()); }
            geometry.mi_rows = frame_rows;
            geometry.mi_cols = frame_cols;
            geometry.unit_count = capacity;
            Ok(())
        })
    };
    fn reset_tile_block_decoded(state: &mut TileBlockDecodedState, chroma: ChromaFormatIdc, params: &TileWalkParams, mi_col_end: usize, mi_row_end: usize) -> Result<()> => {
        let (sx, sy) = chroma.subsampling();
        state.reset(
            if chroma == ChromaFormatIdc::Monochrome { 1 } else { 3 },
            usize::from(sx), usize::from(sy), params.sb_h4,
            mi_col_end.min(params.mi_cols), mi_row_end.min(params.mi_rows),
        ).map_err(|e| inter_tile_block_decoded_error(&e))
    };
    fn luma_rect(mi_rows: &Range<usize>, mi_cols: &Range<usize>, storage: splot_recon::PlaneSize) -> Result<splot_recon::PlaneRect> => {
        let mul4 = |v: usize, context| v.checked_mul(4).ok_or(ReconError::ArithmeticOverflow { context });
        let (x, y) = (mul4(mi_cols.start, "tile rectangle luma x")?, mul4(mi_rows.start, "tile rectangle luma y")?);
        let right = mul4(mi_cols.end, "tile rectangle luma right edge")?.min(storage.width());
        let bottom = mul4(mi_rows.end, "tile rectangle luma bottom edge")?.min(storage.height());
        Ok(splot_recon::PlaneRect::new(x, y, right.saturating_sub(x), bottom.saturating_sub(y))?)
    };
    fn superblock_luma_rect(bounds: splot_recon::PlaneRect, [row, col]: [usize; 2], sb_h4: usize) -> splot_recon::Result<splot_recon::PlaneRect> => {
        let (x, y, side) = (col * 4, row * 4, sb_h4 * 4);
        splot_recon::PlaneRect::new(x, y, side.min((bounds.x() + bounds.width()).saturating_sub(x)), side.min((bounds.y() + bounds.height()).saturating_sub(y)))
    };
    fn no_decoded_block_error() -> crate::DecodeError => DecodeHeaderStateError::InvalidInterTileTraversalState.into();
    pub(crate) fn invalid_inter_tile_scheduling_state() -> crate::DecodeError => DecodeHeaderStateError::InvalidInterTileSchedulingState.into();
    #[inline(never)]
    fn decode_tiles_inner(
        scratch: &mut TileParseScratch, frame_filter_records: &mut crate::filters::wienerns_lr::FrameFilterRecords,
        plan: &mut crate::bitstream::tile_payload::DecodeTilePayloadPlan<'_>, params: &TileWalkParams,
        sequence: &SequenceHeader, core: &FrameHeaderCore, temporal_context: &TemporalMvContext,
        prev_seg: Option<&SegmentIdMapHandle>, mut cdef_state: CdefState, mut gdf_state: GdfState,
        mut ccso_state: CcsoState, mut motion_field: TemporalMotionField, mut segment_ids: Option<&mut FrameSegmentIdMap>,
        wait_refs: &mut dyn FnMut() -> Result<()>, replay_row: &mut ReplayRowFn<'_>,
    ) -> Result<TileDecodeOutput> => {
        let mut parse_state = core::mem::take(&mut scratch.parse);
        let &TileWalkParams { mi_rows, mi_cols, sb_h4, .. } = params;
        frame_filter_records.clear();
        frame_filter_records.arm_frame(mi_rows, mi_cols, core, sequence.general.chroma_format_idc, params.filter_record_needs.deblock)?;
        let (mut decoded_any, single_tile, mut block_decoded) = (false, plan.work_units().len() == 1, TileBlockDecodedState::default());
        scratch.row_buffers.reserve_unit(superblock_coefficient_capacity(sb_h4, sequence.general.chroma_format_idc)?)?;
        for index in 0..plan.work_units().len() {
            let (tile_bytes, tile) = plan.tile_mut(index).ok_or_else(invalid_inter_tile_scheduling_state)?;
            let tile_offset = tile.tile_byte_span().start;
            reset_tile_block_decoded(&mut block_decoded, sequence.general.chroma_format_idc, params, tile.mi_col_range().end as usize, tile.mi_row_range().end as usize)?;
            let (tile_mi_rows, tile_mi_cols) = (tile.mi_row_range().start as usize..tile.mi_row_range().end as usize, tile.mi_col_range().start as usize..tile.mi_col_range().end as usize);
            let unit_count = tile_unit_capacity(&tile_mi_rows, &tile_mi_cols, mi_rows, mi_cols, sb_h4);
            let (frame_filters, (tile_cdef, tile_gdf, tile_ccso)) = if single_tile { (None, (cdef_state, gdf_state, ccso_state)) } else {
                let states = tile_filter_states((&cdef_state, &gdf_state, &ccso_state), tile, parse_state.spent_filters.take())?;
                (Some((cdef_state, gdf_state, ccso_state)), states)
            };
            let parse = params.parse_context(sequence, core, prev_seg);
            let (mut symbols, mut parser) = (tile_symbols(tile, tile_bytes)?, TileParser::new(tile, &parse, tile_cdef, tile_gdf, tile_ccso, parse_state, NeighbourGridMode::Motion)?);
            let resolve = scratch.resolve_state.get_or_insert_with(Box::default);
            resolve.reset_for_tile(sequence, core, tile_mi_rows.clone(), tile_mi_cols.clone(), sb_h4);
            wait_refs()?;
            let (temporal_view, row, superblocks, temporal) = (temporal_context.view(), &mut scratch.row_buffers, &mut scratch.superblocks, &mut scratch.temporal);
            superblocks.clear(); temporal.clear();
            let (mut parsed, mut reached_last) = (0, false);
            while !reached_last && parsed < unit_count {
                reached_last = parser.fill_next_unit(&mut symbols, tile, &parse, row, Some(superblocks))?;
                resolve.resolve_unit(&mut parser.mv_grid, (sequence, core, params), &temporal_view, superblocks, row, tile_offset)?;
                #[cfg(test)] if parser.at_row_start() { crate::prediction::inter::find_mv_stack::neighbour_state_tests::observe_resolved_unit(&parser.mv_grid); }
                if !parser.filter_records.is_empty() { parser.filter_records.publish_into(frame_filter_records); }
                replay_row(tile_offset, superblocks, row, temporal, &mut parsed, &mut decoded_any, &mut block_decoded)?;
                superblocks.clear();
                if params.record_motion { motion_field.record_blocks(temporal); temporal.clear(); }
            }
            if !reached_last { return Err(invalid_inter_tile_scheduling_state()); }
            let (mut output, next_parse_state) = parser.into_output();
            parse_state = next_parse_state;
            if let Some((mut cdef, mut gdf, mut ccso)) = frame_filters {
                merge_tile_filter_state(&mut cdef, &mut gdf, &mut ccso, &output, tile_mi_rows, tile_mi_cols)?;
                parse_state.spent_filters = Some((output.cdef_state, output.gdf_state, output.ccso_state));
                (output.cdef_state, output.gdf_state, output.ccso_state) = (cdef, gdf, ccso);
            }
            if let Some(map) = segment_ids.as_deref_mut() { map.merge_tile(&output.segment_id_state); }
            append_lr_records(frame_filter_records, &mut output.traversal)?;
            parse_state.traversal = core::mem::take(&mut output.traversal);
            (cdef_state, gdf_state, ccso_state) = (output.cdef_state, output.gdf_state, output.ccso_state);
        }
        if !decoded_any { return Err(no_decoded_block_error()); }
        scratch.parse = parse_state;
        Ok(TileDecodeOutput { cdef_state, gdf_state, ccso_state, motion_field })
    };
    pub(super) fn decode_tiles[T: ReconSample](
        backend: splot_core::simd::SimdBackend, mut scratch: TileDecodeScratch<T>,
        frame_filter_records: &mut crate::filters::wienerns_lr::FrameFilterRecords,
        plan: &mut crate::bitstream::tile_payload::DecodeTilePayloadPlan<'_>,
        params: &TileWalkParams, sequence: &SequenceHeader, core: &FrameHeaderCore,
        temporal_context: &TemporalMvContext, reference: &InterReferenceState<T>, ref_frame_idx: &[u32],
        mut workspace: CurrentFrameWorkspace<T>, cdef_state: CdefState, gdf_state: GdfState,
        ccso_state: CcsoState, motion_field: TemporalMotionField, segment_ids: Option<&mut FrameSegmentIdMap>,
    ) -> Result<(TileDecodeScratch<T>, CurrentFrameWorkspace<T>, TileDecodeOutput)> => {
        let context = params.context(sequence, core, reference, ref_frame_idx);
        let quantizer = crate::bitstream::tile_payload::FrameQuantizerSnapshot::capture();
        scratch.ordered.general_intra_mut().residual.quantizer.install_snapshot(&quantizer);
        let references = reference.pixel_reference_gate(super::super::named_pixel_reference_slots(core));
        let (ordered, mut shared) = (&mut scratch.ordered, None);
        let walked = decode_tiles_inner(
            &mut scratch.parse, frame_filter_records, plan, params, sequence, core, temporal_context,
            super::super::previous_segment_handle(core, reference), cdef_state, gdf_state, ccso_state, motion_field, segment_ids,
            &mut || references.wait(),
            &mut |tile_offset, superblocks, row, temporal, parsed, decoded_any, block_decoded| {
                let shared = shared.get_or_insert_with(|| context.recon(tile_offset, temporal_context));
                shared.tile_offset = tile_offset;
                pixel_commit::replay_recon_row(backend, superblocks, row, temporal, parsed, decoded_any, params.record_motion, ordered, Some(&mut workspace), block_decoded, shared)
            },
        )?;
        Ok((scratch, workspace, walked))
    };
}

type ReplayRowFn<'a> = dyn FnMut(
        ByteOffset,
        &[ReconSuperblock],
        &mut ReconRow,
        &mut Vec<TemporalMotionBlock>,
        &mut usize,
        &mut bool,
        &mut TileBlockDecodedState,
    ) -> Result<()>
    + 'a;

#[cfg(test)]
#[path = "tile_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tile_state_tests.rs"]
mod state_tests;
