// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The block-level parse/reconstruct seam of one inter frame.

use std::sync::Arc;

use splot_core::headers::frame::RefIdxBuf;

use super::super::MotionFieldHandle;
use super::*;
use crate::bitstream::tile_payload::DecodeTileWorkUnit;

#[cfg(test)]
mod scheduled_frame;

pub(in crate::prediction::inter) struct PausedTile {
    parser: Box<tile::TileParser>,
    symbols: splot_core::symbol::SymbolDecoderState,
}

/// The parser of a running tile. It moves to the heap only when the tile first pauses.
#[expect(
    clippy::large_enum_variant,
    reason = "most tiles never pause and need no allocation"
)]
enum RunningParser {
    Fresh(tile::TileParser),
    Resumed(Box<tile::TileParser>),
}

#[expect(clippy::large_enum_variant, reason = "callers take it apart at once")]
pub(in crate::prediction::inter) enum TileParseStep {
    Paused(PausedTile),
    Finished(tile::ParsedTile),
}

#[expect(
    clippy::large_enum_variant,
    reason = "The parser consumes the tile state on the same stack"
)]
enum TileStart {
    Fresh((CdefState, GdfState, CcsoState), tile::TileParseState),
    Resume(PausedTile),
}

#[expect(
    clippy::large_enum_variant,
    reason = "The scheduler reuses the slots after each frame"
)]
pub(in crate::prediction::inter) enum TileJobSlot {
    Pending(
        DecodeTileWorkUnit,
        core::num::NonZeroUsize,
        Option<PausedTile>,
    ),
    Done(DecodeTileWorkUnit, tile::ParsedTile),
}

inter_structs! {
    /// One inter frame after its entropy pass, owned so its reconstruction can run after the driver has moved on to the next frame's parse.
    pub struct InterFrameParse {
        unit_count: usize, records: crate::filters::wienerns_lr::FrameFilterRecords,
        pub(crate) frame_cdfs: Arc<FrameCdfSubset>,
        ccso_state: crate::filters::wienerns_lr::tx_records::ccso::CcsoState,
        pub(crate) segment_ids: Arc<FrameSegmentIdMap>,
        core: Arc<FrameHeaderCore>, disable_across: bool,
        products: Option<super::super::FrameProductWriters>,
    }
    /// Resumable entropy state; input bytes are passed per parse step.
    pub struct InterFrameParser {
        parser: Option<PausedTile>, single_parsed: Option<tile::ParsedTile>,
        setup: super::InterParseSetup, tiles: usize,
    }
    pub(in crate::prediction::inter) struct OpenTile { params: tile::TileWalkParams, start: TileStart }
    /// The frame-level filter inputs a scheduled walk needs to attach at `ATTACH`.
    pub struct PendingFilterAttach[T: ReconSample] {
        info: splot_recon::DecodedFrameInfo, plane_sizes: [Option<splot_recon::PlaneSize>; 3],
        filter_sink_setup: crate::pipeline::frame_engine::finish::FilterSinkSetup,
        core: Arc<FrameHeaderCore>, progress: Arc<crate::pipeline::frame_progress::FrameProgress<T>>,
        stream: Arc<crate::filters::wienerns_lr::recon::StreamingFilterState>,
    }
}

impl InterFrameParser {
    inter_fns! {
        pub(crate) const fn new(setup: super::InterParseSetup, tiles: usize) -> Self =>
            Self { parser: None, single_parsed: None, setup, tiles };
        pub(in crate::prediction::inter) fn open_tile(&self, tile: &DecodeTileWorkUnit, parse_progress: &tile::ParseProgress, paused: Option<PausedTile>) -> Result<OpenTile> => {
            let start = if let Some(paused) = paused { TileStart::Resume(paused) } else {
                let mut parse = parse_progress.take_parse_state();
                let (cdef, gdf, ccso) = self.setup.filter_states.as_ref().ok_or_else(tile::invalid_inter_tile_scheduling_state)?;
                TileStart::Fresh(tile::tile_filter_states((cdef, gdf, ccso), tile, parse.spent_filters.take())?, parse)
            };
            Ok(OpenTile { params: self.setup.params.clone(), start })
        };
        pub(in crate::prediction::inter) fn parse_chunks_while(
            &mut self, tile: &mut DecodeTileWorkUnit, tile_bytes: &[u8], sequence: &SequenceHeader,
            core: &FrameHeaderCore, previous_segment_ids: Option<&SegmentIdMapHandle>,
            parse_progress: &tile::ParseProgress, chunk_units: core::num::NonZeroUsize,
            continue_parsing: impl FnMut() -> bool,
        ) -> Result<bool> => {
            if self.tiles != 1 { return Err(tile::invalid_inter_tile_scheduling_state()); }
            if self.single_parsed.is_some() { return Ok(true); }
            let context = &self.setup.params.parse_context(sequence, core, previous_segment_ids);
            let (parser, symbols) = if let Some(paused) = self.parser.take() {
                paused.resume(tile, tile_bytes)?
            } else {
                let (cdef, gdf, ccso) = self.setup.filter_states.take().ok_or_else(tile::invalid_inter_tile_scheduling_state)?;
                (RunningParser::Fresh(tile::TileParser::scheduled(tile, context, cdef, gdf, ccso, parse_progress.take_parse_state(), parse_progress, (0, 1))?), tile::tile_symbols(tile, tile_bytes)?)
            };
            match step_scheduled_parser(parser, symbols, tile, context, parse_progress, chunk_units, continue_parsing)? {
                TileParseStep::Paused(p) => { self.parser = Some(p); Ok(false) }
                TileParseStep::Finished(p) => { self.single_parsed = Some(p); Ok(true) }
            }
        };
        pub(crate) fn finish(
            self, backend: splot_core::simd::SimdBackend, work_units: &mut Vec<DecodeTileWorkUnit>, mut records: crate::filters::wienerns_lr::FrameFilterRecords,
            core: Arc<FrameHeaderCore>, disable_across: bool, previous_segment_ids: Option<&SegmentIdMapHandle>,
            parse_progress: &tile::ParseProgress, mut products: super::super::FrameProductWriters,
        ) -> Result<InterFrameParse> => {
            let err = tile::invalid_inter_tile_scheduling_state;
            let super::InterParseSetup { params, filter_states, initial_frame_cdfs } = self.setup;
            records.clear();
            let previous = final_segment_ids(&core, previous_segment_ids, params.mi_rows, params.mi_cols);
            let mut segment_ids = if previous.is_some() { None } else { products.segment_ids(params.mi_rows, params.mi_cols, super::segmentation_enabled(&core))? };
            let (unit_count, cdef_state, gdf_state, ccso_state) = if self.tiles == 1 {
                self.single_parsed.ok_or_else(err)?.finish_single_tile_filter_state(parse_progress, &mut records, segment_ids)?
            } else {
                let mut frame = filter_states.ok_or_else(err)?;
                let mut jobs = parse_progress.jobs.lock();
                if jobs.len() != self.tiles { return Err(err()); }
                let mut merged_units = 0;
                for (index, slot) in jobs.drain(..).enumerate() {
                    let Some(TileJobSlot::Done(work, parsed)) = slot else { return Err(err()); };
                    let (units, ids) = parsed.merge_scheduled_tile(&work, parse_progress, &mut frame, &mut records)?;
                    if let Some(map) = segment_ids.as_deref_mut() { map.merge_tile(&ids); }
                    merged_units += units - usize::from(index + 1 < self.tiles);
                    work_units.push(work);
                }
                let (cdef, gdf, ccso) = frame;
                (merged_units, cdef, gdf, ccso)
            };
            super::validate_bru_regions(params.bru_modes.as_deref(), work_units)?;
            let frame_cdfs = finish_frame_cdfs(backend, &initial_frame_cdfs, work_units, &mut products)?;
            if let Some(previous) = previous { products.inherit_segment_ids(previous)?; }
            let segment_ids = products.finish_segment_ids()?;
            let _ = (cdef_state.into_grid()?, gdf_state.into_grid()?);
            Ok(InterFrameParse {
                unit_count, records, frame_cdfs, ccso_state,
                segment_ids, core, disable_across, products: Some(products),
            })
        };
    }
}

impl PausedTile {
    inter_fns! {
        fn resume['p](self, tile: &DecodeTileWorkUnit, tile_bytes: &'p [u8]) -> Result<(RunningParser, SymbolDecoder<'p>)> => {
            let symbols = self.symbols.into_decoder(tile_bytes).map_err(|e| map_inter_partition_traversal_error(e.into(), tile.tile_byte_span().start))?;
            Ok((RunningParser::Resumed(self.parser), symbols))
        };
    }
}

impl OpenTile {
    inter_fns! {
        pub(in crate::prediction::inter) fn parse_chunks_while(
            self, tile: &mut DecodeTileWorkUnit, tile_bytes: &[u8], sequence: &SequenceHeader,
            core: &FrameHeaderCore, previous_segment_ids: Option<&SegmentIdMapHandle>,
            parse_progress: &tile::ParseProgress, position: (usize, usize),
            chunk_units: core::num::NonZeroUsize, continue_parsing: impl FnMut() -> bool,
        ) -> Result<TileParseStep> => {
            let context = &self.params.parse_context(sequence, core, previous_segment_ids);
            let (parser, symbols) = match self.start {
                TileStart::Fresh((cdef, gdf, ccso), parse) => (RunningParser::Fresh(tile::TileParser::scheduled(tile, context, cdef, gdf, ccso, parse, parse_progress, position)?), tile::tile_symbols(tile, tile_bytes)?),
                TileStart::Resume(paused) => paused.resume(tile, tile_bytes)?,
            };
            step_scheduled_parser(parser, symbols, tile, context, parse_progress, chunk_units, continue_parsing)
        };
    }
}

impl<T: ReconSample> PendingFilterAttach<T> {
    inter_fns! {
        pub(crate) fn attach_filters(
            self,
            tile: &tile::ScheduledTileRecon<T>,
            filter_shell: crate::filters::wienerns_lr::recon::OwnedFilterShell<T>,
            reused_ccso: [Option<&crate::filters::ccso::CcsoUnitGrid>; 3],
        ) -> Result<()> => {
            let Self { info, plane_sizes, filter_sink_setup, core, progress, stream } = self;
            stream.load_reused_ccso(reused_ccso)?;
            let filter_setup = filter_sink_setup.streamed_filter_setup(info, plane_sizes, core, progress, stream)?;
            tile.attach_filters(filter_setup, filter_shell)
        };
    }
}

impl InterFrameParse {
    inter_fns! {
        pub(crate) fn publish_products(&mut self) -> Result<()> => {
            self.products.as_mut().ok_or(DecodeHeaderStateError::InvalidInterTileSchedulingState)?
                .settle_entropy(Arc::clone(&self.frame_cdfs), Arc::clone(&self.segment_ids));
            Ok(())
        };
        pub(in crate::prediction::inter) fn finalize_stream(
            self, backend: splot_core::simd::SimdBackend, parse_progress: &Arc<super::tile::ParseProgress>,
            stream: &crate::filters::wienerns_lr::recon::StreamingFilterState, reused_ccso: [Option<&crate::filters::ccso::CcsoUnitGrid>; 3],
        ) -> Result<()> => {
            let Self { unit_count, mut records, frame_cdfs: _, mut ccso_state, segment_ids: _, core, disable_across, products } = self;
            let mut products = products.ok_or(DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
            if parse_progress.geometry().is_none_or(|g| g.unit_count != unit_count) {
                return Err(tile::invalid_inter_tile_scheduling_state());
            }
            stream.load_reused_ccso(reused_ccso)?;
            ccso_state.load_reused_blocks(reused_ccso)?;
            let ccso_grid = products.finish_ccso(ccso_state)?;
            products.settle_ccso(ccso_grid.clone());
            parse_progress.finish_tx_records(&mut records);
            stream.finalize(backend, &core, disable_across, records, ccso_grid)?;
            Ok(())
        };
    }
}

inter_fns! {
    fn step_scheduled_parser(
        mut running: RunningParser, mut symbols: SymbolDecoder<'_>, tile: &mut DecodeTileWorkUnit,
        context: &tile::TileParseContext<'_>, parse_progress: &tile::ParseProgress,
        chunk_units: core::num::NonZeroUsize, mut continue_parsing: impl FnMut() -> bool,
    ) -> Result<TileParseStep> => loop {
        let parser = match &mut running { RunningParser::Fresh(p) => p, RunningParser::Resumed(p) => &mut **p };
        for _ in 0..chunk_units.get() {
            if parser.parse_scheduled_unit(&mut symbols, tile, context, parse_progress)? {
                let parser = match running { RunningParser::Fresh(p) => p, RunningParser::Resumed(p) => *p };
                return parser.finish_scheduled(parse_progress).map(TileParseStep::Finished);
            }
        }
        if !parser.is_exhausted() && !continue_parsing() {
            let parser = match running { RunningParser::Fresh(p) => Box::new(p), RunningParser::Resumed(p) => p };
            return Ok(TileParseStep::Paused(PausedTile { parser, symbols: symbols.into_state() }));
        }
    };
    pub(in crate::prediction::inter) fn prepare_scheduled_recon[T: ReconSample](
        reusable: &mut tile::ScheduledTileWorkspace<T>, temporal: &mut Arc<TemporalMvContext>,
        workers: Arc<tile::InterReconScratchPool<T>>,
        filter_sink_setup: crate::pipeline::frame_engine::finish::FilterSinkSetup,
        progress: Arc<crate::pipeline::frame_progress::FrameProgress<T>>,
        sequence: Arc<SequenceHeader>, core: Arc<FrameHeaderCore>, ref_frame_idx: RefIdxBuf,
        reference: Arc<InterReferenceState<T>>, workspace: Option<CurrentFrameWorkspace<T>>,
        motion_handle: MotionFieldHandle, parse_progress: &Arc<super::tile::ParseProgress>,
        params: &tile::TileWalkParams, prelude: TemporalPrelude, motion_field: TemporalMotionField,
        deblock: Option<crate::filters::deblock::OwnedDeblockRecords>,
        stream: Arc<crate::filters::wienerns_lr::recon::StreamingFilterState>,
    ) -> Result<(tile::ScheduledTileRecon<T>, PendingFilterAttach<T>)> => {
        let context = Arc::get_mut(temporal).ok_or(DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
        if let Some(buffers) = progress.buffers() { context.set_decode_buffers(buffers); }
        let temporal_plan = prelude.begin_scheduled(context, &core, ref_frame_idx.as_slice(), &reference)?;
        let (info, plane_sizes) = (progress.info(), progress.plane_storage_sizes());
        let filter_count = crate::filters::gdf::stripe_ranges(&core, filter_sink_setup.luma_height).try_fold(0, |c, r| r.map(|_| c + 1))?;
        let mut tile = tile::prepare_scheduled_tile(
            reusable, workers, params.clone(), sequence, Arc::clone(&core), Arc::clone(temporal),
            reference, ref_frame_idx, workspace, &progress, filter_count, motion_field, motion_handle,
            temporal_plan, Arc::clone(parse_progress),
        )?;
        if let Some(deblock) = deblock {
            tile.arm_deblock(deblock, filter_sink_setup.deblock_quant_deltas)?;
        }
        Ok((tile, PendingFilterAttach { info, plane_sizes, filter_sink_setup, core, progress, stream }))
    };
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
