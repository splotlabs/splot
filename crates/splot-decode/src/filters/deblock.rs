// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::frame::{DeblockingFilterParams, QuantizationParams, TileInfo};
use splot_core::tables::conversion::{SIDE_THRESHOLDS, TX_HEIGHT, TX_WIDTH};
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DeblockEdge, PixelFormat, PlaneId, ReconSample,
    deblock_adaptive_filter_strength, deblock_filter_max_width, deblock_side_threshold_index,
    max_quantizer_index,
};
use std::{cell::Cell, ops::Range};

mod edges;
mod facts;
mod grid;
#[cfg(test)]
mod oracle;
#[cfg(test)]
use oracle::*;

use edges::{PassEdges, PassGeometry};
pub(crate) use grid::DeblockGridStorage;

use facts::PlaneFacts;
#[cfg(test)]
use grid::MiCell;
use grid::{MiGrid, MiGridStorage};

use crate::pipeline::frame_progress::FrontierRows;

const MI_SIZE: usize = 4;

const SB_SIZE: usize = 64;

/// Mode-info positions and transform sizes are stored narrow: a frame holds
/// one record per transform block, so the record size is the frame's
/// deblock-record footprint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DeblockPredictionUnit {
    pub(crate) base_r: u16,
    pub(crate) base_c: u16,
    pub(crate) default_sub_pu_tx: u8,
}

impl DeblockPredictionUnit {
    pub(crate) const fn new(base_r: usize, base_c: usize, default_sub_pu_tx: usize) -> Self {
        Self {
            base_r: base_r as u16,
            base_c: base_c as u16,
            default_sub_pu_tx: default_sub_pu_tx as u8,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DeblockSubPuSize {
    pub(crate) width: u16,
    pub(crate) height: u16,
}

impl DeblockSubPuSize {
    pub(crate) const fn new(width: usize, height: usize) -> Self {
        Self {
            width: width as u16,
            height: height as u16,
        }
    }

    pub(crate) const fn square(size: usize) -> Self {
        Self::new(size, size)
    }
}

/// One plane's transform block: its first luma mode-info unit, which is its
/// § 7.17.2 `TxRowBase`/`TxColBase`, its extent in luma mode-info units, its
/// transform size and the block facts its edges read.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DeblockBlock {
    pub(crate) r: u16,
    pub(crate) c: u16,
    pub(crate) n4w: u8,
    pub(crate) n4h: u8,
    pub(crate) tx: u8,
    pub(crate) skip: bool,
    pub(crate) lossless: bool,
    pub(crate) qindex: u16,
    pub(crate) prediction: DeblockPredictionUnit,
    pub(crate) sub_pu_size: Option<DeblockSubPuSize>,
}

/// The chroma transform records of a frame, which U and V share: § 5.20.7.24
/// `store_tx_info` writes both planes' transform sizes and bases from the same
/// `transform_block` calls, and every other § 7.17.2 input of a chroma edge is
/// indexed by `plane > 0`.
pub(crate) type ChromaDeblockRecords = Vec<DeblockBlock>;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct DeblockQuantDeltas {
    u_ac: i32,
    v_ac: i32,
}

impl DeblockQuantDeltas {
    pub(crate) const ZERO: Self = Self { u_ac: 0, v_ac: 0 };

    pub(crate) const fn from_frame_quant(
        quant: QuantizationParams,
        base_uv_ac_delta_q: i32,
    ) -> Self {
        Self {
            u_ac: quant.delta_q_u_ac + base_uv_ac_delta_q,
            v_ac: quant.delta_q_v_ac + base_uv_ac_delta_q,
        }
    }

    const fn ac_delta(self, plane: usize) -> i32 {
        match plane {
            1 => self.u_ac,
            2 => self.v_ac,
            _ => 0,
        }
    }
}

/// One frame's deblock, prepared once and applied over ascending mode-info row
/// sections.
///
/// § 7.14 filters every vertical edge of a plane before any horizontal one, and
/// walks each pass in ascending row order. Splitting that walk by rows keeps
/// both properties: a section runs pass 0 then pass 1 over its own rows only,
/// and a vertical edge is confined to the four rows of its own mode-info unit,
/// so no section reaches a row a later one still owes. A horizontal edge does
/// reach [`DEBLOCK_PASS_1_REACH`] plane rows back, which is what
/// [`FrameDeblock::final_luma_rows`] subtracts from the section frontier before
/// a row counts as final.
pub(crate) struct FrameDeblock {
    records: OwnedDeblockRecords,
    grid: MiGridStorage,
    chroma: Option<MiGridStorage>,
    /// The cell facts of luma, then of both chroma planes.
    facts: [PlaneFacts; 2],
    /// Optional lossless block grid populated as records stream in when
    /// `has_lossless_segment` is true.
    lossless: Option<crate::filters::lossless::LosslessBlockGrid>,
    /// Whether records stream in via `append_records` rather than arriving
    /// whole in `prepare_owned`.
    streamed: bool,
    /// Whether any block with `sub_pu_size.is_some()` has been observed while
    /// `filter.allow_df_sub_pu` is true.
    has_sub_pu: bool,
    /// Whether the sliding `PlaneFacts` rings have been sized.
    facts_initialized: bool,
    /// Whether the lazy `MiGridStorage` rings have been sized.
    mi_grids_initialized: bool,
    /// Per-plane scan cursors over non-streamed records.
    cursors: [BlockCursors; 2],
    /// How many luma/chroma records have been painted into the active MI rings.
    mi_laid_out: [usize; 2],
    mi_rows: usize,
    filter: DeblockingFilterParams,
    tile_info: Option<TileInfo>,
    disable_loopfilters_across_tiles: bool,
    quant_deltas: DeblockQuantDeltas,
    next_pass_0_mi_row: usize,
    next_pass_1_mi_row: usize,
    /// The edge decisions of each pass of the plane being filtered, which a
    /// V plane with U's strengths reuses.
    edges: [PassEdges; 2],
}

/// One plane band's share of a deblock section: the rows it owns and the passes
/// it still owes over them.
struct PlaneJob<'a, T> {
    band: PlaneBand<'a, T>,
    grid: MiGrid<'a>,
    passes: [Option<PlanePass>; 2],
}

#[derive(Default)]
pub(crate) struct OwnedDeblockRecords {
    pub(crate) grids: DeblockGridStorage,
    pub(crate) blocks: Vec<DeblockBlock>,
    pub(crate) chroma: ChromaDeblockRecords,
    /// Whether any luma / chroma block carries `sub_pu_size.is_some()`.
    pub(crate) has_sub_pu: [bool; 2],
    /// The frame's `BruModes`, whose non-active superblocks § 7.17.2 skips.
    pub(crate) bru_modes: Option<std::sync::Arc<crate::filters::bru::BruModeMap>>,
    /// Decode-wide grid pool so idle frames outside `FRONTIER` do not pin deblock grids.
    pub(crate) buffers: Option<std::sync::Arc<crate::support::decode_buffers::DecodeBuffers>>,
}

/// Capacity cap for recycled streamed deblock record buffers: large enough that
/// steady-state 1080p/4K frames never churn allocator magazines, while still
/// trimming pathological multi-megabyte bursts.
const MAX_STREAMED_DEBLOCK_CAP: usize = 65_536;

/// Clears streamed deblock record buffers and trims runaway capacity from an
/// earlier whole-frame parse burst so recycled slots stay bounded.
pub(crate) fn clear_streamed_deblock_records(
    blocks: &mut Vec<DeblockBlock>,
    chroma: &mut ChromaDeblockRecords,
) {
    for buf in [blocks, chroma] {
        buf.clear();
        if buf.capacity() > MAX_STREAMED_DEBLOCK_CAP {
            buf.shrink_to(MAX_STREAMED_DEBLOCK_CAP);
        }
    }
}

impl OwnedDeblockRecords {
    /// Takes a frame's deblock storage with its record lists emptied.
    pub(crate) fn take_storage(
        records: &mut crate::filters::wienerns_lr::FrameFilterRecords,
    ) -> Self {
        records.has_deblock_sub_pu = [false; 2];
        let buffers = records.buffers.clone();
        let mut grids = core::mem::take(&mut records.deblock_grids);
        if grids.capacity_bytes() == 0
            && let Some(pool) = &buffers
        {
            grids = pool.take_deblock_grids();
        }
        let mut storage = Self {
            grids,
            blocks: core::mem::take(&mut records.deblock_blocks),
            chroma: core::mem::take(&mut records.chroma_deblock_blocks),
            has_sub_pu: [false; 2],
            bru_modes: records.bru_modes.clone(),
            buffers,
        };
        clear_streamed_deblock_records(&mut storage.blocks, &mut storage.chroma);
        storage
    }
}

/// The interior tile starts one pass filters across, or `None` when the frame
/// has no interior tile boundary in that direction.
fn pass_tile_starts(tile_info: Option<&TileInfo>, pass: usize) -> Option<&[u32]> {
    tile_info.and_then(|tile_info| {
        let starts = if pass == 0 {
            &tile_info.mi_col_starts
        } else {
            &tile_info.mi_row_starts
        };
        starts
            .get(1..starts.len().saturating_sub(1))
            .filter(|starts| !starts.is_empty())
    })
}

/// How many plane rows a § 7.14 edge filter reaches on either side of its edge,
/// which is the widest filter's half width and the gathered line's half length.
pub(crate) const DEBLOCK_PASS_1_REACH: usize = 8;

/// How many mode-info rows the vertical pass keeps ahead of the horizontal one.
///
/// A horizontal edge reads [`DEBLOCK_PASS_1_REACH`] plane rows past itself, so
/// the vertical pass must already have filtered them; on a vertically
/// subsampled plane those rows span four mode-info rows. Keeping exactly that
/// lead is what makes the sectioned walk read the same samples the whole-frame
/// walk does, since a vertical edge stays inside its own mode-info unit and so
/// never reaches back into a row the horizontal pass has already rewritten.
const PASS_0_LEAD_MI_ROWS: usize = 4;

/// Maximum MI rows advanced per deblock section so [`PassEdges`] stays bounded
/// to `<= MAX_SECTION_MI_ROWS + PASS_0_LEAD_MI_ROWS` (68) rows even on full-frame
/// advances or 256x256 superblocks.
const MAX_SECTION_MI_ROWS: usize = 64;

/// Power-of-two MI row ring height for sliding [`PlaneFacts`] and [`MiGridStorage`]:
/// holds two 256-sample superblock rows (128 MI rows), allowing every ring advance
/// to align cleanly on 64-MI-row superblock boundaries without splitting superblocks.
const RING_MI_ROWS: usize = 128;

/// Maximum AV2 superblock height in MI rows (256 samples / 4), bounding how far
/// a block's `r` can precede an earlier block within a single tile column.
const MAX_SB_MI_HEIGHT: usize = 64;

fn ring_rows(cell_rows: usize, sub_y: usize) -> usize {
    cell_rows
        .max(1)
        .next_power_of_two()
        .min(RING_MI_ROWS >> sub_y)
}

fn aligned_window_end(
    needed_start: usize,
    needed_end: usize,
    ring_rows: usize,
    cell_rows: usize,
    sub_y: usize,
) -> usize {
    let max_end = needed_start.saturating_add(ring_rows).min(cell_rows);
    let sb_cells = (MAX_SB_MI_HEIGHT >> sub_y).max(1);
    let aligned = max_end & !(sb_cells - 1);
    if max_end < cell_rows && aligned >= needed_end {
        aligned
    } else {
        max_end
    }
}

const fn block_cell_end(block: &DeblockBlock, sub_y: usize) -> usize {
    grid::shr_ceil((block.r as usize).saturating_add(block.n4h as usize), sub_y)
}

/// Tracks scan cursors over a non-streamed block slice so each block is
/// visited O(1) times across sliding-ring advances, including multi-tile frames.
#[derive(Default)]
struct BlockCursors {
    single: usize,
    runs: Vec<(usize, usize)>,
}

impl BlockCursors {
    fn reset(&mut self) {
        self.single = 0;
        self.runs.clear();
    }

    fn init_multi_col(&mut self, blocks: &[DeblockBlock], col_starts: &[u32]) {
        self.runs.clear();
        let Some(first) = blocks.first() else {
            return;
        };
        let tile_col = |c: u16| col_starts.partition_point(|&start| start <= u32::from(c));
        let mut run_start = 0;
        let mut run_max_r = first.r as usize;
        let mut prev_tc = tile_col(first.c);
        for (i, block) in blocks.iter().enumerate().skip(1) {
            let r = block.r as usize;
            let tc = tile_col(block.c);
            if r.saturating_add(MAX_SB_MI_HEIGHT) <= run_max_r || (tc != prev_tc && r < run_max_r) {
                self.runs.push((run_start, i));
                run_start = i;
                run_max_r = r;
            } else {
                run_max_r = run_max_r.max(r);
            }
            prev_tc = tc;
        }
        self.runs.push((run_start, blocks.len()));
    }

    fn visit_opened(
        &mut self,
        blocks: &[DeblockBlock],
        opened_end: usize,
        plane: SectionPlane,
        col_starts: Option<&[u32]>,
        mut paint: impl FnMut(&[DeblockBlock], usize) -> Result<usize, DeblockError>,
    ) -> Result<(), DeblockError> {
        if plane.streamed {
            let _ = paint(blocks, 0)?;
            return Ok(());
        }
        let end_mi = opened_end << plane.sub.1;
        let covers_rest = end_mi >= plane.extent.0;
        let cutoff = if covers_rest {
            usize::MAX
        } else {
            end_mi.next_multiple_of(MAX_SB_MI_HEIGHT)
        };
        let mut paint_run = |cursor: &mut usize, run_end: usize| -> Result<(), DeblockError> {
            let first = *cursor;
            if first >= run_end {
                return Ok(());
            }
            if covers_rest {
                *cursor = run_end;
                let _ = paint(&blocks[first..run_end], first)?;
                return Ok(());
            }
            let tail = &blocks[first..run_end];
            let stop = tail.partition_point(|block| (block.r as usize) < cutoff);
            let advance = paint(&tail[..stop], first)?;
            *cursor = first + advance;
            Ok(())
        };
        match col_starts {
            None => paint_run(&mut self.single, blocks.len()),
            Some(col_starts) => {
                if self.runs.is_empty() && !blocks.is_empty() {
                    self.init_multi_col(blocks, col_starts);
                }
                for (cursor, end) in &mut self.runs {
                    paint_run(cursor, *end)?;
                }
                Ok(())
            }
        }
    }
}

impl FrameDeblock {
    /// Takes ownership of detached deblock records; the first advance lays
    /// the frame's sliding row rings out from them.
    #[expect(
        clippy::too_many_arguments,
        reason = "takes the frame's deblock parameters directly from pipeline setup"
    )]
    pub(crate) fn prepare_owned(
        mut records: OwnedDeblockRecords,
        mi_rows: usize,
        mi_cols: usize,
        filter: DeblockingFilterParams,
        tile_info: Option<TileInfo>,
        disable_loopfilters_across_tiles: bool,
        quant_deltas: DeblockQuantDeltas,
        chroma_subsampling: (usize, usize),
    ) -> Option<Self> {
        if filter.apply_deblocking_filter == [false; 4] {
            return None;
        }
        let luma_active = filter.apply_deblocking_filter[0] || filter.apply_deblocking_filter[1];
        let chroma = (filter.apply_deblocking_filter[2..] != [false; 2]).then(|| {
            MiGridStorage::new_chroma(mi_cols, chroma_subsampling, &mut records.grids.chroma)
        });
        let grid = MiGridStorage::new(mi_cols, &mut records.grids);
        let facts = core::mem::take(&mut records.grids.facts);
        let edges = core::mem::take(&mut records.grids.edges).map(PassEdges::for_frame);
        let streamed = records.blocks.is_empty() && records.chroma.is_empty();
        let has_sub_pu = filter.allow_df_sub_pu
            && ((luma_active && records.has_sub_pu[0])
                || (chroma.is_some() && records.has_sub_pu[1]));
        Some(Self {
            records,
            grid,
            chroma,
            facts,
            lossless: None,
            streamed,
            has_sub_pu,
            facts_initialized: false,
            mi_grids_initialized: false,
            cursors: Default::default(),
            mi_laid_out: [0; 2],
            mi_rows,
            filter,
            tile_info,
            disable_loopfilters_across_tiles,
            quant_deltas,
            next_pass_0_mi_row: 0,
            next_pass_1_mi_row: 0,
            edges,
        })
    }

    /// Initializes `PlaneFacts` upfront for streamed split-frame decoding so
    /// incoming blocks paint straight into `PlaneFacts` without buffering a
    /// whole-frame `Vec<DeblockBlock>`.
    pub(crate) fn arm_streamed_facts(&mut self) -> Result<(), DeblockError> {
        if !self.streamed || self.has_sub_pu || self.facts_initialized {
            return Ok(());
        }
        if self.luma_active() {
            self.facts[0].reset((self.mi_rows, self.grid.cell_cols), PlaneId::Y)?;
        }
        if let Some(grid) = &self.chroma {
            let cell_rows = grid::shr_ceil(self.mi_rows, grid.sub_y);
            self.facts[1].reset((cell_rows, grid.cell_cols), PlaneId::U)?;
        }
        self.facts_initialized = true;
        Ok(())
    }

    /// Enables incremental population of a [`LosslessBlockGrid`] as deblock
    /// records stream in, reusing `cells`.
    pub(crate) fn enable_lossless_grid(
        &mut self,
        cells: [Vec<bool>; 2],
    ) -> Result<(), DeblockError> {
        let mut grid = crate::filters::lossless::LosslessBlockGrid::new_reusing(
            (self.mi_rows, self.grid.cell_cols),
            cells,
        )
        .map_err(|error| match error {
            crate::filters::lossless::LosslessGridError::Allocation(plane) => {
                DeblockError::Allocation {
                    plane,
                    context: "lossless block grid",
                }
            }
            crate::filters::lossless::LosslessGridError::Geometry => DeblockError::Workspace,
        })?;
        grid.paint_luma(&self.records.blocks);
        grid.paint_chroma(&self.records.chroma);
        self.lossless = Some(grid);
        Ok(())
    }

    /// Takes the incrementally populated [`LosslessBlockGrid`], if enabled.
    pub(crate) fn take_lossless_grid(
        &mut self,
    ) -> Option<crate::filters::lossless::LosslessBlockGrid> {
        self.lossless.take()
    }

    const fn luma_active(&self) -> bool {
        self.filter.apply_deblocking_filter[0] || self.filter.apply_deblocking_filter[1]
    }

    /// Deblocks the frame rows past its final prefix in place, then publishes
    /// the newly final prefix for stripe windows.
    pub(crate) fn advance_source<T: ReconSample>(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        source: &mut FrontierRows<T>,
        mi_row_end: usize,
        bit_depth: BitDepth,
    ) -> Result<(), DeblockError> {
        let target = mi_row_end.min(self.mi_rows);
        while self.next_pass_1_mi_row < target
            || self.next_pass_0_mi_row
                < target.saturating_add(PASS_0_LEAD_MI_ROWS).min(self.mi_rows)
        {
            let step_end = self
                .next_pass_1_mi_row
                .saturating_add(MAX_SECTION_MI_ROWS)
                .min(target);
            let (ranges, pass_0_end, pass_1_end) = self.next_ranges(step_end);
            if ranges.iter().all(Range::is_empty) {
                break;
            }
            self.prepare_section(&ranges)?;
            self.run_ranges_source(backend, source, &ranges, bit_depth)?;
            self.next_pass_0_mi_row = pass_0_end;
            self.next_pass_1_mi_row = pass_1_end;
            if self.streamed {
                self.retire_streamed_records()?;
            }
        }
        let sub_y = usize::from(source.info().pixel_format().subsampling_y());
        if !source.publish_final_rows(self.final_luma_rows(sub_y)) {
            return Err(DeblockError::Workspace);
        }
        Ok(())
    }

    fn next_ranges(&self, mi_row_end: usize) -> ([Range<usize>; 2], usize, usize) {
        let pass_1_end = mi_row_end.min(self.mi_rows).max(self.next_pass_1_mi_row);
        let pass_0_end = mi_row_end
            .saturating_add(PASS_0_LEAD_MI_ROWS)
            .min(self.mi_rows)
            .max(self.next_pass_0_mi_row);
        (
            [
                self.next_pass_0_mi_row..pass_0_end,
                self.next_pass_1_mi_row..pass_1_end,
            ],
            pass_0_end,
            pass_1_end,
        )
    }

    fn run_ranges_source<T: ReconSample>(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        source: &mut FrontierRows<T>,
        ranges: &[core::ops::Range<usize>; 2],
        bit_depth: BitDepth,
    ) -> Result<(), DeblockError> {
        if ranges.iter().all(Range::is_empty) {
            return Ok(());
        }
        let pixel_format = source.info().pixel_format();
        let mut active_filter = self.filter;
        active_filter.allow_df_sub_pu = self.has_sub_pu;
        let mut edges = core::mem::take(&mut self.edges);
        let mut u_passes = [None; 2];
        let result = (0..3).try_for_each(|plane| {
            let plane_id = plane_index_to_id(plane);
            if plane != 0 && !active_filter.apply_deblocking_filter[plane + 1] {
                return Ok(());
            }
            let passes = [0usize, 1].map(|pass| {
                (!ranges[pass].is_empty())
                    .then(|| {
                        PlanePass::active(
                            plane,
                            pass,
                            active_filter,
                            self.quant_deltas,
                            bit_depth,
                            pixel_format,
                            &ranges[pass],
                        )
                    })
                    .flatten()
            });
            if passes.iter().all(Option::is_none) {
                return Ok(());
            }
            let same = |u: Option<PlanePass>, v: Option<PlanePass>| match (u, v) {
                (Some(u), Some(v)) => {
                    (u.df_delta_q, u.quant_delta) == (v.df_delta_q, v.quant_delta)
                }
                (None, None) => true,
                _ => false,
            };
            let reuse = plane == 2 && same(u_passes[0], passes[0]) && same(u_passes[1], passes[1]);
            let Some((_, height)) = source.plane_size(plane_id) else {
                return Ok(());
            };
            if plane == 1 {
                u_passes = passes;
            }
            let (start, end) =
                deblock_plane_row_bounds(passes, height).ok_or(DeblockError::Workspace)?;
            source
                .with_plane_rows_mut(
                    plane_id,
                    start,
                    end,
                    |samples, stride, width, height, y_origin| {
                        let band = PlaneBand {
                            storage: PlaneRows { samples, stride },
                            width,
                            height,
                            y_origin,
                            row_count: end - start,
                        };
                        self.run_plane_job(
                            backend,
                            PlaneJob {
                                band,
                                grid: self.plane_grid(plane),
                                passes,
                            },
                            &mut edges,
                            reuse,
                        )
                    },
                )
                .ok_or(DeblockError::Workspace)?
        });
        self.edges = edges;
        result
    }

    /// Runs one plane's owed passes over their mode-info row ranges: decides
    /// each pass's edges, then filters them. Within a plane the passes stay
    /// ordered.
    fn run_plane_job<T: ReconSample>(
        &self,
        backend: splot_core::simd::SimdBackend,
        job: PlaneJob<'_, T>,
        edges: &mut [PassEdges; 2],
        reuse: bool,
    ) -> Result<(), DeblockError> {
        let PlaneJob {
            mut band,
            grid,
            passes,
        } = job;
        for plane_pass in passes.into_iter().flatten() {
            let geometry = PassGeometry {
                mi_rows: self.mi_rows,
                mi_cols: self.grid.cell_cols,
                tile_starts: pass_tile_starts(self.tile_info(), plane_pass.pass),
                disable_loopfilters_across_tiles: self.disable_loopfilters_across_tiles,
                width: band.width,
                height: band.height,
            };
            let edges = &mut edges[plane_pass.pass];
            if !reuse {
                edges.build(backend, &grid, &plane_pass, &geometry)?;
                if let Some(modes) = &self.records.bru_modes {
                    edges.clear_bru_inactive(modes, &plane_pass);
                }
            }
            let mut ctx = PlaneCtx::new(&mut band)?;
            if plane_pass.pass == 0 {
                edges.apply::<T, 0>(backend, &mut ctx, plane_pass.bit_depth)?;
            } else {
                edges.apply::<T, 1>(backend, &mut ctx, plane_pass.bit_depth)?;
            }
        }
        Ok(())
    }

    /// The mode-info grid one plane's edges read; U and V read the same.
    fn plane_grid(&self, plane: usize) -> MiGrid<'_> {
        MiGrid {
            facts: (!self.has_sub_pu).then(|| &self.facts[plane.min(1)]),
            ..MiGrid::new(
                &self.grid,
                self.chroma.as_ref().filter(|_| plane != 0),
                &self.records.blocks,
                &self.records.chroma,
            )
        }
    }

    /// The luma rows whose deblocked samples are final now, given how far
    /// [`Self::advance_source`] has got.
    ///
    /// Every remaining horizontal edge sits at or below the frontier and
    /// reaches at most [`DEBLOCK_PASS_1_REACH`] plane rows back, which is twice
    /// as many luma rows on a vertically subsampled chroma plane. A frontier at
    /// the frame bottom leaves nothing owed, so the whole frame is final.
    pub(crate) const fn final_luma_rows(&self, subsampling_y: usize) -> usize {
        let frontier = self.next_pass_1_mi_row * MI_SIZE;
        if self.next_pass_1_mi_row >= self.mi_rows {
            return frontier;
        }
        frontier.saturating_sub(DEBLOCK_PASS_1_REACH << subsampling_y)
    }

    /// The luma rows one [`Self::advance_source`] to `mi_row_end` can touch.
    ///
    /// The vertical pass runs [`PASS_0_LEAD_MI_ROWS`] mode-info rows ahead of
    /// the horizontal one and every edge it filters stays inside its own
    /// mode-info row, so that lead is the whole advance's reach. A caller that
    /// filters a copy of the reconstructed rows must have sealed this many.
    pub(crate) fn data_reach_luma_rows(&self, mi_row_end: usize) -> usize {
        mi_row_end
            .saturating_add(PASS_0_LEAD_MI_ROWS)
            .min(self.mi_rows)
            .saturating_mul(MI_SIZE)
    }

    /// The frame's luma row count, which is the frontier a completed deblock
    /// reaches.
    pub(crate) const fn luma_rows(&self) -> usize {
        self.mi_rows * MI_SIZE
    }

    /// Streams newly published records directly into the lossless grid and
    /// active sliding `PlaneFacts` rings, retaining only blocks still needed
    /// for future rows (or for lazy `MiGridStorage` fallback if `allow_df_sub_pu`
    /// is enabled).
    pub(crate) fn append_records(
        &mut self,
        blocks: &mut Vec<DeblockBlock>,
        chroma: &mut ChromaDeblockRecords,
    ) {
        if let Some(lossless) = self.lossless.as_mut() {
            lossless.paint_luma(blocks);
            lossless.paint_chroma(chroma);
        }
        let luma_active = self.luma_active();
        if self.filter.allow_df_sub_pu
            && !self.has_sub_pu
            && ((luma_active && blocks.iter().any(|b| b.sub_pu_size.is_some()))
                || (self.chroma.is_some() && chroma.iter().any(|b| b.sub_pu_size.is_some())))
        {
            self.has_sub_pu = true;
        }
        if !self.has_sub_pu && self.facts_initialized {
            let extent = (self.mi_rows, self.grid.cell_cols);
            stream_plane_records(
                &mut self.facts[0],
                luma_active,
                (0, 0),
                extent,
                self.filter.allow_df_sub_pu,
                blocks,
                &mut self.records.blocks,
            );
            let chroma_sub = self.chroma.as_ref().map(|g| (g.sub_x, g.sub_y));
            stream_plane_records(
                &mut self.facts[1],
                chroma_sub.is_some(),
                chroma_sub.unwrap_or((0, 0)),
                extent,
                self.filter.allow_df_sub_pu,
                chroma,
                &mut self.records.chroma,
            );
            return;
        }
        if luma_active {
            self.records.blocks.append(blocks);
        } else {
            blocks.clear();
        }
        if self.chroma.is_some() {
            self.records.chroma.append(chroma);
        } else {
            chroma.clear();
        }
    }

    /// Advances the sliding `PlaneFacts` (or lazy `MiGridStorage`) rings to
    /// cover `ranges` and paints any pending blocks into newly opened rows.
    fn prepare_section(&mut self, ranges: &[Range<usize>; 2]) -> Result<(), DeblockError> {
        let extent = (self.mi_rows, self.grid.cell_cols);
        let p1_start = self.next_pass_1_mi_row;
        let p0_end = ranges[0].end.max(ranges[1].end).min(self.mi_rows);
        let col_starts = self
            .tile_info
            .as_ref()
            .map(|info| info.mi_col_starts.as_ref())
            .filter(|starts: &&[u32]| starts.len() > 2);
        let luma_active = self.luma_active();
        let plane_ctx = |sub| SectionPlane {
            extent,
            sub,
            p1_start,
            p0_end,
            streamed: self.streamed,
        };
        if !self.has_sub_pu {
            if !self.facts_initialized {
                if luma_active {
                    self.facts[0].reset_ring((ring_rows(self.mi_rows, 0), extent.1), PlaneId::Y)?;
                }
                if let Some(grid) = &self.chroma {
                    let cell_rows = self.mi_rows.div_ceil(1 << grid.sub_y);
                    self.facts[1].reset_ring(
                        (ring_rows(cell_rows, grid.sub_y), grid.cell_cols),
                        PlaneId::U,
                    )?;
                }
                self.facts_initialized = true;
            }
            if luma_active {
                advance_facts_plane(
                    &mut self.facts[0],
                    &self.records.blocks,
                    &mut self.cursors[0],
                    col_starts,
                    plane_ctx((0, 0)),
                )?;
            }
            if let Some(grid) = &self.chroma {
                advance_facts_plane(
                    &mut self.facts[1],
                    &self.records.chroma,
                    &mut self.cursors[1],
                    col_starts,
                    plane_ctx((grid.sub_x, grid.sub_y)),
                )?;
            }
            return Ok(());
        }
        if !self.mi_grids_initialized {
            if luma_active {
                self.grid.reset_ring(ring_rows(self.mi_rows, 0))?;
            }
            if let Some(grid) = self.chroma.as_mut() {
                let cell_rows = self.mi_rows.div_ceil(1 << grid.sub_y);
                grid.reset_ring(ring_rows(cell_rows, grid.sub_y))?;
            }
            self.mi_grids_initialized = true;
            self.cursors[0].reset();
            self.cursors[1].reset();
            self.mi_laid_out = [0; 2];
        }
        if luma_active {
            advance_mi_plane(
                &mut self.grid,
                &self.records.blocks,
                &mut self.cursors[0],
                &mut self.mi_laid_out[0],
                col_starts,
                plane_ctx((0, 0)),
            )?;
        }
        if let Some(grid) = self.chroma.as_mut() {
            let sub = (grid.sub_x, grid.sub_y);
            advance_mi_plane(
                grid,
                &self.records.chroma,
                &mut self.cursors[1],
                &mut self.mi_laid_out[1],
                col_starts,
                plane_ctx(sub),
            )?;
        }
        Ok(())
    }

    /// Drops streamed deblock blocks whose rows have been retired past the
    /// active horizontal-pass boundary.
    fn retire_streamed_records(&mut self) -> Result<(), DeblockError> {
        let keep_luma_from = self.next_pass_1_mi_row.saturating_sub(1);
        let luma_active = self.luma_active();
        if !self.has_sub_pu {
            if luma_active && !self.records.blocks.is_empty() {
                let keep_past = if self.filter.allow_df_sub_pu {
                    keep_luma_from
                } else {
                    self.facts[0].valid_end()
                };
                self.records
                    .blocks
                    .retain(|block| block_cell_end(block, 0) > keep_past);
            }
            if let Some(grid) = &self.chroma
                && !self.records.chroma.is_empty()
            {
                let sub_y = grid.sub_y;
                let keep_past = if self.filter.allow_df_sub_pu {
                    (self.next_pass_1_mi_row >> sub_y).saturating_sub(1)
                } else {
                    self.facts[1].valid_end()
                };
                self.records
                    .chroma
                    .retain(|block| block_cell_end(block, sub_y) > keep_past);
            }
            return Ok(());
        }
        let extent = (self.mi_rows, self.grid.cell_cols);
        if luma_active {
            retire_mi_plane(
                &mut self.grid,
                &mut self.records.blocks,
                &mut self.mi_laid_out[0],
                extent,
                keep_luma_from,
            )?;
        }
        if let Some(grid) = self.chroma.as_mut() {
            let keep_chroma_from = (self.next_pass_1_mi_row >> grid.sub_y).saturating_sub(1);
            retire_mi_plane(
                grid,
                &mut self.records.chroma,
                &mut self.mi_laid_out[1],
                extent,
                keep_chroma_from,
            )?;
        }
        Ok(())
    }

    /// Hands the grid vectors back for the next frame to lay out over.
    pub(crate) fn release_grids(&mut self, storage: &mut DeblockGridStorage) {
        storage.cells = core::mem::take(&mut self.grid.cells);
        if let Some(grid) = self.chroma.as_mut() {
            storage.chroma = core::mem::take(&mut grid.cells);
        }
        storage.facts = core::mem::take(&mut self.facts);
        storage.edges = core::mem::take(&mut self.edges);
    }

    pub(crate) fn finish(mut self) -> OwnedDeblockRecords {
        let mut grids = core::mem::take(&mut self.records.grids);
        self.release_grids(&mut grids);
        let mut records = core::mem::take(&mut self.records);
        if self.streamed {
            clear_streamed_deblock_records(&mut records.blocks, &mut records.chroma);
        }
        if let Some(buffers) = records.buffers.take() {
            buffers.give_deblock_grids(grids);
        } else {
            records.grids = grids;
        }
        records
    }

    /// The interior tile boundaries, when the frame has more than one tile.
    fn tile_info(&self) -> Option<&TileInfo> {
        self.tile_info
            .as_ref()
            .filter(|info| info.mi_col_starts.len() > 2 || info.mi_row_starts.len() > 2)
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

#[derive(Clone, Copy)]
struct SectionPlane {
    extent: (usize, usize),
    sub: (usize, usize),
    p1_start: usize,
    p0_end: usize,
    streamed: bool,
}

fn stream_plane_records(
    facts: &mut PlaneFacts,
    active: bool,
    sub: (usize, usize),
    extent: (usize, usize),
    allow_df_sub_pu: bool,
    incoming: &mut Vec<DeblockBlock>,
    retained: &mut Vec<DeblockBlock>,
) {
    if !active {
        incoming.clear();
        return;
    }
    let valid = facts.valid_rows();
    facts.paint_records_in_rows(incoming, extent, sub, valid.clone());
    if !allow_df_sub_pu && valid.start == 0 && valid.end >= grid::shr_ceil(extent.0, sub.1) {
        incoming.clear();
        return;
    }
    let keep_past = if allow_df_sub_pu {
        valid.start
    } else {
        valid.end
    };
    for block in incoming.drain(..) {
        if block_cell_end(&block, sub.1) > keep_past {
            retained.push(block);
        }
    }
}

fn advance_facts_plane(
    facts: &mut PlaneFacts,
    blocks: &[DeblockBlock],
    cursors: &mut BlockCursors,
    col_starts: Option<&[u32]>,
    plane: SectionPlane,
) -> Result<(), DeblockError> {
    let sub_y = plane.sub.1;
    let cell_rows = grid::shr_ceil(plane.extent.0, sub_y);
    if facts.valid_start() == 0 && facts.valid_end() >= cell_rows {
        return Ok(());
    }
    let needed_start = (plane.p1_start >> sub_y).saturating_sub(1);
    let needed_end = grid::shr_ceil(plane.p0_end, sub_y).min(cell_rows);
    let new_end = aligned_window_end(
        needed_start,
        needed_end,
        facts.ring_rows(),
        cell_rows,
        sub_y,
    );
    if needed_end > facts.valid_end()
        || (plane.streamed && (needed_start > facts.valid_start() || new_end > facts.valid_end()))
    {
        let opened = facts.advance_window(needed_start, new_end)?;
        if !opened.is_empty() {
            cursors.visit_opened(blocks, opened.end, plane, col_starts, |slice, _| {
                Ok(facts.paint_records_in_rows(slice, plane.extent, plane.sub, opened.clone()))
            })?;
        }
    }
    Ok(())
}

fn advance_mi_plane(
    grid: &mut MiGridStorage,
    blocks: &[DeblockBlock],
    cursors: &mut BlockCursors,
    laid_out: &mut usize,
    col_starts: Option<&[u32]>,
    plane: SectionPlane,
) -> Result<(), DeblockError> {
    let sub_y = grid.sub_y;
    let cell_rows = grid::shr_ceil(plane.extent.0, sub_y);
    let needed_start = (plane.p1_start >> sub_y).saturating_sub(1);
    let needed_end = grid::shr_ceil(plane.p0_end, sub_y).min(cell_rows);
    let new_end = aligned_window_end(needed_start, needed_end, grid.ring_rows, cell_rows, sub_y);
    let old_end = grid.valid_end;
    if needed_end > old_end
        || (plane.streamed && (needed_start > grid.valid_start || new_end > grid.valid_end))
    {
        let opened = grid.advance_window(needed_start, new_end)?;
        if !opened.is_empty() {
            cursors.visit_opened(blocks, opened.end, plane, col_starts, |slice, first| {
                grid.fill_in_rows(plane.extent, slice, first, opened.clone())
            })?;
        }
    }
    if plane.streamed && *laid_out < blocks.len() {
        let fresh = &blocks[*laid_out..];
        if grid.valid_start < old_end {
            let _ = grid.fill_in_rows(plane.extent, fresh, *laid_out, grid.valid_start..old_end)?;
        }
        *laid_out = blocks.len();
    }
    Ok(())
}

fn retire_mi_plane(
    grid: &mut MiGridStorage,
    blocks: &mut Vec<DeblockBlock>,
    laid_out: &mut usize,
    extent: (usize, usize),
    keep_from: usize,
) -> Result<(), DeblockError> {
    let before = blocks.len();
    blocks.retain(|block| block_cell_end(block, grid.sub_y) > keep_from);
    if blocks.len() != before {
        grid.clear_active(keep_from);
        let _ = grid.fill_in_rows(extent, blocks, 0, grid.valid_start..grid.valid_end)?;
        *laid_out = blocks.len();
    }
    Ok(())
}

#[cfg(test)]
impl FrameDeblock {
    /// Builds a plan over copies of borrowed records, for tests that keep
    /// their records.
    #[expect(clippy::too_many_arguments)]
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
                has_sub_pu: [
                    blocks.iter().any(|b| b.sub_pu_size.is_some()),
                    chroma_blocks.iter().any(|b| b.sub_pu_size.is_some()),
                ],
                blocks: blocks.to_vec(),
                chroma: chroma_blocks.to_vec(),
                bru_modes: None,
                buffers: None,
            },
            mi_rows,
            mi_cols,
            filter,
            tile_info.cloned(),
            disable_loopfilters_across_tiles,
            quant_deltas,
            chroma_subsampling,
        )
    }
}

/// Deblocks the TIP unit edges of a `TIP_FRAME_AS_OUTPUT` frame: every unit
/// column, then every unit row, of each plane through the batched passes. An
/// edge changes and reads only its own 4 lines, so the result is the same as
/// in the per-edge order.
#[expect(clippy::too_many_arguments)]
pub(crate) fn deblock_tip_frame<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    workspace: &mut CurrentFrameWorkspace<T>,
    luma_unit_size: usize,
    quant: QuantizationParams,
    base_uv_ac_delta_q: i32,
    tile_starts: Option<(&[u32], &[u32])>,
    disable_loopfilters_across_tiles: bool,
    bit_depth: BitDepth,
) -> Result<(), DeblockError> {
    let pixel_format = workspace.info().pixel_format();
    let mut dimensions = [None; 3];
    for (plane, dimension) in dimensions.iter_mut().enumerate() {
        let plane_id = plane_index_to_id(plane);
        if workspace.plane(plane_id).is_ok() {
            *dimension = Some(coded_plane_dimensions(workspace, plane_id)?);
        }
    }
    let frame = workspace
        .as_frame_mut()
        .map_err(|_| DeblockError::Workspace)?;
    let (y, u, v) = frame.into_planes();
    let views = [Some(y), u, v];
    if views
        .iter()
        .zip(&dimensions)
        .any(|(view, size)| view.is_none() && size.is_some())
    {
        return Err(DeblockError::Workspace);
    }
    let mut planes = views.into_iter().enumerate().map(|(plane, view)| {
        view.zip(dimensions[plane])
            .map(|(view, size)| (plane, view, size))
    });
    let mut slots: [_; 3] = core::array::from_fn(|_| planes.next().flatten());
    let mut edges = PassEdges::default();
    let deblock_plane =
        |slot: &mut Option<(usize, splot_recon::PlaneMut<'_, T>, (usize, usize))>| {
            let Some((plane, view, (width, height))) = slot.as_mut() else {
                return Ok(());
            };
            let plane = *plane;
            let (width, height) = (*width, *height);
            let (sub_x, sub_y) = if plane == 0 {
                (0, 0)
            } else {
                (
                    usize::from(pixel_format.subsampling_x()),
                    usize::from(pixel_format.subsampling_y()),
                )
            };
            let unit_width = (luma_unit_size >> sub_x).max(1);
            let unit_height = (luma_unit_size >> sub_y).max(1);
            let quant_delta = match plane {
                1 => quant.delta_q_u_ac + base_uv_ac_delta_q,
                2 => quant.delta_q_v_ac + base_uv_ac_delta_q,
                _ => 0,
            };
            let (q_thr, side) = adaptive_strength(
                q_clamped(quant.base_q_idx, quant_delta, bit_depth),
                bit_depth,
            );
            let stride = view.stride_samples();
            let mut band = PlaneBand::plane(view.samples_mut(), stride, width, height);
            let mut plane_ctx = PlaneCtx::new(&mut band)?;
            let edge = |tile_edge: bool, (max_width_neg, max_width_pos): (usize, usize)| {
                if disable_loopfilters_across_tiles && tile_edge {
                    return Ok(DeblockEdge::NONE);
                }
                DeblockEdge::new(q_thr, side, max_width_neg, max_width_pos, false, false)
                    .ok_or(DeblockError::SampleFilter)
            };
            edges.tip::<0>((width, height), unit_width, |x| {
                let tile_edge = tip_tile_edge(tile_starts.map(|(cols, _)| cols), x, sub_x);
                edge(
                    tile_edge,
                    deblock_filter_max_width(unit_width, plane != 0, tile_edge),
                )
            })?;
            edges.apply::<T, 0>(backend, &mut plane_ctx, bit_depth)?;
            edges.tip::<1>((width, height), unit_height, |y| {
                let tile_edge = tip_tile_edge(tile_starts.map(|(_, rows)| rows), y, sub_y);
                let sb_edge = y.is_multiple_of(64 >> sub_y);
                edge(
                    tile_edge,
                    deblock_filter_max_width(unit_height, plane != 0, sb_edge),
                )
            })?;
            edges.apply::<T, 1>(backend, &mut plane_ctx, bit_depth)
        };
    slots.iter_mut().try_for_each(deblock_plane)
}

fn tip_tile_edge(starts: Option<&[u32]>, coordinate: usize, subsampling: usize) -> bool {
    let Some(starts) = starts else {
        return false;
    };
    let Some(luma_coordinate) = coordinate.checked_mul(1 << subsampling) else {
        return false;
    };
    let Ok(mi_coordinate) = u32::try_from(luma_coordinate / MI_SIZE) else {
        return false;
    };
    starts
        .get(1..starts.len().saturating_sub(1))
        .is_some_and(|starts| starts.contains(&mi_coordinate))
}

struct PlaneRows<'samples, T> {
    samples: &'samples mut [T],
    stride: usize,
}

impl<T> PlaneRows<'_, T> {
    fn row(&self, index: usize) -> Option<&[T]> {
        let start = index.checked_mul(self.stride)?;
        let end = start.checked_add(self.stride)?;
        self.samples.get(start..end)
    }

    fn row_mut(&mut self, index: usize) -> Option<&mut [T]> {
        let start = index.checked_mul(self.stride)?;
        let end = start.checked_add(self.stride)?;
        self.samples.get_mut(start..end)
    }

    #[cfg(test)]
    fn contiguous(&self) -> (&[T], usize) {
        (self.samples, self.stride)
    }

    fn contiguous_mut(&mut self) -> (&mut [T], usize) {
        (self.samples, self.stride)
    }
}

struct PlaneCtx<'rows, 'samples, T: ReconSample> {
    rows: &'rows mut PlaneRows<'samples, T>,
    width: usize,
    height: usize,
    y_origin: usize,
    band_rows: usize,
}

/// The plane rows one deblock job filters: a whole plane, or a contiguous band
/// of one.
///
/// `height` stays the plane's own height so edge geometry is unchanged by
/// banding, while `y_origin` and `rows` name the rows the job owns.
struct PlaneBand<'a, T> {
    storage: PlaneRows<'a, T>,
    width: usize,
    height: usize,
    y_origin: usize,
    row_count: usize,
}

impl<'a, T> PlaneBand<'a, T> {
    const fn plane(samples: &'a mut [T], stride: usize, width: usize, height: usize) -> Self {
        Self {
            storage: PlaneRows { samples, stride },
            width,
            height,
            y_origin: 0,
            row_count: height,
        }
    }
}

impl<'rows, 'samples, T: ReconSample> PlaneCtx<'rows, 'samples, T> {
    /// Views the plane rows `y_origin..y_origin + rows` of a `height`-row plane.
    ///
    /// Coordinates stay in plane space, so a band filters exactly the samples
    /// the whole-plane view does; a row outside the band is not addressable.
    fn new(band: &'rows mut PlaneBand<'samples, T>) -> Result<Self, DeblockError> {
        let (stride, width, height) = (band.storage.stride, band.width, band.height);
        let (y_origin, rows) = (band.y_origin, band.row_count);
        if width > stride || stride == 0 || y_origin.checked_add(rows) > Some(height) {
            return Err(DeblockError::Workspace);
        }
        let required = band
            .storage
            .stride
            .checked_mul(rows)
            .ok_or(DeblockError::Workspace)?;
        band.storage
            .samples
            .get_mut(..required)
            .ok_or(DeblockError::Workspace)?;
        Ok(Self {
            rows: &mut band.storage,
            width,
            height,
            y_origin,
            band_rows: rows,
        })
    }

    #[cfg(test)]
    fn local_coords(&self, x: usize, y: usize) -> Option<(usize, usize)> {
        let row = y
            .checked_sub(self.y_origin)
            .filter(|row| *row < self.band_rows)?;
        let column = (x < self.width).then_some(x)?;
        Some((row, column))
    }

    #[cfg(test)]
    fn sample(&self, x: usize, y: usize) -> T {
        self.local_coords(x, y)
            .and_then(|(row, column)| self.rows.row(row)?.get(column))
            .copied()
            .unwrap_or_default()
    }

    #[cfg(test)]
    fn set_sample(&mut self, x: usize, y: usize, value: T) -> Result<(), DeblockError> {
        let (row, column) = self.local_coords(x, y).ok_or(DeblockError::Workspace)?;
        *self
            .rows
            .row_mut(row)
            .and_then(|row| row.get_mut(column))
            .ok_or(DeblockError::Workspace)? = value;
        Ok(())
    }
}

struct StrengthCache {
    /// `(qThr + 1, side)` per qindex, zero until derived: qThr is never negative.
    values: [Cell<(i32, i32)>; max_quantizer_index(BitDepth::Ten) as usize + 1],
    quant_delta: i32,
    df_delta_q: i32,
    bit_depth: BitDepth,
}

impl StrengthCache {
    fn new(quant_delta: i32, df_delta_q: i32, bit_depth: BitDepth) -> Self {
        Self {
            values: [const { Cell::new((0, 0)) }; max_quantizer_index(BitDepth::Ten) as usize + 1],
            quant_delta,
            df_delta_q,
            bit_depth,
        }
    }

    #[expect(clippy::inline_always, reason = "measured deblock hot path")]
    #[inline(always)]
    fn get(&self, qindex: u32) -> (i32, i32) {
        let calculate = || {
            adaptive_strength(
                deblock_level(qindex, self.quant_delta, self.df_delta_q, self.bit_depth),
                self.bit_depth,
            )
        };
        let Some(entry) = usize::try_from(qindex)
            .ok()
            .and_then(|index| self.values.get(index))
        else {
            return calculate();
        };
        let (q_thr, side) = entry.get();
        if q_thr != 0 {
            return (q_thr - 1, side);
        }
        let (q_thr, side) = calculate();
        entry.set((q_thr + 1, side));
        (q_thr, side)
    }
}

#[derive(Clone, Copy)]
struct PlanePass {
    plane: usize,
    /// The mode-info rows this pass still owes, as a half-open range.
    mi_row_range: (usize, usize),
    pass: usize,
    plane_sub_x: usize,
    plane_sub_y: usize,
    row_step: usize,
    df_delta_q: i32,
    quant_delta: i32,
    bit_depth: BitDepth,
    allow_df_sub_pu: bool,
}

fn deblock_plane_row_bounds(
    passes: [Option<PlanePass>; 2],
    height: usize,
) -> Option<(usize, usize)> {
    let mut bounds: Option<(usize, usize)> = None;
    for pass in passes.into_iter().flatten() {
        let (mi_start, mi_end) = pass.mi_row_range;
        if mi_start >= mi_end {
            continue;
        }
        let first = (mi_start * MI_SIZE) >> pass.plane_sub_y;
        let last = ((mi_end - 1) * MI_SIZE) >> pass.plane_sub_y;
        let (start, end) = if pass.pass == 0 {
            (first, last.saturating_add(MI_SIZE).min(height))
        } else {
            (
                first.saturating_sub(GATHER_HALF),
                last.saturating_add(GATHER_HALF).min(height),
            )
        };
        bounds = Some(bounds.map_or((start, end), |(low, high)| (low.min(start), high.max(end))));
    }
    bounds.filter(|(start, end)| start < end)
}

impl PlanePass {
    fn active(
        plane: usize,
        pass: usize,
        filter: DeblockingFilterParams,
        quant_deltas: DeblockQuantDeltas,
        bit_depth: BitDepth,
        pixel_format: PixelFormat,
        mi_row_range: &Range<usize>,
    ) -> Option<Self> {
        let apply_index = if plane == 0 { pass } else { plane + 1 };
        if !filter.apply_deblocking_filter[apply_index] {
            return None;
        }

        let (plane_sub_x, plane_sub_y) = if plane == 0 {
            (0, 0)
        } else {
            (
                usize::from(pixel_format.subsampling_x()),
                usize::from(pixel_format.subsampling_y()),
            )
        };
        Some(Self {
            plane,
            mi_row_range: (mi_row_range.start, mi_row_range.end),
            pass,
            plane_sub_x,
            plane_sub_y,
            row_step: 1 << plane_sub_y,
            df_delta_q: filter.df_delta_q[apply_index],
            quant_delta: quant_deltas.ac_delta(plane),
            bit_depth,
            allow_df_sub_pu: filter.allow_df_sub_pu,
        })
    }

    #[expect(clippy::inline_always, reason = "measured deblock hot path")]
    #[inline(always)]
    fn edge_context(self, row: usize, col: usize, tile_edge: bool) -> EdgeContext {
        EdgeContext {
            row,
            col,
            plane_sub_x: self.plane_sub_x,
            plane_sub_y: self.plane_sub_y,
            allow_df_sub_pu: self.allow_df_sub_pu,
            tile_edge,
        }
    }
}

/// Whether mode-info `coordinate` is one of the interior tile `starts`.
fn starts_tile(starts: Option<&[u32]>, coordinate: usize) -> bool {
    starts.is_some_and(|starts| {
        u32::try_from(coordinate).is_ok_and(|coordinate| starts.contains(&coordinate))
    })
}

#[derive(Clone, Copy)]
struct EdgeContext {
    row: usize,
    col: usize,
    plane_sub_x: usize,
    plane_sub_y: usize,
    allow_df_sub_pu: bool,
    tile_edge: bool,
}

#[expect(clippy::inline_always, reason = "measured deblock hot path")]
#[inline(always)]
fn sub_pu_dimension(info: &DeblockBlock, pass: usize, sub_x: usize, sub_y: usize) -> usize {
    if let Some(size) = info.sub_pu_size {
        let (dimension, subsampling) = if pass == 0 {
            (size.width, sub_x)
        } else {
            (size.height, sub_y)
        };
        return (usize::from(dimension) >> subsampling).max(1);
    }
    let tx = info.prediction.default_sub_pu_tx;
    let dimensions = if pass == 0 { &TX_WIDTH } else { &TX_HEIGHT };
    dimensions
        .get(usize::from(tx))
        .and_then(|&size| usize::try_from(size).ok())
        .unwrap_or(1)
}

#[expect(clippy::inline_always, reason = "measured deblock hot path")]
#[inline(always)]
fn sub_pu_base(
    info: &DeblockBlock,
    x: usize,
    y: usize,
    sub_x: usize,
    sub_y: usize,
) -> (usize, usize) {
    let prediction = info.prediction;
    let block_x = (prediction.base_c as usize * MI_SIZE) >> sub_x;
    let block_y = (prediction.base_r as usize * MI_SIZE) >> sub_y;
    let Some(size) = info.sub_pu_size else {
        return (block_x, block_y);
    };
    let width = (usize::from(size.width) >> sub_x).max(1);
    let height = (usize::from(size.height) >> sub_y).max(1);
    (
        block_x + round_down(x.saturating_sub(block_x), width),
        block_y + round_down(y.saturating_sub(block_y), height),
    )
}

/// `value / step * step`, without the divide for the power-of-two sub-PU
/// sizes.
#[inline]
const fn round_down(value: usize, step: usize) -> usize {
    if step.is_power_of_two() {
        value & !(step - 1)
    } else {
        value / step * step
    }
}

fn sub_pu_filter_dimension(tx_size: usize, sub_pu_size: usize, is_tx_edge: bool) -> (usize, bool) {
    if tx_size < sub_pu_size {
        (tx_size, false)
    } else if !is_tx_edge && tx_size == 8 {
        (4, true)
    } else if !is_tx_edge && tx_size == 16 && sub_pu_size == 16 {
        (8, true)
    } else {
        (sub_pu_size, true)
    }
}

/// Filters the luma vertical edge `ctx` names on its own, as the § 7.17 pass
/// loop visits it.
#[cfg(test)]
fn deblock_filter_edge<T: ReconSample>(
    plane_ctx: &mut PlaneCtx<'_, '_, T>,
    grid: &MiGrid,
    ctx: EdgeContext,
    disable_loopfilters_across_tiles: bool,
    strengths: &StrengthCache,
) -> Result<(), DeblockError> {
    let geometry = PassGeometry {
        mi_rows: usize::MAX,
        mi_cols: usize::MAX,
        tile_starts: None,
        disable_loopfilters_across_tiles,
        width: plane_ctx.width,
        height: plane_ctx.height,
    };
    let edge = edges::edge_at::<0, 0>(grid, ctx, &geometry, strengths)?;
    if edge.is_none() {
        return Ok(());
    }
    let (x_p, y_p) = (ctx.col * MI_SIZE, ctx.row * MI_SIZE);
    filter_edge_lines::<T, 0>((x_p, y_p, edge), plane_ctx, BitDepth::Eight)
}

/// What the records on both sides of an edge decide, before the clamps that
/// depend on where along its row or column the edge sits.
#[derive(Clone, Copy)]
struct EdgeDecision {
    filter_size: usize,
    q_thr: i32,
    side: i32,
    prev_lossless: bool,
    curr_lossless: bool,
}

#[cfg(test)]
fn cell_block<'g, const PLANE: usize>(
    grid: &'g MiGrid,
    row: usize,
    col: usize,
) -> Result<&'g DeblockBlock, DeblockError> {
    grid.cell::<PLANE>(row, col)
        .ok_or(DeblockError::UncoveredMi { row, col })
}

/// The current and previous records across the edge at mode-info
/// (`row`, `col`); the walk visits no edge on the plane's first row or column.
#[cfg(test)]
fn edge_blocks<'g, const PLANE: usize, const PASS: usize>(
    grid: &'g MiGrid,
    row: usize,
    col: usize,
    sub_x: usize,
    sub_y: usize,
) -> Result<(&'g DeblockBlock, &'g DeblockBlock), DeblockError> {
    let prev = if PASS == 0 {
        col.checked_sub(1 << sub_x).map(|col| (row, col))
    } else {
        row.checked_sub(1 << sub_y).map(|row| (row, col))
    };
    let (prev_row, prev_col) = prev.ok_or(DeblockError::UncoveredMi { row, col })?;
    Ok((
        cell_block::<PLANE>(grid, row, col)?,
        cell_block::<PLANE>(grid, prev_row, prev_col)?,
    ))
}

/// [`deblock_filter_max_width`] by chroma plane, super-block edge and filter
/// size up to 64, which every larger size maps as.
const MAX_WIDTHS: [[[(u8, u8); 65]; 2]; 2] = {
    let mut table = [[[(0, 0); 65]; 2]; 2];
    let mut entry = 0;
    while entry < 4 * 65 {
        let (chroma, sb_edge, size) = (entry / 130, entry / 65 % 2, entry % 65);
        let (neg, pos) = deblock_filter_max_width(size, chroma == 1, sb_edge == 1);
        table[chroma][sb_edge][size] = (neg as u8, pos as u8);
        entry += 1;
    }
    table
};

/// Derives § 7.17.2 `applyFilter`, `filterSize`, `qThr` and `side` from the
/// two records of one edge.
#[expect(clippy::inline_always, reason = "measured deblock hot path")]
#[inline(always)]
fn edge_decision<const PASS: usize>(
    curr: &DeblockBlock,
    prev: &DeblockBlock,
    x_p: usize,
    y_p: usize,
    ctx: EdgeContext,
    strengths: &StrengthCache,
) -> Option<EdgeDecision> {
    let EdgeContext {
        plane_sub_x,
        plane_sub_y,
        allow_df_sub_pu,
        ..
    } = ctx;
    let pass = PASS;
    let (dx, dy) = if pass == 0 { (1usize, 0usize) } else { (0, 1) };
    if core::ptr::eq(curr, prev) {
        return same_record_decision::<PASS>(curr, x_p, y_p, ctx, strengths);
    }

    let prediction = curr.prediction;
    let block_y = (prediction.base_r as usize * MI_SIZE) >> plane_sub_y;
    let block_x = (prediction.base_c as usize * MI_SIZE) >> plane_sub_x;
    let skip = curr.skip;
    let tx_sz = usize::from(curr.tx);
    let prev_tx_sz = usize::from(prev.tx);
    let curr_tx_size = usize::try_from(if pass == 0 {
        TX_WIDTH[tx_sz]
    } else {
        TX_HEIGHT[tx_sz]
    })
    .unwrap_or(0);
    let prev_tx_size = usize::try_from(if pass == 0 {
        TX_WIDTH[prev_tx_sz]
    } else {
        TX_HEIGHT[prev_tx_sz]
    })
    .unwrap_or(0);
    let sub_pu_sizes = if allow_df_sub_pu {
        let curr_sub_pu_base = sub_pu_base(curr, x_p, y_p, plane_sub_x, plane_sub_y);
        let prev_sub_pu_base = sub_pu_base(
            prev,
            x_p.saturating_sub(dx),
            y_p.saturating_sub(dy),
            plane_sub_x,
            plane_sub_y,
        );
        (curr_sub_pu_base != prev_sub_pu_base).then(|| {
            (
                sub_pu_dimension(curr, pass, plane_sub_x, plane_sub_y),
                sub_pu_dimension(prev, pass, plane_sub_x, plane_sub_y),
            )
        })
    } else {
        None
    };
    let is_block_edge = (pass == 0 && x_p == block_x) || (pass == 1 && y_p == block_y);
    let is_tx_edge = (curr.r, curr.c) != (prev.r, prev.c);
    let (curr_filter_size, curr_sub_pu_edge) = if let Some((curr_sub_pu_size, _)) = sub_pu_sizes {
        sub_pu_filter_dimension(curr_tx_size, curr_sub_pu_size, is_tx_edge)
    } else {
        (curr_tx_size, false)
    };
    let prev_filter_size = if let Some((_, prev_sub_pu_size)) = sub_pu_sizes {
        sub_pu_filter_dimension(prev_tx_size, prev_sub_pu_size, is_tx_edge).0
    } else {
        prev_tx_size
    };
    let is_sub_pu_edge = curr_sub_pu_edge && !is_block_edge;

    let curr_strength = strengths.get(curr.qindex.into());
    let prev_strength = strengths.get(prev.qindex.into());
    let strong = |(q_thr, side): (i32, i32)| q_thr != 0 && side != 0;
    let apply_filter = (is_tx_edge || is_sub_pu_edge)
        && (strong(curr_strength) || strong(prev_strength))
        && (is_block_edge || !skip || is_sub_pu_edge);
    if !apply_filter {
        return None;
    }

    let (q_thr, side) = edge_strengths(curr_strength, prev_strength, is_sub_pu_edge && !is_tx_edge);
    Some(EdgeDecision {
        filter_size: curr_filter_size.min(prev_filter_size),
        q_thr,
        side,
        prev_lossless: prev.lossless,
        curr_lossless: curr.lossless,
    })
}

/// The § 7.17.2 `qThr` and `side` of an edge from its two records' own,
/// scaled down on an edge that is a sub-PU edge only.
fn edge_strengths(
    (curr_q, curr_side): (i32, i32),
    (prev_q, prev_side): (i32, i32),
    sub_pu_only: bool,
) -> (i32, i32) {
    let (q_thr, side) = combine_strengths(curr_q, prev_q, curr_side, prev_side);
    if sub_pu_only {
        (q_thr >> 3, side >> 3)
    } else {
        (q_thr, side)
    }
}

/// [`edge_decision`] for an edge whose two sides are the same record. Their
/// transform and prediction bases match, so the edge filters only where the
/// sub-PU base changes along the pass: on a multiple of the sub-PU size past
/// the prediction base, which is never the block edge.
#[expect(clippy::inline_always, reason = "measured deblock hot path")]
#[inline(always)]
fn same_record_decision<const PASS: usize>(
    record: &DeblockBlock,
    x_p: usize,
    y_p: usize,
    ctx: EdgeContext,
    strengths: &StrengthCache,
) -> Option<EdgeDecision> {
    let size = record.sub_pu_size.filter(|_| ctx.allow_df_sub_pu)?;
    let (at, sub) = if PASS == 0 {
        (x_p, ctx.plane_sub_x)
    } else {
        (y_p, ctx.plane_sub_y)
    };
    let sub_pu_size = on_sub_pu_edge::<PASS>(record, size, at, sub)?;
    let tx = usize::from(record.tx);
    let tx_size = usize::try_from(if PASS == 0 {
        TX_WIDTH[tx]
    } else {
        TX_HEIGHT[tx]
    })
    .unwrap_or(0);
    let (filter_size, sub_pu_edge) = sub_pu_filter_dimension(tx_size, sub_pu_size, false);
    let strength = strengths.get(record.qindex.into());
    if !sub_pu_edge || strength.0 == 0 || strength.1 == 0 {
        return None;
    }
    let (q_thr, side) = edge_strengths(strength, strength, true);
    Some(EdgeDecision {
        filter_size,
        q_thr,
        side,
        prev_lossless: record.lossless,
        curr_lossless: record.lossless,
    })
}

/// The plane sub-PU size of `record` along the pass when plane position `at`
/// lies on one of its sub-PU boundaries past the prediction base, the only
/// place an edge inside one record filters.
#[expect(clippy::inline_always, reason = "measured deblock hot path")]
#[inline(always)]
fn on_sub_pu_edge<const PASS: usize>(
    record: &DeblockBlock,
    size: DeblockSubPuSize,
    at: usize,
    sub: usize,
) -> Option<usize> {
    let (base, size) = if PASS == 0 {
        (record.prediction.base_c, size.width)
    } else {
        (record.prediction.base_r, size.height)
    };
    let base = (base as usize * MI_SIZE) >> sub;
    let sub_pu_size = (usize::from(size) >> sub).max(1);
    (at > base && round_down(at - base, sub_pu_size) == at - base).then_some(sub_pu_size)
}

fn coded_plane_dimensions<T: ReconSample>(
    workspace: &CurrentFrameWorkspace<T>,
    plane_id: PlaneId,
) -> Result<(usize, usize), DeblockError> {
    let plane = workspace
        .plane(plane_id)
        .map_err(|_| DeblockError::Workspace)?;
    let storage_size = plane.storage_size();
    Ok((storage_size.width(), storage_size.height()))
}

const GATHER_HALF: usize = 8;

const DF_DELTA_SCALE: i32 = 8;

fn deblock_level(qindex: u32, quant_delta: i32, df_delta_q: i32, bit_depth: BitDepth) -> u32 {
    let q_clamped = q_clamped(qindex, quant_delta, bit_depth);
    q_clamped.saturating_add_signed(df_delta_q.saturating_mul(DF_DELTA_SCALE))
}

fn q_clamped(qindex: u32, delta: i32, bit_depth: BitDepth) -> u32 {
    if qindex == 0 && delta <= 0 {
        return 0;
    }
    let adjusted = qindex.saturating_add_signed(delta);
    adjusted.clamp(1, max_quantizer_index(bit_depth))
}

fn adaptive_strength(lvl: u32, bit_depth: BitDepth) -> (i32, i32) {
    let q_ind = deblock_side_threshold_index(lvl, bit_depth);
    let side_threshold = SIDE_THRESHOLDS[q_ind];
    deblock_adaptive_filter_strength(lvl, side_threshold, bit_depth)
}

fn combine_strengths(curr_q: i32, prev_q: i32, curr_side: i32, prev_side: i32) -> (i32, i32) {
    let q_thr = if curr_q != 0 && prev_q != 0 {
        (curr_q + prev_q + 1) >> 1
    } else {
        curr_q.max(prev_q)
    };
    let side = if curr_side != 0 && prev_side != 0 {
        (curr_side + prev_side + 1) >> 1
    } else {
        curr_side.max(prev_side)
    };
    (q_thr, side)
}

fn plane_index_to_id(plane: usize) -> PlaneId {
    match plane {
        0 => PlaneId::Y,
        1 => PlaneId::U,
        _ => PlaneId::V,
    }
}

impl From<crate::filters::source::StripeCopyError> for DeblockError {
    fn from(error: crate::filters::source::StripeCopyError) -> Self {
        match error {
            crate::filters::source::StripeCopyError::Allocation(plane) => Self::Allocation {
                plane,
                context: "deblocked stripe window",
            },
            crate::filters::source::StripeCopyError::Geometry => Self::Workspace,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DeblockError {
    #[error("deblocking MI ({row}, {col}) is not covered by any decoded block")]
    UncoveredMi { row: usize, col: usize },
    #[cfg(test)]
    #[error("deblocking filter-choice primitive rejected its inputs")]
    FilterChoice,
    #[error("deblocking sample-filter primitive rejected its inputs")]
    SampleFilter,
    #[error("deblocking workspace sample access went out of bounds")]
    Workspace,
    #[error("deblocking {context} storage could not be reserved")]
    Allocation {
        plane: splot_recon::PlaneId,
        context: &'static str,
    },
}

#[cfg(test)]
#[path = "deblock_tests.rs"]
mod tests;

#[cfg(test)]
mod sub_pu_tests;

#[cfg(test)]
mod tip_tests;
