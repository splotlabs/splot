// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::{DeblockingFilterParams, QuantizationParams, TileInfo};
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::tables::conversion::SIDE_THRESHOLDS;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DeblockEdge, PixelFormat, PlaneId, ReconSample,
    deblock_adaptive_filter_strength, deblock_filter_max_width, deblock_side_threshold_index,
    max_quantizer_index,
};
use std::{
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

mod edges;
mod facts;
mod grid;

use crate::filters::{
    bru::BruModeMap,
    wienerns_lr::{FrameFilterRecords, WienerNsLrTxSkipTransformRecord},
};
use crate::pipeline::frame_progress::FrontierRows;
use crate::support::decode_buffers::DecodeBuffers;
use edges::{PassEdges, PassGeometry};
use facts::PlaneFacts;
pub(crate) use grid::DeblockGridStorage;

const MI_SIZE: usize = 4;
const SB_SIZE: usize = 64;
const GATHER_HALF: usize = 8;
const DF_DELTA_SCALE: i32 = 8;
pub(crate) const DEBLOCK_PASS_1_REACH: usize = 8;
const PASS_0_LEAD_MI_ROWS: usize = 4;

/// Shared U/V chroma transform records (AV2 § 5.20.7.24).
pub type ChromaDeblockRecords = Vec<DeblockBlock>;

gen_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct DeblockPredictionUnit { pub(crate) base_r: u16, pub(crate) base_c: u16 }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct DeblockSubPuSize { units: core::num::NonZeroU8 }
    /// One plane's transform block and its § 7.17.2 deblock facts.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct DeblockBlock {
        pub(crate) r: u16, pub(crate) c: u16, pub(crate) n4h: u8, pub(crate) n4w: u8,
        pub(crate) tx: u8, pub(crate) flags: u8, pub(crate) qindex: u16,
        pub(crate) prediction: DeblockPredictionUnit, pub sub_pu_size: Option<DeblockSubPuSize>,
    }
    #[derive(Clone, Copy)]
    pub(crate) struct DirectDeblockFacts { pub(crate) mi_rows: usize, pub(crate) mi_cols: usize, pub(crate) luma_active: bool, pub(crate) chroma_sub: Option<(usize, usize)>, pub(crate) allow_df_sub_pu: bool }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct DeblockQuantDeltas { u_ac: i32, v_ac: i32 }
    /// Precomputed immutable § 7.17 deblocking facts reused across encoder trials.
    pub struct DeblockFactsCache {
        layout: DirectDeblockFacts, facts: [PlaneFacts; 2],
        bru_modes: Option<std::sync::Arc<BruModeMap>>, tile_info: Option<TileInfo>,
        disable_loopfilters_across_tiles: bool,
    }
    /// Per-worker scratch buffers for [`CodecSample::deblock_plane_pass`](crate::codec_shared::CodecSample::deblock_plane_pass).
    #[derive(Default)]
    pub struct DeblockPassScratch { edges: [PassEdges; 2] }
    pub(crate) struct FrameDeblock {
        records: OwnedDeblockRecords, layout: DirectDeblockFacts,
        facts: [PlaneFacts; 2], streamed: bool, facts_initialized: bool, laid_out: [usize; 2],
        filter: DeblockingFilterParams, tile_info: Option<TileInfo>, disable_loopfilters_across_tiles: bool,
        quant_deltas: DeblockQuantDeltas, next_pass_0_mi_row: usize, next_pass_1_mi_row: usize, edges: [PassEdges; 2],
    }
    #[derive(Default)]
    pub(crate) struct OwnedDeblockRecords {
        pub(crate) grids: DeblockGridStorage, pub(crate) blocks: Vec<DeblockBlock>,
        pub(crate) chroma: ChromaDeblockRecords, pub(crate) prepainted_facts: bool,
        pub(crate) bru_modes: Option<std::sync::Arc<BruModeMap>>, pub(crate) buffers: Option<std::sync::Arc<DecodeBuffers>>,
    }
    struct PlaneCtx['a, T: ReconSample] { samples: &'a mut [T], stride: usize, width: usize, height: usize, y_origin: usize, band_rows: usize }
    struct StrengthCache {
        values: [AtomicU64; max_quantizer_index(BitDepth::Ten) as usize + 1],
        quant_delta: i32, df_delta_q: i32, bit_depth: BitDepth,
    }
    #[derive(Clone, Copy)]
    struct PlanePass {
        plane: usize, mi_row_range: (usize, usize), pass: usize, plane_sub_x: usize, plane_sub_y: usize,
        row_step: usize, df_delta_q: i32, quant_delta: i32, bit_depth: BitDepth,
    }
}

impl DeblockBlock {
    def_fns! {
        pub(crate) const fn flags(empty_if_coded: Option<bool>, lossless: bool) -> u8 =>
            (if lossless { facts::LOSSLESS as u8 } else { 0 }) | match empty_if_coded { Some(empty) => empty as u8, None => facts::SKIP as u8 };
        pub(crate) const fn skipped(&self) -> bool => self.flags & facts::SKIP as u8 != 0;
        /// Whether this transform block is lossless (§ 7.17.2).
        pub const fn lossless(&self) -> bool => self.flags & facts::LOSSLESS as u8 != 0;
        /// Returns `(r, c, n4h, n4w)` in 4x4 MI units.
        pub const fn rect_mi(&self) -> (usize, usize, usize, usize) => (self.r as usize, self.c as usize, self.n4h as usize, self.n4w as usize);
        pub(crate) const fn coded_skip(&self) -> WienerNsLrTxSkipTransformRecord =>
            WienerNsLrTxSkipTransformRecord { row: self.r, col: self.c, rows: self.n4h, cols: self.n4w, skip_flag: false, empty: self.flags & 1 != 0 };
    }
}

impl DeblockPredictionUnit {
    def_fns! {
        pub(crate) const fn new(base_r: usize, base_c: usize) -> Self => Self { base_r: base_r as u16, base_c: base_c as u16 };
    }
}

impl DeblockSubPuSize {
    def_fns! {
        /// Each axis is 4, 8 or 16 pixels. Bit zero keeps the optional size in one byte.
        pub(crate) const fn new(width: usize, height: usize) -> Self => Self { units: core::num::NonZeroU8::MIN.saturating_add((width | height << 3) as u8) };
        const fn width(self) -> usize => (self.units.get() & 0x1c) as usize;
        const fn height(self) -> usize => (self.units.get() >> 3 & 0x1c) as usize;
        pub const fn square(size: usize) -> Self => Self::new(size, size);
    }
}

impl DeblockQuantDeltas {
    pub(crate) const ZERO: Self = Self { u_ac: 0, v_ac: 0 };
    def_fns! {
        pub(crate) const fn from_frame_quant(quant: QuantizationParams, base_uv_ac_delta_q: i32) -> Self =>
            Self { u_ac: quant.delta_q_u_ac + base_uv_ac_delta_q, v_ac: quant.delta_q_v_ac + base_uv_ac_delta_q };
        /// Returns the per-plane AC delta QP for `plane` (`1` = U, `2` = V, `0` = Y).
        pub const fn ac_delta(self, plane: usize) -> i32 => match plane { 1 => self.u_ac, 2 => self.v_ac, _ => 0 };
    }
}

impl OwnedDeblockRecords {
    def_fns! {
        pub(crate) fn take_from(records: &mut FrameFilterRecords, clear_records: bool) -> Self => {
            let buffers = records.buffers.clone();
            let mut grids = core::mem::take(&mut records.deblock_grids);
            if !grids.has_storage() && let Some(pool) = &buffers { grids = pool.take_deblock_grids(); }
            let prepainted_facts = records.direct_deblock_facts.take().is_some() && !clear_records;
            let mut storage = Self {
                grids, blocks: core::mem::take(&mut records.deblock_blocks),
                chroma: core::mem::take(&mut records.chroma_deblock_blocks),
                prepainted_facts, bru_modes: records.bru_modes.clone(), buffers,
            };
            if clear_records {
                storage.blocks.clear();
                storage.chroma.clear();
            }
            storage
        };
    }
}

impl DirectDeblockFacts {
    def_fns! {
        pub(crate) fn new(mi_rows: usize, mi_cols: usize, filter: DeblockingFilterParams, chroma_subsampling: Option<(usize, usize)>) -> Option<Self> => {
            if filter.apply_deblocking_filter == [false; 4] { return None; }
            let luma_active = filter.apply_deblocking_filter[0] || filter.apply_deblocking_filter[1];
            let chroma_sub = chroma_subsampling.filter(|_| filter.apply_deblocking_filter[2..] != [false; 2]);
            Some(Self { mi_rows, mi_cols, luma_active, chroma_sub, allow_df_sub_pu: filter.allow_df_sub_pu })
        };
        pub(crate) fn init_facts(self, facts: &mut [PlaneFacts; 2]) -> Result<(), DeblockError> => {
            if self.luma_active { facts[0].reset((self.mi_rows, self.mi_cols), PlaneId::Y)?; }
            if let Some((sub_x, sub_y)) = self.chroma_sub {
                facts[1].reset((grid::shr_ceil(self.mi_rows, sub_y), grid::shr_ceil(self.mi_cols, sub_x)), PlaneId::U)?;
            }
            Ok(())
        };
        pub(crate) fn paint_facts(self, facts: &mut [PlaneFacts; 2], blocks: &[DeblockBlock], chroma: &[DeblockBlock]) => {
            if self.luma_active { facts[0].paint_records(blocks, (self.mi_rows, self.mi_cols), (0, 0), self.allow_df_sub_pu); }
            if let Some(sub) = self.chroma_sub { facts[1].paint_records(chroma, (self.mi_rows, self.mi_cols), sub, self.allow_df_sub_pu); }
        };
    }
}

impl DeblockFactsCache {
    def_fns! {
        /// Builds immutable § 7.17 deblocking facts for `blocks` and `chroma_blocks`.
        pub fn new(
            blocks: &[DeblockBlock], chroma_blocks: &[DeblockBlock], mi_rows: usize, mi_cols: usize,
            chroma: ChromaFormatIdc, allow_df_sub_pu: bool, bru_modes: Option<std::sync::Arc<BruModeMap>>,
            tile_info: Option<TileInfo>, disable_loopfilters_across_tiles: bool,
        ) -> crate::Result<Self> => {
            let layout = DirectDeblockFacts { mi_rows, mi_cols, luma_active: true, chroma_sub: chroma_subsampling(chroma), allow_df_sub_pu };
            let mut facts = <[PlaneFacts; 2]>::default();
            layout.init_facts(&mut facts).map_err(|e| crate::filters::wienerns_lr::recon::deblock_prepare_error(&e))?;
            layout.paint_facts(&mut facts, blocks, chroma_blocks);
            Ok(Self { layout, facts, bru_modes, tile_info, disable_loopfilters_across_tiles })
        };
        /// Coded `(mi_rows, mi_cols)` dimensions of the cached frame.
        pub const fn mi_size(&self) -> (usize, usize) => (self.layout.mi_rows, self.layout.mi_cols);
        /// Chroma `(sub_x, sub_y)` subsampling shifts, or `None` for monochrome.
        pub const fn chroma_subsampling(&self) -> Option<(usize, usize)> => self.layout.chroma_sub;
        /// Whether `allow_df_sub_pu` was enabled when painting these facts.
        pub const fn allow_df_sub_pu(&self) -> bool => self.layout.allow_df_sub_pu;
    }
}

impl FrameDeblock {
    def_fns! {
        #[expect(clippy::too_many_arguments, reason = "takes the frame's deblock parameters directly from pipeline setup")]
        pub(crate) fn prepare_owned(
            mut records: OwnedDeblockRecords, mi_rows: usize, mi_cols: usize, filter: DeblockingFilterParams,
            tile_info: Option<TileInfo>, disable_loopfilters_across_tiles: bool,
            quant_deltas: DeblockQuantDeltas, chroma_subsampling: Option<(usize, usize)>,
        ) -> Option<Self> => {
            let layout = DirectDeblockFacts::new(mi_rows, mi_cols, filter, chroma_subsampling)?;
            let facts = core::mem::take(&mut records.grids.facts);
            let edges = core::mem::take(&mut records.grids.edges).map(PassEdges::for_frame);
            let prepainted = records.prepainted_facts;
            let streamed = prepainted || (records.blocks.is_empty() && records.chroma.is_empty());
            Some(Self {
                records, layout, facts, streamed, facts_initialized: prepainted, laid_out: [0; 2],
                filter, tile_info, disable_loopfilters_across_tiles, quant_deltas,
                next_pass_0_mi_row: 0, next_pass_1_mi_row: 0, edges,
            })
        };
        pub(crate) fn prepare_streamed(
            sequence: &splot_core::headers::sequence::SequenceHeader, core: &splot_core::headers::frame::FrameHeaderCore,
            mi_rows: usize, mi_cols: usize, records: OwnedDeblockRecords, quant_deltas: DeblockQuantDeltas,
        ) -> Result<Option<Self>, DeblockError> => {
            let Some(filter) = core.deblocking_filter_params else { return Ok(None); };
            let Some(mut d) = Self::prepare_owned(
                records, mi_rows, mi_cols, filter, core.tile_info.clone(),
                sequence.filter.disable_loopfilters_across_tiles,
                quant_deltas, chroma_subsampling(sequence.general.chroma_format_idc),
            ) else { return Ok(None); };
            if d.streamed && !d.facts_initialized { d.layout.init_facts(&mut d.facts)?; d.facts_initialized = true; }
            Ok(Some(d))
        };
        pub(crate) fn advance_source[T: ReconSample](&mut self, backend: splot_core::simd::SimdBackend, source: &mut FrontierRows<T>, mi_row_end: usize, bit_depth: BitDepth) -> Result<(), DeblockError> => {
            let fmt = source.info().pixel_format();
            let sub_y = usize::from(fmt.subsampling_y());
            let final_rows = self.advance_with(backend, mi_row_end, fmt, bit_depth, sub_y, |plane_id, passes, run| {
                let Some((_, height)) = source.plane_size(plane_id) else { return Ok(()); };
                let (start, end) = deblock_plane_row_bounds(passes, height).ok_or(DeblockError::Workspace)?;
                source.with_plane_rows_mut(plane_id, start, end, |samples, stride, width, height, y_origin| {
                    let mut ctx = PlaneCtx::new(samples, stride, width, height, y_origin, end - start)?;
                    run(&mut ctx)
                }).ok_or(DeblockError::Workspace)?
            })?;
            source.publish_final_rows(final_rows).then_some(()).ok_or(DeblockError::Workspace)
        };
        pub(crate) fn advance_source_locked[T: ReconSample](&mut self, backend: splot_core::simd::SimdBackend, source: &parking_lot::Mutex<Option<FrontierRows<T>>>, mi_row_end: usize, bit_depth: BitDepth) -> Result<(), DeblockError> => {
            let fmt = source.lock().as_ref().ok_or(DeblockError::Workspace)?.info().pixel_format();
            let sub_y = usize::from(fmt.subsampling_y());
            let final_rows = self.advance_with(backend, mi_row_end, fmt, bit_depth, sub_y, |plane_id, passes, run| {
                let (mut lease, start, end) = {
                    let mut guard = source.lock();
                    let rows = guard.as_mut().ok_or(DeblockError::Workspace)?;
                    let Some((_, height)) = rows.plane_size(plane_id) else { return Ok(()); };
                    let (start, end) = deblock_plane_row_bounds(passes, height).ok_or(DeblockError::Workspace)?;
                    (rows.lend_deblock_rows(plane_id, start, end).ok_or(DeblockError::Workspace)?, start, end)
                };
                let res = PlaneCtx::new(&mut lease.samples, lease.stride, lease.width, lease.height, lease.y_origin, end - start).and_then(|mut ctx| run(&mut ctx));
                let returned = source.lock().as_mut().is_some_and(|rows| rows.return_deblock_rows(lease));
                res?;
                returned.then_some(()).ok_or(DeblockError::Workspace)
            })?;
            source.lock().as_mut().is_some_and(|r| r.publish_final_rows(final_rows)).then_some(()).ok_or(DeblockError::Workspace)
        };
        fn next_ranges(&self, mi_row_end: usize) -> ([Range<usize>; 2], usize, usize) => {
            let pass_1_end = mi_row_end.min(self.layout.mi_rows).max(self.next_pass_1_mi_row);
            let pass_0_end = mi_row_end.saturating_add(PASS_0_LEAD_MI_ROWS).min(self.layout.mi_rows).max(self.next_pass_0_mi_row);
            ([self.next_pass_0_mi_row..pass_0_end, self.next_pass_1_mi_row..pass_1_end], pass_0_end, pass_1_end)
        };
        fn advance_with[T: ReconSample](
            &mut self, backend: splot_core::simd::SimdBackend, mi_row_end: usize, pixel_format: splot_recon::PixelFormat, bit_depth: BitDepth, sub_y: usize,
            mut with_plane: impl FnMut(PlaneId, [Option<PlanePass>; 2], &mut dyn FnMut(&mut PlaneCtx<'_, T>) -> Result<(), DeblockError>) -> Result<(), DeblockError>,
        ) -> Result<usize, DeblockError> => {
            let (ranges, pass_0_end, pass_1_end) = self.next_ranges(mi_row_end.min(self.layout.mi_rows));
            if ranges.iter().any(|rows| !rows.is_empty()) { self.lay_out()?; }
            if !ranges.iter().all(Range::is_empty) {
                let mut edges = core::mem::take(&mut self.edges);
                let mut u_passes = [None; 2];
                let same = |u: Option<PlanePass>, v: Option<PlanePass>| match (u, v) { (Some(u), Some(v)) => (u.df_delta_q, u.quant_delta) == (v.df_delta_q, v.quant_delta), (None, None) => true, _ => false };
                let result = (0..3).try_for_each(|plane| {
                    let plane_id = [PlaneId::Y, PlaneId::U, PlaneId::V][plane];
                    if plane != 0 && !self.filter.apply_deblocking_filter[plane + 1] { return Ok(()); }
                    let passes = [0usize, 1].map(|pass| (!ranges[pass].is_empty()).then(|| PlanePass::active(plane, pass, self.filter, self.quant_deltas, bit_depth, pixel_format, &ranges[pass])).flatten());
                    if passes.iter().all(Option::is_none) { return Ok(()); }
                    let reuse = plane == 2 && same(u_passes[0], passes[0]) && same(u_passes[1], passes[1]);
                    if plane == 1 { u_passes = passes; }
                    with_plane(plane_id, passes, &mut |ctx| self.run_plane_passes(backend, ctx, &self.facts[plane.min(1)], passes, &mut edges, reuse))
                });
                self.edges = edges;
                result?;
            }
            (self.next_pass_0_mi_row, self.next_pass_1_mi_row) = (pass_0_end, pass_1_end);
            Ok(self.final_luma_rows(sub_y))
        };
        fn run_plane_passes[T: ReconSample](&self, backend: splot_core::simd::SimdBackend, ctx: &mut PlaneCtx<'_, T>, facts: &PlaneFacts, passes: [Option<PlanePass>; 2], edges: &mut [PassEdges; 2], reuse: bool) -> Result<(), DeblockError> => {
            for plane_pass in passes.into_iter().flatten() {
                let geometry = PassGeometry { mi_rows: self.layout.mi_rows, mi_cols: self.layout.mi_cols, tile_starts: pass_tile_starts(self.tile_info(), plane_pass.pass), disable_loopfilters_across_tiles: self.disable_loopfilters_across_tiles, width: ctx.width, height: ctx.height };
                run_one_pass(backend, ctx, facts, &plane_pass, &geometry, self.records.bru_modes.as_deref(), &mut edges[plane_pass.pass], reuse)?;
            }
            Ok(())
        };
        pub(crate) const fn final_luma_rows(&self, subsampling_y: usize) -> usize => {
            let frontier = self.next_pass_1_mi_row * MI_SIZE;
            if self.next_pass_1_mi_row >= self.layout.mi_rows { frontier } else { frontier.saturating_sub(DEBLOCK_PASS_1_REACH << subsampling_y) }
        };
        pub(crate) fn data_reach_luma_rows(&self, mi_row_end: usize) -> usize =>
            mi_row_end.saturating_add(PASS_0_LEAD_MI_ROWS).min(self.layout.mi_rows).saturating_mul(MI_SIZE);
        pub(crate) const fn luma_rows(&self) -> usize => self.layout.mi_rows * MI_SIZE;
        pub(crate) fn append_records(&mut self, records: &mut FrameFilterRecords) => {
            let (blocks, chroma) = (&mut records.deblock_blocks, &mut records.chroma_deblock_blocks);
            if self.facts_initialized {
                self.layout.paint_facts(&mut self.facts, blocks, chroma);
                blocks.clear();
                chroma.clear();
                return;
            }
            if self.layout.luma_active { self.records.blocks.append(blocks); } else { blocks.clear(); }
            if self.layout.chroma_sub.is_some() { self.records.chroma.append(chroma); } else { chroma.clear(); }
        };
        fn lay_out(&mut self) -> Result<(), DeblockError> => {
            let target = [self.records.blocks.len(), self.records.chroma.len()];
            if self.facts_initialized && self.laid_out == target { return Ok(()); }
            if !self.facts_initialized { self.layout.init_facts(&mut self.facts)?; self.facts_initialized = true; }
            self.layout.paint_facts(&mut self.facts, self.records.blocks.get(self.laid_out[0]..).unwrap_or(&[]), self.records.chroma.get(self.laid_out[1]..).unwrap_or(&[]));
            self.laid_out = target;
            Ok(())
        };
        pub(crate) fn release_grids(&mut self, storage: &mut DeblockGridStorage) => {
            storage.facts = core::mem::take(&mut self.facts);
            storage.edges = core::mem::take(&mut self.edges);
        };
        pub(crate) fn finish(mut self) -> OwnedDeblockRecords => {
            let mut grids = core::mem::take(&mut self.records.grids);
            self.release_grids(&mut grids);
            let mut records = core::mem::take(&mut self.records);
            if self.streamed { records.blocks.clear(); records.chroma.clear(); }
            if let Some(buffers) = records.buffers.take() { buffers.give_deblock_grids(grids); } else { records.grids = grids; }
            records
        };
        fn tile_info(&self) -> Option<&TileInfo> =>
            self.tile_info.as_ref().filter(|info| info.mi_col_starts.len() > 2 || info.mi_row_starts.len() > 2);
    }
}

impl Drop for FrameDeblock {
    fn drop(&mut self) {
        if let Some(buffers) = self.records.buffers.take() {
            let mut grids = core::mem::take(&mut self.records.grids);
            self.release_grids(&mut grids);
            buffers.give_deblock_grids(grids);
        }
    }
}

#[cfg(test)]
impl FrameDeblock {
    /// Builds a plan over copies of borrowed records, for tests that keep
    /// their records.
    pub(crate) fn prepare(
        blocks: &[DeblockBlock],
        chroma_blocks: &[DeblockBlock],
        mi_rows: usize,
        mi_cols: usize,
        filter: DeblockingFilterParams,
        tile_info: Option<&TileInfo>,
        disable_loopfilters_across_tiles: bool,
        quant_deltas: DeblockQuantDeltas,
        chroma_subsampling: (usize, usize),
        grids: &mut DeblockGridStorage,
    ) -> Option<Self> {
        Self::prepare_owned(
            OwnedDeblockRecords {
                grids: core::mem::take(grids),
                blocks: blocks.to_vec(),
                chroma: chroma_blocks.to_vec(),
                prepainted_facts: false,
                bru_modes: None,
                buffers: None,
            },
            mi_rows,
            mi_cols,
            filter,
            tile_info.cloned(),
            disable_loopfilters_across_tiles,
            quant_deltas,
            Some(chroma_subsampling),
        )
    }
}

impl<'a, T: ReconSample> PlaneCtx<'a, T> {
    def_fns! {
        fn new(samples: &'a mut [T], stride: usize, width: usize, height: usize, y_origin: usize, band_rows: usize) -> Result<Self, DeblockError> => {
            if width > stride || stride == 0 || y_origin.checked_add(band_rows) > Some(height) { return Err(DeblockError::Workspace); }
            let required = stride.checked_mul(band_rows).ok_or(DeblockError::Workspace)?;
            samples.get_mut(..required).ok_or(DeblockError::Workspace)?;
            Ok(Self { samples, stride, width, height, y_origin, band_rows })
        };
        fn row(&self, index: usize) -> Option<&[T]> => {
            let start = index.checked_mul(self.stride)?;
            self.samples.get(start..start.checked_add(self.stride)?)
        };
        fn row_mut(&mut self, index: usize) -> Option<&mut [T]> => {
            let start = index.checked_mul(self.stride)?;
            self.samples.get_mut(start..start.checked_add(self.stride)?)
        };
    }
}

impl StrengthCache {
    def_fns! {
        fn new(quant_delta: i32, df_delta_q: i32, bit_depth: BitDepth) -> Self => Self {
            values: [const { AtomicU64::new(0) }; max_quantizer_index(BitDepth::Ten) as usize + 1],
            quant_delta, df_delta_q, bit_depth,
        };
        fn prepare(&mut self, quant_delta: i32, df_delta_q: i32, bit_depth: BitDepth) => {
            if (self.quant_delta, self.df_delta_q, self.bit_depth) == (quant_delta, df_delta_q, bit_depth) { return; }
            for slot in &mut self.values { *slot.get_mut() = 0; }
            (self.quant_delta, self.df_delta_q, self.bit_depth) = (quant_delta, df_delta_q, bit_depth);
        };
        #[inline(always)]
        fn get(&self, qindex: u32) -> (i32, i32) => {
            let calculate = || adaptive_strength(deblock_level(qindex, self.quant_delta, self.df_delta_q, self.bit_depth), self.bit_depth);
            let Some(entry) = usize::try_from(qindex).ok().and_then(|index| self.values.get(index)) else { return calculate(); };
            let packed = entry.load(Ordering::Relaxed);
            let q_thr = packed as u32 as i32;
            if q_thr != 0 { return (q_thr - 1, (packed >> 32) as u32 as i32); }
            let (q_thr, side) = calculate();
            entry.store(u64::from((q_thr + 1) as u32) | (u64::from(side as u32) << 32), Ordering::Relaxed);
            (q_thr, side)
        };
    }
}

impl PlanePass {
    def_fns! {
        fn active(plane: usize, pass: usize, filter: DeblockingFilterParams, quant_deltas: DeblockQuantDeltas, bit_depth: BitDepth, pixel_format: PixelFormat, mi_row_range: &Range<usize>) -> Option<Self> => {
            let apply_index = if plane == 0 { pass } else { plane + 1 };
            if !filter.apply_deblocking_filter[apply_index] { return None; }
            let (plane_sub_x, plane_sub_y) = if plane == 0 { (0, 0) } else { (usize::from(pixel_format.subsampling_x()), usize::from(pixel_format.subsampling_y())) };
            Some(Self {
                plane, mi_row_range: (mi_row_range.start, mi_row_range.end), pass, plane_sub_x, plane_sub_y,
                row_step: 1 << plane_sub_y, df_delta_q: filter.df_delta_q[apply_index],
                quant_delta: quant_deltas.ac_delta(plane), bit_depth,
            })
        };
    }
}

def_fns! {
    fn run_one_pass[T: ReconSample](
        backend: splot_core::simd::SimdBackend, ctx: &mut PlaneCtx<'_, T>, facts: &PlaneFacts, plane_pass: &PlanePass,
        geometry: &PassGeometry<'_>, bru_modes: Option<&BruModeMap>, edges: &mut PassEdges, reuse: bool,
    ) -> Result<(), DeblockError> => {
        if !reuse {
            edges.build(backend, facts, plane_pass, geometry)?;
            if let Some(modes) = bru_modes { edges.clear_bru_inactive(modes, plane_pass); }
        }
        if plane_pass.pass == 0 { edges.apply::<T, 0>(backend, ctx, plane_pass.bit_depth) } else { edges.apply::<T, 1>(backend, ctx, plane_pass.bit_depth) }
    };
    pub(crate) fn deblock_plane_pass[T: ReconSample](
        backend: splot_core::simd::SimdBackend, cache: &DeblockFactsCache, scratch: &mut DeblockPassScratch,
        (plane, pass, df_delta_q, quant_delta, bit_depth, pixel_format): (usize, usize, i32, i32, BitDepth, PixelFormat),
        (samples, stride, width, height): (&mut [T], usize, usize, usize), live_out: &mut Vec<bool>,
    ) -> crate::Result<()> => {
        let mut run = || -> Result<(), DeblockError> {
            if plane >= 3 || pass >= 2 { return Err(DeblockError::Workspace); }
            if plane != 0 && cache.layout.chroma_sub.is_none() { live_out.clear(); return Ok(()); }
            let (plane_sub_x, plane_sub_y) = if plane == 0 { (0, 0) } else { (usize::from(pixel_format.subsampling_x()), usize::from(pixel_format.subsampling_y())) };
            let plane_pass = PlanePass { plane, mi_row_range: (0, cache.layout.mi_rows), pass, plane_sub_x, plane_sub_y, row_step: 1 << plane_sub_y, df_delta_q, quant_delta, bit_depth };
            let mut ctx = PlaneCtx::new(samples, stride, width, height, 0, height)?;
            let tile_info = cache.tile_info.as_ref().filter(|i| i.mi_col_starts.len() > 2 || i.mi_row_starts.len() > 2);
            let geometry = PassGeometry { mi_rows: cache.layout.mi_rows, mi_cols: cache.layout.mi_cols, tile_starts: pass_tile_starts(tile_info, pass), disable_loopfilters_across_tiles: cache.disable_loopfilters_across_tiles, width, height };
            let edges = &mut scratch.edges[pass];
            run_one_pass(backend, &mut ctx, &cache.facts[plane.min(1)], &plane_pass, &geometry, cache.bru_modes.as_deref(), edges, false)?;
            live_out.clone_from(&edges.live);
            Ok(())
        };
        run().map_err(|e| crate::filters::wienerns_lr::recon::deblock_prepare_error(&e))
    };
    pub(crate) fn chroma_subsampling(chroma: ChromaFormatIdc) -> Option<(usize, usize)> =>
        (chroma != ChromaFormatIdc::Monochrome).then(|| { let (sx, sy) = chroma.subsampling(); (usize::from(sx), usize::from(sy)) });
    fn pass_tile_starts(tile_info: Option<&TileInfo>, pass: usize) -> Option<&[u32]> => tile_info.and_then(|t| {
        let starts = if pass == 0 { &t.mi_col_starts } else { &t.mi_row_starts };
        starts.get(1..starts.len().saturating_sub(1)).filter(|s| !s.is_empty())
    });
    pub(crate) fn deblock_tip_frame[T: ReconSample](
        backend: splot_core::simd::SimdBackend, workspace: &mut CurrentFrameWorkspace<T>,
        luma_unit_size: usize, quant: QuantizationParams, base_uv_ac_delta_q: i32,
        tile_starts: Option<(&[u32], &[u32])>, disable_loopfilters_across_tiles: bool, bit_depth: BitDepth,
    ) -> Result<(), DeblockError> => {
        let pixel_format = workspace.info().pixel_format();
        let dimensions: [Option<(usize, usize)>; 3] = core::array::from_fn(|p| {
            workspace.plane([PlaneId::Y, PlaneId::U, PlaneId::V][p]).ok().map(|pl| { let s = pl.storage_size(); (s.width(), s.height()) })
        });
        let mut views = workspace.planes_mut().map_err(|_| DeblockError::Workspace)?;
        if views.iter().zip(&dimensions).any(|(v, d)| v.is_none() && d.is_some()) { return Err(DeblockError::Workspace); }
        let mut edges = PassEdges::default();
        for (plane, (view, dim)) in views.iter_mut().zip(dimensions).enumerate() {
            let (Some(view), Some((width, height))) = (view.as_mut(), dim) else { continue; };
            let (sub_x, sub_y) = if plane == 0 { (0, 0) } else { (usize::from(pixel_format.subsampling_x()), usize::from(pixel_format.subsampling_y())) };
            let (unit_w, unit_h) = ((luma_unit_size >> sub_x).max(1), (luma_unit_size >> sub_y).max(1));
            let quant_delta = match plane { 1 => quant.delta_q_u_ac + base_uv_ac_delta_q, 2 => quant.delta_q_v_ac + base_uv_ac_delta_q, _ => 0 };
            let (q_thr, side) = adaptive_strength(quant.base_q_idx.saturating_add_signed(quant_delta), bit_depth);
            let stride = view.stride_samples();
            let mut plane_ctx = PlaneCtx::new(view.samples_mut(), stride, width, height, 0, height)?;
            let edge = |tile_edge: bool, (neg, pos): (usize, usize)| {
                if disable_loopfilters_across_tiles && tile_edge { Ok(DeblockEdge::NONE) }
                else { DeblockEdge::new(q_thr, side, neg, pos, false, false).ok_or(DeblockError::SampleFilter) }
            };
            let tip_edge = |starts: Option<&[u32]>, coord: usize, sub: usize| {
                let inner = starts.and_then(|s| s.get(1..s.len().saturating_sub(1)));
                coord.checked_mul(1 << sub).is_some_and(|c| starts_tile(inner, c / MI_SIZE))
            };
            edges.tip::<0>((width, height), unit_w, |x| {
                let te = tip_edge(tile_starts.map(|(cols, _)| cols), x, sub_x);
                edge(te, deblock_filter_max_width(unit_w, plane != 0, te))
            })?;
            edges.apply::<T, 0>(backend, &mut plane_ctx, bit_depth)?;
            edges.tip::<1>((width, height), unit_h, |y| {
                let te = tip_edge(tile_starts.map(|(_, rows)| rows), y, sub_y);
                edge(te, deblock_filter_max_width(unit_h, plane != 0, y.is_multiple_of(64 >> sub_y)))
            })?;
            edges.apply::<T, 1>(backend, &mut plane_ctx, bit_depth)?;
        }
        Ok(())
    };
    #[inline]
    fn deblock_plane_row_bounds(passes: [Option<PlanePass>; 2], height: usize) -> Option<(usize, usize)> => {
        let mut bounds: Option<(usize, usize)> = None;
        for pass in passes.into_iter().flatten() {
            let (mi_start, mi_end) = pass.mi_row_range;
            if mi_start >= mi_end { continue; }
            let (first, last) = ((mi_start * MI_SIZE) >> pass.plane_sub_y, ((mi_end - 1) * MI_SIZE) >> pass.plane_sub_y);
            let (start, end) = if pass.pass == 0 { (first, last.saturating_add(MI_SIZE).min(height)) }
                else { (first.saturating_sub(GATHER_HALF), last.saturating_add(GATHER_HALF).min(height)) };
            bounds = Some(bounds.map_or((start, end), |(low, high)| (low.min(start), high.max(end))));
        }
        bounds.filter(|(start, end)| start < end)
    };
    fn starts_tile(starts: Option<&[u32]>, coordinate: usize) -> bool =>
        starts.is_some_and(|s| u32::try_from(coordinate).is_ok_and(|c| s.contains(&c)));
    fn deblock_level(qindex: u32, quant_delta: i32, df_delta_q: i32, bit_depth: BitDepth) -> u32 => {
        let clamped = if qindex == 0 && quant_delta <= 0 { 0 } else { qindex.saturating_add_signed(quant_delta).clamp(1, max_quantizer_index(bit_depth)) };
        clamped.saturating_add_signed(df_delta_q.saturating_mul(DF_DELTA_SCALE))
    };
    #[inline]
    fn adaptive_strength(lvl: u32, bit_depth: BitDepth) -> (i32, i32) =>
        deblock_adaptive_filter_strength(lvl, SIDE_THRESHOLDS[deblock_side_threshold_index(lvl, bit_depth)], bit_depth);
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DeblockError {
    #[error("deblocking MI ({row}, {col}) is not covered by any decoded block")]
    UncoveredMi { row: usize, col: usize },
    #[error("deblocking sample-filter primitive rejected its inputs")]
    SampleFilter,
    #[error("deblocking workspace sample access went out of bounds")]
    Workspace,
    #[error("deblocking {context} storage could not be reserved")]
    Allocation {
        plane: PlaneId,
        context: &'static str,
    },
}

#[cfg(test)]
#[path = "deblock_tests.rs"]
mod tests;

#[cfg(test)]
mod tip_tests;
