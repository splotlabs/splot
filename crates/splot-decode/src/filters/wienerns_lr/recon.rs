// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Wiener-NS loop-restoration final-filter sink.
//!
//! [`WienerNsLrReconSink`] wraps a reconstructed [`CurrentFrameWorkspace`] produced
//! by the unified decode engine and runs the shared §7.2 in-loop filter chain
//! (deblock → CDEF → CCSO → loop-restoration) over it via
//! `WienerNsLrReconSink::into_filtered_frame`. The module also exposes the
//! §7.13.2.17 intra edge-filter-strength selection and the §7.17 chroma-transform
//! deblock helper used by the surrounding filter code.

use splot_core::tables::conversion::{TX_HEIGHT_LOG2, TX_WIDTH_LOG2};
use splot_recon::{BitDepth, CurrentFrameWorkspace, DecodedFrame, PlaneId, ReconSample};
use std::sync::Arc;

use crate::Result;
use crate::pipeline::inflight::FrameSlotWriter;
use parking_lot::Mutex;

#[cfg(feature = "block-evidence")]
use crate::block_evidence::{BlockEvidenceState, DecodeStage};

const MI_SIZE: usize = 4;

pub struct WienerNsLrReconSink<T: ReconSample> {
    workspace: Option<CurrentFrameWorkspace<T>>,
    info: splot_recon::DecodedFrameInfo,
    plane_sizes: [Option<splot_recon::PlaneSize>; 3],
    bit_depth: BitDepth,
    #[cfg(feature = "block-evidence")]
    stage_capture: Option<Arc<BlockEvidenceState>>,
    cfl_ds_filter_index: u8,
    luma_width: usize,
    luma_height: usize,
    filter_records: super::FrameFilterRecords,
    cdef_grid: Option<crate::filters::cdef::CdefUnitGrid>,
    ccso_grid: Option<std::sync::Arc<crate::filters::ccso::CcsoUnitGrid>>,
    gdf_grid: Option<crate::filters::gdf::GdfBlockGrid>,
    tx_skip_grid: Option<super::WienerNsLrTxSkipGrid>,
    gdf_reference: Option<crate::filters::gdf::GdfReferenceContext>,
    lossless_grid: Option<crate::filters::lossless::LosslessBlockGrid>,
}

/// One frame's owned final-filter state after reconstruction and deblock have
/// separated their sample ownership.
///
/// Every immutable grid and filter record lives here, so a stripe job with its
/// private input window can run on any worker.
/// The output sink and pending stripe list stay frame-owned until the single
/// terminal freeze consumes this value.
pub(crate) struct OwnedFilterSetup<T: ReconSample> {
    core: Arc<splot_core::headers::frame::FrameHeaderCore>,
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
    ccso_grid: Option<std::sync::Arc<crate::filters::ccso::CcsoUnitGrid>>,
    ccso_config: Option<crate::filters::ccso::CcsoFrameConfig>,
    gdf_grid: Option<crate::filters::gdf::GdfBlockGrid>,
    tx_skip_grid: Option<super::WienerNsLrTxSkipGrid>,
    gdf_reference: Option<crate::filters::gdf::GdfReferenceContext>,
    gdf_active: bool,
    /// The planes whose deblocked window rows a filter of this frame may read.
    ///
    /// A plane is left out only when CDEF is off, no `cdef_overlap_planes`
    /// fringe is built, and the stripe target already holds the
    /// deblocked rows, so CDEF initializes it without a read. Then GDF and
    /// CCSO read only luma, and loop restoration of any plane reads luma and
    /// its own plane.
    window_reads: [bool; 3],
    cdef_units: [Option<splot_recon::CdefUnitFilters>; 8],
    lossless_grid: Option<crate::filters::lossless::LosslessBlockGrid>,
    plane_sizes: [Option<splot_recon::PlaneSize>; 3],
    max_sample_fits: bool,
    lr_source_blocks: Vec<crate::bitstream::tile_payload::WienerNsLrSourceBlock>,
    lr_plane_ends: [usize; 2],
    lr_max_block_height: usize,
    lr_unit_filters: Vec<crate::bitstream::tile_payload::WienerNsLrUnitFilter>,
    ranges: Vec<(usize, usize)>,
    filter_records: super::FrameFilterRecords,
    /// Where the filtered stripes are published: the progress a pipelined
    /// frame's slot already shares, or a private one over an inline frame's
    /// workspace, so both keep one in-place filter path.
    progress: Arc<crate::pipeline::frame_progress::FrameProgress<T>>,
    stripe_state: Mutex<Vec<StripeLifecycle>>,
    deblock_records: Mutex<Option<crate::filters::deblock::OwnedDeblockRecords>>,
    /// Spent stripe windows of a frame that has no decode-wide pool.
    windows: Mutex<Vec<splot_recon::RetiredFramePlanes>>,
}

pub(crate) type OwnedFilterShell<T> = Arc<Option<OwnedFilterSetup<T>>>;

/// A stripe window's planes, and the rows the last CDEF block row reads of
/// each plane that holds only the rows of its first and last block rows.
type WindowPlanes<'a, T> = (
    crate::filters::source::DeblockedPlanes<'a, T>,
    [Option<crate::filters::source::FramePlane<'a, T>>; 3],
);

type ExternalDeblocked<'a, T> = [Option<crate::filters::source::FramePlane<'a, T>>; 3];

type LrBlockRanges = [core::ops::Range<usize>; 3];

struct StripePlan {
    blocks: LrBlockRanges,
    in_place: [bool; 3],
    skip: [bool; 3],
    edges: [bool; 3],
}

type FilledWindow<T> = (crate::filters::source::DeblockedFringes<T>, StripePlan);

type ClaimedStripe<'a, T> = (
    &'a (usize, usize),
    crate::pipeline::frame_progress::DirectStripeLease<T>,
    crate::pipeline::frame_progress::DirectStripeTarget<T>,
);

/// Maximum retired fringe buffers retained per decode pool.
const MAX_SPARE_FRINGES: usize = 64;

/// The terminal freeze's result: the frame of a private sink, or `None` once a
/// slot writer settled it, plus the records handed back to the scratch.
pub(crate) type FrozenFrame<T> = Result<(Option<DecodedFrame<T>>, super::FrameFilterRecords)>;

/// One scheduled stripe with its private deblocked input window.
pub(crate) struct OwnedFilterJob<T: ReconSample> {
    setup: OwnedFilterShell<T>,
    stripe: usize,
    window: FilledWindow<T>,
}

/// The sole setup owner after every scheduled stripe has settled.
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
    let mut strength = 0u8;
    if filter_type == 0 {
        if blk_wh <= 8 {
            if d >= 56 {
                strength = 1;
            }
        } else if blk_wh <= 16 {
            if d >= 40 {
                strength = 1;
            }
        } else if blk_wh <= 24 {
            if d >= 8 {
                strength = 1;
            }
            if d >= 16 {
                strength = 2;
            }
            if d >= 32 {
                strength = 3;
            }
        } else if blk_wh <= 32 {
            strength = 1;
            if d >= 4 {
                strength = 2;
            }
            if d >= 32 {
                strength = 3;
            }
        } else {
            strength = 3;
        }
    } else if blk_wh <= 8 {
        if d >= 40 {
            strength = 1;
        }
        if d >= 64 {
            strength = 2;
        }
    } else if blk_wh <= 16 {
        if d >= 20 {
            strength = 1;
        }
        if d >= 48 {
            strength = 2;
        }
    } else if blk_wh <= 24 {
        if d >= 4 {
            strength = 3;
        }
    } else {
        strength = 3;
    }
    strength
}

/// The three plane storage sizes a filter setup needs from a workspace.
pub(crate) fn plane_storage_sizes<T: ReconSample>(
    workspace: &CurrentFrameWorkspace<T>,
) -> [Option<splot_recon::PlaneSize>; 3] {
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

    /// Builds the sink for a scheduled frame whose workspace remains with
    /// reconstruction until its finalized rows are published for filtering.
    pub(crate) fn for_deferred_filtering(
        info: splot_recon::DecodedFrameInfo,
        plane_sizes: [Option<splot_recon::PlaneSize>; 3],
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

    /// Returns the geometry the frozen frame will report: the filter chain
    /// publishes into a workspace built from this one's metadata, so the
    /// decoded-frame info is known before the samples are filtered.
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

    pub(crate) fn set_ccso_grid(
        &mut self,
        grid: Option<std::sync::Arc<crate::filters::ccso::CcsoUnitGrid>>,
    ) {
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

    /// Builds a filter setup whose progressive output handle is owned by
    /// scheduled row tasks.
    pub(crate) fn into_owned_filter_setup_published(
        self,
        core: Arc<splot_core::headers::frame::FrameHeaderCore>,
        disable_loopfilters_across_tiles: bool,
        progress: Arc<crate::pipeline::frame_progress::FrameProgress<T>>,
    ) -> Result<OwnedFilterSetup<T>> {
        self.into_owned_filter_setup(core, disable_loopfilters_across_tiles, Some(progress))
    }

    pub(crate) fn into_owned_filter_setup(
        mut self,
        core: Arc<splot_core::headers::frame::FrameHeaderCore>,
        disable_loopfilters_across_tiles: bool,
        progress: Option<Arc<crate::pipeline::frame_progress::FrameProgress<T>>>,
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
            (None, Some(workspace)) => Arc::new(
                crate::pipeline::frame_progress::FrameProgress::from_workspace(workspace, None)?,
            ),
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
        backend: splot_core::simd::SimdBackend,
        core: Arc<splot_core::headers::frame::FrameHeaderCore>,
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
}

impl WienerNsLrReconSink<u16> {
    pub fn into_filtered_frame_u16(
        self,
        backend: splot_core::simd::SimdBackend,
        core: Arc<splot_core::headers::frame::FrameHeaderCore>,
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

    /// Runs loop restoration alone over a workspace that already holds the
    /// post-CDEF/CCSO frame while reading § 7.20.2
    /// (`docs/spec/av2/1.0.0/07-decoding-process.md`) rows past each stripe
    /// (and lossless samples) from `deblocked`.
    pub fn into_restored_frame(
        self,
        backend: splot_core::simd::SimdBackend,
        mut core: splot_core::headers::frame::FrameHeaderCore,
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
                    external_deblocked[index] = Some(
                        crate::filters::source::FramePlane::strided(
                            plane.samples(),
                            (size.width(), size.height()),
                            plane.stride_samples(),
                            0,
                            size.height(),
                        )
                        .ok_or_else(lr_pipeline_state_error)?,
                    );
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

/// Deblocks a reconstructed frame stripe by stripe and hands each stripe's
/// filter job out as soon as its input window is final, so a scheduler runs
/// the stripes concurrently while the deblock continues below them.
pub(crate) struct OwnedFilterFrontier<T: ReconSample> {
    setup: OwnedFilterShell<T>,
    rows: crate::pipeline::frame_progress::FrontierRows<T>,
    deblock: Option<crate::filters::deblock::FrameDeblock>,
    carry: crate::filters::source::DeblockedWindow<T>,
    next: usize,
}

impl<T: ReconSample> OwnedFilterFrontier<T> {
    /// Opens the frontier over the frame's rows, with the deblock owning the
    /// records it reads.
    ///
    /// # Errors
    /// Returns the state error of a frame whose frontier is already claimed.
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
            .map(crate::filters::source::DeblockedWindow::from_samples)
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

    /// The stripes the frame owes.
    pub(crate) fn stripes(&self) -> usize {
        self.setup
            .as_ref()
            .as_ref()
            .map_or(0, |setup| setup.ranges.len())
    }

    fn deblock_next_stripe(
        &mut self,
        backend: splot_core::simd::SimdBackend,
    ) -> Result<Option<usize>> {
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

    /// Deblocks up to the next stripe's window and returns that stripe's job,
    /// or `None` once every stripe is out.
    ///
    /// # Errors
    /// Returns the deblock's or the window copy's own diagnostic.
    pub(crate) fn advance(
        &mut self,
        backend: splot_core::simd::SimdBackend,
    ) -> Result<Option<OwnedFilterJob<T>>> {
        let Some(stripe) = self.deblock_next_stripe(backend)? else {
            return Ok(None);
        };
        let job =
            OwnedFilterSetup::window_job(&self.setup, stripe, &mut self.rows, &mut self.carry)?
                .ok_or_else(lr_pipeline_state_error)?;
        Ok(Some(job))
    }

    pub(crate) fn run_inline(
        self,
        backend: splot_core::simd::SimdBackend,
    ) -> Result<OwnedFilterFinish<T>> {
        self.run_inline_with(backend, None)
    }

    fn run_inline_with(
        mut self,
        backend: splot_core::simd::SimdBackend,
        external_deblocked: Option<ExternalDeblocked<'_, T>>,
    ) -> Result<OwnedFilterFinish<T>> {
        while let Some(stripe) = self.deblock_next_stripe(backend)? {
            let setup = self
                .setup
                .as_ref()
                .as_ref()
                .ok_or_else(lr_pipeline_state_error)?;
            setup.run_inline_stripe(
                backend,
                stripe,
                &mut self.rows,
                &mut self.carry,
                external_deblocked,
            )?;
        }
        self.finish()
    }

    /// Hands the deblock records back and transfers the setup to the freeze,
    /// once every stripe job ran.
    ///
    /// # Errors
    /// Returns the state error of a deblock that did not finish.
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
    /// Transfers deblock geometry to the incremental deblock owner after every
    /// setup grid that reads it has been derived.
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
            cdef_grid: self.cdef_grid.as_ref(),
            ccso_grid: self.ccso_grid.as_deref(),
            gdf_grid: self.gdf_grid.as_ref(),
            tx_skip_grid: self.tx_skip_grid.as_ref(),
            gdf_reference: self.gdf_reference,
            lossless_grid: self.lossless_grid.as_ref(),
            plane_sizes: self.plane_sizes,
            max_sample_fits: self.max_sample_fits,
        }
    }

    /// Returns the ordered luma ranges this frame still owes.
    pub(crate) fn stripe_ranges(&self) -> &[(usize, usize)] {
        &self.ranges
    }

    fn one_tile_row(&self) -> bool {
        self.core
            .tile_info
            .as_ref()
            .is_none_or(|tile| tile.mi_row_starts.len() <= 2)
    }

    /// A stripe cut short by an internal tile row can read post-CCSO rows
    /// across that boundary when § 7.20.1 permits filtering across tiles.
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

    /// The plane rows a stripe's window holds past each end of the stripe.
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
        let (start, end) = self.stripe_bounds(stripe)?;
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

    fn take_spare_planes(&self) -> Option<splot_recon::FramePlaneSamples<T>> {
        self.spare_windows()
            .lock()
            .pop()
            .map(|mut spent| T::reclaim_planes(&mut spent))
    }

    fn give_spare_planes(&self, samples: splot_recon::FramePlaneSamples<T>) {
        let mut windows = self.spare_windows().lock();
        if windows.len() < MAX_SPARE_FRINGES && windows.try_reserve(1).is_ok() {
            windows.push(T::retire_planes(samples));
        }
    }

    fn give_fringes(&self, fringes: crate::filters::source::DeblockedFringes<T>) {
        self.give_spare_planes(fringes.into_samples());
    }

    fn stripe_plan(&self, range: (usize, usize)) -> StripePlan {
        let blocks = self.lr_block_ranges(range);
        let active_lr = blocks.each_ref().map(|rows| !rows.is_empty());
        let in_place = self.stripe_in_place(range, active_lr);
        let [all, chroma, luma] = in_place;
        let skip = [all || luma, chroma, chroma];
        let edges = self.edge_planes(range, active_lr, skip);
        StripePlan {
            blocks,
            in_place,
            skip,
            edges,
        }
    }

    /// Saves only the inter-stripe overlap border rows (`margin` rows above and
    /// below the stripe) so `FILTER` workers can lazily materialize the window
    /// from untouched interior frame rows regardless of execution order.
    fn fill_window(
        &self,
        stripe: usize,
        frame: &mut crate::pipeline::frame_progress::FrontierRows<T>,
        carry: &mut crate::filters::source::DeblockedWindow<T>,
    ) -> Result<FilledWindow<T>> {
        let range = self
            .ready_stripe(stripe, frame.final_luma_rows())?
            .ok_or_else(lr_pipeline_state_error)?;
        let plan = self.stripe_plan(range);
        let mut fringes = self
            .take_spare_planes()
            .map(crate::filters::source::DeblockedFringes::from_samples)
            .unwrap_or_default();
        if let Err(error) = fringes.capture_fringes(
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

    /// The planes whose window holds only the rows the first and the last
    /// CDEF block row of the stripe read: no cross-tile fringe, and loop restoration
    /// filters the plane in the stripe, so CDEF reads the deblocked rows
    /// inside the stripe from its target before loop restoration writes it,
    /// with the CDEF output in the samples it does not filter. CDEF reads U
    /// and V at one offset, so both chroma planes or neither. A frame with a
    /// lossless segment keeps the full window: loop restoration copies its
    /// lossless samples from the deblocked rows inside the stripe.
    fn edge_planes(
        &self,
        range: (usize, usize),
        active_lr: [bool; 3],
        skip: [bool; 3],
    ) -> [bool; 3] {
        let lossless = self
            .core
            .lossless_info
            .as_ref()
            .is_some_and(|lossless| lossless.has_lossless_segment);
        if lossless || self.tile_row_fringes(range).contains(&true) {
            return [false; 3];
        }
        let [luma, u, v] = core::array::from_fn(|index| active_lr[index] && !skip[index]);
        [luma, u && v, u && v]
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

    #[cfg_attr(not(feature = "block-evidence"), expect(clippy::unused_self))]
    fn capture_active(&self) -> bool {
        #[cfg(feature = "block-evidence")]
        {
            self.stage_capture
                .as_ref()
                .and_then(|capture| capture.stage_region())
                .is_some()
        }
        #[cfg(not(feature = "block-evidence"))]
        {
            false
        }
    }

    fn finish_window_stripe(
        &self,
        backend: splot_core::simd::SimdBackend,
        stripe: usize,
        range: &(usize, usize),
        (window, external_deblocked): (
            &crate::filters::source::DeblockedWindow<T>,
            Option<ExternalDeblocked<'_, T>>,
        ),
        (target, direct): (
            crate::pipeline::frame_progress::DirectStripeTarget<T>,
            crate::pipeline::frame_progress::DirectStripeLease<T>,
        ),
        (blocks, in_place): (LrBlockRanges, [bool; 3]),
    ) -> Result<()> {
        let planes = window.planes().ok_or_else(lr_pipeline_state_error)?;
        let lower = [PlaneId::Y, PlaneId::U, PlaneId::V].map(|plane| window.lower(plane));
        let frame = self.run_planes(
            backend,
            range,
            (&(planes, lower), external_deblocked),
            target,
            blocks,
            in_place,
        )?;
        self.publish(stripe, frame, direct)
    }

    /// Fills, filters, and publishes one sequential inline stripe using a
    /// single reused `window` (zero per-stripe pool locks, `Arc` clones, or
    /// fringe double-copies).
    fn run_inline_stripe(
        &self,
        backend: splot_core::simd::SimdBackend,
        stripe: usize,
        frame: &mut crate::pipeline::frame_progress::FrontierRows<T>,
        window: &mut crate::filters::source::DeblockedWindow<T>,
        external_deblocked: Option<ExternalDeblocked<'_, T>>,
    ) -> Result<()> {
        let range = self
            .ready_stripe(stripe, frame.final_luma_rows())?
            .ok_or_else(lr_pipeline_state_error)?;
        let plan = self.stripe_plan(range);
        window.fill_inline(
            frame,
            range,
            self.window_margin(),
            self.window_reads,
            plan.skip,
            plan.edges,
        )?;
        let (range, direct, mut target) = self.claim_direct_stripe(stripe)?;
        if plan.in_place[0] && !self.capture_active() {
            return self.publish(stripe, take_all_in_place(&mut target)?, direct);
        }
        self.finish_window_stripe(
            backend,
            stripe,
            range,
            (window, external_deblocked),
            (target, direct),
            (plan.blocks, plan.in_place),
        )
    }

    /// Claims, lazily materializes the input window into worker-local scratch,
    /// filters, and publishes one stripe.
    fn run_window(
        &self,
        backend: splot_core::simd::SimdBackend,
        stripe: usize,
        (fringes, plan): FilledWindow<T>,
    ) -> Result<()> {
        let (range, direct, mut target) = match self.claim_direct_stripe(stripe) {
            Ok(claimed) => claimed,
            Err(error) => {
                self.give_fringes(fringes);
                return Err(error);
            }
        };
        if plan.in_place[0] && !self.capture_active() {
            self.give_fringes(fringes);
            return self.publish(stripe, take_all_in_place(&mut target)?, direct);
        }
        crate::filters::source::with_worker_deblocked_window(|window| {
            let materialized = window.materialize_from_fringes(
                &fringes,
                &target,
                *range,
                self.window_margin(),
                self.window_reads,
                plan.skip,
                plan.edges,
                self.subsampling.1,
            );
            self.give_fringes(fringes);
            materialized?;
            self.finish_window_stripe(
                backend,
                stripe,
                range,
                (window, None),
                (target, direct),
                (plan.blocks, plan.in_place),
            )
        })
    }

    fn stripe_bounds(&self, stripe: usize) -> Result<(usize, usize)> {
        self.ranges
            .get(stripe)
            .copied()
            .ok_or_else(lr_pipeline_state_error)
    }

    /// Restores the moved deblock vectors exactly once before terminal freeze.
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

    fn publish(
        &self,
        stripe: usize,
        frame: final_filters::FilteredStripe<T>,
        direct: crate::pipeline::frame_progress::DirectStripeLease<T>,
    ) -> Result<()> {
        let chain = self.chain();
        chain.validate_filter_stripe(PlaneId::Y, &frame.y)?;
        if let Some(plane) = frame.u.as_ref() {
            chain.validate_filter_stripe(PlaneId::U, plane)?;
        }
        if let Some(plane) = frame.v.as_ref() {
            chain.validate_filter_stripe(PlaneId::V, plane)?;
        }
        {
            let mut state = self.stripe_state.lock();
            let Some(lifecycle) = state.get_mut(stripe) else {
                return Err(lr_pipeline_state_error());
            };
            if *lifecycle != StripeLifecycle::Claimed {
                return Err(lr_pipeline_state_error());
            }
            *lifecycle = StripeLifecycle::Submitted;
        }
        if !frame.y.is_direct()
            || frame.u.as_ref().is_some_and(|plane| !plane.is_direct())
            || frame.v.as_ref().is_some_and(|plane| !plane.is_direct())
        {
            return Err(lr_pipeline_state_error());
        }
        drop(frame);
        direct
            .submit()
            .then_some(())
            .ok_or_else(lr_pipeline_state_error)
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

    /// Tile MI starts when § 7.5's in-loop filters must stay inside their tile.
    fn tile_starts(&self) -> Option<(&[u32], &[u32])> {
        if !self.disable_loopfilters_across_tiles {
            return None;
        }
        self.core
            .tile_info
            .as_ref()
            .map(|tile| (tile.mi_row_starts.as_ref(), tile.mi_col_starts.as_ref()))
    }

    #[cfg(feature = "block-evidence")]
    fn capture_filter(
        &self,
        stage: DecodeStage,
        range: (usize, usize),
        applied: bool,
        plane: Option<crate::filters::source::FramePlane<'_, T>>,
    ) {
        let Some(capture) = &self.stage_capture else {
            return;
        };
        let Some((id, _)) = capture.stage_region() else {
            return;
        };
        let Some(plane) = plane else { return };
        let scale = 1
            << (if id == PlaneId::Y {
                0
            } else {
                self.subsampling.1
            });
        let top = range.0 / scale;
        let bottom = range.1.div_ceil(scale);
        if let Ok(rect) = splot_recon::PlaneRect::new(0, top, plane.width(), bottom - top) {
            capture.record_stage(stage, id, rect, applied, |x, y| {
                plane.row(y)?.get(x).map(|value| i32::from(value.to_u16()))
            });
        }
    }

    #[cfg(feature = "block-evidence")]
    fn capture_cdef_ccso(
        &self,
        stage: DecodeStage,
        range: (usize, usize),
        cdef: &crate::filters::cdef::CdefFrame<'_, T>,
        applied: impl FnOnce(PlaneId) -> bool,
    ) {
        let Some((plane, _)) = self
            .stage_capture
            .as_ref()
            .and_then(|capture| capture.stage_region())
        else {
            return;
        };
        let filtered = match plane {
            PlaneId::Y => Some(&cdef.filtered_y),
            PlaneId::U => cdef.filtered_u.as_ref(),
            PlaneId::V => cdef.filtered_v.as_ref(),
        };
        self.capture_filter(
            stage,
            range,
            applied(plane),
            filtered.and_then(|filtered| filtered.view().ok()),
        );
    }

    #[expect(clippy::too_many_arguments)]
    fn cdef_ccso_range<'d>(
        &self,
        backend: splot_core::simd::SimdBackend,
        deblocked: crate::filters::source::DeblockedPlanes<'d, T>,
        chain: &StripeChain<'_>,
        start: usize,
        end: usize,
        target: Option<crate::pipeline::frame_progress::DirectStripeTarget<T>>,
        luma_output: bool,
    ) -> Result<crate::filters::cdef::CdefFrame<'d, T>> {
        #[cfg(feature = "block-evidence")]
        let primary = target.is_some()
            && self
                .stage_capture
                .as_ref()
                .and_then(|capture| capture.stage_region())
                .is_some_and(|(plane, _)| luma_output || plane != PlaneId::Y);
        let mut cdef = crate::filters::cdef::cdef_stripe_into(
            backend,
            deblocked,
            self.cdef_strengths.as_deref(),
            &self.cdef_units,
            chain.cdef_grid,
            self.cdef_skip_grid.as_ref(),
            chain.lossless_grid,
            (self.mi_rows, self.mi_cols),
            self.subsampling,
            self.bit_depth,
            self.tile_starts(),
            start,
            end,
            target,
            luma_output,
        )
        .map_err(|error| match error {
            crate::filters::cdef::CdefError::Allocation(plane) => Some(plane),
            _ => None,
        })
        .map_err(|plane| filter_error(plane, "CDEF stripe output"))?;
        #[cfg(feature = "block-evidence")]
        if primary {
            self.capture_cdef_ccso(DecodeStage::Cdef, (start, end), &cdef, |plane| {
                let identity = crate::filters::cdef::cdef_stripe_identity(
                    self.cdef_strengths.as_deref(),
                    chain.cdef_grid,
                    self.cdef_skip_grid.as_ref(),
                    (self.mi_rows, self.mi_cols),
                    (start, end),
                );
                !identity[usize::from(plane != PlaneId::Y)]
            });
        }
        if let Some((grid, config)) = chain.ccso_grid.zip(self.ccso_config.as_ref()) {
            crate::filters::ccso::ccso_stripe(
                backend,
                &mut cdef,
                grid,
                config,
                chain.lossless_grid,
                self.tile_starts(),
                self.filter_records.bru_modes.as_deref(),
            )
            .map_err(|error| ccso_filter_error(&error))?;
        }
        #[cfg(feature = "block-evidence")]
        if primary {
            self.capture_cdef_ccso(DecodeStage::Ccso, (start, end), &cdef, |plane| {
                chain
                    .ccso_grid
                    .and(self.ccso_config.as_ref())
                    .is_some_and(|config| config.filters_plane(plane))
            });
        }
        Ok(cdef)
    }

    /// Builds the post-CCSO rows GDF and § 7.20.2 read outside this stripe.
    ///
    /// § 7.20.1 clips a stripe to its tile row, but § 7.20.2 still sources the
    /// in-stripe filter neighbourhood from `CdefFrame`, so a stripe abutting a
    /// tile row boundary needs rows the stripe itself never covers.
    /// Ranges are aligned to CDEF's `STEP4 * MI_SIZE` step on both ends; rows
    /// the stripe already holds are resolved from it first, so any overlap
    /// between the two is redundant rather than wrong. `GDF_READ_RADIUS` is the
    /// widest of the stripe-crossing readers, so one fringe serves them all.
    fn cdef_overlap_planes(
        &self,
        backend: splot_core::simd::SimdBackend,
        deblocked: crate::filters::source::DeblockedPlanes<'_, T>,
        chain: &StripeChain<'_>,
        start: usize,
        end: usize,
    ) -> Result<final_filters::CdefOverlap<T>> {
        const CDEF_START_ALIGN: usize = 8;
        let mut overlap = final_filters::CdefOverlap::default();
        let [above, below] = self.tile_row_fringes((start, end));
        if !above && !below {
            return Ok(overlap);
        }
        let frame_height = self.ranges.last().map_or(0, |&(_, last_end)| last_end);
        let push_range = |overlap: &mut final_filters::CdefOverlap<T>,
                          range_start: usize,
                          range_end: usize|
         -> Result<()> {
            let fringe = self.cdef_ccso_range(
                backend,
                deblocked,
                chain,
                range_start,
                range_end,
                None,
                true,
            )?;
            overlap.y.push(fringe.filtered_y);
            overlap.u.extend(fringe.filtered_u);
            overlap.v.extend(fringe.filtered_v);
            Ok(())
        };
        let back_start = start.saturating_sub(crate::filters::gdf::GDF_READ_RADIUS)
            / CDEF_START_ALIGN
            * CDEF_START_ALIGN;
        if above && back_start < start {
            push_range(&mut overlap, back_start, start)?;
        }
        let forward_start = end / CDEF_START_ALIGN * CDEF_START_ALIGN;
        let forward_end = end
            .saturating_add(crate::filters::gdf::GDF_READ_RADIUS)
            .next_multiple_of(CDEF_START_ALIGN)
            .min(frame_height);
        if below && forward_end > end && forward_start < forward_end {
            push_range(&mut overlap, forward_start, forward_end)?;
        }
        Ok(overlap)
    }

    /// Whether no filter changes stripe `(start, end)`, whether none changes
    /// its chroma planes, so their targets keep the deblocked rows, and
    /// whether none changes its luma and the chroma filters read no luma past
    /// the stripe, so the luma target serves as the deblocked luma.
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

    fn run_planes(
        &self,
        backend: splot_core::simd::SimdBackend,
        &(start, end): &(usize, usize),
        (&(deblocked, lower), external_deblocked): (
            &WindowPlanes<'_, T>,
            Option<ExternalDeblocked<'_, T>>,
        ),
        mut target: crate::pipeline::frame_progress::DirectStripeTarget<T>,
        blocks: LrBlockRanges,
        [all_in_place, chroma_in_place, luma_in_place]: [bool; 3],
    ) -> Result<final_filters::FilteredStripe<T>> {
        let chain = self.chain();
        #[cfg(feature = "block-evidence")]
        if let Some((plane, _)) = self
            .stage_capture
            .as_ref()
            .and_then(|capture| capture.stage_region())
        {
            let views = [Some(deblocked.y), deblocked.u, deblocked.v];
            let direct = target
                .get(plane)
                .filter(|dest| dest.holds_deblocked())
                .and_then(crate::pipeline::frame_progress::DirectPlaneTarget::rows);
            let view = direct.or(views[plane.index()]);
            let deb = self.core.deblocking_filter_params.is_some_and(|params| {
                let switches = params.apply_deblocking_filter;
                match plane {
                    PlaneId::Y => switches[0] || switches[1],
                    PlaneId::U => switches[2],
                    PlaneId::V => switches[3],
                }
            });
            self.capture_filter(DecodeStage::Deblock, (start, end), deb, view);
            if all_in_place
                || (luma_in_place && plane == PlaneId::Y)
                || (chroma_in_place && plane != PlaneId::Y)
            {
                for stage in [
                    DecodeStage::Cdef,
                    DecodeStage::Ccso,
                    DecodeStage::Restoration,
                    DecodeStage::Gdf,
                ] {
                    self.capture_filter(stage, (start, end), false, view);
                }
            }
        }
        if all_in_place {
            return take_all_in_place(&mut target);
        }
        let chroma = if chroma_in_place {
            Some([
                take_in_place_plane(&mut target, PlaneId::U)?,
                take_in_place_plane(&mut target, PlaneId::V)?,
            ])
        } else {
            None
        };
        if luma_in_place {
            let luma = take_in_place_plane(&mut target, PlaneId::Y)?
                .ok_or_else(lr_pipeline_state_error)?;
            let deblocked = crate::filters::source::DeblockedPlanes {
                y: luma.view().map_err(|_| lr_pipeline_state_error())?,
                ..deblocked
            };
            let crate::filters::cdef::CdefFrame {
                filtered_u: u,
                filtered_v: v,
                ..
            } =
                self.cdef_ccso_range(backend, deblocked, &chain, start, end, Some(target), false)?;
            #[cfg(feature = "block-evidence")]
            if let Some((plane, _)) = self
                .stage_capture
                .as_ref()
                .and_then(|capture| capture.stage_region())
            {
                let filtered = match plane {
                    PlaneId::Y => None,
                    PlaneId::U => u.as_ref(),
                    PlaneId::V => v.as_ref(),
                };
                self.capture_filter(
                    DecodeStage::Restoration,
                    (start, end),
                    false,
                    filtered.and_then(|filtered| filtered.view().ok()),
                );
                self.capture_filter(
                    DecodeStage::Gdf,
                    (start, end),
                    false,
                    filtered.and_then(|filtered| filtered.view().ok()),
                );
            }
            return Ok(final_filters::FilteredStripe { y: luma, u, v });
        }
        let deblocked = if chroma_in_place {
            crate::filters::source::DeblockedPlanes {
                u: None,
                v: None,
                ..deblocked
            }
        } else {
            deblocked
        };
        let plane_blocks = blocks.map(|range| &self.lr_source_blocks[range]);
        let active_lr = plane_blocks.map(|runs| !runs.is_empty());
        let edges = lower.map(|plane| plane.is_some());
        let lr_copies: [bool; 3] = core::array::from_fn(|index| {
            edges[index]
                || active_lr[index]
                    && !target
                        .get([PlaneId::Y, PlaneId::U, PlaneId::V][index])
                        .is_some_and(
                            crate::pipeline::frame_progress::DirectPlaneTarget::holds_deblocked,
                        )
        });
        let (cdef_target, lr_target) = target.split(lr_copies);
        let lr_initializations = final_filters::lr_initializations(active_lr, &lr_target);
        let planes = [Some(deblocked.y), deblocked.u, deblocked.v];
        let mut edged = [None; 3];
        let mut cores = [None; 3];
        for (index, plane) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
            let Some(lower) = lower[index].as_ref() else {
                continue;
            };
            let core = lr_target
                .get(plane)
                .filter(|target| target.holds_deblocked())
                .and_then(crate::pipeline::frame_progress::DirectPlaneTarget::rows)
                .filter(|_| {
                    lr_initializations[index]
                        != crate::filters::source::StripeInitialization::CopyAll
                });
            edged[index] = planes[index].map(|plane| plane.over(lower));
            cores[index] = Some(core.ok_or_else(lr_pipeline_state_error)?);
        }
        let full: [_; 3] = core::array::from_fn(|index| {
            cores[index]
                .zip(edged[index].as_ref())
                .map(|(core, edged)| core.over(edged))
        });
        let cdef = self.cdef_ccso_range(
            backend,
            crate::filters::source::DeblockedPlanes {
                y: full[0].or(planes[0]).ok_or_else(lr_pipeline_state_error)?,
                u: full[1].or(planes[1]),
                v: full[2].or(planes[2]),
            },
            &chain,
            start,
            end,
            Some(cdef_target),
            true,
        )?;
        let cdef = crate::filters::cdef::CdefFrame {
            deblocked_y: external_deblocked
                .and_then(|planes| planes[0])
                .or(edged[0])
                .or(planes[0])
                .ok_or_else(lr_pipeline_state_error)?,
            deblocked_u: external_deblocked
                .map_or_else(|| edged[1].or(planes[1]), |planes| planes[1]),
            deblocked_v: external_deblocked
                .map_or_else(|| edged[2].or(planes[2]), |planes| planes[2]),
            filtered_y: cdef.filtered_y,
            filtered_u: cdef.filtered_u,
            filtered_v: cdef.filtered_v,
        };
        let cdef_overlap = if self.gdf_active || active_lr.contains(&true) {
            self.cdef_overlap_planes(backend, deblocked, &chain, start, end)?
        } else {
            final_filters::CdefOverlap::default()
        };
        let mut frame = chain.apply_lr_stripe(
            backend,
            &self.core,
            cdef,
            &cdef_overlap,
            plane_blocks,
            &self.lr_unit_filters,
            final_filters::LrStripeOutput {
                active_planes: active_lr,
                initializations: lr_initializations,
                target: lr_target,
            },
        )?;
        #[cfg(feature = "block-evidence")]
        if let Some((plane, _)) = self
            .stage_capture
            .as_ref()
            .and_then(|capture| capture.stage_region())
        {
            let filtered = match plane {
                PlaneId::Y => Some(frame.post_lr_y.as_ref().unwrap_or(&frame.cdef_y)),
                PlaneId::U => frame.post_lr_u.as_ref().or(frame.cdef_u.as_ref()),
                PlaneId::V => frame.post_lr_v.as_ref().or(frame.cdef_v.as_ref()),
            };
            self.capture_filter(
                DecodeStage::Restoration,
                (start, end),
                active_lr[plane.index()],
                filtered.and_then(|filtered| filtered.view().ok()),
            );
        }
        if self.gdf_active {
            let (separate_cdef_luma, output_luma) =
                if let Some(post_lr_y) = frame.post_lr_y.as_mut() {
                    (Some(&frame.cdef_y), post_lr_y)
                } else {
                    (None, &mut frame.cdef_y)
                };
            crate::filters::gdf::apply_stripe(
                backend,
                &self.core,
                frame.deblocked_y,
                separate_cdef_luma,
                &cdef_overlap.y,
                output_luma,
                chain.gdf_grid,
                chain.lossless_grid,
                self.bit_depth,
                self.disable_loopfilters_across_tiles,
                chain.gdf_reference,
                self.filter_records.bru_modes.as_deref(),
            )?;
        }
        let mut filtered = frame.into_filtered();
        #[cfg(feature = "block-evidence")]
        if let Some((plane, _)) = self
            .stage_capture
            .as_ref()
            .and_then(|capture| capture.stage_region())
            && !(chroma_in_place && plane != PlaneId::Y)
        {
            let output = match plane {
                PlaneId::Y => Some(&filtered.y),
                PlaneId::U => filtered.u.as_ref(),
                PlaneId::V => filtered.v.as_ref(),
            };
            self.capture_filter(
                DecodeStage::Gdf,
                (start, end),
                self.gdf_active && plane == PlaneId::Y,
                output.and_then(|output| output.view().ok()),
            );
        }
        if let Some([u, v]) = chroma {
            (filtered.u, filtered.v) = (u, v);
        }
        Ok(filtered)
    }

    /// Publishes every completed stripe, then consumes the sole output owner to
    /// freeze exactly once.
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
}

impl<T: ReconSample> OwnedFilterJob<T> {
    /// Stable stripe index used by the scheduler's completion table.
    pub(crate) const fn stripe(&self) -> usize {
        self.stripe
    }

    /// Claims and runs one stripe, then publishes it exactly once.
    pub(crate) fn run(self, backend: splot_core::simd::SimdBackend) -> Result<()> {
        self.setup
            .as_ref()
            .as_ref()
            .ok_or_else(lr_pipeline_state_error)?
            .run_window(backend, self.stripe, self.window)
    }
}

impl<T: ReconSample> OwnedFilterFinish<T> {
    /// Freezes only when this is the last live setup owner.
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

impl<T: ReconSample> OwnedFilterSetup<T> {
    /// Copies one stripe's input window out of the frame once its rows are
    /// final, and wraps it in the stripe's job; `None` while they are not.
    pub(crate) fn window_job(
        setup: &OwnedFilterShell<T>,
        stripe: usize,
        frame: &mut crate::pipeline::frame_progress::FrontierRows<T>,
        carry: &mut crate::filters::source::DeblockedWindow<T>,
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

    /// Transfers terminal ownership to the exactly-once freeze job.
    pub(crate) fn owned_finish(setup: OwnedFilterShell<T>) -> OwnedFilterFinish<T> {
        OwnedFilterFinish { setup }
    }
}

/// The lossless grid of a frame with a lossless segment, laid out from its
/// deblock records.
fn lossless_grid(
    core: &splot_core::headers::frame::FrameHeaderCore,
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
            splot_recon::ReconError::WorkspaceAllocationFailed {
                plane,
                context: "lossless block grid",
            }
            .into()
        }
        crate::filters::lossless::LosslessGridError::Geometry => lr_pipeline_state_error(),
    })
}

/// How many plane rows past each end of a stripe the § 7.2 chain reads.
///
/// CDEF reaches two samples past the stripe and § 7.17 loop restoration clamps
/// its own reads to the stripe it is filtering plus one row. Every read outside
/// the window is refused rather than served from another stripe's rows.
const STRIPE_WINDOW_MARGIN: usize = 2;

/// The extra rows the post-CCSO fringes of a frame with more than one tile row
/// read past each stripe end (`cdef_overlap_planes`).
const TILE_ROW_FRINGE_MARGIN: usize = 8;

/// Deblocks far enough to copy one stripe's finalized input window.
///
/// The private window lets the stripe chain run while deblock continues in
/// place below it.
fn advance_deblock_for_stripe<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    sections: Option<&mut crate::filters::deblock::FrameDeblock>,
    source: &mut crate::pipeline::frame_progress::FrontierRows<T>,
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
            splot_recon::ReconError::WorkspaceAllocationFailed {
                plane: *plane,
                context,
            }
            .into()
        }
        _ => lr_pipeline_state_error(),
    }
}

/// The allocation failure of `plane` in `context`, or the state error.
fn filter_error(plane: Option<PlaneId>, context: &'static str) -> crate::error::DecodeError {
    plane.map_or_else(lr_pipeline_state_error, |plane| {
        splot_recon::ReconError::WorkspaceAllocationFailed { plane, context }.into()
    })
}

fn ccso_filter_error(error: &crate::filters::ccso::CcsoError) -> crate::error::DecodeError {
    let plane = match error {
        crate::filters::ccso::CcsoError::Allocation(plane) => Some(*plane),
        _ => None,
    };
    filter_error(plane, "CCSO lookup table")
}

fn take_in_place_plane<T: ReconSample>(
    target: &mut crate::pipeline::frame_progress::DirectStripeTarget<T>,
    plane: PlaneId,
) -> Result<Option<crate::filters::source::StripePlane<T>>> {
    target
        .take(plane)
        .map(|target| {
            target
                .holds_deblocked()
                .then(|| crate::filters::source::StripePlane::from_target(target))
                .ok_or_else(lr_pipeline_state_error)
        })
        .transpose()
}

fn take_all_in_place<T: ReconSample>(
    target: &mut crate::pipeline::frame_progress::DirectStripeTarget<T>,
) -> Result<final_filters::FilteredStripe<T>> {
    Ok(final_filters::FilteredStripe {
        y: take_in_place_plane(target, PlaneId::Y)?.ok_or_else(lr_pipeline_state_error)?,
        u: take_in_place_plane(target, PlaneId::U)?,
        v: take_in_place_plane(target, PlaneId::V)?,
    })
}

pub fn lr_pipeline_state_error() -> crate::error::DecodeError {
    crate::error::DecodeHeaderStateError::InvalidLoopRestorationFilterState.into()
}

/// Immutable setup state one filter stripe reads alongside its source lease.
pub(crate) struct StripeChain<'a> {
    pub(crate) bit_depth: BitDepth,
    pub(crate) cfl_ds_filter_index: u8,
    pub(crate) luma_width: usize,
    pub(crate) luma_height: usize,
    pub(crate) pixel_format: splot_recon::PixelFormat,
    pub(crate) cdef_grid: Option<&'a crate::filters::cdef::CdefUnitGrid>,
    pub(crate) ccso_grid: Option<&'a crate::filters::ccso::CcsoUnitGrid>,
    pub(crate) gdf_grid: Option<&'a crate::filters::gdf::GdfBlockGrid>,
    pub(crate) tx_skip_grid: Option<&'a super::WienerNsLrTxSkipGrid>,
    pub(crate) gdf_reference: Option<crate::filters::gdf::GdfReferenceContext>,
    pub(crate) lossless_grid: Option<&'a crate::filters::lossless::LosslessBlockGrid>,
    pub(crate) plane_sizes: [Option<splot_recon::PlaneSize>; 3],
    /// Whether the sink's sample type can hold the frame's largest sample,
    /// which the stripe validation reports without naming that type.
    pub(crate) max_sample_fits: bool,
}

#[cfg(test)]
impl<T: ReconSample> WienerNsLrReconSink<T> {
    /// Borrows the sink's stripe-side state, which is what the filter phase
    /// hands the stripes once the deblock has taken the frame.
    pub(crate) fn stripe_chain(&self) -> StripeChain<'_> {
        StripeChain {
            bit_depth: self.bit_depth,
            cfl_ds_filter_index: self.cfl_ds_filter_index,
            luma_width: self.luma_width,
            luma_height: self.luma_height,
            pixel_format: self.info.pixel_format(),
            cdef_grid: self.cdef_grid.as_ref(),
            ccso_grid: self.ccso_grid.as_deref(),
            gdf_grid: self.gdf_grid.as_ref(),
            tx_skip_grid: self.tx_skip_grid.as_ref(),
            gdf_reference: self.gdf_reference,
            lossless_grid: self.lossless_grid.as_ref(),
            plane_sizes: self.plane_sizes,
            max_sample_fits: T::try_from_u16(self.bit_depth.max_sample()).is_ok(),
        }
    }
}

impl StripeChain<'_> {
    fn validate_filter_stripe<T: ReconSample>(
        &self,
        plane: PlaneId,
        stripe: &crate::filters::source::StripePlane<T>,
    ) -> Result<()> {
        let error = || lr_pipeline_state_error();
        let size = self.plane_sizes[plane.index()].ok_or_else(error)?;
        let end_y = stripe.end_y().ok_or_else(error)?;
        if stripe.width() != size.width()
            || stripe.frame_height() != size.height()
            || stripe.origin_y() > end_y
            || end_y > size.height()
            || !self.max_sample_fits
        {
            return Err(error());
        }
        Ok(())
    }
}

impl<T: ReconSample> WienerNsLrReconSink<T> {
    #[cfg(test)]
    fn needs_lr_tx_skip_grid(&self, core: &splot_core::headers::frame::FrameHeaderCore) -> bool {
        super::lr_uses_tx_skip(core)
            && self
                .filter_records
                .lr_source_blocks
                .iter()
                .any(|block| block.plane == PlaneId::Y.index())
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

pub(crate) fn chroma_transform_deblock_block(
    x: usize,
    y: usize,
    chroma_tx: usize,
    log2_dimensions: Option<(u32, u32)>,
    chroma_subsampling: (u32, u32),
    qindex: u16,
    lossless: bool,
) -> Option<crate::filters::deblock::DeblockBlock> {
    let [r, c, n4w, n4h] =
        chroma_transform_cells(x, y, chroma_tx, log2_dimensions, chroma_subsampling)?;
    Some(crate::filters::deblock::DeblockBlock {
        r: r as u16,
        c: c as u16,
        n4w: n4w as u8,
        n4h: n4h as u8,
        tx: chroma_tx as u8,
        skip: false,
        lossless,
        qindex,
        prediction: crate::filters::deblock::DeblockPredictionUnit::new(r, c, chroma_tx),
        sub_pu_size: None,
    })
}

/// The luma mode-info row, column, width and height of the chroma transform
/// block `chroma_tx` (of `log2_dimensions` when given) at plane sample
/// (`x`, `y`), which its deblock record covers.
fn chroma_transform_cells(
    x: usize,
    y: usize,
    chroma_tx: usize,
    log2_dimensions: Option<(u32, u32)>,
    (sub_x, sub_y): (u32, u32),
) -> Option<[usize; 4]> {
    let (log2_width, log2_height) = log2_dimensions.or_else(|| tx_size_log2(chroma_tx))?;
    let (mi_w, mi_h) = mi_extent(log2_width, log2_height);
    let scale_x = 1usize.checked_shl(sub_x)?;
    let scale_y = 1usize.checked_shl(sub_y)?;
    Some([
        (y / MI_SIZE).saturating_mul(scale_y),
        (x / MI_SIZE).saturating_mul(scale_x),
        mi_w.saturating_mul(scale_x),
        mi_h.saturating_mul(scale_y),
    ])
}

fn tx_size_log2(tx_size: usize) -> Option<(u32, u32)> {
    Some((
        *TX_WIDTH_LOG2.get(tx_size)? as u32,
        *TX_HEIGHT_LOG2.get(tx_size)? as u32,
    ))
}

fn mi_extent(log2_width: u32, log2_height: u32) -> (usize, usize) {
    let mi_w = (1usize << log2_width >> 2).max(1);
    let mi_h = (1usize << log2_height >> 2).max(1);
    (mi_w, mi_h)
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
    core: &splot_core::headers::frame::FrameHeaderCore,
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
