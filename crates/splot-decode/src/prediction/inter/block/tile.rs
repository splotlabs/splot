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

enum TileParserWalk<T> {
    Active(T),
    Finished,
}

pub(super) enum EntryState {
    Intra(crate::pipeline::general_intra::GeneralIntraReconCommand),
    Inter(u32, prediction::InterPlacement),
    Intrabc(u32),
    OutOfFrame,
    Spent,
}

pub(super) enum LeafSlot {
    PendingIntrabc(PendingIntrabcBlock),
    PendingInter(deferred_recon::PendingInterBlock),
    Inter(deferred_recon::ResolvedInter),
    Intrabc(intrabc::IntrabcReconCommand),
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
    pub(super) struct TileParser[S] {
        walk: TileParserWalk<GeneralIntraMultiblockCursor<S>>,
        coeff_ctx: TileCoeffContextState, luma_tx_types: InterLumaTxTypeMap,
        delta_q_state: DeltaQState, mv_grid: NeighbourMvGrid, frame: FrameTileCtx,
        output: TileParserOutput, parser_ordinal: usize, numbering: Option<UnitNumbering>, tile: usize,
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
    pub(super) struct ReconSuperblock {
        pub(super) origin: [usize; 2], pub(super) entries: Range<usize>,
        pub(super) allow_extra_ibc_range: bool, pub(super) bru_inactive: bool,
    }
    struct ScheduledRow[T: ReconSample] {
        row: ReconRow, surface: Option<splot_recon::OwnedFrameRect<T>>, surface_written: bool,
    }
    #[derive(Default)]
    struct ReconWorker[T: ReconSample] {
        scratch: Mutex<deferred_recon::InterReconScratch<T>>,
        surfaces: Mutex<Vec<splot_recon::OwnedFrameRect<T>>>,
    }
    #[cfg_attr(test, derive(Default))]
    pub(crate) struct InterReconScratchPool[T: ReconSample] {
        workers: Vec<ReconWorker<T>>, shared: Mutex<Vec<splot_recon::OwnedFrameRect<T>>>,
    }
    #[derive(Default)]
    pub(crate) struct TileParsePool {
        states: Vec<TileParseState>,
        finished: Vec<(crate::bitstream::tile_payload::TileTraversalStorage, Option<TileFilters>)>,
    }
    #[derive(Default)]
    pub(super) struct TileParseState {
        luma_tx_types: InterLumaTxTypeMap, mv_grid: NeighbourMvGrid,
        coeff_ctx: TileCoeffContextState,
        traversal: crate::bitstream::tile_payload::TileTraversalStorage,
        pub(super) spent_filters: Option<TileFilters>,
    }
    #[derive(Default)]
    pub(in crate::prediction::inter) struct TileDecodeScratch[T: ReconSample] {
        parse: TileParseState, ordered: Box<deferred_recon::InterReconScratch<T>>,
        row_buffers: ReconRow, resolve_state: Option<Box<TileResolveState>>,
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
    struct FilterPublication { next_batch: usize, records: crate::filters::wienerns_lr::FrameFilterRecords }
    #[derive(Default)]
    pub(crate) struct ParseProgress {
        pub(in crate::prediction::inter) jobs: Mutex<Vec<Option<super::frame_parse::TileJobSlot>>>,
        buffers: Option<Arc<DecodeBuffers>>, finished: splot_parallel::WatermarkCell,
        rows: Mutex<ParsedRows>, geometry: Mutex<GeometryState>, publication: Mutex<FilterPublication>,
    }
}

#[derive(Default)]
pub(crate) struct ReconRow {
    #[cfg(test)]
    owner: std::sync::Weak<DecodeBuffers>,
    pub(super) ordinal: usize,
    pub(super) tile: usize,
    pub(super) superblocks: Vec<ReconSuperblock>,
    pub(super) residual_coeffs: Vec<i32>,
    pub(super) entries: Vec<ReconRowEntry>,
    pub(super) slots: Vec<LeafSlot>,
    pub(super) residual_blocks: Vec<InterResidualBlock>,
    pub(super) temporal: Vec<TemporalMotionBlock>,
    pub(super) residual_planes: crate::residual::pipeline::ResidualPlaneArena,
    pub(super) filter_records: TileFilterRecords,
    pub(super) intrabc_end: usize,
    precompute_error: Option<(usize, crate::DecodeError)>,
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
        fn parse(&self) -> TileParseContext<'a> =>
            self.params.parse_context(self.sequence, self.core, super::super::previous_segment_handle(self.core, self.reference));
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
        #[cfg(feature = "block-evidence")]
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
        let leaf = if frontier.bru_active() {
            decode_block(work_unit, symbols, frontier, self, neighbours, leaf_mode)
        } else {
            super::bru::decode_bru_leaf(work_unit, symbols, frontier, self)
        };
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

impl<T> TileParserWalk<T> {
    inter_fns! {
        fn active_mut(&mut self) -> Result<&mut T> => match self {
            Self::Active(w) => Ok(w),
            Self::Finished => Err(DecodeHeaderStateError::InvalidInterTileTraversalState.into()),
        };
        fn finish(&mut self) -> Result<T> => match core::mem::replace(self, Self::Finished) {
            Self::Active(w) => Ok(w),
            Self::Finished => Err(DecodeHeaderStateError::InvalidInterTileTraversalState.into()),
        };
    }
}

impl<S> TileParser<S> {
    inter_fns! {
        fn map_walk[T, E](self, f: impl FnOnce(GeneralIntraMultiblockCursor<S>) -> core::result::Result<GeneralIntraMultiblockCursor<T>, E>) -> core::result::Result<TileParser<T>, E> => {
            let walk = match self.walk { TileParserWalk::Active(w) => TileParserWalk::Active(f(w)?), TileParserWalk::Finished => TileParserWalk::Finished };
            Ok(TileParser {
                walk, coeff_ctx: self.coeff_ctx, luma_tx_types: self.luma_tx_types, delta_q_state: self.delta_q_state,
                mv_grid: self.mv_grid, frame: self.frame, output: self.output,
                parser_ordinal: self.parser_ordinal, numbering: self.numbering, tile: self.tile,
            })
        };
    }
}

impl TileParser<splot_core::symbol::SymbolDecoderState> {
    inter_fns! {
        pub(super) fn resume(self, tile_bytes: &[u8], tile_offset: ByteOffset) -> Result<TileParser<SymbolDecoder<'_>>> =>
            self.map_walk(|w| w.resume(tile_bytes).map_err(|e| map_inter_multiblock_error(GeneralIntraMultiblockError::<crate::DecodeError>::Setup(e), tile_offset)));
    }
}

impl<'payload> TileParser<SymbolDecoder<'payload>> {
    #[cfg(test)]
    fn at_row_start(&self) -> bool {
        match &self.walk {
            TileParserWalk::Active(walk) => walk.at_row_start(),
            TileParserWalk::Finished => true,
        }
    }

    inter_fns! {
        pub(super) fn is_exhausted(&self) -> bool => match &self.walk { TileParserWalk::Active(w) => w.is_exhausted(), TileParserWalk::Finished => true };
        pub(super) fn suspend(self) -> TileParser<splot_core::symbol::SymbolDecoderState> => {
            let Ok(suspended) = self.map_walk::<_, core::convert::Infallible>(|w| Ok(w.suspend()));
            suspended
        };
        #[expect(clippy::too_many_arguments)]
        fn new(
            tile: &mut DecodeTileWorkUnit, tile_bytes: &'payload [u8], context: &TileParseContext<'_>,
            cdef_state: CdefState, gdf_state: GdfState, ccso_state: CcsoState,
            mut parse: TileParseState, grid_mode: NeighbourGridMode,
        ) -> Result<Self> => {
            let tile_offset = tile.tile_byte_span().start;
            let chroma = context.sequence.general.chroma_format_idc;
            let tile_rows = tile.mi_row_range().start as usize..(tile.mi_row_range().end as usize).min(context.params.mi_rows);
            let tile_cols = tile.mi_col_range().start as usize..(tile.mi_col_range().end as usize).min(context.params.mi_cols);
            parse.coeff_ctx.reset_for_tile_chroma(tile_rows.clone(), tile_cols.clone(), chroma)
                .map_err(|e| inter_tile_coeff_context_error(&e))?;
            let delta_q_state = DeltaQState::new(context.sequence, context.core)?;
            let segment_id_state = if let Some(seg) = context.core.segmentation_params.as_ref().filter(|s| s.segmentation_enabled) {
                let prediction_rows = (seg.segmentation_update_map && seg.segmentation_temporal_update).then_some(context.params.sb_h4);
                TileSegmentIdState::new_for_tile(tile_rows.clone(), tile_cols.clone(), prediction_rows).map_err(|e| inter_tile_segment_id_error(&e))?
            } else { TileSegmentIdState::disabled() };
            parse.mv_grid.reset_for_tile(tile_rows.clone(), tile_cols.clone(), context.params.sb_h4, grid_mode)
                .map_err(|e| inter_tile_grid_error(&e, "inter parser MV grid"))?;
            let walk = GeneralIntraMultiblockCursor::new(tile, tile_bytes, context.sequence, context.core, context.params.limits, core::mem::take(&mut parse.traversal))
                .map_err(|e| map_inter_multiblock_error(GeneralIntraMultiblockError::<crate::DecodeError>::Setup(e), tile_offset))?;
            Ok(Self {
                walk: TileParserWalk::Active(walk), coeff_ctx: parse.coeff_ctx, luma_tx_types: parse.luma_tx_types,
                delta_q_state, mv_grid: parse.mv_grid,
                frame: FrameTileCtx::new(context.params.mi_cols, context.params.mi_rows, context.params.bit_depth, chroma)
                    .with_tile_bounds(tile_rows.start, tile_cols.start, tile_cols.end),
                output: TileParserOutput { cdef_state, gdf_state, ccso_state, segment_id_state, traversal: crate::bitstream::tile_payload::TileTraversalStorage::default() },
                parser_ordinal: 0, numbering: None, tile: tile.tile_num() as usize,
            })
        };
        pub(super) fn fill_next_unit(&mut self, tile: &mut DecodeTileWorkUnit, context: &TileParseContext<'_>, recon_row: &mut ReconRow) -> Result<bool> => {
            let tile_offset = tile.tile_byte_span().start;
            recon_row.ordinal = self.numbering.map_or(self.parser_ordinal, |n| n.ordinal(self.parser_ordinal));
            recon_row.tile = self.tile;
            recon_row.intrabc_end = 0;
            recon_row.precompute_error = None;
            self.parser_ordinal = self.parser_ordinal.saturating_add(1);
            recon_row.residual_planes.frame = self.frame;
            recon_row.filter_records.needs = context.params.filter_record_needs;
            let more = self.walk_leaves(tile, context, recon_row)?;
            self.close_walk(more, tile_offset)?;
            Ok(!more)
        };
        fn walk_leaves(&mut self, tile: &mut DecodeTileWorkUnit, context: &TileParseContext<'_>, row: &mut ReconRow) -> Result<bool> => {
            let tile_offset = tile.tile_byte_span().start;
            let walk = self.walk.active_mut()?;
            let sb_mask = walk.sb_mask();
            let mut block_context = super::BlockDecodeContext {
                sink: super::InterLeafSink {
                    sequence: context.sequence, core: context.core, params: context.params, tile_offset,
                    coeff_ctx: &mut self.coeff_ctx, luma_tx_types: &mut self.luma_tx_types,
                    residual_blocks: &mut row.residual_blocks, residual_arena: &mut row.residual_coeffs,
                    mv_grid: &mut self.mv_grid, filter_records: &mut row.filter_records, slots: &mut row.slots, entries: &mut row.entries, sb_mask, sb_has_intrabc: false,
                },
                previous_segment_ids: context.previous_segment_ids,
                gdf_state: &mut self.output.gdf_state, cdef_state: &mut self.output.cdef_state,
                ccso_state: &mut self.output.ccso_state, delta_q_state: &mut self.delta_q_state,
                segment_id_state: &mut self.output.segment_id_state,
                #[cfg(feature = "block-evidence")] evidence_parent: None,
                arena: &mut row.residual_planes,
            };
            let mut on_published = |_: DecodedLeafPublication, ()| {};
            loop {
                block_context.sink.sb_has_intrabc = false;
                let first = block_context.sink.entries.len();
                let Some(origin) = walk.decode_next_superblock(tile, &mut block_context, &mut on_published)
                    .map_err(|e| map_inter_multiblock_error(e, tile_offset))? else { return Ok(false); };
                if let Some(sb) = ReconSuperblock::new(origin, first..block_context.sink.entries.len(), walk.allow_extra_ibc_range(), walk.bru_mode() == crate::bitstream::tile_payload::BRU_INACTIVE) {
                    row.superblocks.push(sb);
                    if block_context.sink.sb_has_intrabc { row.intrabc_end = row.superblocks.len(); }
                }
                if let Some(modes) = &context.params.bru_modes { modes.set(origin[0], origin[1], walk.bru_mode()); }
                if self.numbering.is_some() || walk.at_row_start() { return Ok(true); }
            }
        };
        fn close_walk(&mut self, more: bool, tile_offset: ByteOffset) -> Result<()> => {
            let walk = self.walk.active_mut()?;
            if walk.window_violated() || self.mv_grid.window_violated() { return Err(invalid_inter_tile_scheduling_state()); }
            if more { return Ok(()); }
            let crate::bitstream::tile_payload::GeneralIntraPartitionTreeOutput { symbols, storage } = self.walk.finish()?.into_output();
            self.output.traversal = storage;
            finish_tile_symbols(symbols, tile_offset)
        };
        fn into_output(self) -> (TileParserOutput, TileParseState) => (
            self.output,
            TileParseState { mv_grid: self.mv_grid, coeff_ctx: self.coeff_ctx, luma_tx_types: self.luma_tx_types, traversal: crate::bitstream::tile_payload::TileTraversalStorage::default(), spent_filters: None },
        );
        #[expect(clippy::too_many_arguments)]
        pub(super) fn scheduled(
            tile: &mut DecodeTileWorkUnit, tile_bytes: &'payload [u8], context: &TileParseContext<'_>,
            cdef_state: CdefState, gdf_state: GdfState, ccso_state: CcsoState,
            parse: TileParseState, parse_progress: &ParseProgress, (index, tiles): (usize, usize),
        ) -> Result<Self> => {
            let unit_count = parse_progress.geometry().ok_or_else(invalid_inter_tile_scheduling_state)?.unit_count;
            let mut parser = Self::new(tile, tile_bytes, context, cdef_state, gdf_state, ccso_state, parse, NeighbourGridMode::Edges)?;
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
        pub(super) fn parse_scheduled_unit(&mut self, tile: &mut DecodeTileWorkUnit, context: &TileParseContext<'_>, parse_progress: &ParseProgress) -> Result<bool> => {
            let mut row = parse_progress.take_row_buffers();
            let last = self.fill_next_unit(tile, context, &mut row)?;
            if last && self.numbering.is_some_and(|n| n.trailing.is_none()) {
                if !row.superblocks.is_empty() { return Err(invalid_inter_tile_scheduling_state()); }
                parse_progress.return_row_buffers(row);
            } else { parse_progress.publish_row(row)?; }
            Ok(last)
        };
        pub(super) fn finish_scheduled(self, parse_progress: &ParseProgress) -> Result<ParsedTile> => {
            if !matches!(self.walk, TileParserWalk::Finished) { return Err(invalid_inter_tile_scheduling_state()); }
            parse_progress.geometry().ok_or_else(invalid_inter_tile_scheduling_state)?;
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
            if sequence.inter.as_ref().is_some_and(|i| i.enable_refmvbank) {
                self.ref_mv_bank.get_or_insert_with(super::super::find_mv_stack::RefMvBank::new).reset();
            } else { self.ref_mv_bank = None; }
            self.warp_param_bank.reset();
            self.ibc_local.reset_for_tile(sequence, core, tile_rows, tile_cols, sb_h4);
        };
        fn resolve_unit(
            &mut self, grid: &mut NeighbourMvGrid, (sequence, core, params): (&SequenceHeader, &FrameHeaderCore, &TileWalkParams),
            temporal_context: &TemporalMvView<'_>, local_ibc_end: usize, row: &mut ReconRow, tile_offset: ByteOffset,
        ) -> Result<()> => {
            if row.superblocks.is_empty() { return Ok(()); }
            if core.frame_is_intra == Some(true) && !params.allow_intrabc && row.slots.is_empty() {
                if row.superblocks.iter().any(|sb| row.entries.get(sb.entries.clone()).is_none()) { return Err(invalid_inter_tile_scheduling_state()); }
                grid.resolve_new_intra_leaves();
            } else {
                let ibc_local = if local_ibc_end > 0 { self.ibc_local.ensure_active()? } else { None };
                resolve_parsed_leaves(row, local_ibc_end, &mut MvResolutionState {
                    #[cfg(feature = "block-evidence")]
                    evidence: params.block_evidence.as_ref().and_then(|e| e.tile(row.tile)).filter(|e| e.wants_blocks()),
                    grid, ref_mv_bank: &mut self.ref_mv_bank, warp_param_bank: &mut self.warp_param_bank,
                    ibc_local, core,
                    temporal: frame_uses_temporal_mvs(core).then_some(temporal_context),
                    order_hints: temporal_context.order_hint_mv_context(),
                    drl_reorder: sequence_drl_reorder(sequence),
                    max_drl_bits_minus_1: params.max_drl_bits_minus_1,
                    frame_precision: params.frame_mv_precision(),
                    tile_offset, sb_h4: params.sb_h4, mi_rows: params.mi_rows, mi_cols: params.mi_cols,
                })?;
            }
            if grid.window_violated() { return Err(invalid_inter_tile_scheduling_state()); }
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
            for sb in &self.superblocks {
                let entries = self.entries.get(sb.entries.clone()).ok_or_else(invalid_inter_tile_scheduling_state)?;
                for entry in entries {
                    let Some((r, c, n4w, n4h)) = entry.publication.luma_tree_block(sb.origin) else { continue; };
                    let (syntax, stored) = match entry.slot_mut(&mut self.slots) {
                        Some(LeafSlot::PendingInter(cmd)) => (cmd.syntax.flag_syntax(cmd.block.ref_frame0), Some(&mut cmd.leaf)),
                        Some(LeafSlot::PendingIntrabc(b)) => (non_inter_flag_syntax(Some((b.residual.is_none(), b.info.morph_pred())), frame_precision), None),
                        None if matches!(entry.state, EntryState::Intra(_)) => (non_inter_flag_syntax(None, frame_precision), None),
                        _ => continue,
                    };
                    let leaf = grid.record_flags(r, c, n4w, n4h, syntax);
                    if let Some(stored) = stored { *stored = leaf; }
                }
            }
            Ok(())
        };
        pub(super) fn take_precompute_error(&mut self) -> Option<(usize, crate::DecodeError)> => self.precompute_error.take();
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
            workers: (0..workers.max(1)).map(|_| ReconWorker::default()).collect(),
            shared: Mutex::default(),
        };
        fn worker(&self, worker: usize) -> Option<&ReconWorker<T>> => self.workers.get(worker.checked_rem(self.workers.len())?);
        fn with_scratch[R](&self, worker: usize, f: impl FnOnce(&mut deferred_recon::InterReconScratch<T>) -> R) -> Result<R> =>
            Ok(f(&mut self.worker(worker).ok_or_else(invalid_inter_tile_scheduling_state)?.scratch.lock()));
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
            let pub_ = self.publication.get_mut();
            pub_.next_batch = 0;
            pub_.records.clear();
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
        pub(super) fn take_row(&self, index: usize) -> Option<ReconRow> => self.rows.lock().slots.get_mut(index).and_then(Option::take);
        pub(super) fn take_deblock_records(&self, deblock: &mut crate::filters::deblock::FrameDeblock) =>
            deblock.append_records(&mut self.publication.lock().records);
        pub(super) fn finish_records(&self, target: &mut crate::filters::wienerns_lr::FrameFilterRecords) => {
            let records = &mut self.publication.lock().records;
            debug_assert!(target.tx_skip_records.is_empty());
            debug_assert!(target.deblock_blocks.is_empty() && target.chroma_deblock_blocks.is_empty());
            core::mem::swap(&mut target.tx_skip_records, &mut records.tx_skip_records);
            if !records.deblock_blocks.is_empty() || !records.chroma_deblock_blocks.is_empty() {
                core::mem::swap(&mut target.deblock_blocks, &mut records.deblock_blocks);
                core::mem::swap(&mut target.chroma_deblock_blocks, &mut records.chroma_deblock_blocks);
            }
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
        pub(crate) fn kernels(&self) -> splot_recon::KernelSelection => DecodeBuffers::kernels_of(self.buffers.as_ref());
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
    fn inter_tile_coeff_context_error(error: &TileCoeffStateError) -> crate::DecodeError => match error {
        TileCoeffStateError::Allocation(_) => inter_allocation!("inter coefficient context state"),
        _ => DecodeHeaderStateError::InvalidInterTileConstructionState.into(),
    };
    fn inter_tile_segment_id_error(error: &TileSegmentIdStateError) -> crate::DecodeError => match error {
        TileSegmentIdStateError::Allocation { .. } => inter_allocation!("inter segment id state"),
        TileSegmentIdStateError::EmptyDimensions { .. } | TileSegmentIdStateError::ArithmeticOverflow { .. } =>
            DecodeHeaderStateError::InvalidInterTileConstructionState.into(),
    };
    fn inter_tile_block_decoded_error(error: &TileBlockDecodedStateError) -> crate::DecodeError => match error {
        TileBlockDecodedStateError::InvalidPlanes { .. } | TileBlockDecodedStateError::EmptySuperblock
        | TileBlockDecodedStateError::InvalidSubsampling { .. } | TileBlockDecodedStateError::Overflow =>
            DecodeHeaderStateError::InvalidInterTileConstructionState.into(),
    };
    fn inter_tile_grid_error(error: &TileGridConstructionError, allocation_context: &'static str) -> crate::DecodeError => match error {
        TileGridConstructionError::Allocation => splot_recon::ReconError::WorkspaceAllocationFailed { plane: PlaneId::Y, context: allocation_context }.into(),
        TileGridConstructionError::EmptyDimensions | TileGridConstructionError::ReversedDimensions | TileGridConstructionError::AreaOverflow =>
            DecodeHeaderStateError::InvalidInterTileConstructionState.into(),
    };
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
    fn precompute_recon_row[T: ReconSample](
        backend: splot_core::simd::SimdBackend, ready: &mut ScheduledRow<T>, tile_offset: ByteOffset,
        scratch: &mut deferred_recon::InterReconScratch<T>, block_decoded: &TileBlockDecodedState,
        temporal: &TemporalMvContext, context: &TileDecodeContext<'_, T>,
    ) => {
        let Some(rect) = ready.surface.as_mut() else { return; };
        let row = &mut ready.row;
        let surface = &mut CurrentFrameSurface::OwnedRect(rect);
        let info = surface.info();
        let shared = context.recon(tile_offset, temporal);
        let TileWalkParams { sb_h4, record_motion, .. } = *context.params;
        'superblocks: for superblock in &mut row.superblocks {
            let entry_start = superblock.entries.start;
            let Some(entries) = row.entries.get_mut(superblock.entries.clone()) else { break; };
            let mut skipped_any = false;
            for (offset, entry) in entries.iter_mut().enumerate() {
                let Some((resolved, placement)) = entry.inter(&row.slots) else {
                    if record_motion
                        && let Some(clear) = entry.temporal_clear_record(superblock.origin)
                    {
                        row.temporal.push(clear);
                    }
                    skipped_any = true;
                    continue;
                };
                let command = &deferred_recon::InterReconCommand::from_resolved(resolved, placement, entry.publication.tree_block(superblock.origin));
                let placed = &command.placed;
                let safe = !placed.block.reads_current_frame()
                    && (!skipped_any || (placed.luma_w() >= 8 && placed.luma_h() >= 8
                        && [placed.chroma_luma_x(), placed.chroma_luma_y(), placed.chroma_luma_w(), placed.chroma_luma_h()]
                            == [placed.luma_x(), placed.luma_y(), placed.luma_w(), placed.luma_h()]));
                debug_assert!(!safe || command.prepass_write_is_contained(superblock.origin, sb_h4, info, &row.residual_blocks), "a superblock's leaves write only inside it");
                let start = row.temporal.len();
                let result = if safe {
                    ready.surface_written = true;
                    entry.state = EntryState::Spent;
                    scratch.reconstruct(backend, command, surface, block_decoded, record_motion.then_some(&mut row.temporal), &row.residual_blocks, &row.residual_coeffs, &shared)
                } else {
                    skipped_any = true;
                    if !record_motion { continue; }
                    scratch.predict(backend, command, surface, None, Some(&mut row.temporal), &shared)
                };
                if let Err(error) = result {
                    row.temporal.truncate(start);
                    row.precompute_error.get_or_insert((entry_start + offset, error));
                    break 'superblocks;
                }
            }
            if !skipped_any { superblock.entries.end = entry_start; }
        }
    };
    pub(super) fn tile_filter_states(
        (cdef, gdf, ccso): (&CdefState, &GdfState, &CcsoState), tile: &DecodeTileWorkUnit, spent: Option<TileFilters>,
    ) -> Result<TileFilters> => {
        let rows = tile.mi_row_range().start as usize..tile.mi_row_range().end as usize;
        let cols = tile.mi_col_range().start as usize..tile.mi_col_range().end as usize;
        let (sc, sg, scc) = match spent { Some((c, g, cc)) => (Some(c), Some(g), Some(cc)), None => (None, None, None) };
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
    #[expect(clippy::too_many_arguments)]
    pub(super) fn decode_tiles[T: ReconSample](
        backend: splot_core::simd::SimdBackend, mut scratch: TileDecodeScratch<T>,
        frame_filter_records: &mut crate::filters::wienerns_lr::FrameFilterRecords,
        plan: &mut crate::bitstream::tile_payload::DecodeTilePayloadPlan<'_>,
        params: &TileWalkParams, sequence: &SequenceHeader, core: &FrameHeaderCore,
        temporal_context: &TemporalMvContext, reference: &InterReferenceState<T>, ref_frame_idx: &[u32],
        mut workspace: CurrentFrameWorkspace<T>, mut cdef_state: CdefState, mut gdf_state: GdfState,
        mut ccso_state: CcsoState, mut motion_field: TemporalMotionField, mut segment_ids: Option<&mut FrameSegmentIdMap>,
    ) -> Result<(TileDecodeScratch<T>, CurrentFrameWorkspace<T>, TileDecodeOutput)> => {
        let mut parse_state = core::mem::take(&mut scratch.parse);
        let context = params.context(sequence, core, reference, ref_frame_idx);
        let &TileWalkParams { mi_rows, mi_cols, sb_h4, .. } = params;
        frame_filter_records.clear();
        let any_lossless = plan.work_units().first().is_some_and(|u| u.coeff_frame_facts().lossless_array.iter().any(|&b| b));
        if params.filter_record_needs.deblock && !any_lossless
            && let Some(df) = core.deblocking_filter_params.filter(|df| !df.allow_df_sub_pu && df.apply_deblocking_filter != [false; 4])
        {
            frame_filter_records.arm_direct_deblock_facts(mi_rows, mi_cols, df, sequence.general.chroma_format_idc)?;
        }
        let (mut decoded_any, single_tile) = (false, plan.work_units().len() == 1);
        let mut block_decoded = TileBlockDecodedState::default();
        let references = reference.pixel_reference_gate(super::super::named_pixel_reference_slots(core));
        scratch.row_buffers.reserve_unit(superblock_coefficient_capacity(sb_h4, sequence.general.chroma_format_idc)?)?;
        for index in 0..plan.work_units().len() {
            let (tile_bytes, tile) = plan.tile_mut(index).ok_or_else(invalid_inter_tile_scheduling_state)?;
            let tile_offset = tile.tile_byte_span().start;
            reset_tile_block_decoded(&mut block_decoded, context.sequence.general.chroma_format_idc, context.params, tile.mi_col_range().end as usize, tile.mi_row_range().end as usize)?;
            let tile_mi_rows = tile.mi_row_range().start as usize..tile.mi_row_range().end as usize;
            let tile_mi_cols = tile.mi_col_range().start as usize..tile.mi_col_range().end as usize;
            let unit_count = tile_unit_capacity(&tile_mi_rows, &tile_mi_cols, mi_rows, mi_cols, sb_h4);
            let frame_filters;
            let (tile_cdef, tile_gdf, tile_ccso) = if single_tile {
                frame_filters = None;
                (cdef_state, gdf_state, ccso_state)
            } else {
                let states = tile_filter_states((&cdef_state, &gdf_state, &ccso_state), tile, parse_state.spent_filters.take())?;
                frame_filters = Some((cdef_state, gdf_state, ccso_state));
                states
            };
            let parse = context.parse();
            let mut parser = TileParser::new(tile, tile_bytes, &parse, tile_cdef, tile_gdf, tile_ccso, parse_state, NeighbourGridMode::Motion)?;
            let resolve = scratch.resolve_state.get_or_insert_with(Box::default);
            resolve.reset_for_tile(sequence, core, tile_mi_rows.clone(), tile_mi_cols.clone(), sb_h4);
            references.wait()?;
            let temporal_view = temporal_context.view();
            let shared = context.recon(tile_offset, temporal_context);
            let (row, ordered) = (&mut scratch.row_buffers, &mut scratch.ordered);
            crate::pipeline::general_intra::swap_general_intra_scratch(ordered.general_intra_mut(), &mut workspace);
            let result = ordered.with_installed(|scratch| {
                let (mut parsed, mut reached_last) = (0, false);
                while !reached_last && parsed < unit_count {
                    reached_last = parser.fill_next_unit(tile, &parse, row)?;
                    let local_ibc_end = if params.allow_local_intrabc { row.superblocks.len() } else { 0 };
                    resolve.resolve_unit(&mut parser.mv_grid, (sequence, core, params), &temporal_view, local_ibc_end, row, tile_offset)?;
                    #[cfg(test)]
                    if reached_last || parser.at_row_start() {
                        crate::prediction::inter::find_mv_stack::neighbour_state_tests::observe_resolved_unit(&parser.mv_grid);
                    }
                    row.filter_records.publish_into(frame_filter_records);
                    pixel_commit::replay_recon_row::<T, true>(backend, row, &mut parsed, &mut decoded_any, params.record_motion, scratch, Some(&mut workspace), &mut block_decoded, &shared)?;
                    if params.record_motion {
                        motion_field.record_blocks(&row.temporal);
                        row.temporal.clear();
                    }
                }
                if !reached_last { return Err(invalid_inter_tile_scheduling_state()); }
                Ok(())
            });
            crate::pipeline::general_intra::swap_general_intra_scratch(ordered.general_intra_mut(), &mut workspace);
            result?;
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
        Ok((scratch, workspace, TileDecodeOutput { cdef_state, gdf_state, ccso_state, motion_field }))
    };
}

#[cfg(test)]
#[path = "tile_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tile_state_tests.rs"]
mod state_tests;
