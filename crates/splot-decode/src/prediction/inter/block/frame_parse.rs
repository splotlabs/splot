// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The block-level parse/reconstruct seam of one inter frame.
//!
//! The entropy pass reads no reference sample and no projected motion field —
//! its § 7.12.2 TIP reference pair comes from the header's order hints — so it
//! settles by the bitstream alone. [`InterFrameParser`] advances one unit at a
//! time, then finalizes the frame's CDF subset and filter
//! grids, which are entropy-pass products too. What is still owed is the § 7.9
//! temporal prelude, the § 7.12 resolve pass and reconstruction.
//! [`prepare_scheduled_recon`] converts that work into the row graph
//! once the frame becomes admissible.

use super::super::MotionFieldHandle;
use super::*;
use splot_core::headers::frame::RefIdxBuf;
use std::sync::Arc;

#[cfg(test)]
mod scheduled_frame;

/// One inter frame after its entropy pass, owned so its reconstruction can run
/// after the driver has moved on to the next frame's parse.
pub(crate) struct InterFrameParse {
    unit_count: usize,
    records: crate::filters::wienerns_lr::FrameFilterRecords,
    /// The end-of-walk CDF subset published to the canonical `PipelineFrame`.
    pub(crate) frame_cdfs: Arc<FrameCdfSubset>,
    cdef_grid: crate::filters::cdef::CdefUnitGrid,
    /// The walk-parsed CCSO blocks, whose reused planes are copied once the
    /// grids they reuse are published.
    ccso_state: crate::filters::wienerns_lr::tx_records::ccso::CcsoState,
    pub(crate) segment_ids: Arc<FrameSegmentIdMap>,
    gdf_grid: Option<crate::filters::gdf::GdfBlockGrid>,
    products: Option<super::super::FrameProductWriters>,
}

/// Resumable entropy state; input bytes are passed per parse step.
pub(crate) struct InterFrameParser {
    parser: Option<Box<tile::TileParser<splot_core::symbol::SymbolDecoderState>>>,
    single_parsed: Option<tile::ParsedTile>,
    setup: super::InterParseSetup,
    tiles: usize,
    /// Tiles parsed so far.
    tile: usize,
    /// The parsed tiles of a multi-tile frame, until they merge in tile order.
    kept: Vec<Option<tile::ParsedTile>>,
    /// Units the merged tiles published: all but the last tile parse a
    /// trailing empty unit they do not publish.
    merged_units: usize,
    segment_ids: Vec<TileSegmentIdState>,
}

impl InterFrameParser {
    pub(crate) const fn new(setup: super::InterParseSetup, tiles: usize) -> Self {
        Self {
            parser: None,
            single_parsed: None,
            setup,
            tiles,
            tile: 0,
            kept: Vec::new(),
            merged_units: 0,
            segment_ids: Vec::new(),
        }
    }

    /// Lays tile `tile`'s filter states out of the frame's, which no tile
    /// merges into before every tile is parsed.
    pub(crate) fn open_tile(
        &self,
        tile: &crate::bitstream::tile_payload::DecodeTileWorkUnit,
        parse_progress: &tile::ParseProgress,
    ) -> Result<OpenTile> {
        let mut parse = parse_progress.take_parse_state();
        let (cdef, gdf, ccso) = self
            .setup
            .filter_states
            .as_ref()
            .ok_or_else(tile::invalid_inter_tile_scheduling_state)?;
        let states = tile::tile_filter_states((cdef, gdf, ccso), tile, parse.spent_filters.take())?;
        Ok(OpenTile {
            params: self.setup.params.clone(),
            states,
            parse,
        })
    }

    /// Keeps tile `index`'s parse, returning whether every tile is kept.
    pub(crate) fn keep_tile(&mut self, index: usize, parsed: TileParse) -> Result<bool> {
        if self.kept.is_empty() {
            self.kept
                .try_reserve_exact(self.tiles)
                .map_err(|_| inter_allocation!("inter parsed tiles"))?;
            self.kept.resize_with(self.tiles, || None);
        }
        match self.kept.get_mut(index) {
            Some(slot @ None) => *slot = Some(parsed.0),
            _ => return Err(tile::invalid_inter_tile_scheduling_state()),
        }
        self.tile += 1;
        Ok(self.tile == self.tiles)
    }

    /// Merges the kept tiles into the frame in tile order.
    pub(crate) fn merge_tiles(
        &mut self,
        work_units: &[crate::bitstream::tile_payload::DecodeTileWorkUnit],
        parse_progress: &tile::ParseProgress,
        records: &mut crate::filters::wienerns_lr::FrameFilterRecords,
    ) -> Result<()> {
        records.clear();
        let frame = self
            .setup
            .filter_states
            .as_mut()
            .ok_or_else(tile::invalid_inter_tile_scheduling_state)?;
        let last = self.tiles.saturating_sub(1);
        for (index, (tile, parsed)) in work_units.iter().zip(&mut self.kept).enumerate() {
            let units = parsed
                .take()
                .ok_or_else(tile::invalid_inter_tile_scheduling_state)?
                .merge_scheduled_tile(
                    tile,
                    parse_progress,
                    frame,
                    records,
                    &mut self.segment_ids,
                )?;
            self.merged_units += units - usize::from(index < last);
        }
        Ok(())
    }

    /// Parses superblock units in `chunk_units` batches while `continue_parsing`
    /// holds, returning whether the frame's entropy pass has ended.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn parse_chunks_while(
        &mut self,
        tile: &mut crate::bitstream::tile_payload::DecodeTileWorkUnit,
        tile_bytes: &[u8],
        sequence: &SequenceHeader,
        core: &FrameHeaderCore,
        previous_segment_ids: Option<&SegmentIdMapHandle>,
        parse_progress: &tile::ParseProgress,
        chunk_units: core::num::NonZeroUsize,
        continue_parsing: impl FnMut() -> bool,
    ) -> Result<bool> {
        if self.tiles != 1 {
            return Err(tile::invalid_inter_tile_scheduling_state());
        }
        if self.single_parsed.is_some() {
            return Ok(true);
        }
        let context = &self
            .setup
            .params
            .parse_context(sequence, core, previous_segment_ids);
        let tile_offset = tile.tile_byte_span().start;
        let parser = if let Some(paused) = self.parser.take() {
            paused.resume(tile_bytes, tile_offset)?
        } else {
            let (cdef_state, gdf_state, ccso_state) = self
                .setup
                .filter_states
                .take()
                .ok_or_else(tile::invalid_inter_tile_scheduling_state)?;
            tile::TileParser::scheduled(
                tile,
                tile_bytes,
                context,
                cdef_state,
                gdf_state,
                ccso_state,
                parse_progress.take_parse_state(),
                parse_progress,
                (0, 1),
            )?
        };
        match step_scheduled_parser(
            parser,
            tile,
            context,
            parse_progress,
            chunk_units,
            continue_parsing,
        )? {
            ParserStep::Paused(paused) => {
                self.parser = Some(paused);
                Ok(false)
            }
            ParserStep::Finished(parsed) => {
                self.single_parsed = Some(parsed);
                Ok(true)
            }
        }
    }

    pub(crate) fn finish(
        self,
        work_units: &mut [crate::bitstream::tile_payload::DecodeTileWorkUnit],
        mut records: crate::filters::wienerns_lr::FrameFilterRecords,
        core: &FrameHeaderCore,
        previous_segment_ids: Option<&SegmentIdMapHandle>,
        parse_progress: &tile::ParseProgress,
        mut products: super::super::FrameProductWriters,
    ) -> Result<InterFrameParse> {
        let super::InterParseSetup {
            params,
            filter_states,
            initial_frame_cdfs,
        } = self.setup;
        let previous =
            final_segment_ids(core, previous_segment_ids, params.mi_rows, params.mi_cols);
        let segment_ids = if previous.is_some() {
            None
        } else {
            products.segment_ids(
                params.mi_rows,
                params.mi_cols,
                super::segmentation_enabled(core),
            )?
        };
        let (unit_count, cdef_state, gdf_state, ccso_state) = if self.tiles == 1 {
            let parsed = self
                .single_parsed
                .ok_or_else(tile::invalid_inter_tile_scheduling_state)?;
            records.clear();
            parsed.finish_single_tile_filter_state(parse_progress, &mut records, segment_ids)?
        } else {
            if self.parser.is_some() || self.tile != self.tiles {
                return Err(tile::invalid_inter_tile_scheduling_state());
            }
            if let Some(map) = segment_ids {
                self.segment_ids
                    .iter()
                    .for_each(|tile| map.merge_tile(tile));
            }
            let (cdef, gdf, ccso) =
                filter_states.ok_or_else(tile::invalid_inter_tile_scheduling_state)?;
            (self.merged_units, cdef, gdf, ccso)
        };
        super::validate_bru_regions(params.bru_modes.as_deref(), work_units)?;
        let frame_cdfs = finish_frame_cdfs(&initial_frame_cdfs, work_units, &mut products)?;
        if let Some(previous) = previous {
            products.inherit_segment_ids(previous)?;
        }
        let segment_ids = products.finish_segment_ids()?;
        Ok(InterFrameParse {
            unit_count,
            records,
            frame_cdfs,
            cdef_grid: cdef_state.into_grid()?,
            ccso_state,
            segment_ids,
            gdf_grid: gdf_state.into_grid()?,
            products: Some(products),
        })
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "transient parse step return value; Finished is moved immediately into kept or single_parsed"
)]
enum ParserStep {
    Paused(Box<tile::TileParser<splot_core::symbol::SymbolDecoderState>>),
    Finished(tile::ParsedTile),
}

fn step_scheduled_parser(
    mut parser: tile::TileParser<SymbolDecoder<'_>>,
    tile: &mut crate::bitstream::tile_payload::DecodeTileWorkUnit,
    context: &tile::TileParseContext<'_>,
    parse_progress: &tile::ParseProgress,
    chunk_units: core::num::NonZeroUsize,
    mut continue_parsing: impl FnMut() -> bool,
) -> Result<ParserStep> {
    loop {
        for _ in 0..chunk_units.get() {
            if parser.parse_scheduled_unit(tile, context, parse_progress)? {
                return parser
                    .finish_scheduled(parse_progress)
                    .map(ParserStep::Finished);
            }
        }
        if !parser.is_exhausted() && !continue_parsing() {
            return Ok(ParserStep::Paused(Box::new(parser.suspend())));
        }
    }
}

/// One tile of a multi-tile frame, laid out to parse on its own.
pub(crate) struct OpenTile {
    params: tile::TileWalkParams,
    states: (CdefState, GdfState, CcsoState),
    parse: tile::TileParseState,
}

struct PausedTileState {
    params: tile::TileWalkParams,
    parser: tile::TileParser<splot_core::symbol::SymbolDecoderState>,
}

/// A multi-tile parser suspended between superblock rows under backpressure.
pub(crate) struct PausedTile(Box<PausedTileState>);

/// Outcome of one bounded parse step on a multi-tile job.
#[expect(
    clippy::large_enum_variant,
    reason = "transient parse step return value; Finished is moved immediately into kept"
)]
pub(crate) enum TileParseStep {
    Paused(PausedTile),
    Finished(TileParse),
}

/// One parsed tile, kept until the frame merges every tile.
pub(crate) struct TileParse(tile::ParsedTile);

impl OpenTile {
    /// Steps tile `index` of `tiles` in `chunk_units` batches while `continue_parsing` holds.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn parse_chunks_while(
        self,
        tile: &mut crate::bitstream::tile_payload::DecodeTileWorkUnit,
        tile_bytes: &[u8],
        sequence: &SequenceHeader,
        core: &FrameHeaderCore,
        previous_segment_ids: Option<&SegmentIdMapHandle>,
        parse_progress: &tile::ParseProgress,
        (index, tiles): (usize, usize),
        chunk_units: core::num::NonZeroUsize,
        continue_parsing: impl FnMut() -> bool,
    ) -> Result<TileParseStep> {
        let step = {
            let context = &self
                .params
                .parse_context(sequence, core, previous_segment_ids);
            let (cdef, gdf, ccso) = self.states;
            let parser = tile::TileParser::scheduled(
                tile,
                tile_bytes,
                context,
                cdef,
                gdf,
                ccso,
                self.parse,
                parse_progress,
                (index, tiles),
            )?;
            step_scheduled_parser(
                parser,
                tile,
                context,
                parse_progress,
                chunk_units,
                continue_parsing,
            )?
        };
        Ok(finish_tile_step(self.params, step))
    }
}

impl PausedTile {
    /// Resumes a paused multi-tile parser in `chunk_units` batches while `continue_parsing` holds.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn parse_chunks_while(
        self,
        tile: &mut crate::bitstream::tile_payload::DecodeTileWorkUnit,
        tile_bytes: &[u8],
        sequence: &SequenceHeader,
        core: &FrameHeaderCore,
        previous_segment_ids: Option<&SegmentIdMapHandle>,
        parse_progress: &tile::ParseProgress,
        chunk_units: core::num::NonZeroUsize,
        continue_parsing: impl FnMut() -> bool,
    ) -> Result<TileParseStep> {
        let PausedTileState { params, parser } = *self.0;
        let step = {
            let context = &params.parse_context(sequence, core, previous_segment_ids);
            let parser = parser.resume(tile_bytes, tile.tile_byte_span().start)?;
            step_scheduled_parser(
                parser,
                tile,
                context,
                parse_progress,
                chunk_units,
                continue_parsing,
            )?
        };
        Ok(finish_tile_step(params, step))
    }
}

fn finish_tile_step(params: tile::TileWalkParams, step: ParserStep) -> TileParseStep {
    match step {
        ParserStep::Paused(parser) => {
            TileParseStep::Paused(PausedTile(Box::new(PausedTileState {
                params,
                parser: *parser,
            })))
        }
        ParserStep::Finished(parsed) => TileParseStep::Finished(TileParse(parsed)),
    }
}

impl InterFrameParse {
    /// Publishes the products the next frames' entropy passes read.
    pub(crate) fn publish_products(&mut self) -> Result<()> {
        self.products
            .as_mut()
            .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?
            .settle_entropy(Arc::clone(&self.frame_cdfs), Arc::clone(&self.segment_ids));
        Ok(())
    }
    /// Hands the frontier the filter state the § 8.2 pass settles last.
    ///
    /// Reconstruction is already admitted by the time this runs; only the
    /// § 7.17 frontier chain waits on it.
    pub(in crate::prediction::inter) fn attach_filters<T: ReconSample>(
        self,
        pending: PendingFilterAttach<T>,
        tile: &tile::ScheduledTileRecon<T>,
        parse_progress: &Arc<super::tile::ParseProgress>,
        filter_shell: crate::filters::wienerns_lr::recon::OwnedFilterShell<T>,
        reused_ccso: [Option<&crate::filters::ccso::CcsoUnitGrid>; 3],
    ) -> Result<()> {
        let Self {
            unit_count,
            mut records,
            frame_cdfs: _,
            cdef_grid,
            mut ccso_state,
            segment_ids: _,
            gdf_grid,
            products,
        } = self;
        let mut products =
            products.ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
        ccso_state.load_reused_blocks(reused_ccso)?;
        let ccso_grid = products.finish_ccso(ccso_state)?;
        products.settle_ccso(ccso_grid.clone());
        let PendingFilterAttach {
            info,
            plane_sizes,
            filter_sink_setup,
            core,
            progress,
        } = pending;
        if parse_progress
            .geometry()
            .is_none_or(|geometry| geometry.unit_count != unit_count)
        {
            return Err(tile::invalid_inter_tile_scheduling_state());
        }
        let lossless_grid = tile.take_deblock_records();
        parse_progress.append_records(&mut records);
        let (filter_setup, _) = filter_sink_setup.deferred_filter_setup(
            info,
            plane_sizes,
            InterFilterInputs {
                #[cfg(feature = "block-evidence")]
                stage_capture: None,
                records,
                cdef_grid,
                ccso_grid,
                gdf_grid,
                motion_field: TemporalMotionField::empty(),
            },
            lossless_grid,
            core,
            progress,
        )?;
        tile.attach_filters(filter_setup, filter_shell)
    }
}

/// The frame-level filter inputs a scheduled walk keeps until its § 8.2 pass
/// has settled the grids they are built from.
pub(crate) struct PendingFilterAttach<T: ReconSample> {
    info: splot_recon::DecodedFrameInfo,
    plane_sizes: [Option<splot_recon::PlaneSize>; 3],
    filter_sink_setup: crate::pipeline::frame_engine::finish::FilterSinkSetup,
    core: Arc<FrameHeaderCore>,
    progress: Arc<crate::pipeline::frame_progress::FrameProgress<T>>,
}

/// Runs the temporal prelude and builds the scheduled reconstruction from the
/// half of the walk that is settled before the entropy pass reads a unit.
#[expect(clippy::too_many_arguments)]
pub(in crate::prediction::inter) fn prepare_scheduled_recon<T: ReconSample>(
    scratch: InterDecodeScratch<T>,
    reusable: &mut tile::ScheduledTileWorkspace<T>,
    temporal: &mut Arc<TemporalMvContext>,
    workers: Arc<tile::InterReconScratchPool<T>>,
    filter_sink_setup: crate::pipeline::frame_engine::finish::FilterSinkSetup,
    progress: Arc<crate::pipeline::frame_progress::FrameProgress<T>>,
    sequence: Arc<SequenceHeader>,
    core: Arc<FrameHeaderCore>,
    ref_frame_idx: RefIdxBuf,
    reference: Arc<InterReferenceState<T>>,
    workspace: Option<CurrentFrameWorkspace<T>>,
    motion_handle: MotionFieldHandle,
    parse_progress: &Arc<super::tile::ParseProgress>,
    params: &tile::TileWalkParams,
    prelude: TemporalPrelude,
    motion_field: TemporalMotionField,
    deblock: Option<crate::filters::deblock::OwnedDeblockRecords>,
    lossless_cells: Option<[Vec<bool>; 2]>,
) -> Result<(tile::ScheduledTileRecon<T>, PendingFilterAttach<T>)> {
    let mut parked = scratch;
    let mut tile = parked.tile.take().unwrap_or_default();
    tile.buffers.clone_from(&parked.buffers);
    let context =
        Arc::get_mut(temporal).ok_or(DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
    if let Some(buffers) = &parked.buffers {
        context.set_decode_buffers(buffers);
    }
    let temporal_plan =
        prelude.begin_scheduled(context, &core, ref_frame_idx.as_slice(), &reference)?;
    let info = progress.info();
    let plane_sizes = progress.plane_storage_sizes();
    let filter_count = crate::filters::gdf::stripe_ranges(&core, filter_sink_setup.luma_height)
        .try_fold(0, |count, range| range.map(|_| count + 1))?;
    let tile = tile::prepare_scheduled_tile(
        tile,
        parked,
        reusable,
        workers,
        params.clone(),
        sequence,
        Arc::clone(&core),
        Arc::clone(temporal),
        reference,
        ref_frame_idx,
        workspace,
        &progress,
        filter_count,
        motion_field,
        motion_handle,
        temporal_plan,
        Arc::clone(parse_progress),
    )?;
    if let Some(deblock) = deblock {
        tile.arm_deblock(
            deblock,
            filter_sink_setup.deblock_quant_deltas,
            lossless_cells,
        )?;
    }
    Ok((
        tile,
        PendingFilterAttach {
            info,
            plane_sizes,
            filter_sink_setup,
            core,
            progress,
        },
    ))
}

#[cfg(test)]
impl<T: ReconSample> InterDecodeScratch<T> {
    pub(crate) fn frame_filter_records_capacity(&self) -> usize {
        self.frame_filter_records
            .last()
            .map_or(0, |records| records.deblock_blocks.capacity())
    }

    pub(crate) fn derived_filter_record_capacities(&self) -> (usize, usize, usize) {
        let empty = crate::filters::wienerns_lr::FrameFilterRecords::default();
        let records = self.frame_filter_records.last().unwrap_or(&empty);
        (
            records.cdef_grid_values.capacity(),
            records.cdef_strengths.capacity(),
            records.tx_skip_grid_values.capacity(),
        )
    }
}
