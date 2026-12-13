// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Rolling in-place loop-filter pipeline (deblock → CDEF → CCSO → LR → GDF).

use parking_lot::Mutex;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DecodedFrame, FramePlaneSamples, LoopRestorationSource,
    PlaneId, PlaneSize, ReconError, ReconSample,
};
use std::sync::Arc;

use crate::Result;
use crate::filters::cdef::{CdefLookup, PlaneStrip};
use crate::pipeline::frame_progress::{
    DirectPlaneTarget, DirectStripeLease, DirectStripeTarget, FrameProgress, FrontierRows,
};
use crate::pipeline::inflight::FrameSlotWriter;
use crate::tile::block_context::TxShape;

#[cfg(feature = "block-evidence")]
use crate::block_evidence::{BlockEvidenceState, DecodeStage};

const MI_SIZE: usize = 4;
const CDEF_STRIP_ROWS: usize = 8;
const CDEF_TAP_REACH: usize = 2;
const STRIPE_WINDOW_MARGIN: usize = 2;
const TILE_ROW_FRINGE_MARGIN: usize = 8;
mod rolling;
use rolling::{
    OverlapSpan, WorkerFilterScratch, overlap_strip, overlap_strip_mut, overlap_sub_strip_mut,
    read_deblocked_row, reserve_vec, roll_ring_plane, target_strip_mut, target_sub_strip_mut,
    with_worker_filter_scratch,
};
pub(crate) use rolling::{StripeCarry, StripeFringes};

pub struct WienerNsLrReconSink<T: ReconSample> {
    workspace: Option<CurrentFrameWorkspace<T>>,
    info: splot_recon::DecodedFrameInfo,
    plane_sizes: [Option<PlaneSize>; 3],
    bit_depth: BitDepth,
    #[cfg(feature = "block-evidence")]
    stage_capture: Option<Arc<BlockEvidenceState>>,
    cfl_ds_filter_index: u8,
    luma_width: usize,
    luma_height: usize,
    filter_records: super::FrameFilterRecords,
    cdef_grid: Option<crate::filters::cdef::CdefUnitGrid>,
    ccso_grid: Option<Arc<crate::filters::ccso::CcsoUnitGrid>>,
    gdf_grid: Option<crate::filters::gdf::GdfBlockGrid>,
    tx_skip_grid: Option<super::WienerNsLrTxSkipGrid>,
    gdf_reference: Option<crate::filters::gdf::GdfReferenceContext>,
    lossless_grid: Option<crate::filters::lossless::LosslessBlockGrid>,
}

pub(crate) struct OwnedFilterSetup<T: ReconSample> {
    core: Arc<FrameHeaderCore>,
    disable_loopfilters_across_tiles: bool,
    mi_rows: usize,
    mi_cols: usize,
    subsampling: (usize, usize),
    bit_depth: BitDepth,
    #[cfg(feature = "block-evidence")]
    stage_capture: Option<Arc<BlockEvidenceState>>,
    cfl_ds_filter_index: u8,
    luma_width: usize,
    luma_height: usize,
    pixel_format: splot_recon::PixelFormat,
    cdef_grid: Option<crate::filters::cdef::CdefUnitGrid>,
    cdef_skip_grid: Option<crate::filters::cdef::CdefSkipGrid>,
    cdef_strengths: Option<Vec<crate::filters::cdef::CdefFrameParams>>,
    ccso_grid: Option<Arc<crate::filters::ccso::CcsoUnitGrid>>,
    ccso_config: Option<crate::filters::ccso::CcsoFrameConfig>,
    gdf_grid: Option<crate::filters::gdf::GdfBlockGrid>,
    tx_skip_grid: Option<super::WienerNsLrTxSkipGrid>,
    gdf_reference: Option<crate::filters::gdf::GdfReferenceContext>,
    gdf_active: bool,
    window_reads: [bool; 3],
    cdef_units: [Option<splot_recon::CdefUnitFilters>; 8],
    lossless_grid: Option<crate::filters::lossless::LosslessBlockGrid>,
    plane_sizes: [Option<PlaneSize>; 3],
    max_sample_fits: bool,
    lr_source_blocks: Vec<crate::bitstream::tile_payload::WienerNsLrSourceBlock>,
    lr_plane_ends: [usize; 2],
    lr_max_block_height: usize,
    lr_unit_filters: Vec<crate::bitstream::tile_payload::WienerNsLrUnitFilter>,
    ranges: Vec<(usize, usize)>,
    filter_records: super::FrameFilterRecords,
    progress: Arc<FrameProgress<T>>,
    stripe_state: Mutex<Vec<StripeLifecycle>>,
    deblock_records: Mutex<Option<crate::filters::deblock::OwnedDeblockRecords>>,
    windows: Mutex<Vec<splot_recon::RetiredFramePlanes>>,
}

pub(crate) type OwnedFilterShell<T> = Arc<Option<OwnedFilterSetup<T>>>;
type ExternalDeblocked<'a, T> = [Option<PlaneStrip<'a, T>>; 3];
type LrBlockRanges = [core::ops::Range<usize>; 3];

struct StripePlan {
    blocks: LrBlockRanges,
    in_place: [bool; 3],
    skip: [bool; 3],
}

type FilledStripe<T> = (StripeFringes<T>, StripePlan);
type ClaimedStripe<'a, T> = (
    &'a (usize, usize),
    DirectStripeLease<T>,
    DirectStripeTarget<T>,
);
pub(crate) type FrozenFrame<T> = Result<(Option<DecodedFrame<T>>, super::FrameFilterRecords)>;

pub(crate) struct OwnedFilterJob<T: ReconSample> {
    setup: OwnedFilterShell<T>,
    stripe: usize,
    window: FilledStripe<T>,
}

pub(crate) struct OwnedFilterFinish<T: ReconSample> {
    setup: OwnedFilterShell<T>,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(crate) enum StripeLifecycle {
    #[default]
    Pending,
    Claimed,
    Submitted,
}

pub(crate) fn intra_edge_filter_strength(w: u32, h: u32, filter_type: u8, delta: i32) -> u8 {
    let d = delta.unsigned_abs();
    let blk_wh = w + h;
    if filter_type == 0 {
        match blk_wh {
            ..=8 => u8::from(d >= 56),
            9..=16 => u8::from(d >= 40),
            17..=24 => u8::from(d >= 8) + u8::from(d >= 16) + u8::from(d >= 32),
            25..=32 => 1 + u8::from(d >= 4) + u8::from(d >= 32),
            _ => 3,
        }
    } else {
        match blk_wh {
            ..=8 => u8::from(d >= 40) + u8::from(d >= 64),
            9..=16 => u8::from(d >= 20) + u8::from(d >= 48),
            17..=24 => {
                if d >= 4 {
                    3
                } else {
                    0
                }
            }
            _ => 3,
        }
    }
}

pub(crate) fn plane_storage_sizes<T: ReconSample>(
    workspace: &CurrentFrameWorkspace<T>,
) -> [Option<PlaneSize>; 3] {
    [PlaneId::Y, PlaneId::U, PlaneId::V].map(|plane| {
        workspace
            .plane(plane)
            .ok()
            .map(splot_recon::CurrentFramePlane::storage_size)
    })
}

impl<T: ReconSample> WienerNsLrReconSink<T> {
    pub(crate) fn for_final_filtering(
        workspace: CurrentFrameWorkspace<T>,
        luma_width: usize,
        luma_height: usize,
        bit_depth: BitDepth,
    ) -> Self {
        let info = workspace.info();
        let plane_sizes = plane_storage_sizes(&workspace);
        Self {
            workspace: Some(workspace),
            ..Self::for_deferred_filtering(info, plane_sizes, luma_width, luma_height, bit_depth)
        }
    }

    pub(crate) fn for_deferred_filtering(
        info: splot_recon::DecodedFrameInfo,
        plane_sizes: [Option<PlaneSize>; 3],
        luma_width: usize,
        luma_height: usize,
        bit_depth: BitDepth,
    ) -> Self {
        let (luma_width, luma_height) = plane_sizes[PlaneId::Y.index()]
            .map_or((luma_width, luma_height), |size| {
                (size.width(), size.height())
            });
        Self {
            workspace: None,
            info,
            plane_sizes,
            bit_depth,
            cfl_ds_filter_index: 0,
            luma_width,
            luma_height,
            filter_records: super::FrameFilterRecords::default(),
            #[cfg(feature = "block-evidence")]
            stage_capture: None,
            cdef_grid: None,
            ccso_grid: None,
            gdf_grid: None,
            tx_skip_grid: None,
            gdf_reference: None,
            lossless_grid: None,
        }
    }

    pub(crate) fn set_filter_records(&mut self, records: super::FrameFilterRecords) {
        self.filter_records = records;
    }
    pub(crate) fn take_workspace(&mut self) -> Option<CurrentFrameWorkspace<T>> {
        self.workspace.take()
    }
    pub(crate) const fn frame_info(&self) -> splot_recon::DecodedFrameInfo {
        self.info
    }
    #[cfg(feature = "block-evidence")]
    pub(crate) fn set_stage_capture(&mut self, capture: Option<Arc<BlockEvidenceState>>) {
        self.stage_capture = capture;
    }
    pub(crate) fn set_cdef_grid(&mut self, grid: Option<crate::filters::cdef::CdefUnitGrid>) {
        self.cdef_grid = grid;
    }
    pub(crate) fn set_ccso_grid(&mut self, grid: Option<Arc<crate::filters::ccso::CcsoUnitGrid>>) {
        self.ccso_grid = grid;
    }
    pub(crate) fn set_gdf_grid(&mut self, grid: Option<crate::filters::gdf::GdfBlockGrid>) {
        self.gdf_grid = grid;
    }
    pub(crate) const fn set_cfl_ds_filter_index(&mut self, index: u8) {
        self.cfl_ds_filter_index = index;
    }
    pub(crate) const fn set_gdf_reference_context(
        &mut self,
        context: Option<crate::filters::gdf::GdfReferenceContext>,
    ) {
        self.gdf_reference = context;
    }
    pub(crate) fn set_lossless_grid(
        &mut self,
        grid: Option<crate::filters::lossless::LosslessBlockGrid>,
    ) {
        self.lossless_grid = grid;
    }

    pub(crate) fn into_owned_filter_setup_published(
        self,
        core: Arc<FrameHeaderCore>,
        disable_loopfilters_across_tiles: bool,
        progress: Arc<FrameProgress<T>>,
    ) -> Result<OwnedFilterSetup<T>> {
        self.into_owned_filter_setup(core, disable_loopfilters_across_tiles, Some(progress))
    }

    pub(crate) fn into_owned_filter_setup(
        mut self,
        core: Arc<FrameHeaderCore>,
        disable_loopfilters_across_tiles: bool,
        progress: Option<Arc<FrameProgress<T>>>,
    ) -> Result<OwnedFilterSetup<T>> {
        let mi_rows = self.luma_height.div_ceil(MI_SIZE);
        let mi_cols = self.luma_width.div_ceil(MI_SIZE);
        let info = self.info;
        let pixel_format = info.pixel_format();
        let subsampling = (
            usize::from(pixel_format.subsampling_x()),
            usize::from(pixel_format.subsampling_y()),
        );
        if self.lossless_grid.is_none() {
            self.lossless_grid = lossless_grid(
                &core,
                (mi_rows, mi_cols),
                &self.filter_records.deblock_blocks,
                &self.filter_records.chroma_deblock_blocks,
                &mut self.filter_records.lossless_cells,
            )?;
        }
        let lr_source_blocks = core::mem::take(&mut self.filter_records.lr_source_blocks);
        #[cfg(test)]
        let bru_lr_pre_blocks = has_bru_lr_audit_sink().then(|| lr_source_blocks.clone());
        let lr_source_blocks = final_filters::filter_lr_source_blocks_for_bru(
            lr_source_blocks,
            self.filter_records.bru_modes.as_deref(),
            subsampling,
        )?;
        #[cfg(test)]
        if let Some(pre_bru_blocks) = bru_lr_pre_blocks {
            record_bru_lr_audit(
                &core,
                disable_loopfilters_across_tiles,
                mi_rows,
                mi_cols,
                self.filter_records.bru_modes.as_deref(),
                self.gdf_grid.as_ref(),
                pre_bru_blocks,
                &lr_source_blocks,
            );
        }
        let lr_unit_filters = core::mem::take(&mut self.filter_records.lr_unit_filters);
        let (lr_source_blocks, lr_plane_ends) =
            final_filters::lr_source_blocks_by_plane(lr_source_blocks);
        let lr_max_block_height = lr_source_blocks
            .iter()
            .map(|block| block.height)
            .max()
            .unwrap_or(0);
        if super::lr_uses_tx_skip(&core) && lr_plane_ends[0] > 0 {
            self.ensure_tx_skip_grid(mi_rows, mi_cols)?;
        }
        let cdef_skip_grid = self.cdef_skip_grid(&core, mi_rows, mi_cols)?;
        let cdef_strengths = crate::filters::cdef::cdef_frame_strengths(
            &core,
            &mut self.filter_records.cdef_strengths,
        )
        .map(|()| core::mem::take(&mut self.filter_records.cdef_strengths));
        let mut stripes = core::mem::take(&mut self.filter_records.stripes);
        let mut ranges = core::mem::take(&mut stripes.ranges);
        crate::filters::gdf::stripe_ranges_into(&core, self.luma_height, &mut ranges)?;
        let mut stripe_lifecycles = core::mem::take(&mut stripes.lifecycles);
        let ccso_config = self
            .ccso_grid
            .as_ref()
            .map(|grid| {
                crate::filters::ccso::prepare_ccso(&core, grid, self.bit_depth, subsampling)
            })
            .transpose()
            .map_err(|error| ccso_filter_error(&error))?;
        let gdf_active = crate::filters::gdf::is_active(
            &core,
            self.gdf_grid.as_ref(),
            self.bit_depth,
            self.gdf_reference,
        )?;
        let cdef_units = crate::filters::cdef::cdef_units(
            cdef_strengths.as_deref().unwrap_or_default(),
            u32::from(self.bit_depth.bits()) - 8,
            subsampling,
        );
        let progress = match (progress, self.workspace.take()) {
            (Some(progress), None) => progress,
            (None, Some(workspace)) => Arc::new(FrameProgress::from_workspace(workspace, None)?),
            _ => return Err(lr_pipeline_state_error()),
        };
        progress.begin(&ranges)?;
        let stripe_count = ranges.len();
        let plane_sizes = self.plane_sizes;

        let Self {
            workspace: _,
            info: _,
            plane_sizes: _,
            bit_depth,
            cfl_ds_filter_index,
            luma_width,
            luma_height,
            mut filter_records,
            #[cfg(feature = "block-evidence")]
            stage_capture,
            cdef_grid,
            ccso_grid,
            gdf_grid,
            tx_skip_grid,
            gdf_reference,
            lossless_grid,
        } = self;
        let windows = Mutex::new(core::mem::take(&mut filter_records.filter_windows));
        let mut setup = OwnedFilterSetup {
            core,
            disable_loopfilters_across_tiles,
            mi_rows,
            mi_cols,
            subsampling,
            bit_depth,
            cfl_ds_filter_index,
            luma_width,
            luma_height,
            pixel_format,
            #[cfg(feature = "block-evidence")]
            stage_capture,
            cdef_grid,
            cdef_skip_grid,
            cdef_strengths,
            ccso_grid,
            ccso_config,
            gdf_grid,
            tx_skip_grid,
            gdf_reference,
            gdf_active,
            window_reads: [true; 3],
            cdef_units,
            lossless_grid,
            plane_sizes,
            max_sample_fits: T::try_from_u16(bit_depth.max_sample()).is_ok(),
            lr_source_blocks,
            lr_plane_ends,
            lr_max_block_height,
            lr_unit_filters,
            ranges,
            filter_records,
            progress,
            stripe_state: Mutex::new({
                stripe_lifecycles.clear();
                stripe_lifecycles.resize(stripe_count, StripeLifecycle::Pending);
                stripe_lifecycles
            }),
            deblock_records: Mutex::new(None),
            windows,
        };
        setup.window_reads = setup.frame_window_reads();
        Ok(setup)
    }

    pub(crate) fn into_filtered_frame(
        self,
        backend: SimdBackend,
        core: Arc<FrameHeaderCore>,
        disable_loopfilters_across_tiles: bool,
        deblock_quant_deltas: crate::filters::deblock::DeblockQuantDeltas,
        writer: Option<FrameSlotWriter<T>>,
    ) -> FrozenFrame<T> {
        let progress = writer.as_ref().map(FrameSlotWriter::progress_handle);
        let setup =
            self.into_owned_filter_setup(core, disable_loopfilters_across_tiles, progress)?;
        let frontier = OwnedFilterFrontier::start(setup, deblock_quant_deltas, None)?;
        let (frame, _shell) = frontier.run_inline(backend)?.finish(writer);
        frame
    }

    fn ensure_tx_skip_grid(&mut self, mi_rows: usize, mi_cols: usize) -> Result<()> {
        if self.tx_skip_grid.is_some() {
            return Ok(());
        }
        let grid = super::derive_wienerns_lr_tx_skip_grid_reusing(
            mi_rows,
            mi_cols,
            &self.filter_records.tx_skip_records,
            core::mem::take(&mut self.filter_records.tx_skip_grid_values),
        )
        .map_err(|_| lr_pipeline_state_error())?;
        self.tx_skip_grid = Some(grid);
        Ok(())
    }
}

impl WienerNsLrReconSink<u16> {
    pub fn into_filtered_frame_u16(
        self,
        backend: SimdBackend,
        core: Arc<FrameHeaderCore>,
        disable_loopfilters_across_tiles: bool,
        deblock_quant_deltas: crate::filters::deblock::DeblockQuantDeltas,
    ) -> FrozenFrame<u16> {
        self.into_filtered_frame(
            backend,
            core,
            disable_loopfilters_across_tiles,
            deblock_quant_deltas,
            None,
        )
    }

    /// Runs loop restoration alone over a workspace holding post-CDEF/CCSO samples
    /// while reading § 7.20.2 rows past each stripe (and lossless samples) from `deblocked`.
    pub fn into_restored_frame(
        self,
        backend: SimdBackend,
        mut core: FrameHeaderCore,
        disable_loopfilters_across_tiles: bool,
        deblocked: &DecodedFrame<u16>,
    ) -> FrozenFrame<u16> {
        let (a, b) = (deblocked.info(), self.info);
        if a.bit_depth() != b.bit_depth()
            || a.pixel_format() != b.pixel_format()
            || a.coded_luma_size() != b.coded_luma_size()
            || a.storage_luma_size() != b.storage_luma_size()
        {
            return Err(lr_pipeline_state_error());
        }
        let mut external_deblocked = [None; 3];
        for (index, id) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
            match (deblocked.plane(id), self.plane_sizes[index]) {
                (Some(plane), Some(expected)) if plane.storage_size() == expected => {
                    let size = plane.storage_size();
                    external_deblocked[index] = Some(PlaneStrip {
                        samples: plane.samples(),
                        width: size.width(),
                        stride: plane.stride_samples(),
                        frame_height: size.height(),
                        origin_y: 0,
                        rows: size.height(),
                    });
                }
                (None, None) => {}
                _ => return Err(lr_pipeline_state_error()),
            }
        }
        if external_deblocked[0].is_none() {
            return Err(lr_pipeline_state_error());
        }
        core.deblocking_filter_params = None;
        core.cdef_params = None;
        core.ccso_params = None;
        core.gdf_params = None;
        let setup =
            self.into_owned_filter_setup(Arc::new(core), disable_loopfilters_across_tiles, None)?;
        let frontier = OwnedFilterFrontier::start(
            setup,
            crate::filters::deblock::DeblockQuantDeltas::default(),
            None,
        )?;
        let (frame, _shell) = frontier
            .run_inline_with(backend, Some(external_deblocked))?
            .finish(None);
        frame
    }
}

pub(crate) struct OwnedFilterFrontier<T: ReconSample> {
    setup: OwnedFilterShell<T>,
    rows: FrontierRows<T>,
    deblock: Option<crate::filters::deblock::FrameDeblock>,
    carry: StripeCarry<T>,
    next: usize,
}

impl<T: ReconSample> OwnedFilterFrontier<T> {
    pub(crate) fn start(
        mut setup: OwnedFilterSetup<T>,
        deblock_quant_deltas: crate::filters::deblock::DeblockQuantDeltas,
        shell: Option<OwnedFilterShell<T>>,
    ) -> Result<Self> {
        let mut rows = setup
            .progress
            .frontier_rows()
            .ok_or_else(lr_pipeline_state_error)?;
        #[cfg(feature = "block-evidence")]
        if let Some(capture) = &setup.stage_capture
            && let Some((plane, region)) = capture.stage_region()
        {
            let _ = rows.with_plane_rows_mut(
                plane,
                region.y(),
                region.y() + region.height(),
                |samples, stride, _, _, origin| {
                    capture.record_stage(
                        DecodeStage::Reconstruction,
                        plane,
                        region,
                        true,
                        |x, y| {
                            samples
                                .get((y - origin) * stride + x)
                                .map(|value| i32::from(value.to_u16()))
                        },
                    );
                },
            );
        }
        let deblock = match setup.core.deblocking_filter_params {
            Some(filter) if filter.apply_deblocking_filter == [false; 4] => None,
            Some(filter) => crate::filters::deblock::FrameDeblock::prepare_owned(
                setup.detach_deblock_records(),
                setup.mi_rows,
                setup.mi_cols,
                filter,
                setup.core.tile_info.clone(),
                setup.disable_loopfilters_across_tiles,
                deblock_quant_deltas,
                setup.subsampling,
            ),
            None => None,
        };
        if deblock.is_none() && !rows.publish_final_rows(setup.luma_height) {
            return Err(lr_pipeline_state_error());
        }
        let carry = setup
            .take_spare_planes()
            .map(StripeCarry::from_samples)
            .unwrap_or_default();
        let setup = if let Some(mut shell) = shell
            && let Some(slot) = Arc::get_mut(&mut shell)
        {
            *slot = Some(setup);
            shell
        } else {
            Arc::new(Some(setup))
        };
        Ok(Self {
            setup,
            rows,
            deblock,
            carry,
            next: 0,
        })
    }

    pub(crate) fn stripes(&self) -> usize {
        self.setup
            .as_ref()
            .as_ref()
            .map_or(0, |setup| setup.ranges.len())
    }

    fn deblock_next_stripe(&mut self, backend: SimdBackend) -> Result<Option<usize>> {
        let setup = self
            .setup
            .as_ref()
            .as_ref()
            .ok_or_else(lr_pipeline_state_error)?;
        let Some(range) = setup.ranges.get(self.next) else {
            return Ok(None);
        };
        advance_deblock_for_stripe(
            backend,
            self.deblock.as_mut(),
            &mut self.rows,
            range,
            setup.window_margin(),
            setup.subsampling.1,
            setup.bit_depth,
        )?;
        let stripe = self.next;
        self.next += 1;
        Ok(Some(stripe))
    }

    pub(crate) fn advance(&mut self, backend: SimdBackend) -> Result<Option<OwnedFilterJob<T>>> {
        let Some(stripe) = self.deblock_next_stripe(backend)? else {
            return Ok(None);
        };
        let job =
            OwnedFilterSetup::window_job(&self.setup, stripe, &mut self.rows, &mut self.carry)?
                .ok_or_else(lr_pipeline_state_error)?;
        Ok(Some(job))
    }

    pub(crate) fn run_inline(self, backend: SimdBackend) -> Result<OwnedFilterFinish<T>> {
        self.run_inline_with(backend, None)
    }

    fn run_inline_with(
        mut self,
        backend: SimdBackend,
        external_deblocked: Option<ExternalDeblocked<'_, T>>,
    ) -> Result<OwnedFilterFinish<T>> {
        let mut fringes = self
            .setup
            .as_ref()
            .as_ref()
            .and_then(OwnedFilterSetup::take_spare_planes)
            .map(StripeFringes::from_samples)
            .unwrap_or_default();
        while let Some(stripe) = self.deblock_next_stripe(backend)? {
            let setup = self
                .setup
                .as_ref()
                .as_ref()
                .ok_or_else(lr_pipeline_state_error)?;
            let range = setup
                .ready_stripe(stripe, self.rows.final_luma_rows())?
                .ok_or_else(lr_pipeline_state_error)?;
            let plan = setup.stripe_plan(range);
            fringes.capture(
                &mut self.rows,
                &mut self.carry,
                range,
                setup.window_margin(),
                setup.window_reads,
                plan.skip,
            )?;
            setup.run_stripe(backend, stripe, &fringes, plan, external_deblocked)?;
        }
        if let Some(setup) = self.setup.as_ref().as_ref() {
            setup.give_fringes(fringes);
        }
        self.finish()
    }

    pub(crate) fn finish(self) -> Result<OwnedFilterFinish<T>> {
        let Self {
            setup,
            rows,
            deblock,
            carry,
            next: _,
        } = self;
        let owner = setup
            .as_ref()
            .as_ref()
            .ok_or_else(lr_pipeline_state_error)?;
        owner.give_spare_planes(carry.into_samples());
        if let Some(deblock) = deblock {
            owner.restore_deblock_records(deblock.finish())?;
        }
        drop(rows);
        Ok(OwnedFilterSetup::owned_finish(setup))
    }
}

impl<T: ReconSample> OwnedFilterSetup<T> {
    pub(crate) fn detach_deblock_records(
        &mut self,
    ) -> crate::filters::deblock::OwnedDeblockRecords {
        crate::filters::deblock::OwnedDeblockRecords::take_from(&mut self.filter_records, false)
    }

    fn chain(&self) -> StripeChain<'_> {
        StripeChain {
            bit_depth: self.bit_depth,
            cfl_ds_filter_index: self.cfl_ds_filter_index,
            luma_width: self.luma_width,
            luma_height: self.luma_height,
            pixel_format: self.pixel_format,
            gdf_grid: self.gdf_grid.as_ref(),
            tx_skip_grid: self.tx_skip_grid.as_ref(),
            gdf_reference: self.gdf_reference,
            lossless_grid: self.lossless_grid.as_ref(),
        }
    }

    pub(crate) fn stripe_ranges(&self) -> &[(usize, usize)] {
        &self.ranges
    }

    fn one_tile_row(&self) -> bool {
        self.core
            .tile_info
            .as_ref()
            .is_none_or(|tile| tile.mi_row_starts.len() <= 2)
    }

    fn tile_row_fringes(&self, (start, end): (usize, usize)) -> [bool; 2] {
        let Some(tile) = self.core.tile_info.as_ref() else {
            return [false; 2];
        };
        if self.disable_loopfilters_across_tiles || tile.mi_row_starts.len() <= 2 {
            return [false; 2];
        }
        let starts = &tile.mi_row_starts[1..tile.mi_row_starts.len() - 1];
        [start, end].map(|y| {
            y.is_multiple_of(MI_SIZE) && starts.binary_search(&((y / MI_SIZE) as u32)).is_ok()
        })
    }

    fn window_margin(&self) -> usize {
        STRIPE_WINDOW_MARGIN + usize::from(!self.one_tile_row()) * TILE_ROW_FRINGE_MARGIN
    }

    fn frame_window_reads(&self) -> [bool; 3] {
        if !self.one_tile_row() || (self.cdef_strengths.is_some() && self.cdef_grid.is_some()) {
            return [true; 3];
        }
        let [y_end, u_end] = self.lr_plane_ends;
        let lr = [
            y_end > 0,
            u_end > y_end,
            self.lr_source_blocks.len() > u_end,
        ];
        let luma = lr.contains(&true)
            || (self.ccso_grid.is_some() && self.ccso_config.is_some())
            || self.gdf_active;
        [luma, lr[1], lr[2]]
    }

    fn lr_block_ranges(&self, (start, end): (usize, usize)) -> LrBlockRanges {
        let [u, v] = self.lr_plane_ends;
        let planes = [0..u, u..v, v..self.lr_source_blocks.len()];
        core::array::from_fn(|plane| {
            let shift = if plane == 0 { 0 } else { self.subsampling.1 };
            let start_y = start >> shift;
            let range = &planes[plane];
            let blocks = &self.lr_source_blocks[range.clone()];
            let earliest_overlapping_y =
                start_y.saturating_sub(self.lr_max_block_height.saturating_sub(1));
            let first = blocks.partition_point(|block| block.y < earliest_overlapping_y);
            let near = final_filters::lr_blocks_near_rows(
                &blocks[first..],
                start_y,
                end.div_ceil(1 << shift),
            );
            let base = range.start + first;
            base + near.start..base + near.end
        })
    }

    fn ready_stripe(&self, stripe: usize, final_rows: usize) -> Result<Option<(usize, usize)>> {
        let (start, end) = self
            .ranges
            .get(stripe)
            .copied()
            .ok_or_else(lr_pipeline_state_error)?;
        let needed = end
            .checked_add(self.window_margin() << self.subsampling.1)
            .ok_or_else(lr_pipeline_state_error)?
            .min(self.luma_height);
        Ok((final_rows.min(self.luma_height) >= needed).then_some((start, end)))
    }

    fn spare_windows(&self) -> &Mutex<Vec<splot_recon::RetiredFramePlanes>> {
        self.filter_records
            .buffers
            .as_deref()
            .map_or(&self.windows, |buffers| &buffers.filter_windows)
    }

    fn take_spare_planes(&self) -> Option<FramePlaneSamples<T>> {
        self.spare_windows()
            .lock()
            .pop()
            .map(|mut spent| T::reclaim_planes(&mut spent))
    }

    fn give_spare_planes(&self, samples: FramePlaneSamples<T>) {
        let mut windows = self.spare_windows().lock();
        if windows.try_reserve(1).is_ok() {
            windows.push(T::retire_planes(samples));
        }
    }

    fn give_fringes(&self, fringes: StripeFringes<T>) {
        self.give_spare_planes(fringes.into_samples());
    }

    fn stripe_in_place(&self, (start, end): (usize, usize), active_lr: [bool; 3]) -> [bool; 3] {
        let ccso = self.ccso_grid.as_ref().and(self.ccso_config.as_ref());
        let unfiltered = |plane: PlaneId| {
            !active_lr[plane.index()] && !ccso.is_some_and(|config| config.filters_plane(plane))
        };
        if !unfiltered(PlaneId::U) || !unfiltered(PlaneId::V) {
            return [false; 3];
        }
        let [luma, chroma] = crate::filters::cdef::cdef_stripe_identity(
            self.cdef_strengths.as_deref(),
            self.cdef_grid.as_ref(),
            self.cdef_skip_grid.as_ref(),
            (self.mi_rows, self.mi_cols),
            (start, end),
        );
        let luma = luma && !self.gdf_active && unfiltered(PlaneId::Y);
        [chroma && luma, chroma, luma && !chroma]
    }

    fn stripe_plan(&self, range: (usize, usize)) -> StripePlan {
        let blocks = self.lr_block_ranges(range);
        let active_lr = blocks.each_ref().map(|rows| !rows.is_empty());
        let in_place = self.stripe_in_place(range, active_lr);
        let [all, chroma, luma] = in_place;
        StripePlan {
            blocks,
            in_place,
            skip: [all || luma, chroma, chroma],
        }
    }

    fn fill_window(
        &self,
        stripe: usize,
        frame: &mut FrontierRows<T>,
        carry: &mut StripeCarry<T>,
    ) -> Result<FilledStripe<T>> {
        let range = self
            .ready_stripe(stripe, frame.final_luma_rows())?
            .ok_or_else(lr_pipeline_state_error)?;
        let plan = self.stripe_plan(range);
        let mut fringes = self
            .take_spare_planes()
            .map(StripeFringes::from_samples)
            .unwrap_or_default();
        if let Err(error) = fringes.capture(
            frame,
            carry,
            range,
            self.window_margin(),
            self.window_reads,
            plan.skip,
        ) {
            self.give_fringes(fringes);
            return Err(error);
        }
        Ok((fringes, plan))
    }

    fn claim_direct_stripe(&self, stripe: usize) -> Result<ClaimedStripe<'_, T>> {
        let range = self.claim(stripe)?;
        let mut direct = self
            .progress
            .direct_stripe(stripe)
            .ok_or_else(lr_pipeline_state_error)?;
        let target = direct.take_target().ok_or_else(lr_pipeline_state_error)?;
        Ok((range, direct, target))
    }

    fn claim(&self, stripe: usize) -> Result<&(usize, usize)> {
        let range = self
            .ranges
            .get(stripe)
            .ok_or_else(lr_pipeline_state_error)?;
        let mut state = self.stripe_state.lock();
        let lifecycle = state.get_mut(stripe).ok_or_else(lr_pipeline_state_error)?;
        if *lifecycle != StripeLifecycle::Pending {
            return Err(lr_pipeline_state_error());
        }
        *lifecycle = StripeLifecycle::Claimed;
        Ok(range)
    }

    fn submit_stripe(
        &self,
        stripe: usize,
        target: DirectStripeTarget<T>,
        direct: DirectStripeLease<T>,
    ) -> Result<()> {
        drop(target);
        {
            let mut state = self.stripe_state.lock();
            let lifecycle = state.get_mut(stripe).ok_or_else(lr_pipeline_state_error)?;
            if *lifecycle != StripeLifecycle::Claimed {
                return Err(lr_pipeline_state_error());
            }
            *lifecycle = StripeLifecycle::Submitted;
        }
        direct
            .submit()
            .then_some(())
            .ok_or_else(lr_pipeline_state_error)
    }

    #[cfg(feature = "block-evidence")]
    fn capture_active(&self) -> bool {
        self.stage_capture
            .as_ref()
            .and_then(|capture| capture.stage_region())
            .is_some()
    }

    fn tile_starts(&self) -> Option<(&[u32], &[u32])> {
        if !self.disable_loopfilters_across_tiles {
            return None;
        }
        self.core
            .tile_info
            .as_ref()
            .map(|tile| (tile.mi_row_starts.as_ref(), tile.mi_col_starts.as_ref()))
    }

    fn cdef_lookup(&self) -> Option<CdefLookup<'_>> {
        let (strengths, grid) = (self.cdef_strengths.as_deref()?, self.cdef_grid.as_ref()?);
        let tile_starts = self.tile_starts();
        Some(CdefLookup {
            strengths,
            grid,
            tile_row_starts: tile_starts.map(|(rows, _)| rows),
            tile_col_starts: tile_starts.map(|(_, cols)| cols),
            skip_grid: self.cdef_skip_grid.as_ref(),
            lossless_grid: self.lossless_grid.as_ref(),
            mi_rows: self.mi_rows,
            mi_cols: self.mi_cols,
            sub_x: self.subsampling.0,
            sub_y: self.subsampling.1,
            coeff_shift: u32::from(self.bit_depth.bits()) - 8,
            units: &self.cdef_units,
        })
    }

    fn validate_target(&self, target: &DirectStripeTarget<T>) -> Result<()> {
        if !self.max_sample_fits {
            return Err(lr_pipeline_state_error());
        }
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            match (self.plane_sizes[plane.index()], target.get(plane)) {
                (Some(size), Some(dest)) => {
                    let end_y = dest.end_y().ok_or_else(lr_pipeline_state_error)?;
                    if !dest.holds_deblocked()
                        || dest.width() != size.width()
                        || dest.frame_height() != size.height()
                        || dest.origin_y() > end_y
                        || end_y > size.height()
                    {
                        return Err(lr_pipeline_state_error());
                    }
                }
                (None, None) => {}
                _ => return Err(lr_pipeline_state_error()),
            }
        }
        Ok(())
    }

    fn run_window(
        &self,
        backend: SimdBackend,
        stripe: usize,
        (fringes, plan): FilledStripe<T>,
    ) -> Result<()> {
        let result = self.run_stripe(backend, stripe, &fringes, plan, None);
        self.give_fringes(fringes);
        result
    }

    fn run_stripe(
        &self,
        backend: SimdBackend,
        stripe: usize,
        fringes: &StripeFringes<T>,
        plan: StripePlan,
        external_deblocked: Option<ExternalDeblocked<'_, T>>,
    ) -> Result<()> {
        let (&(start, end), direct, mut target) = self.claim_direct_stripe(stripe)?;
        self.validate_target(&target)?;
        let [all_in_place, chroma_in_place, luma_in_place] = plan.in_place;
        #[cfg(feature = "block-evidence")]
        if self.capture_active() {
            self.capture_target(DecodeStage::Deblock, (start, end), &target, |plane| {
                self.core.deblocking_filter_params.is_some_and(|params| {
                    let switches = params.apply_deblocking_filter;
                    match plane {
                        PlaneId::Y => switches[0] || switches[1],
                        PlaneId::U => switches[2],
                        PlaneId::V => switches[3],
                    }
                })
            });
            if all_in_place {
                for stage in [
                    DecodeStage::Cdef,
                    DecodeStage::Ccso,
                    DecodeStage::Restoration,
                    DecodeStage::Gdf,
                ] {
                    self.capture_target(stage, (start, end), &target, |_| false);
                }
            }
        }
        if all_in_place {
            return self.submit_stripe(stripe, target, direct);
        }
        if !start.is_multiple_of(CDEF_STRIP_ROWS) || start >= end {
            return Err(lr_pipeline_state_error());
        }
        let plane_blocks = plan.blocks.map(|range| &self.lr_source_blocks[range]);
        let active_lr = plane_blocks.map(|runs| !runs.is_empty());
        let any_lr = active_lr.contains(&true);
        let lookup = self.cdef_lookup();
        let ccso = self.ccso_grid.as_deref().zip(self.ccso_config.as_ref());
        let chain = self.chain();

        with_worker_filter_scratch(|scratch| -> Result<()> {
            let overlap_spans = if self.gdf_active || any_lr {
                self.compute_overlap_bands(
                    backend,
                    (start, end),
                    active_lr[1] || active_lr[2],
                    &target,
                    fringes,
                    external_deblocked,
                    lookup.as_ref(),
                    ccso,
                    scratch,
                )?
            } else {
                [[OverlapSpan::default(); 2]; 3]
            };

            if lookup.is_some() || ccso.is_some() {
                self.run_rolling_cdef_ccso(
                    backend,
                    (start, end),
                    [luma_in_place, chroma_in_place],
                    &mut target,
                    fringes,
                    external_deblocked,
                    lookup.as_ref(),
                    ccso,
                    scratch,
                )?;
            } else {
                #[cfg(feature = "block-evidence")]
                if self.capture_active() {
                    self.capture_target(DecodeStage::Cdef, (start, end), &target, |_| false);
                    self.capture_target(DecodeStage::Ccso, (start, end), &target, |_| false);
                }
            }

            if any_lr {
                for (p, plane_id) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
                    if !active_lr[p] {
                        continue;
                    }
                    let Some(dest) = target.get(plane_id) else {
                        return Err(lr_pipeline_state_error());
                    };
                    let rows = dest
                        .end_y()
                        .and_then(|e| e.checked_sub(dest.origin_y()))
                        .ok_or_else(lr_pipeline_state_error)?;
                    let width = dest.width();
                    let buf = scratch.post_ccso[p].get::<T>();
                    reserve_vec(buf, rows * width, plane_id, "post-CCSO LR source")?;
                    for r in 0..rows {
                        let row = dest
                            .row(dest.origin_y() + r)
                            .ok_or_else(lr_pipeline_state_error)?;
                        buf[r * width..(r + 1) * width].copy_from_slice(row);
                    }
                }
                let [ov_y, ov_u, ov_v] = &mut scratch.overlap;
                let ([ov_y0, ov_y1], [ov_u0, ov_u1], [ov_v0, ov_v1]) = (ov_y, ov_u, ov_v);
                let [pc_y, pc_u, pc_v] = &mut scratch.post_ccso;
                let ov_strips: [[Option<PlaneStrip<'_, T>>; 2]; 3] = [
                    [
                        overlap_strip(&overlap_spans[0][0], ov_y0),
                        overlap_strip(&overlap_spans[0][1], ov_y1),
                    ],
                    [
                        overlap_strip(&overlap_spans[1][0], ov_u0),
                        overlap_strip(&overlap_spans[1][1], ov_u1),
                    ],
                    [
                        overlap_strip(&overlap_spans[2][0], ov_v0),
                        overlap_strip(&overlap_spans[2][1], ov_v1),
                    ],
                ];
                let pc_slices: [&[T]; 3] = [pc_y.get::<T>(), pc_u.get::<T>(), pc_v.get::<T>()];
                let [t_y, t_u, t_v] = target.planes_mut();
                let (y_cdef_strip, dst_y) = if active_lr[0] {
                    let y_dest = t_y.as_mut().ok_or_else(lr_pipeline_state_error)?;
                    let y_end = y_dest.end_y().ok_or_else(lr_pipeline_state_error)?;
                    let strip = PlaneStrip {
                        samples: pc_slices[0],
                        width: y_dest.width(),
                        stride: y_dest.width(),
                        frame_height: y_dest.frame_height(),
                        origin_y: y_dest.origin_y(),
                        rows: y_end - y_dest.origin_y(),
                    };
                    (strip, Some(target_strip_mut(y_dest)?))
                } else {
                    let y_dest = t_y.as_ref().ok_or_else(lr_pipeline_state_error)?;
                    let y_end = y_dest.end_y().ok_or_else(lr_pipeline_state_error)?;
                    let strip = PlaneStrip {
                        samples: y_dest.samples(),
                        width: y_dest.width(),
                        stride: y_dest.stride(),
                        frame_height: y_dest.frame_height(),
                        origin_y: y_dest.origin_y(),
                        rows: y_end - y_dest.origin_y(),
                    };
                    (strip, None)
                };
                let make_chroma_src =
                    |p: usize,
                     plane_id: PlaneId,
                     dest: &Option<DirectPlaneTarget<T>>|
                     -> Result<Option<final_filters::LrPlaneSources<'_, T>>> {
                        if !active_lr[p] {
                            return Ok(None);
                        }
                        let dest = dest.as_ref().ok_or_else(lr_pipeline_state_error)?;
                        let end_y = dest.end_y().ok_or_else(lr_pipeline_state_error)?;
                        Ok(Some(final_filters::LrPlaneSources {
                            plane_id,
                            cdef: PlaneStrip {
                                samples: pc_slices[p],
                                width: dest.width(),
                                stride: dest.width(),
                                frame_height: dest.frame_height(),
                                origin_y: dest.origin_y(),
                                rows: end_y - dest.origin_y(),
                            },
                            external_deblocked: external_deblocked.and_then(|ext| ext[p]),
                            fringes,
                            overlap: ov_strips[p],
                        }))
                    };
                let src_y = final_filters::LrPlaneSources {
                    plane_id: PlaneId::Y,
                    cdef: y_cdef_strip,
                    external_deblocked: external_deblocked.and_then(|ext| ext[0]),
                    fringes,
                    overlap: ov_strips[0],
                };
                let src_u = make_chroma_src(1, PlaneId::U, t_u)?;
                let src_v = make_chroma_src(2, PlaneId::V, t_v)?;
                let dst_u = if active_lr[1] {
                    t_u.as_mut().map(target_strip_mut).transpose()?
                } else {
                    None
                };
                let dst_v = if active_lr[2] {
                    t_v.as_mut().map(target_strip_mut).transpose()?
                } else {
                    None
                };
                chain.apply_lr_stripe_in_place(
                    backend,
                    &self.core,
                    &[Some(src_y), src_u, src_v],
                    [dst_y, dst_u, dst_v],
                    plane_blocks,
                    active_lr,
                    &self.lr_unit_filters,
                )?;
            }
            #[cfg(feature = "block-evidence")]
            if self.capture_active() {
                self.capture_target(DecodeStage::Restoration, (start, end), &target, |plane| {
                    active_lr[plane.index()]
                });
            }

            if self.gdf_active {
                let y_dest = target
                    .get_mut(PlaneId::Y)
                    .ok_or_else(lr_pipeline_state_error)?;
                let (width, frame_height, y0, stride) = (
                    y_dest.width(),
                    y_dest.frame_height(),
                    y_dest.origin_y(),
                    y_dest.stride(),
                );
                let end_y = y_dest.end_y().ok_or_else(lr_pipeline_state_error)?;
                let height = end_y.checked_sub(y0).ok_or_else(lr_pipeline_state_error)?;
                let separate_cdef = active_lr[0].then(|| {
                    let cdef_y: &[T] = scratch.post_ccso[0].get::<T>();
                    (cdef_y, width)
                });
                let [ov0_buf, ov1_buf] = &mut scratch.overlap[0];
                let ov0 = overlap_strip::<T>(&overlap_spans[0][0], ov0_buf);
                let ov1 = overlap_strip::<T>(&overlap_spans[0][1], ov1_buf);
                let ext_y = external_deblocked.and_then(|ext| ext[0]);
                crate::filters::gdf::apply_stripe_in_place(
                    backend,
                    &self.core,
                    (width, frame_height, y0, height, stride),
                    separate_cdef,
                    y_dest.samples_mut(),
                    (chain.gdf_grid, chain.lossless_grid),
                    self.bit_depth,
                    self.disable_loopfilters_across_tiles,
                    chain.gdf_reference,
                    self.filter_records.bru_modes.as_deref(),
                    |src, row_y| match src {
                        LoopRestorationSource::CurrFrame => ext_y
                            .and_then(|e| e.row(row_y))
                            .or_else(|| fringes.row(PlaneId::Y, row_y)),
                        LoopRestorationSource::CdefFrame => ov0
                            .and_then(|b| b.row(row_y))
                            .or_else(|| ov1.and_then(|b| b.row(row_y))),
                    },
                )?;
            }
            #[cfg(feature = "block-evidence")]
            if self.capture_active() {
                self.capture_target(DecodeStage::Gdf, (start, end), &target, |plane| {
                    self.gdf_active && plane == PlaneId::Y
                });
            }
            Ok(())
        })?;
        self.submit_stripe(stripe, target, direct)
    }

    #[expect(clippy::too_many_arguments)]
    fn compute_overlap_bands(
        &self,
        backend: SimdBackend,
        (start, end): (usize, usize),
        need_chroma: bool,
        target: &DirectStripeTarget<T>,
        fringes: &StripeFringes<T>,
        external_deblocked: Option<ExternalDeblocked<'_, T>>,
        lookup: Option<&CdefLookup<'_>>,
        ccso: Option<(
            &crate::filters::ccso::CcsoUnitGrid,
            &crate::filters::ccso::CcsoFrameConfig,
        )>,
        scratch: &mut WorkerFilterScratch,
    ) -> Result<[[OverlapSpan; 2]; 3]> {
        let mut spans = [[OverlapSpan::default(); 2]; 3];
        let [above, below] = self.tile_row_fringes((start, end));
        if !above && !below {
            return Ok(spans);
        }
        let need_plane = [true, need_chroma, need_chroma];
        let frame_height = self.ranges.last().map_or(0, |&(_, last_end)| last_end);
        let back_start = start.saturating_sub(crate::filters::gdf::GDF_READ_RADIUS)
            / CDEF_STRIP_ROWS
            * CDEF_STRIP_ROWS;
        let forward_start = end / CDEF_STRIP_ROWS * CDEF_STRIP_ROWS;
        let forward_end = end
            .saturating_add(crate::filters::gdf::GDF_READ_RADIUS)
            .next_multiple_of(CDEF_STRIP_ROWS)
            .min(frame_height);
        let bands = [
            (above && back_start < start).then_some((back_start, start)),
            (below && forward_end > end && forward_start < forward_end)
                .then_some((forward_start, forward_end)),
        ];
        for (slot, band) in bands.into_iter().enumerate() {
            let Some((band_start, band_end)) = band else {
                continue;
            };
            for (p, plane_id) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
                if !need_plane[p] {
                    continue;
                }
                let Some(dest) = target.get(plane_id) else {
                    continue;
                };
                let shift = usize::from(plane_id != PlaneId::Y) * self.subsampling.1;
                let p_start = band_start >> shift;
                let p_end = band_end.div_ceil(1 << shift);
                let rows = p_end - p_start;
                let width = dest.width();
                let buf = scratch.overlap[p][slot].get::<T>();
                reserve_vec(buf, rows * width, plane_id, "CDEF overlap band")?;
                for r in 0..rows {
                    let y = p_start + r;
                    let src = read_deblocked_row(
                        plane_id,
                        y,
                        target,
                        fringes,
                        external_deblocked.and_then(|e| e[p]),
                    )
                    .ok_or_else(lr_pipeline_state_error)?;
                    buf[r * width..(r + 1) * width].copy_from_slice(src);
                }
                spans[p][slot] = OverlapSpan {
                    width,
                    frame_height: dest.frame_height(),
                    origin_y: p_start,
                    rows,
                };
            }
            if lookup.is_none() && ccso.is_none() {
                continue;
            }
            let mut ring_bounds = [(0usize, 0usize); 3];
            for strip_y in (band_start..band_end).step_by(CDEF_STRIP_ROWS) {
                let strip_end = (strip_y + CDEF_STRIP_ROWS).min(band_end);
                let mut ring_meta = [(0usize, 0usize, 0usize, 0usize); 3];
                for (p, plane_id) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
                    if !need_plane[p] {
                        continue;
                    }
                    let Some(dest) = target.get(plane_id) else {
                        continue;
                    };
                    let shift = usize::from(plane_id != PlaneId::Y) * self.subsampling.1;
                    let p_strip_start = strip_y >> shift;
                    let p_strip_end = strip_end.div_ceil(1 << shift);
                    let (win_start, win_end) = fringes.window_bounds(
                        plane_id,
                        dest.origin_y(),
                        dest.end_y().ok_or_else(lr_pipeline_state_error)?,
                    );
                    let want_start = p_strip_start.saturating_sub(CDEF_TAP_REACH).max(win_start);
                    let want_end = (p_strip_end + CDEF_TAP_REACH).min(win_end);
                    roll_ring_plane(
                        scratch.ring[p].get::<T>(),
                        &mut ring_bounds[p],
                        (want_start, want_end),
                        dest.width(),
                        plane_id,
                        |y| {
                            read_deblocked_row(
                                plane_id,
                                y,
                                target,
                                fringes,
                                external_deblocked.and_then(|e| e[p]),
                            )
                        },
                    )?;
                    ring_meta[p] = (
                        dest.width(),
                        dest.frame_height(),
                        want_start,
                        want_end - want_start,
                    );
                }
                let [ry, ru, rv] = &mut scratch.ring;
                let src_y = PlaneStrip {
                    samples: ry.get::<T>(),
                    width: ring_meta[0].0,
                    stride: ring_meta[0].0,
                    frame_height: ring_meta[0].1,
                    origin_y: ring_meta[0].2,
                    rows: ring_meta[0].3,
                };
                let src_u = (spans[1][slot].rows > 0).then(|| PlaneStrip {
                    samples: ru.get::<T>(),
                    width: ring_meta[1].0,
                    stride: ring_meta[1].0,
                    frame_height: ring_meta[1].1,
                    origin_y: ring_meta[1].2,
                    rows: ring_meta[1].3,
                });
                let src_v = (spans[2][slot].rows > 0).then(|| PlaneStrip {
                    samples: rv.get::<T>(),
                    width: ring_meta[2].0,
                    stride: ring_meta[2].0,
                    frame_height: ring_meta[2].1,
                    origin_y: ring_meta[2].2,
                    rows: ring_meta[2].3,
                });
                let [oy, ou, ov] = &mut scratch.overlap;
                if let Some(lookup) = lookup {
                    let dst_y = overlap_strip_mut::<T>(spans[0][slot], &mut oy[slot]);
                    let dst_u = overlap_strip_mut::<T>(spans[1][slot], &mut ou[slot]);
                    let dst_v = overlap_strip_mut::<T>(spans[2][slot], &mut ov[slot]);
                    crate::filters::cdef::cdef_filter_strip(
                        backend,
                        lookup,
                        strip_y / MI_SIZE,
                        (src_y, src_u, src_v),
                        (dst_y, dst_u, dst_v),
                        &mut scratch.cdef,
                    )
                    .map_err(|error| match error {
                        crate::filters::cdef::CdefError::Allocation(plane) => Some(plane),
                        _ => None,
                    })
                    .map_err(|plane| filter_error(plane, "CDEF overlap strip"))?;
                }
                if let Some((grid, config)) = ccso {
                    let dst = [
                        overlap_sub_strip_mut::<T>(
                            spans[0][slot],
                            &mut oy[slot],
                            strip_y,
                            strip_end,
                            0,
                        ),
                        overlap_sub_strip_mut::<T>(
                            spans[1][slot],
                            &mut ou[slot],
                            strip_y,
                            strip_end,
                            self.subsampling.1,
                        ),
                        overlap_sub_strip_mut::<T>(
                            spans[2][slot],
                            &mut ov[slot],
                            strip_y,
                            strip_end,
                            self.subsampling.1,
                        ),
                    ];
                    crate::filters::ccso::ccso_filter_strip(
                        backend,
                        dst,
                        src_y,
                        grid,
                        config,
                        self.lossless_grid.as_ref(),
                        self.tile_starts(),
                        self.filter_records.bru_modes.as_deref(),
                        scratch.lossless_saved.get::<T>(),
                    )
                    .map_err(|error| ccso_filter_error(&error))?;
                }
            }
        }
        Ok(spans)
    }

    #[expect(clippy::too_many_arguments)]
    fn run_rolling_cdef_ccso(
        &self,
        backend: SimdBackend,
        (start, end): (usize, usize),
        [luma_in_place, chroma_in_place]: [bool; 2],
        target: &mut DirectStripeTarget<T>,
        fringes: &StripeFringes<T>,
        external_deblocked: Option<ExternalDeblocked<'_, T>>,
        lookup: Option<&CdefLookup<'_>>,
        ccso: Option<(
            &crate::filters::ccso::CcsoUnitGrid,
            &crate::filters::ccso::CcsoFrameConfig,
        )>,
        scratch: &mut WorkerFilterScratch,
    ) -> Result<()> {
        let has_chroma = target.get(PlaneId::U).is_some() && target.get(PlaneId::V).is_some();
        let need_ring = [
            lookup.is_some() || ccso.is_some(),
            lookup.is_some() && !chroma_in_place && has_chroma,
            lookup.is_some() && !chroma_in_place && has_chroma,
        ];
        #[cfg(feature = "block-evidence")]
        let cdef_identity = if self.capture_active() {
            crate::filters::cdef::cdef_stripe_identity(
                self.cdef_strengths.as_deref(),
                self.cdef_grid.as_ref(),
                self.cdef_skip_grid.as_ref(),
                (self.mi_rows, self.mi_cols),
                (start, end),
            )
        } else {
            [true; 2]
        };
        let mut ring_bounds = [(0usize, 0usize); 3];
        for strip_y in (start..end).step_by(CDEF_STRIP_ROWS) {
            let strip_end = (strip_y + CDEF_STRIP_ROWS).min(end);
            let mut ring_meta = [(0usize, 0usize, 0usize, 0usize); 3];
            for (p, plane_id) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
                if !need_ring[p] {
                    continue;
                }
                let dest = target.get(plane_id).ok_or_else(lr_pipeline_state_error)?;
                let shift = usize::from(plane_id != PlaneId::Y) * self.subsampling.1;
                let p_strip_start = strip_y >> shift;
                let p_strip_end = strip_end.div_ceil(1 << shift);
                let p_end = dest.end_y().ok_or_else(lr_pipeline_state_error)?;
                let (win_start, win_end) = fringes.window_bounds(plane_id, dest.origin_y(), p_end);
                let want_start = p_strip_start.saturating_sub(CDEF_TAP_REACH).max(win_start);
                let want_end = (p_strip_end + CDEF_TAP_REACH).min(win_end);
                roll_ring_plane(
                    scratch.ring[p].get::<T>(),
                    &mut ring_bounds[p],
                    (want_start, want_end),
                    dest.width(),
                    plane_id,
                    |y| {
                        read_deblocked_row(
                            plane_id,
                            y,
                            target,
                            fringes,
                            external_deblocked.and_then(|e| e[p]),
                        )
                    },
                )?;
                ring_meta[p] = (
                    dest.width(),
                    dest.frame_height(),
                    want_start,
                    want_end - want_start,
                );
            }
            let [ry, ru, rv] = &mut scratch.ring;
            let src_y = PlaneStrip {
                samples: ry.get::<T>(),
                width: ring_meta[0].0,
                stride: ring_meta[0].0,
                frame_height: ring_meta[0].1,
                origin_y: ring_meta[0].2,
                rows: ring_meta[0].3,
            };
            let src_u = need_ring[1].then(|| PlaneStrip {
                samples: ru.get::<T>(),
                width: ring_meta[1].0,
                stride: ring_meta[1].0,
                frame_height: ring_meta[1].1,
                origin_y: ring_meta[1].2,
                rows: ring_meta[1].3,
            });
            let src_v = need_ring[2].then(|| PlaneStrip {
                samples: rv.get::<T>(),
                width: ring_meta[2].0,
                stride: ring_meta[2].0,
                frame_height: ring_meta[2].1,
                origin_y: ring_meta[2].2,
                rows: ring_meta[2].3,
            });
            if let Some(lookup) = lookup {
                let [t_y, t_u, t_v] = target.planes_mut();
                let dst_y = if luma_in_place {
                    None
                } else {
                    t_y.as_mut()
                        .map(|d| target_sub_strip_mut(d, strip_y, strip_end))
                        .transpose()?
                };
                let (dst_u, dst_v) = if chroma_in_place || !has_chroma {
                    (None, None)
                } else {
                    let c0 = strip_y >> self.subsampling.1;
                    let c1 = strip_end.div_ceil(1 << self.subsampling.1);
                    (
                        t_u.as_mut()
                            .map(|d| target_sub_strip_mut(d, c0, c1))
                            .transpose()?,
                        t_v.as_mut()
                            .map(|d| target_sub_strip_mut(d, c0, c1))
                            .transpose()?,
                    )
                };
                crate::filters::cdef::cdef_filter_strip(
                    backend,
                    lookup,
                    strip_y / MI_SIZE,
                    (src_y, src_u, src_v),
                    (dst_y, dst_u, dst_v),
                    &mut scratch.cdef,
                )
                .map_err(|error| match error {
                    crate::filters::cdef::CdefError::Allocation(plane) => Some(plane),
                    _ => None,
                })
                .map_err(|plane| filter_error(plane, "CDEF stripe output"))?;
            }
            #[cfg(feature = "block-evidence")]
            if self.capture_active() {
                self.capture_target(DecodeStage::Cdef, (strip_y, strip_end), target, |plane| {
                    lookup.is_some() && !cdef_identity[usize::from(plane != PlaneId::Y)]
                });
            }
            if let Some((grid, config)) = ccso {
                let [t_y, t_u, t_v] = target.planes_mut();
                let c0 = strip_y >> self.subsampling.1;
                let c1 = strip_end.div_ceil(1 << self.subsampling.1);
                let dst = [
                    if luma_in_place {
                        None
                    } else {
                        t_y.as_mut()
                            .map(|d| target_sub_strip_mut(d, strip_y, strip_end))
                            .transpose()?
                    },
                    if chroma_in_place {
                        None
                    } else {
                        t_u.as_mut()
                            .map(|d| target_sub_strip_mut(d, c0, c1))
                            .transpose()?
                    },
                    if chroma_in_place {
                        None
                    } else {
                        t_v.as_mut()
                            .map(|d| target_sub_strip_mut(d, c0, c1))
                            .transpose()?
                    },
                ];
                crate::filters::ccso::ccso_filter_strip(
                    backend,
                    dst,
                    src_y,
                    grid,
                    config,
                    self.lossless_grid.as_ref(),
                    self.tile_starts(),
                    self.filter_records.bru_modes.as_deref(),
                    scratch.lossless_saved.get::<T>(),
                )
                .map_err(|error| ccso_filter_error(&error))?;
            }
            #[cfg(feature = "block-evidence")]
            if self.capture_active() {
                self.capture_target(DecodeStage::Ccso, (strip_y, strip_end), target, |plane| {
                    ccso.is_some_and(|(_, config)| config.filters_plane(plane))
                });
            }
        }
        Ok(())
    }

    #[cfg(feature = "block-evidence")]
    fn capture_target(
        &self,
        stage: DecodeStage,
        range: (usize, usize),
        target: &DirectStripeTarget<T>,
        applied: impl FnOnce(PlaneId) -> bool,
    ) {
        let Some(capture) = &self.stage_capture else {
            return;
        };
        let Some((id, _)) = capture.stage_region() else {
            return;
        };
        let Some(plane) = target.get(id) else {
            return;
        };
        let scale = 1
            << (if id == PlaneId::Y {
                0
            } else {
                self.subsampling.1
            });
        let top = range.0 / scale;
        let bottom = range.1.div_ceil(scale);
        if let Ok(rect) = splot_recon::PlaneRect::new(0, top, plane.width(), bottom - top) {
            capture.record_stage(stage, id, rect, applied(id), |x, y| {
                plane.row(y)?.get(x).map(|value| i32::from(value.to_u16()))
            });
        }
    }

    pub(crate) fn restore_deblock_records(
        &self,
        records: crate::filters::deblock::OwnedDeblockRecords,
    ) -> Result<()> {
        crate::support::decode_buffers::restore_slot(
            &self.deblock_records,
            records,
            lr_pipeline_state_error,
        )
    }

    pub(crate) fn finish(mut self, writer: Option<FrameSlotWriter<T>>) -> FrozenFrame<T> {
        let complete = self
            .stripe_state
            .get_mut()
            .iter()
            .all(|lifecycle| *lifecycle == StripeLifecycle::Submitted);
        if !complete {
            return Err(lr_pipeline_state_error());
        }
        self.filter_records.lr_source_blocks = self.lr_source_blocks;
        self.filter_records.lr_unit_filters = self.lr_unit_filters;
        self.filter_records.stripes.ranges = core::mem::take(&mut self.ranges);
        self.filter_records.stripes.lifecycles = core::mem::take(self.stripe_state.get_mut());
        self.filter_records.filter_windows = core::mem::take(self.windows.get_mut());
        let has_restored_deblock = self.deblock_records.get_mut().is_some();
        if has_restored_deblock
            && (!self.filter_records.deblock_blocks.is_empty()
                || !self.filter_records.chroma_deblock_blocks.is_empty())
        {
            return Err(lr_pipeline_state_error());
        }
        if let Some(records) = self.deblock_records.into_inner() {
            self.filter_records.deblock_grids = records.grids;
            self.filter_records.deblock_blocks = records.blocks;
            self.filter_records.chroma_deblock_blocks = records.chroma;
            self.filter_records.has_deblock_sub_pu = records.has_sub_pu;
        }
        if let Some(grid) = self.cdef_grid.take() {
            self.filter_records.cdef_grid_values = grid.into_values();
        }
        if let Some(grid) = self.gdf_grid.take() {
            self.filter_records.gdf_grid_values = grid.into_values();
        }
        if let Some(strengths) = self.cdef_strengths.take() {
            self.filter_records.cdef_strengths = strengths;
        }
        if let Some(grid) = self.tx_skip_grid.take() {
            self.filter_records.tx_skip_grid_values = grid.into_values();
        }
        if let Some(grid) = self.cdef_skip_grid.take() {
            self.filter_records.cdef_skip_grid_values = grid.into_values();
        }
        if let Some(grid) = self.lossless_grid.take() {
            self.filter_records.lossless_cells = grid.into_cells();
        }
        let frame = match writer {
            Some(writer) => self.progress.freeze_workspace(writer).map(|()| None),
            None => Arc::get_mut(&mut self.progress)
                .ok_or_else(lr_pipeline_state_error)?
                .freeze()
                .map(Some),
        }?;
        Ok((frame, self.filter_records))
    }

    pub(crate) fn window_job(
        setup: &OwnedFilterShell<T>,
        stripe: usize,
        frame: &mut FrontierRows<T>,
        carry: &mut StripeCarry<T>,
    ) -> Result<Option<OwnedFilterJob<T>>> {
        let owner = setup
            .as_ref()
            .as_ref()
            .ok_or_else(lr_pipeline_state_error)?;
        if owner
            .ready_stripe(stripe, frame.final_luma_rows())?
            .is_none()
        {
            return Ok(None);
        }
        Ok(Some(OwnedFilterJob {
            setup: Arc::clone(setup),
            stripe,
            window: owner.fill_window(stripe, frame, carry)?,
        }))
    }

    pub(crate) fn owned_finish(setup: OwnedFilterShell<T>) -> OwnedFilterFinish<T> {
        OwnedFilterFinish { setup }
    }
}

impl<T: ReconSample> OwnedFilterJob<T> {
    pub(crate) const fn stripe(&self) -> usize {
        self.stripe
    }

    pub(crate) fn run(self, backend: SimdBackend) -> Result<()> {
        self.setup
            .as_ref()
            .as_ref()
            .ok_or_else(lr_pipeline_state_error)?
            .run_window(backend, self.stripe, self.window)
    }
}

impl<T: ReconSample> OwnedFilterFinish<T> {
    pub(crate) fn finish(
        self,
        writer: Option<FrameSlotWriter<T>>,
    ) -> (FrozenFrame<T>, OwnedFilterShell<T>) {
        let mut setup = self.setup;
        let result = Arc::get_mut(&mut setup)
            .ok_or_else(lr_pipeline_state_error)
            .and_then(|setup| setup.take().ok_or_else(lr_pipeline_state_error))
            .and_then(|setup| setup.finish(writer));
        (result, setup)
    }
}

fn lossless_grid(
    core: &FrameHeaderCore,
    (mi_rows, mi_cols): (usize, usize),
    blocks: &[crate::filters::deblock::DeblockBlock],
    chroma: &crate::filters::deblock::ChromaDeblockRecords,
    cells: &mut [Vec<bool>; 2],
) -> Result<Option<crate::filters::lossless::LosslessBlockGrid>> {
    if !core
        .lossless_info
        .as_ref()
        .is_some_and(|lossless| lossless.has_lossless_segment)
    {
        return Ok(None);
    }
    crate::filters::lossless::LosslessBlockGrid::from_deblock_blocks_reusing(
        (mi_rows, mi_cols),
        blocks,
        chroma,
        core::mem::take(cells),
    )
    .map(Some)
    .map_err(|error| match error {
        crate::filters::lossless::LosslessGridError::Allocation(plane) => {
            ReconError::WorkspaceAllocationFailed {
                plane,
                context: "lossless block grid",
            }
            .into()
        }
        crate::filters::lossless::LosslessGridError::Geometry => lr_pipeline_state_error(),
    })
}

fn advance_deblock_for_stripe<T: ReconSample>(
    backend: SimdBackend,
    sections: Option<&mut crate::filters::deblock::FrameDeblock>,
    source: &mut FrontierRows<T>,
    range: &(usize, usize),
    margin: usize,
    subsampling_y: usize,
    bit_depth: BitDepth,
) -> Result<()> {
    let needed = range.1 + (margin << subsampling_y);
    if let Some(sections) = sections {
        let reach = crate::filters::deblock::DEBLOCK_PASS_1_REACH << subsampling_y;
        sections
            .advance_source(
                backend,
                source,
                needed.saturating_add(reach).div_ceil(MI_SIZE),
                bit_depth,
            )
            .map_err(|_| lr_pipeline_state_error())?;
        if sections.final_luma_rows(subsampling_y) < needed.min(sections.luma_rows()) {
            return Err(lr_pipeline_state_error());
        }
    }
    Ok(())
}

pub(crate) fn deblock_prepare_error(
    error: &crate::filters::deblock::DeblockError,
) -> crate::error::DecodeError {
    match error {
        crate::filters::deblock::DeblockError::Allocation { plane, context } => {
            ReconError::WorkspaceAllocationFailed {
                plane: *plane,
                context,
            }
            .into()
        }
        _ => lr_pipeline_state_error(),
    }
}

fn filter_error(plane: Option<PlaneId>, context: &'static str) -> crate::error::DecodeError {
    plane.map_or_else(lr_pipeline_state_error, |plane| {
        ReconError::WorkspaceAllocationFailed { plane, context }.into()
    })
}

fn ccso_filter_error(error: &crate::filters::ccso::CcsoError) -> crate::error::DecodeError {
    let plane = match error {
        crate::filters::ccso::CcsoError::Allocation(plane) => Some(*plane),
        _ => None,
    };
    filter_error(plane, "CCSO lookup table")
}

pub fn lr_pipeline_state_error() -> crate::error::DecodeError {
    crate::error::DecodeHeaderStateError::InvalidLoopRestorationFilterState.into()
}

pub(crate) struct StripeChain<'a> {
    pub(crate) bit_depth: BitDepth,
    pub(crate) cfl_ds_filter_index: u8,
    pub(crate) luma_width: usize,
    pub(crate) luma_height: usize,
    pub(crate) pixel_format: splot_recon::PixelFormat,
    pub(crate) gdf_grid: Option<&'a crate::filters::gdf::GdfBlockGrid>,
    pub(crate) tx_skip_grid: Option<&'a super::WienerNsLrTxSkipGrid>,
    pub(crate) gdf_reference: Option<crate::filters::gdf::GdfReferenceContext>,
    pub(crate) lossless_grid: Option<&'a crate::filters::lossless::LosslessBlockGrid>,
}

pub(crate) fn chroma_transform_deblock_block(
    x: usize,
    y: usize,
    chroma_tx: usize,
    shape: Option<TxShape>,
    (sub_x, sub_y): (u32, u32),
    qindex: u16,
    lossless: bool,
) -> Option<crate::filters::deblock::DeblockBlock> {
    let shape = shape.or_else(|| TxShape::from_tx_size(chroma_tx))?;
    let (scale_x, scale_y) = (1usize.checked_shl(sub_x)?, 1usize.checked_shl(sub_y)?);
    let r = (y / MI_SIZE).saturating_mul(scale_y);
    let c = (x / MI_SIZE).saturating_mul(scale_x);
    Some(crate::filters::deblock::DeblockBlock {
        r: r as u16,
        c: c as u16,
        n4w: shape.width4().saturating_mul(scale_x) as u8,
        n4h: shape.height4().saturating_mul(scale_y) as u8,
        tx: chroma_tx as u8,
        skip: false,
        lossless,
        qindex,
        prediction: crate::filters::deblock::DeblockPredictionUnit::new(r, c, chroma_tx),
        sub_pu_size: None,
    })
}

mod final_filters;
pub use final_filters::clipped_lr_source_block;

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct BruLrFrameAudit {
    pub(crate) use_bru: bool,
    pub(crate) bru_inactive: bool,
    pub(crate) disable_loopfilters_across_tiles: bool,
    pub(crate) lr_uses_lr: bool,
    pub(crate) plane_restoration_types: [splot_core::headers::frame::FrameRestorationType; 3],
    pub(crate) gdf_frame_enable: bool,
    pub(crate) gdf_per_block: bool,
    pub(crate) gdf_enabled_units: usize,
    pub(crate) gdf_total_units: usize,
    pub(crate) allow_intrabc: bool,
    pub(crate) allow_local_intrabc: bool,
    pub(crate) allow_global_intrabc: bool,
    pub(crate) intrabc_block_count: usize,
    pub(crate) superblock_modes: Vec<(usize, usize, Option<u8>)>,
    pub(crate) pre_bru_blocks: Vec<crate::bitstream::tile_payload::WienerNsLrSourceBlock>,
    pub(crate) post_bru_blocks: Vec<crate::bitstream::tile_payload::WienerNsLrSourceBlock>,
}

#[cfg(test)]
std::thread_local! {
    static BRU_LR_AUDIT_SINK: core::cell::RefCell<Option<Vec<BruLrFrameAudit>>> =
        const { core::cell::RefCell::new(None) };
    static BRU_INTRABC_BLOCKS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn record_bru_intrabc_block() {
    if has_bru_lr_audit_sink() {
        BRU_INTRABC_BLOCKS.with(|count| count.set(count.get() + 1));
    }
}

#[cfg(test)]
fn has_bru_lr_audit_sink() -> bool {
    BRU_LR_AUDIT_SINK.with(|sink| sink.borrow().is_some())
}

#[cfg(test)]
#[expect(clippy::too_many_arguments)]
fn record_bru_lr_audit(
    core: &FrameHeaderCore,
    disable_loopfilters_across_tiles: bool,
    mi_rows: usize,
    mi_cols: usize,
    bru_modes: Option<&crate::filters::bru::BruModeMap>,
    gdf_grid: Option<&crate::filters::gdf::GdfBlockGrid>,
    pre_bru_blocks: Vec<crate::bitstream::tile_payload::WienerNsLrSourceBlock>,
    post_bru_blocks: &[crate::bitstream::tile_payload::WienerNsLrSourceBlock],
) {
    use splot_core::headers::frame::FrameRestorationType;

    let mut superblock_modes = Vec::new();
    if let Some(modes) = bru_modes {
        let sb_h4 = (modes.sb_samples() / MI_SIZE).max(1);
        for mi_row in (0..mi_rows).step_by(sb_h4) {
            for mi_col in (0..mi_cols).step_by(sb_h4) {
                superblock_modes.push((mi_row, mi_col, modes.mode(mi_row, mi_col)));
            }
        }
    }
    let plane_restoration_types =
        core.lr_params
            .as_ref()
            .map_or([FrameRestorationType::None; 3], |lr| {
                core::array::from_fn(|plane| {
                    lr.planes
                        .get(plane)
                        .map_or(FrameRestorationType::None, |cfg| cfg.restoration_type)
                })
            });
    let gdf_frame_enable = core
        .gdf_params
        .as_ref()
        .is_some_and(|gdf| gdf.gdf_frame_enable);
    let gdf_per_block = core
        .gdf_params
        .as_ref()
        .is_some_and(|gdf| gdf.gdf_frame_enable && gdf.gdf_per_block == Some(true));
    let (gdf_enabled_units, gdf_total_units) = gdf_grid.map_or(
        (0, 0),
        crate::filters::gdf::GdfBlockGrid::enabled_unit_counts,
    );
    let intrabc_block_count = BRU_INTRABC_BLOCKS.with(|count| count.replace(0));
    let allow_intrabc = super::intrabc_records::frame_allows_intrabc(core);
    let allow_local_intrabc = super::intrabc_records::frame_allows_local_intrabc(core);
    let allow_global_intrabc = core.frame_is_intra != Some(false)
        && core.intrabc.and_then(|params| params.allow_global_intrabc) == Some(true);
    let record = BruLrFrameAudit {
        use_bru: core.inter.as_ref().and_then(|inter| inter.use_bru) == Some(true),
        bru_inactive: core.inter.as_ref().and_then(|inter| inter.bru_inactive) == Some(true),
        disable_loopfilters_across_tiles,
        lr_uses_lr: core.lr_params.as_ref().is_some_and(|lr| lr.uses_lr),
        plane_restoration_types,
        gdf_frame_enable,
        gdf_per_block,
        gdf_enabled_units,
        gdf_total_units,
        allow_intrabc,
        allow_local_intrabc,
        allow_global_intrabc,
        intrabc_block_count,
        superblock_modes,
        pre_bru_blocks,
        post_bru_blocks: post_bru_blocks.to_vec(),
    };
    BRU_LR_AUDIT_SINK.with(|sink| {
        if let Some(records) = sink.borrow_mut().as_mut() {
            records.push(record);
        }
    });
}

#[cfg(test)]
pub(crate) fn with_bru_lr_audit<R>(f: impl FnOnce() -> R) -> (R, Vec<BruLrFrameAudit>) {
    struct ResetGuard(Option<Vec<BruLrFrameAudit>>, usize);
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            BRU_LR_AUDIT_SINK.with(|sink| {
                *sink.borrow_mut() = self.0.take();
            });
            BRU_INTRABC_BLOCKS.with(|count| count.set(self.1));
        }
    }
    let previous = BRU_LR_AUDIT_SINK.with(|sink| sink.borrow_mut().replace(Vec::new()));
    let prev_intrabc = BRU_INTRABC_BLOCKS.with(|count| count.replace(0));
    let _guard = ResetGuard(previous, prev_intrabc);
    let result = f();
    let captured = BRU_LR_AUDIT_SINK.with(|sink| sink.borrow_mut().take().unwrap_or_default());
    (result, captured)
}
