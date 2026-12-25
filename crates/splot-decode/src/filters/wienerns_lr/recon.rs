// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Rolling in-place loop-filter pipeline (deblock → CDEF → CCSO → LR → GDF).

use parking_lot::Mutex;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::simd::SimdBackend;
use splot_parallel::WorkerPool;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DecodedFrame, FramePlaneSamples, LoopRestorationSource,
    PlaneId, PlaneSize, ReconError, ReconSample,
};
use std::sync::Arc;

use crate::Result;
use crate::filters::{
    ccso::{CcsoError, CcsoFrameConfig, CcsoUnitGrid, ccso_filter_strip, prepare_ccso},
    cdef::{CdefFrameParams, CdefLookup, CdefSkipGrid, CdefUnitGrid, PlaneStrip, PlaneStripMut},
    deblock::{
        DEBLOCK_PASS_1_REACH, DeblockBlock, DeblockError, DeblockPredictionUnit,
        DeblockQuantDeltas, FrameDeblock, OwnedDeblockRecords,
    },
    gdf::{GDF_READ_RADIUS, GdfBlockGrid, GdfReferenceContext},
    lossless::LosslessBlockGrid,
};
use crate::pipeline::frame_progress::{
    DirectPlaneTarget, DirectStripeLease, DirectStripeTarget, FrameProgress, FrontierRows,
};
use crate::pipeline::inflight::FrameSlotWriter;
use crate::tile::block_context::TxShape;

#[cfg(feature = "block-evidence")]
use crate::block_evidence::{BlockEvidenceState, CcsoEvidence, DecodeStage};

const MI_SIZE: usize = 4;
const CDEF_STRIP_ROWS: usize = 8;
const CDEF_TAP_REACH: usize = 2;
const STRIPE_WINDOW_MARGIN: usize = 2;
const TILE_ROW_FRINGE_MARGIN: usize = 8;
const LR_EDGE_PAD: usize = 8;
const _: () = assert!(LR_EDGE_PAD <= splot_recon::PLANE_BORDER);
mod rolling;
mod streaming;
use rolling::{
    StripMeta, WorkerFilterScratch, copy_target_rows, stage_deblocked_rows, target_strip,
    target_strip_mut, with_worker_filter_scratch,
};
pub(crate) use rolling::{StripeCarry, StripeFringes};
pub(crate) use streaming::{StreamingFilterState, StripeFilterSnapshot};

pub(crate) type OwnedFilterShell<T> = Arc<Option<OwnedFilterSetup<T>>>;
type ExternalDeblocked<'a, T> = [Option<PlaneStrip<'a, T>>; 3];
type LrPreparedPlane<'a, T> = (
    Option<final_filters::LrPlaneSources<'a, T>>,
    Option<PlaneStripMut<'a, T>>,
);
type LrBlockRanges = [core::ops::Range<usize>; 3];
type FilledStripe<T> = (StripeFringes<T>, Option<StripePlan>);
type ClaimedStripe<'a, T> = (
    &'a (usize, usize),
    DirectStripeLease<T>,
    DirectStripeTarget<T>,
);
pub(crate) type FrozenFrame<T> = Result<(Option<DecodedFrame<T>>, super::FrameFilterRecords)>;

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(crate) enum StripeLifecycle {
    #[default]
    Pending,
    Claimed,
    Submitted,
}

gen_structs! {
    struct FilterSinkFields {
        info: splot_recon::DecodedFrameInfo, plane_sizes: [Option<PlaneSize>; 3], bit_depth: BitDepth, #[cfg(feature = "block-evidence")] stage_capture: Option<Arc<BlockEvidenceState>>,
        cfl_ds_filter_index: u8, luma_width: usize, luma_height: usize, filter_records: super::FrameFilterRecords, cdef_grid: Option<CdefUnitGrid>, ccso_grid: Option<Arc<CcsoUnitGrid>>,
        gdf_grid: Option<GdfBlockGrid>, tx_skip_grid: Option<super::WienerNsLrTxSkipGrid>, gdf_reference: Option<GdfReferenceContext>,
    }
    pub struct WienerNsLrReconSink[T: ReconSample] { workspace: Option<CurrentFrameWorkspace<T>>, fields: FilterSinkFields }
    pub(crate) struct FilterSetupCore {
        pub(super) core: Arc<FrameHeaderCore>, disable_loopfilters_across_tiles: bool, pub(super) mi_rows: usize, mi_cols: usize, pub(super) subsampling: (usize, usize),
        pub(super) bit_depth: BitDepth, #[cfg(feature = "block-evidence")] stage_capture: Option<Arc<BlockEvidenceState>>, pub(super) cfl_ds_filter_index: u8, pub(super) luma_width: usize, pub(super) luma_height: usize,
        cdef_grid: Option<CdefUnitGrid>, cdef_skip_grid: Option<CdefSkipGrid>, cdef_strengths: Option<Vec<CdefFrameParams>>, ccso_grid: Option<Arc<CcsoUnitGrid>>, ccso_config: Option<CcsoFrameConfig>,
        gdf_grid: Option<GdfBlockGrid>, pub(super) tx_skip_grid: Option<super::WienerNsLrTxSkipGrid>, gdf_reference: Option<GdfReferenceContext>, gdf_active: bool, window_reads: [bool; 3],
        cdef_units: Box<[Option<splot_recon::CdefUnitFilters>; 8]>, pub(super) lossless_grid: Option<LosslessBlockGrid>, plane_sizes: [Option<PlaneSize>; 3], max_sample_fits: bool,
        lr_source_blocks: Vec<crate::bitstream::tile_payload::WienerNsLrSourceBlock>, lr_plane_ends: [usize; 2], lr_max_block_height: usize, pub(super) lr_unit_filters: Vec<crate::bitstream::tile_payload::WienerNsLrUnitFilter>,
        ranges: Vec<(usize, usize)>, filter_records: super::FrameFilterRecords, stripe_state: Mutex<Vec<StripeLifecycle>>, deblock_records: Mutex<Option<OwnedDeblockRecords>>, windows: Mutex<Vec<splot_recon::RetiredFramePlanes>>,
        stream: Option<Arc<StreamingFilterState>>,
    }
    #[derive(Clone, Copy)]
    pub(super) struct ResolvedGrids['a] {
        pub(super) cdef_grid: Option<&'a CdefUnitGrid>, pub(super) cdef_skip_grid: Option<&'a CdefSkipGrid>,
        pub(super) ccso_grid: Option<&'a CcsoUnitGrid>, pub(super) gdf_grid: Option<&'a GdfBlockGrid>,
        pub(super) tx_skip_grid: Option<&'a super::WienerNsLrTxSkipGrid>, pub(super) lossless_grid: Option<&'a LosslessBlockGrid>,
        pub(super) lr_source_blocks: &'a [crate::bitstream::tile_payload::WienerNsLrSourceBlock],
        pub(super) lr_plane_ends: [usize; 2], pub(super) lr_max_block_height: usize,
        pub(super) lr_unit_filters: &'a [crate::bitstream::tile_payload::WienerNsLrUnitFilter],
    }
    pub(crate) struct OwnedFilterSetup[T: ReconSample] { setup: FilterSetupCore, progress: Arc<FrameProgress<T>> }
    struct StripePlan { tile_edges: [bool; 2], blocks: LrBlockRanges, cdef_id: [bool; 2], in_place: [bool; 3], skip: [bool; 3] }
    pub(crate) struct OwnedFilterJob[T: ReconSample] { setup: OwnedFilterShell<T>, stripe: usize, window: FilledStripe<T> }
    pub(crate) struct OwnedFilterFinish[T: ReconSample] { pub(crate) setup: OwnedFilterShell<T> }
    pub(crate) struct OwnedFilterFrontier[T: ReconSample] {
        setup: OwnedFilterShell<T>, rows: FrontierRows<T>, deblock: Option<FrameDeblock>, carry: StripeCarry<T>, next: usize,
    }
}

impl<T: ReconSample> core::ops::Deref for OwnedFilterSetup<T> {
    type Target = FilterSetupCore;
    fn deref(&self) -> &Self::Target {
        &self.setup
    }
}
impl<T: ReconSample> core::ops::DerefMut for OwnedFilterSetup<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.setup
    }
}

impl FilterSinkFields {
    def_fns! {
        fn build_core(mut self, core: Arc<FrameHeaderCore>, disable_loopfilters_across_tiles: bool, max_sample_fits: bool, stream: Option<Arc<StreamingFilterState>>) -> Result<FilterSetupCore> => {
            let ((mi_rows, mi_cols), fmt) = ((self.luma_height.div_ceil(MI_SIZE), self.luma_width.div_ceil(MI_SIZE)), self.info.pixel_format());
            let subsampling = (usize::from(fmt.subsampling_x()), usize::from(fmt.subsampling_y()));
            let cdef_strengths = crate::filters::cdef::cdef_frame_strengths(&core, &mut self.filter_records.cdef_strengths).map(|()| core::mem::take(&mut self.filter_records.cdef_strengths));
            let mut s = core::mem::take(&mut self.filter_records.stripes);
            crate::filters::gdf::stripe_ranges_into(&core, self.luma_height, &mut s.ranges)?;
            s.lifecycles.clear(); s.lifecycles.resize(s.ranges.len(), StripeLifecycle::Pending);
            let mut cdef_units = self.filter_records.cdef_units.take().unwrap_or_default();
            crate::filters::cdef::fill_cdef_units(&mut cdef_units, cdef_strengths.as_deref().unwrap_or_default(), u32::from(self.bit_depth.bits()) - 8, subsampling);
            let (lossless_grid, lr_source_blocks, lr_plane_ends, lr_max_block_height, lr_unit_filters, cdef_skip_grid, cdef_grid, ccso_grid, gdf_grid, ccso_config, gdf_active, has_ccso) = if let Some(st) = &stream {
                let (gdf_active, ccso_config, bru_modes, has_ccso) = st.initial_config(&core, self.bit_depth, self.gdf_reference)?;
                if bru_modes.is_some() { self.filter_records.bru_modes = bru_modes; }
                (None, Vec::new(), [0; 2], 0, Vec::new(), None, None, None, None, ccso_config, gdf_active, has_ccso)
            } else {
                let lossless_grid = if let Some(g) = self.filter_records.lossless_grid.take() { Some(g) } else if core.lossless_info.as_ref().is_some_and(|l| l.has_lossless_segment) { Some(LosslessBlockGrid::from_deblock_blocks_reusing((mi_rows, mi_cols), &self.filter_records.deblock_blocks, &self.filter_records.chroma_deblock_blocks, core::mem::take(&mut self.filter_records.lossless_cells))?) } else { None };
                let lr_blocks = core::mem::take(&mut self.filter_records.lr_source_blocks);
                let lr_blocks = bru_audit::filter_frame((&core, disable_loopfilters_across_tiles), (mi_rows, mi_cols), self.filter_records.bru_modes.as_deref(), self.gdf_grid.as_ref(), subsampling, lr_blocks)?;
                let (lr_unit_filters, (lr_source_blocks, lr_plane_ends)) = (core::mem::take(&mut self.filter_records.lr_unit_filters), final_filters::lr_source_blocks_by_plane(lr_blocks));
                let lr_max_block_height = lr_source_blocks.iter().map(|b| b.height).max().unwrap_or(0);
                let lr = super::lr_uses_tx_skip(&core) && lr_plane_ends[0] > 0 && self.tx_skip_grid.is_none();
                let rec = &mut self.filter_records;
                let cdef_skip_grid = if core.cdef_params.as_ref().is_some_and(|c| c.cdef_on_skip_txfm_frame_enable == Some(false)) {
                    let (grid, tx) = super::derive_cdef_skip_grid(mi_rows, mi_cols, &rec.tx_skip_records, core::mem::take(&mut rec.cdef_skip_grid_values), lr.then(|| core::mem::take(&mut rec.tx_skip_grid_values))).map_err(|_| lr_pipeline_state_error())?;
                    if tx.is_some() { self.tx_skip_grid = tx; }
                    Some(grid)
                } else {
                    if lr { self.tx_skip_grid = Some(super::derive_wienerns_lr_tx_skip_grid_reusing(mi_rows, mi_cols, &rec.tx_skip_records, core::mem::take(&mut rec.tx_skip_grid_values)).map_err(|_| lr_pipeline_state_error())?); }
                    None
                };
                let ccso_config = self.ccso_grid.as_ref().map(|g| prepare_ccso(&core, g, self.bit_depth, subsampling)).transpose().map_err(|e| ccso_filter_error(&e))?;
                let gdf_active = crate::filters::gdf::is_active(&core, self.gdf_grid.as_ref(), self.bit_depth, self.gdf_reference)?;
                let has_ccso = self.ccso_grid.is_some();
                (lossless_grid, lr_source_blocks, lr_plane_ends, lr_max_block_height, lr_unit_filters, cdef_skip_grid, self.cdef_grid.take(), self.ccso_grid.take(), self.gdf_grid.take(), ccso_config, gdf_active, has_ccso)
            };
            let mut setup = FilterSetupCore {
                core, disable_loopfilters_across_tiles, mi_rows, mi_cols, subsampling, bit_depth: self.bit_depth, cfl_ds_filter_index: self.cfl_ds_filter_index,
                luma_width: self.luma_width, luma_height: self.luma_height, #[cfg(feature = "block-evidence")] stage_capture: self.stage_capture,
                cdef_grid, cdef_skip_grid, cdef_strengths, ccso_grid, ccso_config, gdf_grid, tx_skip_grid: self.tx_skip_grid,
                gdf_reference: self.gdf_reference, gdf_active, window_reads: [true; 3], cdef_units, lossless_grid, plane_sizes: self.plane_sizes,
                max_sample_fits, lr_source_blocks, lr_plane_ends, lr_max_block_height, lr_unit_filters, ranges: s.ranges,
                windows: Mutex::new(core::mem::take(&mut self.filter_records.filter_windows)), filter_records: self.filter_records, stripe_state: Mutex::new(s.lifecycles), deblock_records: Mutex::new(None),
                stream,
            };
            setup.window_reads = setup.compute_window_reads(has_ccso);
            Ok(setup)
        };
    }
}

impl<T: ReconSample> WienerNsLrReconSink<T> {
    def_fns! {
        pub(crate) fn for_final_filtering(workspace: CurrentFrameWorkspace<T>, luma_width: usize, luma_height: usize, bit_depth: BitDepth) -> Self => {
            let (info, plane_sizes) = (workspace.info(), plane_storage_sizes(&workspace));
            Self { workspace: Some(workspace), ..Self::for_deferred_filtering(info, plane_sizes, luma_width, luma_height, bit_depth) }
        };
        pub(crate) fn for_deferred_filtering(info: splot_recon::DecodedFrameInfo, plane_sizes: [Option<PlaneSize>; 3], luma_width: usize, luma_height: usize, bit_depth: BitDepth) -> Self => {
            let (luma_width, luma_height) = plane_sizes[PlaneId::Y.index()].map_or((luma_width, luma_height), |s| (s.width(), s.height()));
            Self {
                workspace: None,
                fields: FilterSinkFields {
                    info, plane_sizes, bit_depth, cfl_ds_filter_index: 0, luma_width, luma_height,
                    filter_records: super::FrameFilterRecords::default(), #[cfg(feature = "block-evidence")] stage_capture: None,
                    cdef_grid: None, ccso_grid: None, gdf_grid: None, tx_skip_grid: None, gdf_reference: None,
                },
            }
        };
        /// Attaches the frame-level deblock, skip, and restoration filter records collected during decoding.
        pub fn set_filter_records(&mut self, records: super::FrameFilterRecords) => self.fields.filter_records = records;
        pub(crate) fn take_workspace(&mut self) -> Option<CurrentFrameWorkspace<T>> => self.workspace.take();
        pub(crate) const fn frame_info(&self) -> splot_recon::DecodedFrameInfo => self.fields.info;
        #[cfg(feature = "block-evidence")] pub(crate) fn set_stage_capture(&mut self, capture: Option<Arc<BlockEvidenceState>>) => self.fields.stage_capture = capture;
        /// Sets the frame-matching CDEF unit grid, or `None` when CDEF is inactive.
        pub fn set_cdef_grid(&mut self, grid: Option<CdefUnitGrid>) => self.fields.cdef_grid = grid;
        /// Sets the frame-matching CCSO unit grid, or `None` when CCSO is inactive.
        pub fn set_ccso_grid(&mut self, grid: Option<Arc<CcsoUnitGrid>>) => self.fields.ccso_grid = grid;
        /// Sets the frame-matching GDF block grid, or `None` when GDF is inactive.
        pub fn set_gdf_grid(&mut self, grid: Option<GdfBlockGrid>) => self.fields.gdf_grid = grid;
        /// Sets the CfL downsampling filter index applied during CCSO luma preparation.
        pub const fn set_cfl_ds_filter_index(&mut self, index: u8) => self.fields.cfl_ds_filter_index = index;
        /// Sets the GDF reference-frame context, or `None` when GDF reference guidance is absent.
        pub const fn set_gdf_reference_context(&mut self, context: Option<GdfReferenceContext>) => self.fields.gdf_reference = context;
        pub(crate) fn into_owned_filter_setup(self, core: Arc<FrameHeaderCore>, disable_loopfilters_across_tiles: bool, progress: Option<Arc<FrameProgress<T>>>) -> Result<OwnedFilterSetup<T>> => {
            let fits = T::try_from_u16(self.fields.bit_depth.max_sample()).is_ok();
            let setup = self.fields.build_core(core, disable_loopfilters_across_tiles, fits, None)?;
            let progress = match (progress, self.workspace) { (Some(p), None) => p, (None, Some(w)) => Arc::new(FrameProgress::from_workspace(w, None)?), _ => return Err(lr_pipeline_state_error()) };
            progress.begin(&setup.ranges)?; Ok(OwnedFilterSetup { setup, progress })
        };
        pub(crate) fn into_streamed_filter_setup(self, core: Arc<FrameHeaderCore>, disable_loopfilters_across_tiles: bool, progress: Arc<FrameProgress<T>>, stream: Arc<StreamingFilterState>) -> Result<OwnedFilterSetup<T>> => {
            let fits = T::try_from_u16(self.fields.bit_depth.max_sample()).is_ok();
            let setup = self.fields.build_core(core, disable_loopfilters_across_tiles, fits, Some(stream))?;
            if self.workspace.is_some() { return Err(lr_pipeline_state_error()); }
            progress.begin(&setup.ranges)?; Ok(OwnedFilterSetup { setup, progress })
        };
        /// Runs the full rolling loop-filter pipeline and returns the filtered frame with recycled records.
        pub(crate) fn into_filtered_frame(self, backend: SimdBackend, core: Arc<FrameHeaderCore>, disable_loopfilters_across_tiles: bool, deblock_quant_deltas: DeblockQuantDeltas, writer: Option<FrameSlotWriter<T>>, workers: Option<&WorkerPool>) -> FrozenFrame<T> => {
            let setup = self.into_owned_filter_setup(core, disable_loopfilters_across_tiles, writer.as_ref().map(FrameSlotWriter::progress_handle))?;
            OwnedFilterFrontier::start(setup, deblock_quant_deltas, None)?.run(backend, None, workers)?.finish(writer).0
        };
        /// Runs loop restoration alone over post-CDEF/CCSO samples with § 7.20.2 rows from `deblocked`.
        pub(crate) fn into_restored_frame(self, backend: SimdBackend, mut core: FrameHeaderCore, disable_loopfilters_across_tiles: bool, deblocked: &DecodedFrame<T>, workers: Option<&WorkerPool>) -> FrozenFrame<T> => {
            let key = |i: splot_recon::DecodedFrameInfo| (i.bit_depth(), i.pixel_format(), i.coded_luma_size(), i.storage_luma_size());
            if key(deblocked.info()) != key(self.fields.info) { return Err(lr_pipeline_state_error()); }
            let mut ext = [None; 3];
            for (i, id) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
                match (deblocked.plane(id), self.fields.plane_sizes[i]) {
                    (Some(p), Some(exp)) if p.storage_size() == exp => {
                        let s = p.storage_size();
                        ext[i] = Some(PlaneStrip { samples: p.samples(), width: s.width(), stride: p.stride_samples(), frame_height: s.height(), origin_y: 0, rows: s.height() });
                    }
                    (None, None) => {}
                    _ => return Err(lr_pipeline_state_error()),
                }
            }
            if ext[0].is_none() { return Err(lr_pipeline_state_error()); }
            (core.deblocking_filter_params, core.cdef_params, core.ccso_params, core.gdf_params) = (None, None, None, None);
            let setup = self.into_owned_filter_setup(Arc::new(core), disable_loopfilters_across_tiles, None)?;
            OwnedFilterFrontier::start(setup, DeblockQuantDeltas::default(), None)?.run(backend, Some(ext), workers)?.finish(None).0
        };
    }
}

impl<T: ReconSample> OwnedFilterFrontier<T> {
    def_fns! {
        pub(crate) fn start(mut setup: OwnedFilterSetup<T>, deblock_quant_deltas: DeblockQuantDeltas, shell: Option<OwnedFilterShell<T>>) -> Result<Self> => {
            let mut rows = setup.progress.frontier_rows().ok_or_else(lr_pipeline_state_error)?;
            #[cfg(feature = "block-evidence")]
            if let Some(capture) = &setup.stage_capture && let Some((plane, region)) = capture.stage_region() {
                let _ = rows.with_plane_rows_mut(plane, region.y(), region.y() + region.height(), |samples, stride, _, _, origin| {
                    capture.record_stage(DecodeStage::Reconstruction, plane, region, true, |x, y| samples.get((y - origin) * stride + x).map(|v| i32::from(v.to_u16())));
                });
            }
            let deblock = match setup.core.deblocking_filter_params {
                Some(f) if f.apply_deblocking_filter != [false; 4] => FrameDeblock::prepare_owned(setup.detach_deblock_records(), setup.mi_rows, setup.mi_cols, f, setup.core.tile_info.clone(), setup.disable_loopfilters_across_tiles, deblock_quant_deltas, setup.plane_sizes[1].is_some().then_some(setup.subsampling)),
                _ => None,
            };
            if deblock.is_none() && !rows.publish_final_rows(setup.luma_height) { return Err(lr_pipeline_state_error()); }
            let carry = setup.take_spare_planes().map(StripeCarry::from_samples).unwrap_or_default();
            let setup = if let Some(mut shell) = shell && let Some(slot) = Arc::get_mut(&mut shell) { *slot = Some(setup); shell } else { Arc::new(Some(setup)) };
            Ok(Self { setup, rows, deblock, carry, next: 0 })
        };
        pub(crate) fn stripes(&self) -> usize => self.setup.as_ref().as_ref().map_or(0, |s| s.ranges.len());
        fn deblock_next_stripe(&mut self, backend: SimdBackend) -> Result<Option<usize>> => {
            let setup = setup_ref(&self.setup)?;
            let Some(range) = setup.ranges.get(self.next) else { return Ok(None); };
            advance_deblock_for_stripe(backend, self.deblock.as_mut(), &mut self.rows, range, setup.window_margin(), setup.subsampling.1, setup.bit_depth)?;
            let stripe = self.next;
            self.next += 1;
            Ok(Some(stripe))
        };
        pub(crate) fn advance(&mut self, backend: SimdBackend) -> Result<Option<OwnedFilterJob<T>>> => {
            let Some(stripe) = self.deblock_next_stripe(backend)? else { return Ok(None); };
            OwnedFilterSetup::window_job(&self.setup, stripe, &mut self.rows, &mut self.carry)?.ok_or_else(lr_pipeline_state_error).map(Some)
        };
        /// Filters every stripe: with more than one thread in `workers`, as jobs of that pool after the deblocking of the frame.
        pub(crate) fn run(mut self, backend: SimdBackend, external_deblocked: Option<ExternalDeblocked<'_, T>>, workers: Option<&WorkerPool>) -> Result<OwnedFilterFinish<T>> => {
            let Some(workers) = workers.filter(|w| w.threads().get() > 1 && self.stripes() > 1) else { return self.run_inline(backend, external_deblocked); };
            let mut jobs = Vec::with_capacity(self.stripes());
            while let Some(job) = self.advance(backend)? { jobs.push(job); }
            workers.try_map(jobs, |job| job.run(backend, external_deblocked))?;
            self.finish()
        };
        pub(crate) fn run_inline(mut self, backend: SimdBackend, external_deblocked: Option<ExternalDeblocked<'_, T>>) -> Result<OwnedFilterFinish<T>> => {
            let mut fringes = setup_ref(&self.setup).ok().filter(|s| !s.ranges.is_empty()).and_then(OwnedFilterSetup::take_spare_planes).map(StripeFringes::from_samples).unwrap_or_default();
            while let Some(stripe) = self.deblock_next_stripe(backend)? {
                let setup = setup_ref(&self.setup)?;
                let range = setup.ready_stripe(stripe, self.rows.final_luma_rows())?.ok_or_else(lr_pipeline_state_error)?;
                let grids = setup.resolved_grids(None);
                let plan = setup.stripe_plan_with(&grids, range, false);
                fringes.capture(&mut self.rows, &mut self.carry, range, plan.tile_edges, setup.window_reads, plan.skip)?;
                setup.run_stripe(backend, stripe, &fringes, (plan, None), external_deblocked)?;
            }
            if let Ok(setup) = setup_ref(&self.setup) && !setup.ranges.is_empty() { setup.give_spare_planes(fringes.into_samples()); }
            self.finish()
        };
        pub(crate) fn finish(self) -> Result<OwnedFilterFinish<T>> => {
            let owner = setup_ref(&self.setup)?;
            owner.give_spare_planes(self.carry.into_samples());
            if let Some(deblock) = self.deblock { owner.restore_deblock_records(deblock.finish())?; }
            drop(self.rows);
            Ok(OwnedFilterFinish { setup: self.setup })
        };
    }
}

impl FilterSetupCore {
    def_fns! {
        pub(crate) fn detach_deblock_records(&mut self) -> OwnedDeblockRecords => OwnedDeblockRecords::take_from(&mut self.filter_records, false);
        pub(crate) fn stripe_ranges(&self) -> &[(usize, usize)] => &self.ranges;
        fn one_tile_row(&self) -> bool => self.core.tile_info.as_ref().is_none_or(|t| t.mi_row_starts.len() <= 2);
        fn tile_row_fringes(&self, (start, end): (usize, usize)) -> [bool; 2] => {
            let Some(tile) = self.core.tile_info.as_ref().filter(|t| !self.disable_loopfilters_across_tiles && t.mi_row_starts.len() > 2) else { return [false; 2]; };
            let starts = &tile.mi_row_starts[1..tile.mi_row_starts.len() - 1];
            [start, end].map(|y| y.is_multiple_of(MI_SIZE) && starts.binary_search(&((y / MI_SIZE) as u32)).is_ok())
        };
        fn window_margin(&self) -> usize => STRIPE_WINDOW_MARGIN + usize::from(!self.one_tile_row()) * TILE_ROW_FRINGE_MARGIN;
        pub(super) fn resolved_grids['a](&'a self, snapshot: Option<&'a StripeFilterSnapshot>) -> ResolvedGrids<'a> => {
            macro_rules! grids { ($s:expr, $ccso:expr, $max_h:expr) => { ResolvedGrids {
                cdef_grid: $s.cdef_grid.as_ref(), cdef_skip_grid: $s.cdef_skip_grid.as_ref(), ccso_grid: $ccso,
                gdf_grid: $s.gdf_grid.as_ref(), tx_skip_grid: $s.tx_skip_grid.as_ref(), lossless_grid: $s.lossless_grid.as_ref(),
                lr_source_blocks: &$s.lr_source_blocks, lr_plane_ends: $s.lr_plane_ends, lr_max_block_height: $max_h, lr_unit_filters: &$s.lr_unit_filters,
            } }; }
            if let Some(s) = snapshot { return grids!(s, s.ccso_grid.as_ref(), 0); }
            if let Some(f) = self.stream.as_deref().and_then(StreamingFilterState::finalized) { return grids!(f, f.ccso_grid.as_deref(), f.lr_max_block_height); }
            grids!(self, self.ccso_grid.as_deref(), self.lr_max_block_height)
        };
        fn compute_window_reads(&self, has_ccso: bool) -> [bool; 3] => {
            let cdef_on = self.cdef_strengths.is_some() && (self.stream.is_some() || self.cdef_grid.is_some());
            if !self.one_tile_row() || cdef_on { return [true; 3]; }
            let [ly, lu, lv] = if self.stream.is_some() {
                [0, 1, 2].map(|p| self.core.lr_params.as_ref().and_then(|lp| lp.planes.get(p)).is_some_and(|lp| lp.restoration_type != splot_core::headers::frame::FrameRestorationType::None))
            } else {
                let ([y_end, u_end], total) = (self.lr_plane_ends, self.lr_source_blocks.len());
                [y_end > 0, u_end > y_end, total > u_end]
            };
            [ly || lu || lv || (has_ccso && self.ccso_config.is_some()) || self.gdf_active, lu, lv]
        };
        fn lr_block_ranges_with(&self, grids: &ResolvedGrids<'_>, (start, end): (usize, usize), pre_filtered: bool) -> LrBlockRanges => {
            let [u, v] = grids.lr_plane_ends;
            let planes = [0..u, u..v, v..grids.lr_source_blocks.len()];
            if pre_filtered { return planes; }
            core::array::from_fn(|plane| {
                let shift = if plane == 0 { 0 } else { self.subsampling.1 };
                let (start_y, range) = (start >> shift, &planes[plane]);
                let blocks = &grids.lr_source_blocks[range.clone()];
                let first = blocks.partition_point(|b| b.y < start_y.saturating_sub(grids.lr_max_block_height.saturating_sub(1)));
                let near = final_filters::lr_blocks_near_rows(&blocks[first..], start_y, end.div_ceil(1 << shift));
                range.start + first + near.start..range.start + first + near.end
            })
        };
        fn ready_stripe(&self, stripe: usize, final_rows: usize) -> Result<Option<(usize, usize)>> => {
            let (start, end) = self.ranges.get(stripe).copied().ok_or_else(lr_pipeline_state_error)?;
            let needed = end.checked_add(self.window_margin() << self.subsampling.1).ok_or_else(lr_pipeline_state_error)?.min(self.luma_height);
            Ok((final_rows.min(self.luma_height) >= needed).then_some((start, end)))
        };
        fn spare_windows(&self) -> &Mutex<Vec<splot_recon::RetiredFramePlanes>> =>
            self.filter_records.buffers.as_deref().map_or(&self.windows, |b| &b.filter_windows);
        fn stripe_plan_with(&self, grids: &ResolvedGrids<'_>, range: (usize, usize), pre_filtered: bool) -> StripePlan => {
            let blocks = self.lr_block_ranges_with(grids, range, pre_filtered);
            let active_lr = blocks.each_ref().map(|r| !r.is_empty());
            let ccso = grids.ccso_grid.and(self.ccso_config.as_ref());
            let unfiltered = |p: PlaneId| !active_lr[p.index()] && !ccso.is_some_and(|c| c.filters_plane(p));
            let cdef_id = if self.cdef_strengths.is_some() && grids.cdef_grid.is_some() {
                crate::filters::cdef::cdef_stripe_identity(self.cdef_strengths.as_deref(), grids.cdef_grid, grids.cdef_skip_grid, (self.mi_rows, self.mi_cols), range)
            } else { [true; 2] };
            let in_place = if unfiltered(PlaneId::U) && unfiltered(PlaneId::V) {
                let luma = cdef_id[0] && !self.gdf_active && unfiltered(PlaneId::Y);
                [cdef_id[1] && luma, cdef_id[1], luma && !cdef_id[1]]
            } else { [false; 3] };
            let [all, chroma, luma] = in_place;
            StripePlan { tile_edges: self.tile_row_fringes(range), blocks, cdef_id, in_place, skip: [all || luma, chroma, chroma] }
        };
        fn transition_stripe(&self, stripe: usize, expected: StripeLifecycle, next: StripeLifecycle) -> Result<()> => {
            let mut state = self.stripe_state.lock();
            let lc = state.get_mut(stripe).ok_or_else(lr_pipeline_state_error)?;
            if *lc != expected { return Err(lr_pipeline_state_error()); }
            *lc = next;
            Ok(())
        };
        #[cfg(feature = "block-evidence")] fn capture_active(&self) -> bool => self.stage_capture.as_ref().and_then(|c| c.stage_region()).is_some();
        fn tile_starts(&self) -> Option<(&[u32], &[u32])> =>
            self.disable_loopfilters_across_tiles.then(|| self.core.tile_info.as_ref().map(|t| (t.mi_row_starts.as_ref(), t.mi_col_starts.as_ref()))).flatten();
        fn cdef_lookup_with['a](&'a self, grids: &'a ResolvedGrids<'a>) -> Option<CdefLookup<'a>> => {
            let ((strengths, grid), tile) = ((self.cdef_strengths.as_deref()?, grids.cdef_grid?), self.tile_starts());
            Some(CdefLookup {
                strengths, grid, tile_row_starts: tile.map(|t| t.0), tile_col_starts: tile.map(|t| t.1),
                skip_grid: grids.cdef_skip_grid, lossless_grid: grids.lossless_grid,
                mi_rows: self.mi_rows, mi_cols: self.mi_cols, sub_x: self.subsampling.0, sub_y: self.subsampling.1,
                coeff_shift: u32::from(self.bit_depth.bits()) - 8, units: &self.cdef_units,
            })
        };
        #[cfg(feature = "block-evidence")]
        fn ccso_capture(&self, lossless_grid: Option<&LosslessBlockGrid>) -> Option<(&BlockEvidenceState, PlaneId, splot_recon::PlaneRect)> => {
            let capture = self.stage_capture.as_deref()?;
            let (plane, point) = capture.ccso_point()?;
            let (sx, sy) = if plane == PlaneId::Y { (0, 0) } else { self.subsampling };
            let (x, y) = (point.x(), point.y());
            if lossless_grid.is_some_and(|g| g.plane_sample_lossless(plane, x, y, sx, sy))
                || self.filter_records.bru_modes.as_ref().is_some_and(|m| m.mode((y << sy) / MI_SIZE, (x << sx) / MI_SIZE) != Some(crate::bitstream::tile_payload::BRU_ACTIVE))
            { return None; }
            Some((capture, plane, point))
        };
        pub(crate) fn restore_deblock_records(&self, records: OwnedDeblockRecords) -> Result<()> =>
            crate::support::decode_buffers::restore_slot(&self.deblock_records, records, lr_pipeline_state_error);
        fn into_records(mut self) -> Result<super::FrameFilterRecords> => {
            if !self.stripe_state.get_mut().iter().all(|lc| *lc == StripeLifecycle::Submitted) { return Err(lr_pipeline_state_error()); }
            let (stream, mut rec) = if let Some(st) = self.stream.take() {
                let mut rec = Arc::try_unwrap(st).map_or_else(|st| st.take_records_only(), StreamingFilterState::into_finalized_records).ok_or_else(lr_pipeline_state_error)?;
                if let Some(buffers) = self.filter_records.buffers.take() { rec.buffers = Some(buffers); }
                if rec.bru_modes.is_none() { rec.bru_modes = self.filter_records.bru_modes.take(); }
                (true, rec)
            } else {
                let mut rec = self.filter_records;
                (rec.lr_source_blocks, rec.lr_unit_filters) = (self.lr_source_blocks, self.lr_unit_filters);
                if let Some(g) = self.cdef_grid.take() { rec.cdef_grid_values = g.into_values(); }
                if let Some(g) = self.gdf_grid.take() { rec.gdf_grid_values = g.into_values(); }
                if let Some(g) = self.tx_skip_grid.take() { rec.tx_skip_grid_values = g.into_values(); }
                if let Some(g) = self.cdef_skip_grid.take() { rec.cdef_skip_grid_values = g.into_values(); }
                if let Some(g) = self.lossless_grid.take() { rec.lossless_cells = g.into_cells(); }
                (false, rec)
            };
            if let Some(r) = self.deblock_records.into_inner() {
                if !stream && (!rec.deblock_blocks.is_empty() || !rec.chroma_deblock_blocks.is_empty()) { return Err(lr_pipeline_state_error()); }
                rec.deblock_grids = r.grids;
                if rec.deblock_blocks.is_empty() { rec.deblock_blocks = r.blocks; }
                if rec.chroma_deblock_blocks.is_empty() { rec.chroma_deblock_blocks = r.chroma; }
            }
            if let Some(s) = self.cdef_strengths.take() { rec.cdef_strengths = s; }
            (rec.stripes.ranges, rec.stripes.lifecycles, rec.filter_windows, rec.cdef_units) = (
                core::mem::take(&mut self.ranges), core::mem::take(self.stripe_state.get_mut()),
                core::mem::take(self.windows.get_mut()), Some(self.cdef_units),
            );
            Ok(rec)
        };
    }
}

impl<T: ReconSample> OwnedFilterSetup<T> {
    def_fns! {
        fn take_spare_planes(&self) -> Option<FramePlaneSamples<T>> => self.spare_windows().lock().pop().map(|mut s| T::reclaim_planes(&mut s));
        fn give_spare_planes(&self, samples: FramePlaneSamples<T>) => {
            let mut windows = self.spare_windows().lock();
            if windows.try_reserve(1).is_ok() { windows.push(T::retire_planes(samples)); }
        };
        fn fill_window(&self, stripe: usize, frame: &mut FrontierRows<T>, carry: &mut StripeCarry<T>) -> Result<FilledStripe<T>> => {
            let range = self.ready_stripe(stripe, frame.final_luma_rows())?.ok_or_else(lr_pipeline_state_error)?;
            let tile_edges = self.tile_row_fringes(range);
            let plan = self.stream.as_ref().is_none_or(|s| s.finalized().is_some()).then(|| self.stripe_plan_with(&self.resolved_grids(None), range, false));
            let (skip, mut fringes) = (plan.as_ref().map_or([false; 3], |p| p.skip), self.take_spare_planes().map(StripeFringes::from_samples).unwrap_or_default());
            if let Err(error) = fringes.capture(frame, carry, range, tile_edges, self.window_reads, skip) {
                self.give_spare_planes(fringes.into_samples());
                return Err(error);
            }
            Ok((fringes, plan))
        };
        fn claim_direct_stripe(&self, stripe: usize) -> Result<ClaimedStripe<'_, T>> => {
            let (range, mut direct) = (self.ranges.get(stripe).ok_or_else(lr_pipeline_state_error)?, { self.transition_stripe(stripe, StripeLifecycle::Pending, StripeLifecycle::Claimed)?; self.progress.direct_stripe(stripe).ok_or_else(lr_pipeline_state_error)? });
            let target = direct.take_target().ok_or_else(lr_pipeline_state_error)?; Ok((range, direct, target))
        };
        fn submit_stripe(&self, stripe: usize, target: DirectStripeTarget<T>, direct: DirectStripeLease<T>) -> Result<()> => {
            drop(target); self.transition_stripe(stripe, StripeLifecycle::Claimed, StripeLifecycle::Submitted)?; direct.submit().then_some(()).ok_or_else(lr_pipeline_state_error)
        };
        fn validate_target(&self, target: &DirectStripeTarget<T>) -> Result<()> => {
            if !self.max_sample_fits { return Err(lr_pipeline_state_error()); }
            for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                let ok = match (self.plane_sizes[plane.index()], target.get(plane)) {
                    (Some(s), Some(d)) => d.holds_deblocked() && (d.width(), d.frame_height()) == (s.width(), s.height()) && d.origin_y() <= d.end_y() && d.end_y() <= s.height(),
                    (None, None) => true, _ => false,
                };
                if !ok { return Err(lr_pipeline_state_error()); }
            }
            Ok(())
        };
        fn run_window(&self, backend: SimdBackend, stripe: usize, (fringes, plan): FilledStripe<T>, external_deblocked: Option<ExternalDeblocked<'_, T>>) -> Result<()> => {
            let range = self.ranges.get(stripe).copied().ok_or_else(lr_pipeline_state_error)?;
            let (snap, plan) = if let Some(plan) = plan { (None, plan) } else {
                let snap = match &self.stream { Some(s) => s.snapshot_or_finalized(range, self.tile_row_fringes(range))?, None => None };
                let plan = self.stripe_plan_with(&self.resolved_grids(snap.as_ref()), range, snap.is_some());
                (snap, plan)
            };
            let result = self.run_stripe(backend, stripe, &fringes, (plan, snap.as_ref()), external_deblocked);
            self.give_spare_planes(fringes.into_samples());
            result
        };
        fn run_stripe(&self, backend: SimdBackend, stripe: usize, fringes: &StripeFringes<T>, (plan, snap): (StripePlan, Option<&StripeFilterSnapshot>), external_deblocked: Option<ExternalDeblocked<'_, T>>) -> Result<()> => {
            let (&(start, end), direct, mut target) = self.claim_direct_stripe(stripe)?;
            let [all_in_place, chroma_in_place, luma_in_place] = plan.in_place;
            let grids = self.resolved_grids(snap);
            #[cfg(feature = "block-evidence")] let capture_active = self.capture_active();
            #[cfg(not(feature = "block-evidence"))] let capture_active = false;
            if all_in_place && !capture_active { return self.submit_stripe(stripe, target, direct); }
            self.validate_target(&target)?;
            #[cfg(feature = "block-evidence")]
            if capture_active {
                self.capture_target(DecodeStage::Deblock, (start, end), &target, grids.lossless_grid, |plane| {
                    self.core.deblocking_filter_params.is_some_and(|p| match plane { PlaneId::Y => p.apply_deblocking_filter[0] || p.apply_deblocking_filter[1], PlaneId::U => p.apply_deblocking_filter[2], PlaneId::V => p.apply_deblocking_filter[3] })
                });
                if all_in_place {
                    for stage in [DecodeStage::Cdef, DecodeStage::Ccso, DecodeStage::Restoration, DecodeStage::Gdf] { self.capture_target(stage, (start, end), &target, grids.lossless_grid, |_| false); }
                }
            }
            if all_in_place { return self.submit_stripe(stripe, target, direct); }
            if !start.is_multiple_of(CDEF_STRIP_ROWS) || start >= end { return Err(lr_pipeline_state_error()); }
            let plane_blocks = plan.blocks.map(|r| &grids.lr_source_blocks[r]);
            let active_lr = plane_blocks.map(|r| !r.is_empty());
            let (any_lr, lookup, ccso) = (active_lr.contains(&true), self.cdef_lookup_with(&grids), grids.ccso_grid.zip(self.ccso_config.as_ref()));
            let planes = [PlaneId::Y, PlaneId::U, PlaneId::V];
            let (has_chroma, in_place, cdef_id) = (target.get(PlaneId::U).is_some() && target.get(PlaneId::V).is_some(), [luma_in_place, chroma_in_place, chroma_in_place], plan.cdef_id);
            let (cdef_y, cdef_uv) = (lookup.is_some() && !luma_in_place && !cdef_id[0], lookup.is_some() && !chroma_in_place && !cdef_id[1] && has_chroma);
            let ccso_on: [bool; 3] = core::array::from_fn(|p| ccso.is_some_and(|(_, cfg)| cfg.filters_plane(planes[p])) && !in_place[p] && target.get(planes[p]).is_some());
            with_worker_filter_scratch(|scratch| -> Result<()> {
                let overlap_spans = if self.gdf_active || any_lr {
                    self.compute_overlap_bands(backend, (start, end), plan.tile_edges, active_lr[1] || active_lr[2], &target, fringes, lookup.as_ref(), ccso, grids.lossless_grid, scratch)?
                } else { [[StripMeta::default(); 2]; 3] };
                if lookup.is_some() || ccso.is_some() {
                    self.run_stripe_cdef_ccso(backend, (start, end), (cdef_id, cdef_y, cdef_uv, ccso_on), &mut target, fringes, lookup.as_ref(), ccso, grids.lossless_grid, scratch)?;
                } else {
                    #[cfg(feature = "block-evidence")]
                    if capture_active {
                        self.capture_target(DecodeStage::Cdef, (start, end), &target, grids.lossless_grid, |_| false);
                        self.capture_target(DecodeStage::Ccso, (start, end), &target, grids.lossless_grid, |_| false);
                    }
                }
                if any_lr {
                    let mut pc_span = [(0usize, 0usize); 3];
                    for (p, plane_id) in planes.into_iter().enumerate() {
                        if !active_lr[p] { continue; }
                        let dest = target.get(plane_id).ok_or_else(lr_pipeline_state_error)?;
                        let (oy, ey) = (dest.origin_y(), dest.end_y());
                        let (y0, y1) = if p == 0 && self.gdf_active { (oy, ey) } else {
                            let rad = if p == 0 { 7 } else { 3 };
                            let y0 = plane_blocks[p].first().map_or(oy, |b| b.y).saturating_sub(rad).clamp(oy, ey);
                            (y0, plane_blocks[p].iter().map(|b| b.y + b.height).max().unwrap_or(ey).saturating_add(rad).clamp(y0, ey))
                        };
                        copy_target_rows(dest, (y0, y1), scratch.ring[p].get::<T>(), plane_id)?;
                        pc_span[p] = (y0, y1 - y0);
                    }
                    let ([[y0, y1], [u0, u1], [v0, v1]], [[sy0, sy1], [su0, su1], [sv0, sv1]]) = (&mut scratch.overlap, overlap_spans);
                    let ov_strips = [[sy0.opt_strip(y0), sy1.opt_strip(y1)], [su0.opt_strip(u0), su1.opt_strip(u1)], [sv0.opt_strip(v0), sv1.opt_strip(v1)]];
                    let [pc_y, pc_u, pc_v] = &mut scratch.ring;
                    let (pc, [t_y, t_u, t_v]): ([&[T]; 3], _) = ([pc_y.get::<T>(), pc_u.get::<T>(), pc_v.get::<T>()], target.planes_mut());
                    let prep = |p, id, t| prep_lr_plane(p, id, t, active_lr[p], (pc[p], pc_span[p].0, pc_span[p].1), external_deblocked, fringes, ov_strips[p]);
                    let [(s0, d0), (s1, d1), (s2, d2)] = [prep(0, PlaneId::Y, t_y)?, prep(1, PlaneId::U, t_u)?, prep(2, PlaneId::V, t_v)?];
                    self.apply_lr_stripe_in_place(backend, &grids, &[s0, s1, s2], [d0, d1, d2], plane_blocks, active_lr)?;
                }
                #[cfg(feature = "block-evidence")]
                if capture_active { self.capture_target(DecodeStage::Restoration, (start, end), &target, grids.lossless_grid, |p| active_lr[p.index()]); }
                if self.gdf_active {
                    let y_dest = target.get_mut(PlaneId::Y).ok_or_else(lr_pipeline_state_error)?;
                    let (width, frame_height, y0, stride) = (y_dest.width(), y_dest.frame_height(), y_dest.origin_y(), y_dest.stride());
                    let height = y_dest.end_y().checked_sub(y0).ok_or_else(lr_pipeline_state_error)?;
                    let separate_cdef = active_lr[0].then(|| (&scratch.ring[0].get::<T>()[LR_EDGE_PAD..LR_EDGE_PAD + height * stride], stride));
                    let [ov0_buf, ov1_buf] = &mut scratch.overlap[0];
                    let (ov0, ov1, ext_y) = (overlap_spans[0][0].opt_strip::<T>(ov0_buf), overlap_spans[0][1].opt_strip::<T>(ov1_buf), external_deblocked.and_then(|e| e[0]));
                    crate::filters::gdf::apply_stripe(
                        backend, &self.core, (width, frame_height, y0, height, stride), separate_cdef, y_dest.samples_mut(),
                        (grids.gdf_grid, grids.lossless_grid), self.bit_depth, self.disable_loopfilters_across_tiles,
                        self.gdf_reference, self.filter_records.bru_modes.as_deref(), false,
                        &|src, row_y| match src {
                            LoopRestorationSource::CurrFrame => ext_y.and_then(|e| e.row(row_y)).or_else(|| fringes.row(PlaneId::Y, row_y)),
                            LoopRestorationSource::CdefFrame => ov0.and_then(|b| b.row(row_y)).or_else(|| ov1.and_then(|b| b.row(row_y))),
                        },
                    )?;
                }
                #[cfg(feature = "block-evidence")]
                if capture_active { self.capture_target(DecodeStage::Gdf, (start, end), &target, grids.lossless_grid, |p| self.gdf_active && p == PlaneId::Y); }
                Ok(())
            })?;
            self.submit_stripe(stripe, target, direct)
        };
        fn stage_ring_plane(plane_id: PlaneId, (y0, y1): (usize, usize), dest: &DirectPlaneTarget<T>, fringes: &StripeFringes<T>, buf: &mut rolling::DepthBufs, ctx: &'static str) -> Result<StripMeta> => {
            let (win_start, win_end) = fringes.window_bounds(plane_id, dest.origin_y(), dest.end_y());
            let (want_start, want_end) = (y0.saturating_sub(CDEF_TAP_REACH).max(win_start), (y1 + CDEF_TAP_REACH).min(win_end));
            stage_deblocked_rows(buf.get::<T>(), (want_start, want_end), dest, plane_id, fringes, ctx)?;
            Ok(StripMeta { width: dest.width(), stride: dest.stride(), frame_height: dest.frame_height(), origin_y: want_start, rows: want_end - want_start })
        };
        #[inline(never)]
        fn compute_overlap_bands(&self, backend: SimdBackend, (start, end): (usize, usize), [above, below]: [bool; 2], need_chroma: bool, target: &DirectStripeTarget<T>, fringes: &StripeFringes<T>, lookup: Option<&CdefLookup<'_>>, ccso: Option<(&CcsoUnitGrid, &CcsoFrameConfig)>, lossless_grid: Option<&LosslessBlockGrid>, scratch: &mut WorkerFilterScratch) -> Result<[[StripMeta; 2]; 3]> => {
            let mut spans = [[StripMeta::default(); 2]; 3];
            if !above && !below { return Ok(spans); }
            let (need_plane, frame_height) = ([true, need_chroma, need_chroma], self.ranges.last().map_or(0, |&(_, e)| e));
            let (back_start, fwd_start, fwd_end) = (start.saturating_sub(GDF_READ_RADIUS) / CDEF_STRIP_ROWS * CDEF_STRIP_ROWS, end / CDEF_STRIP_ROWS * CDEF_STRIP_ROWS, end.saturating_add(GDF_READ_RADIUS).next_multiple_of(CDEF_STRIP_ROWS).min(frame_height));
            for (slot, band) in [(above && back_start < start).then_some((back_start, start)), (below && fwd_end > end && fwd_start < fwd_end).then_some((fwd_start, fwd_end))].into_iter().enumerate() {
                let Some((band_start, band_end)) = band else { continue; };
                let (mut ring_spans, stage_cdef) = ([StripMeta::default(); 3], [true, need_chroma, need_chroma]);
                for (p, plane_id) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
                    let Some(dest) = need_plane[p].then(|| target.get(plane_id)).flatten() else { continue; };
                    let shift = usize::from(plane_id != PlaneId::Y) * self.subsampling.1;
                    let (p_start, p_end) = (band_start >> shift, band_end.div_ceil(1 << shift));
                    stage_deblocked_rows(scratch.overlap[p][slot].get::<T>(), (p_start, p_end), dest, plane_id, fringes, "CDEF overlap band")?;
                    spans[p][slot] = StripMeta { width: dest.width(), stride: dest.stride(), frame_height: dest.frame_height(), origin_y: p_start, rows: p_end - p_start };
                    if (lookup.is_some() && stage_cdef[p]) || (ccso.is_some() && p == 0) {
                        ring_spans[p] = Self::stage_ring_plane(plane_id, (p_start, p_end), dest, fringes, &mut scratch.ring[p], "CDEF overlap ring")?;
                    }
                }
                let [s0, s1, s2] = [spans[0][slot], spans[1][slot], spans[2][slot]];
                if let Some(lookup) = lookup {
                    let ([oy, ou, ov], [ry, ru, rv]) = (&mut scratch.overlap, &mut scratch.ring);
                    let src = (ring_spans[0].strip::<T>(ry), need_chroma.then(|| ring_spans[1].strip::<T>(ru)), need_chroma.then(|| ring_spans[2].strip::<T>(rv)));
                    crate::filters::cdef::cdef_filter_range(
                        backend, lookup, band_start / MI_SIZE..band_end.div_ceil(MI_SIZE).min(self.mi_rows), src,
                        (s0.strip_mut::<T>(&mut oy[slot]), s1.strip_mut::<T>(&mut ou[slot]), s2.strip_mut::<T>(&mut ov[slot])), &mut scratch.cdef,
                    ).map_err(|e| filter_error(e.alloc_plane(), "CDEF overlap strip"))?;
                }
                if let Some((grid, config)) = ccso {
                    let (src_y, [oy, ou, ov]) = (ring_spans[0].strip::<T>(&mut scratch.ring[0]), &mut scratch.overlap);
                    ccso_filter_strip(
                        backend, [s0.strip_mut::<T>(&mut oy[slot]), s1.strip_mut::<T>(&mut ou[slot]), s2.strip_mut::<T>(&mut ov[slot])],
                        src_y, grid, config, lossless_grid, self.tile_starts(), self.filter_records.bru_modes.as_deref(), scratch.lossless_saved.get::<T>(),
                        #[cfg(feature = "block-evidence")] None,
                    ).map_err(|e| ccso_filter_error(&e))?;
                }
            }
            Ok(spans)
        };
        #[inline(never)]
        fn run_stripe_cdef_ccso(&self, backend: SimdBackend, (start, end): (usize, usize), (cdef_id, cdef_y, cdef_uv, ccso_on): ([bool; 2], bool, bool, [bool; 3]), target: &mut DirectStripeTarget<T>, fringes: &StripeFringes<T>, lookup: Option<&CdefLookup<'_>>, ccso: Option<(&CcsoUnitGrid, &CcsoFrameConfig)>, lossless_grid: Option<&LosslessBlockGrid>, scratch: &mut WorkerFilterScratch) -> Result<()> => {
            #[cfg(not(feature = "block-evidence"))] let _ = cdef_id;
            let [stage_y, stage_u, stage_v] = [cdef_y || cdef_uv || ccso_on != [false; 3], cdef_uv, cdef_uv];
            let mut full_ring = [StripMeta::default(); 3];
            for (p, plane_id) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
                if ![stage_y, stage_u, stage_v][p] { continue; }
                let dest = target.get(plane_id).ok_or_else(lr_pipeline_state_error)?;
                full_ring[p] = Self::stage_ring_plane(plane_id, (dest.origin_y(), dest.end_y()), dest, fringes, &mut scratch.ring[p], "CDEF rolling ring")?;
            }
            if let Some(lk) = lookup && (cdef_y || cdef_uv) {
                let ([ry, ru, rv], [t_y, t_u, t_v]) = (&mut scratch.ring, target.planes_mut());
                crate::filters::cdef::cdef_filter_range(
                    backend, lk, start / MI_SIZE..end.div_ceil(MI_SIZE).min(self.mi_rows),
                    (full_ring[0].strip::<T>(ry), cdef_uv.then(|| full_ring[1].strip::<T>(ru)), cdef_uv.then(|| full_ring[2].strip::<T>(rv))),
                    (strip_if(cdef_y, t_y.as_mut()), strip_if(cdef_uv, t_u.as_mut()), strip_if(cdef_uv, t_v.as_mut())), &mut scratch.cdef,
                ).map_err(|e| filter_error(e.alloc_plane(), "CDEF stripe output"))?;
            }
            #[cfg(feature = "block-evidence")]
            if self.capture_active() { self.capture_target(DecodeStage::Cdef, (start, end), target, lossless_grid, |p| lookup.is_some() && !cdef_id[usize::from(p != PlaneId::Y)]); }
            if let Some((grid, config)) = ccso && ccso_on != [false; 3] {
                let [t_y, t_u, t_v] = target.planes_mut();
                ccso_filter_strip(
                    backend, [strip_if(ccso_on[0], t_y.as_mut()), strip_if(ccso_on[1], t_u.as_mut()), strip_if(ccso_on[2], t_v.as_mut())],
                    full_ring[0].strip::<T>(&mut scratch.ring[0]), grid, config, lossless_grid, self.tile_starts(), self.filter_records.bru_modes.as_deref(), scratch.lossless_saved.get::<T>(),
                    #[cfg(feature = "block-evidence")] self.ccso_capture(lossless_grid),
                ).map_err(|e| ccso_filter_error(&e))?;
            }
            #[cfg(feature = "block-evidence")]
            if self.capture_active() { self.capture_target(DecodeStage::Ccso, (start, end), target, lossless_grid, |p| ccso.is_some_and(|(_, cfg)| cfg.filters_plane(p))); }
            Ok(())
        };
        #[cfg(feature = "block-evidence")]
        fn capture_target(&self, stage: DecodeStage, range: (usize, usize), target: &DirectStripeTarget<T>, lossless_grid: Option<&LosslessBlockGrid>, applied: impl FnOnce(PlaneId) -> bool) => {
            let Some(capture) = &self.stage_capture else { return; };
            let Some((id, _)) = capture.stage_region() else { return; };
            let Some(plane) = target.get(id) else { return; };
            let scale = 1 << if id == PlaneId::Y { 0 } else { self.subsampling.1 };
            let (top, bottom) = (range.0 / scale, range.1.div_ceil(scale));
            if let Ok(rect) = splot_recon::PlaneRect::new(0, top, plane.width(), bottom - top) {
                let active = applied(id);
                if stage == DecodeStage::Ccso && !active
                    && let Some((_, _, point)) = self.ccso_capture(lossless_grid) && (top..bottom).contains(&point.y())
                    && self.core.ccso_params.as_ref().is_none_or(|p| p.ccso_frame_flag != Some(true) || p.planes.get(id.index()).is_some_and(|pl| !pl.ccso_planes))
                { capture.record_ccso(CcsoEvidence::PlaneDisabled); }
                capture.record_stage(stage, id, rect, active, |x, y| plane.row(y)?.get(x).map(|v| i32::from(v.to_u16())));
            }
        };
        pub(crate) fn finish(mut self, writer: Option<FrameSlotWriter<T>>) -> FrozenFrame<T> => {
            let records = self.setup.into_records()?;
            let frame = match writer { Some(w) => self.progress.freeze_workspace(w).map(|()| None), None => Arc::get_mut(&mut self.progress).ok_or_else(lr_pipeline_state_error)?.freeze().map(Some) }?;
            Ok((frame, records))
        };
        pub(crate) fn window_job(setup: &OwnedFilterShell<T>, stripe: usize, frame: &mut FrontierRows<T>, carry: &mut StripeCarry<T>) -> Result<Option<OwnedFilterJob<T>>> => {
            let owner = setup_ref(setup)?;
            if owner.ready_stripe(stripe, frame.final_luma_rows())?.is_none() { return Ok(None); }
            Ok(Some(OwnedFilterJob { setup: Arc::clone(setup), stripe, window: owner.fill_window(stripe, frame, carry)? }))
        };
    }
}

impl<T: ReconSample> OwnedFilterJob<T> {
    def_fns! {
        pub(crate) const fn stripe(&self) -> usize => self.stripe;
        pub(crate) fn run(self, backend: SimdBackend, external_deblocked: Option<ExternalDeblocked<'_, T>>) -> Result<()> => setup_ref(&self.setup)?.run_window(backend, self.stripe, self.window, external_deblocked);
    }
}

impl<T: ReconSample> OwnedFilterFinish<T> {
    def_fns! {
        pub(crate) fn finish(self, writer: Option<FrameSlotWriter<T>>) -> (FrozenFrame<T>, OwnedFilterShell<T>) => {
            let mut setup = self.setup;
            let result = Arc::get_mut(&mut setup).and_then(Option::take).ok_or_else(lr_pipeline_state_error).and_then(|s| s.finish(writer));
            (result, setup)
        };
    }
}

def_fns! {
    fn setup_ref[T: ReconSample](shell: &OwnedFilterShell<T>) -> Result<&OwnedFilterSetup<T>> => shell.as_ref().as_ref().ok_or_else(lr_pipeline_state_error);
    fn strip_if[T: ReconSample](on: bool, target: Option<&mut DirectPlaneTarget<T>>) -> Option<PlaneStripMut<'_, T>> => on.then(|| target.map(target_strip_mut)).flatten();
    fn prep_lr_plane['a, T: ReconSample](p: usize, plane_id: PlaneId, dest: &'a mut Option<DirectPlaneTarget<T>>, active: bool, (pc, pc_y0, pc_rows): (&'a [T], usize, usize), external_deblocked: Option<ExternalDeblocked<'a, T>>, fringes: &'a StripeFringes<T>, overlap: [Option<PlaneStrip<'a, T>>; 2]) -> Result<LrPreparedPlane<'a, T>> => {
        if p != 0 && !active { return Ok((None, None)); }
        let d = dest.as_mut().ok_or_else(lr_pipeline_state_error)?;
        let (w, stride, fh) = (d.width(), d.stride(), d.frame_height());
        let (cdef, out) = if active {
            (PlaneStrip { samples: pc.get(LR_EDGE_PAD..LR_EDGE_PAD + pc_rows * stride).ok_or_else(lr_pipeline_state_error)?, width: w, stride, frame_height: fh, origin_y: pc_y0, rows: pc_rows }, Some(target_strip_mut(d)))
        } else { (target_strip(d), None) };
        Ok((Some(final_filters::LrPlaneSources { plane_id, cdef, padded: active.then_some(pc), external_deblocked: external_deblocked.and_then(|e| e[p]), fringes, overlap }), out))
    };
    pub(crate) fn intra_edge_filter_strength(w: u32, h: u32, filter_type: u8, delta: i32) -> u8 => {
        const NEVER: u32 = u32::MAX;
        const STEPS: [[[u32; 3]; 5]; 2] = [
            [[56, NEVER, NEVER], [40, NEVER, NEVER], [8, 16, 32], [0, 4, 32], [0; 3]],
            [[40, 64, NEVER], [20, 48, NEVER], [4; 3], [0; 3], [0; 3]],
        ];
        let (d, bucket) = (delta.unsigned_abs(), ((w + h).clamp(1, 33) as usize - 1) / 8);
        STEPS[usize::from(filter_type != 0)][bucket].iter().map(|&step| u8::from(d >= step)).sum()
    };
    pub(crate) fn plane_storage_sizes[T: ReconSample](workspace: &CurrentFrameWorkspace<T>) -> [Option<PlaneSize>; 3] =>
        [PlaneId::Y, PlaneId::U, PlaneId::V].map(|p| workspace.plane(p).ok().map(splot_recon::CurrentFramePlane::storage_size));
    fn advance_deblock_for_stripe[T: ReconSample](backend: SimdBackend, sections: Option<&mut FrameDeblock>, source: &mut FrontierRows<T>, range: &(usize, usize), margin: usize, subsampling_y: usize, bit_depth: BitDepth) -> Result<()> => {
        let needed = range.1 + (margin << subsampling_y);
        let Some(sections) = sections else { return Ok(()); };
        sections.advance_source(backend, source, needed.saturating_add(DEBLOCK_PASS_1_REACH << subsampling_y).div_ceil(MI_SIZE), bit_depth).map_err(|_| lr_pipeline_state_error())?;
        (sections.final_luma_rows(subsampling_y) >= needed.min(sections.luma_rows())).then_some(()).ok_or_else(lr_pipeline_state_error)
    };
    pub(crate) fn deblock_prepare_error(error: &DeblockError) -> crate::error::DecodeError => match error {
        DeblockError::Allocation { plane, context } => filter_error(Some(*plane), context),
        _ => lr_pipeline_state_error(),
    };
    fn filter_error(plane: Option<PlaneId>, context: &'static str) -> crate::error::DecodeError =>
        plane.map_or_else(lr_pipeline_state_error, |plane| ReconError::WorkspaceAllocationFailed { plane, context }.into());
    fn ccso_filter_error(error: &CcsoError) -> crate::error::DecodeError => match error {
        CcsoError::Allocation(p) => filter_error(Some(*p), "CCSO lookup table"),
        _ => lr_pipeline_state_error(),
    };
    pub(crate) fn lr_pipeline_state_error() -> crate::error::DecodeError => crate::error::DecodeHeaderStateError::InvalidLoopRestorationFilterState.into();
    pub(crate) fn chroma_transform_deblock_block(x: usize, y: usize, chroma_tx: usize, shape: Option<TxShape>, (sub_x, sub_y): (u32, u32), qindex: u16, lossless: bool) -> Option<DeblockBlock> => {
        let shape = shape.or_else(|| TxShape::from_tx_size(chroma_tx))?;
        let (scale_x, scale_y) = (1usize.checked_shl(sub_x)?, 1usize.checked_shl(sub_y)?);
        let (r, c) = ((y / MI_SIZE).saturating_mul(scale_y), (x / MI_SIZE).saturating_mul(scale_x));
        Some(DeblockBlock {
            r: r as u16, c: c as u16, n4w: shape.width4().saturating_mul(scale_x) as u8, n4h: shape.height4().saturating_mul(scale_y) as u8,
            tx: chroma_tx as u8, flags: DeblockBlock::flags(Some(false), lossless), qindex, prediction: DeblockPredictionUnit::new(r, c), sub_pu_size: None,
        })
    };
}

mod final_filters;
pub use final_filters::clipped_lr_source_block;

#[cfg(test)]
mod bru_audit {
    use super::*;
    use crate::bitstream::tile_payload::WienerNsLrSourceBlock;
    #[derive(Default)]
    pub(super) struct Capture(Vec<WienerNsLrSourceBlock>);
    impl Capture {
        def_fns! {
            pub(super) fn new() -> Self => Self(Vec::new());
            pub(super) fn push(&mut self, b: WienerNsLrSourceBlock) => { if has_bru_lr_audit_sink() { self.0.push(b); } };
            pub(super) fn finish(&mut self, (core, disable): (&FrameHeaderCore, bool), mi: (usize, usize), bru: Option<&crate::filters::bru::BruModeMap>, gdf: Option<&GdfBlockGrid>, sub: (usize, usize), blocks: Vec<WienerNsLrSourceBlock>) -> Result<Vec<WienerNsLrSourceBlock>> =>
                filter_frame((core, disable), mi, bru, gdf, sub, blocks).inspect(|out| { if has_bru_lr_audit_sink() { record_bru_lr_audit(core, disable, mi.0, mi.1, bru, gdf, core::mem::take(&mut self.0), out); } });
        }
    }
    def_fns! {
        pub(super) fn filter_frame((core, disable): (&FrameHeaderCore, bool), mi: (usize, usize), bru: Option<&crate::filters::bru::BruModeMap>, gdf: Option<&GdfBlockGrid>, sub: (usize, usize), blocks: Vec<WienerNsLrSourceBlock>) -> Result<Vec<WienerNsLrSourceBlock>> => {
            let pre = has_bru_lr_audit_sink().then(|| blocks.clone());
            let out = final_filters::filter_lr_source_blocks_for_bru(blocks, bru, sub)?;
            if let Some(p) = pre { record_bru_lr_audit(core, disable, mi.0, mi.1, bru, gdf, p, &out); }
            Ok(out)
        };
    }
}

#[cfg(not(test))]
mod bru_audit {
    use super::*;
    use crate::bitstream::tile_payload::WienerNsLrSourceBlock;
    #[derive(Default)]
    pub(super) struct Capture;
    impl Capture {
        def_fns! {
            pub(super) const fn new() -> Self => Self;
            pub(super) fn push(&mut self, _: WienerNsLrSourceBlock) => {};
            pub(super) fn finish(&mut self, _: (&FrameHeaderCore, bool), _: (usize, usize), bru: Option<&crate::filters::bru::BruModeMap>, _: Option<&GdfBlockGrid>, sub: (usize, usize), blocks: Vec<WienerNsLrSourceBlock>) -> Result<Vec<WienerNsLrSourceBlock>> => final_filters::filter_lr_source_blocks_for_bru(blocks, bru, sub);
        }
    }
    def_fns! { pub(super) fn filter_frame(_: (&FrameHeaderCore, bool), _: (usize, usize), bru: Option<&crate::filters::bru::BruModeMap>, _: Option<&GdfBlockGrid>, sub: (usize, usize), blocks: Vec<WienerNsLrSourceBlock>) -> Result<Vec<WienerNsLrSourceBlock>> => final_filters::filter_lr_source_blocks_for_bru(blocks, bru, sub); }
}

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
pub(super) fn has_bru_lr_audit_sink() -> bool {
    BRU_LR_AUDIT_SINK.with(|sink| sink.borrow().is_some())
}

#[cfg(test)]
def_fns! {
    pub(super) fn record_bru_lr_audit(core: &FrameHeaderCore, disable_loopfilters_across_tiles: bool, mi_rows: usize, mi_cols: usize, bru_modes: Option<&crate::filters::bru::BruModeMap>, gdf_grid: Option<&crate::filters::gdf::GdfBlockGrid>, pre_bru_blocks: Vec<crate::bitstream::tile_payload::WienerNsLrSourceBlock>, post_bru_blocks: &[crate::bitstream::tile_payload::WienerNsLrSourceBlock]) -> () => {
        use splot_core::headers::frame::FrameRestorationType;
        let mut superblock_modes = Vec::new();
        if let Some(modes) = bru_modes {
            let sb_h4 = (modes.sb_samples() / MI_SIZE).max(1);
            for mi_row in (0..mi_rows).step_by(sb_h4) { for mi_col in (0..mi_cols).step_by(sb_h4) { superblock_modes.push((mi_row, mi_col, modes.mode(mi_row, mi_col))); } }
        }
        let plane_restoration_types = core.lr_params.as_ref().map_or([FrameRestorationType::None; 3], |lr| core::array::from_fn(|p| lr.planes.get(p).map_or(FrameRestorationType::None, |c| c.restoration_type)));
        let (gdf_enabled_units, gdf_total_units) = gdf_grid.map_or((0, 0), crate::filters::gdf::GdfBlockGrid::enabled_unit_counts);
        let record = BruLrFrameAudit {
            use_bru: core.inter.as_ref().and_then(|i| i.use_bru) == Some(true), bru_inactive: core.inter.as_ref().and_then(|i| i.bru_inactive) == Some(true),
            disable_loopfilters_across_tiles, lr_uses_lr: core.lr_params.as_ref().is_some_and(|lr| lr.uses_lr), plane_restoration_types,
            gdf_frame_enable: core.gdf_params.as_ref().is_some_and(|g| g.gdf_frame_enable),
            gdf_per_block: core.gdf_params.as_ref().is_some_and(|g| g.gdf_frame_enable && g.gdf_per_block == Some(true)),
            gdf_enabled_units, gdf_total_units,
            allow_intrabc: super::intrabc_records::frame_allows_intrabc(core), allow_local_intrabc: super::intrabc_records::frame_allows_local_intrabc(core),
            allow_global_intrabc: core.frame_is_intra != Some(false) && core.intrabc.and_then(|p| p.allow_global_intrabc) == Some(true),
            intrabc_block_count: BRU_INTRABC_BLOCKS.with(|c| c.replace(0)), superblock_modes, pre_bru_blocks, post_bru_blocks: post_bru_blocks.to_vec(),
        };
        BRU_LR_AUDIT_SINK.with(|sink| { if let Some(records) = sink.borrow_mut().as_mut() { records.push(record); } });
    };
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
