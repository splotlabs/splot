// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! In-flight frames as row-scheduled stages: a [`SplitFrame`] per single-tile
//! inter frame, a [`TipFrame`] per TIP output frame, and a [`FinishFrame`]
//! for the filter phase of a frame the driver walked itself.
//!
//! A [`SplitFrame`] runs on the [`RowScheduler`] as eight stages: parse (one
//! superblock row at a time while within the live-unit budget, publishing a
//! unit count as it goes), prepare (the temporal
//! prelude and the per-tile reconstruction state), attach (the filter state
//! the parse settles last), project (one § 7.9.8 temporal band at a time, at
//! most one band ahead of the resolve, each when its reference bands are
//! published), resolve (one projected temporal band at a time), recon (one
//! batch of superblocks at a time, in order, straight into the frame
//! workspace), frontier (one superblock row at a time: in-place deblock behind
//! the lead, then the filter stripes that row releases), and output (the
//! freeze). Readiness is read from the frame's own counters and from the
//! cells its references publish; nothing registers a waiter.
//!
//! Feature tracking: `INFRA-DECODE-FRAME-PIPELINING`.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::{Mutex, RwLock};
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_core::simd::SimdBackend;
use splot_parallel::{Claim, FrameWork, ParallelStage, RowScheduler, RowWake, Stage};
use splot_recon::BitDepth;

use super::PipelineFrame;
use super::inflight::{PendingFinish, PipelineFrameSlot, RefFrameSlot, SpareFramePlanes};
use crate::bitstream::byte_stream::UnitBytes;
use crate::bitstream::tile_payload::FrameQuantizerSnapshot;
use crate::error::DecodeError;
use crate::filters::wienerns_lr::FrameFilterRecords;
use crate::filters::wienerns_lr::recon::OwnedFilterFrontier;
use crate::prediction::inter::{self, ScheduledTileRecon, ScheduledTileWorkspace};
use crate::reference::buffer::RefSlots;
use crate::support::decode_buffers::DecodeBuffers;
use crate::{DecodeOptions, DecodePlannedObu, Result};
use splot_core::span::ByteOffset;

const PARSE: usize = 0;
const PREPARE: usize = 1;
const ATTACH: usize = 2;
const RESOLVE: usize = 3;
const COMMIT: usize = 4;
const FRONTIER: usize = 5;
const OUTPUT: usize = 6;
const PRECOMPUTE: usize = 7;
const FILTER: usize = 8;
const TILE: usize = 9;
const PROJECT: usize = 10;
const UNSET_SEQ: u64 = u64::MAX;

/// Structural live-unit budget across in-flight frames before non-oldest frames
/// pause entropy parsing until commit recycles row buffers.
const fn parse_unit_budget(threads: usize, units_per_row: core::num::NonZeroUsize) -> usize {
    let rows = if threads > 4 {
        threads.saturating_mul(2)
    } else {
        threads.saturating_add(4)
    };
    rows.saturating_mul(units_per_row.get())
}

#[expect(
    clippy::large_enum_variant,
    reason = "ParseState lives inline inside a reusable Arc<SplitFrame> slot"
)]
enum ParseState<T: SplitSample> {
    Armed(SplitFrameInputs<T>),
    Pending(Box<inter::PendingInterWalk>),
}

/// A sample type the decode driver is typed for below its bit-depth boundary.
pub(crate) trait SplitSample: SpareFramePlanes + Send + 'static {
    const BIT_DEPTH: BitDepth;
    fn erase(slot: RefFrameSlot<Self>) -> PipelineFrameSlot;
    fn slot(frame: &PipelineFrame) -> Result<RefFrameSlot<Self>>;
    fn pools(pools: &mut RowPools) -> &mut SamplePools<Self>;
    fn split_work(slot: Arc<SplitFrame<Self>>) -> DecoderWork;
    fn tip_work(slot: Arc<TipFrame<Self>>) -> DecoderWork;
    fn finish_work(slot: Arc<FinishFrame<Self>>) -> DecoderWork;
}

macro_rules! impl_split_sample {
    ($sample:ty, $depth:ident, $slot_fn:ident, $pool_field:ident, $split:ident, $tip:ident, $finish:ident) => {
        impl SplitSample for $sample {
            const BIT_DEPTH: BitDepth = BitDepth::$depth;
            fn erase(slot: RefFrameSlot<Self>) -> PipelineFrameSlot {
                PipelineFrameSlot::$depth(slot)
            }
            fn slot(frame: &PipelineFrame) -> Result<RefFrameSlot<Self>> {
                frame.$slot_fn()
            }
            fn pools(pools: &mut RowPools) -> &mut SamplePools<Self> {
                let (depth, threads, buffers) = (pools.depth, pools.threads, &pools.buffers);
                pools
                    .$pool_field
                    .get_or_insert_with(|| SamplePools::new(depth, threads, buffers))
            }
            fn split_work(slot: Arc<SplitFrame<Self>>) -> DecoderWork {
                DecoderWork::$split(slot)
            }
            fn tip_work(slot: Arc<TipFrame<Self>>) -> DecoderWork {
                DecoderWork::$tip(slot)
            }
            fn finish_work(slot: Arc<FinishFrame<Self>>) -> DecoderWork {
                DecoderWork::$finish(slot)
            }
        }
    };
}

impl_split_sample!(u8, Eight, slot_eight, eight, Split8, Tip8, Finish8);
impl_split_sample!(u16, Ten, slot_ten, ten, Split16, Tip16, Finish16);

/// Concrete handle to an in-flight decode job scheduled onto [`DecoderRowScheduler`].
#[derive(Clone)]
pub(crate) enum DecoderWork {
    Split8(Arc<SplitFrame<u8>>),
    Split16(Arc<SplitFrame<u16>>),
    Tip8(Arc<TipFrame<u8>>),
    Tip16(Arc<TipFrame<u16>>),
    Finish8(Arc<FinishFrame<u8>>),
    Finish16(Arc<FinishFrame<u16>>),
}

const _: () = assert!(core::mem::size_of::<DecoderWork>() <= 2 * core::mem::size_of::<usize>());

pub(crate) type DecoderRowScheduler = RowScheduler<DecoderWork>;

macro_rules! delegate_work {
    ($work:expr, $inner:ident => $body:expr) => {
        match $work {
            DecoderWork::Split8($inner) => $body,
            DecoderWork::Split16($inner) => $body,
            DecoderWork::Tip8($inner) => $body,
            DecoderWork::Tip16($inner) => $body,
            DecoderWork::Finish8($inner) => $body,
            DecoderWork::Finish16($inner) => $body,
        }
    };
}

impl FrameWork for DecoderWork {
    fn claim(&self) -> Option<Claim> {
        delegate_work!(self, frame => frame.claim())
    }

    fn claim_critical(&self) -> Option<Claim> {
        match self {
            Self::Split8(frame) => frame.claim_critical(),
            Self::Split16(frame) => frame.claim_critical(),
            Self::Tip8(frame) => frame.claim_critical(),
            Self::Tip16(frame) => frame.claim_critical(),
            Self::Finish8(_) | Self::Finish16(_) => None,
        }
    }

    fn run(&self, claim: Claim, worker: usize) {
        if let Ok(resolved) = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto)
        {
            self.run_with_backend(resolved.backend(), claim, worker);
        }
    }

    fn done(&self) -> bool {
        delegate_work!(self, frame => frame.done())
    }
}

impl DecoderWork {
    /// Executes one claimed row on the worker's startup-selected backend.
    #[inline]
    pub(crate) fn run_with_backend(&self, backend: SimdBackend, claim: Claim, worker: usize) {
        delegate_work!(self, frame => frame.run_with_backend(backend, claim, worker));
    }
}

/// What the driver settles for one frame before its parse starts.
pub(crate) struct SplitFrameInputs<T: SplitSample> {
    pub(crate) records: FrameFilterRecords,
    pub(crate) candidate: DecodePlannedObu,
    pub(crate) core: Arc<FrameHeaderCore>,
    pub(crate) sequence: Arc<SequenceHeader>,
    pub(crate) reference: Box<inter::InterReferenceState<T>>,
    pub(crate) bit_depth: BitDepth,
    pub(crate) geometry: inter::FrameDecodeGeometry,
    pub(crate) motion: inter::MotionFieldHandle,
    pub(crate) parse_progress: Arc<inter::ParseProgress>,
    pub(crate) quantizer: FrameQuantizerSnapshot,
    pub(crate) products: inter::FrameProductWriters,
    pub(crate) unit: UnitBytes,
    pub(crate) entropy: inter::EntropyDependencies,
    pub(crate) motion_deps: RefSlots<Option<inter::MotionFieldHandle>>,
    pub(crate) finish: PendingFinish<T>,
}

/// The deblock frontier publishes consecutive stripes. Workers claim them
/// in order and can finish them in any order.
#[derive(Default)]
struct FilterStripes {
    published: AtomicUsize,
    next: AtomicUsize,
    remaining: AtomicUsize,
}

impl FilterStripes {
    fn publish(&self, stripe: usize) {
        self.published.store(stripe + 1, Ordering::Release);
    }

    fn claim(&self) -> Option<usize> {
        let end = self.published.load(Ordering::Acquire);
        self.next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |row| {
                (row < end).then_some(row + 1)
            })
            .ok()
    }
}

/// One inter frame's row-scheduled state, reused across frames by its slot.
pub(crate) struct SplitFrame<T: SplitSample> {
    wake: RowWake,
    options: DecodeOptions,
    buffers: Arc<DecodeBuffers>,
    threads: usize,
    frame_seq: AtomicU64,
    units_per_row: core::num::NonZeroUsize,
    parse_budget: usize,
    stages: [Stage; 7],
    precompute: ParallelStage,
    filter: FilterStripes,
    tiles: ParallelStage,
    project: Stage,
    tile_jobs: OnceLock<inter::TileParseJobs>,
    filter_jobs: Mutex<Vec<Option<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>>>,
    filter_error: Mutex<Option<DecodeError>>,
    early_ready: AtomicBool,
    parse_done: AtomicBool,
    prepared: AtomicBool,
    attached: AtomicBool,
    resolved_batches: AtomicUsize,
    awaiting_units: AtomicUsize,
    closed_rows: AtomicUsize,
    output_ready: AtomicBool,
    failed: AtomicBool,
    parse_state: Mutex<Option<ParseState<T>>>,
    motion: Mutex<Option<inter::MotionFieldHandle>>,
    entropy: OnceLock<inter::EntropyDependencies>,
    motion_deps: OnceLock<RefSlots<Option<inter::MotionFieldHandle>>>,
    parse_progress: OnceLock<Arc<inter::ParseProgress>>,
    early: Mutex<Option<inter::InterWalkEarly<T>>>,
    deferred: Mutex<Option<inter::DeferredInterWalk>>,
    pending_filters: Mutex<Option<inter::PendingFilterAttach<T>>>,
    finish: Mutex<Option<PendingFinish<T>>>,
    output_filter: Mutex<Option<crate::filters::wienerns_lr::recon::OwnedFilterFinish<T>>>,
    recon: OnceLock<ScheduledTileRecon<T>>,
    workspace: Mutex<ScheduledTileWorkspace<T>>,
    temporal: Mutex<Arc<inter::TemporalMvContext>>,
    workers: Arc<inter::InterReconScratchPool<T>>,
    scratch: Mutex<Option<inter::InterDecodeScratch<T>>>,
    filter_shell: Mutex<Option<crate::filters::wienerns_lr::recon::OwnedFilterShell<T>>>,
}

impl<T: SplitSample> Drop for SplitFrame<T> {
    fn drop(&mut self) {
        let _ = self.settle_commit();
    }
}

impl<T: SplitSample> SplitFrame<T> {
    pub fn new(
        wake: RowWake,
        options: &DecodeOptions,
        workers: Arc<inter::InterReconScratchPool<T>>,
        buffers: Arc<DecodeBuffers>,
        threads: usize,
    ) -> Self {
        let threads = threads.max(1);
        let units_per_row = core::num::NonZeroUsize::MIN;
        Self {
            wake,
            options: *options,
            buffers,
            threads,
            frame_seq: AtomicU64::new(UNSET_SEQ),
            units_per_row,
            parse_budget: parse_unit_budget(threads, units_per_row),
            stages: core::array::from_fn(|_| Stage::new(0)),
            precompute: ParallelStage::new(),
            filter: FilterStripes::default(),
            tiles: ParallelStage::new(),
            project: Stage::new(0),
            tile_jobs: OnceLock::new(),
            filter_jobs: Mutex::new(Vec::new()),
            filter_error: Mutex::new(None),
            early_ready: AtomicBool::new(false),
            parse_done: AtomicBool::new(false),
            prepared: AtomicBool::new(false),
            attached: AtomicBool::new(false),
            resolved_batches: AtomicUsize::new(0),
            awaiting_units: AtomicUsize::new(0),
            closed_rows: AtomicUsize::new(0),
            output_ready: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            parse_state: Mutex::new(None),
            motion: Mutex::new(None),
            entropy: OnceLock::new(),
            motion_deps: OnceLock::new(),
            parse_progress: OnceLock::new(),
            early: Mutex::new(None),
            deferred: Mutex::new(None),
            pending_filters: Mutex::new(None),
            finish: Mutex::new(None),
            output_filter: Mutex::new(None),
            recon: OnceLock::new(),
            workspace: Mutex::new(ScheduledTileWorkspace::default()),
            temporal: Mutex::new(Arc::new(inter::TemporalMvContext::empty())),
            workers,
            scratch: Mutex::new(None),
            filter_shell: Mutex::new(None),
        }
    }

    /// Returns the slot's storage to its idle state, or `false` while a
    /// reader of the last frame still holds part of it.
    fn reset(&mut self) -> bool {
        let _ = self.settle_commit();
        self.tile_jobs.take();
        self.parse_state.get_mut().take();
        self.motion.get_mut().take();
        self.entropy.take();
        self.motion_deps.take();
        self.parse_progress.take();
        self.early.get_mut().take();
        self.deferred.get_mut().take();
        self.pending_filters.get_mut().take();
        self.finish.get_mut().take();
        self.output_filter.get_mut().take();
        if let Some(recon) = self.recon.take() {
            *self.workspace.get_mut() = recon.retire();
        }
        if Arc::get_mut(self.temporal.get_mut()).is_none() {
            return false;
        }
        let workspace = self.workspace.get_mut();
        if !workspace.producer_storage_reusable() || !workspace.retire_reference_handles() {
            return false;
        }
        for stage in &mut self.stages {
            stage.reset(0);
        }
        self.precompute.reset();
        self.filter = FilterStripes::default();
        self.tiles.reset();
        self.project.reset(0);
        self.filter_jobs.get_mut().clear();
        self.filter_error.get_mut().take();
        *self.early_ready.get_mut() = false;
        *self.parse_done.get_mut() = false;
        *self.prepared.get_mut() = false;
        *self.attached.get_mut() = false;
        *self.resolved_batches.get_mut() = 0;
        *self.awaiting_units.get_mut() = 0;
        *self.closed_rows.get_mut() = 0;
        *self.output_ready.get_mut() = false;
        *self.failed.get_mut() = false;
        true
    }

    /// Loads one frame into an idle slot. The parse stage becomes claimable.
    fn arm(&mut self, mut inputs: SplitFrameInputs<T>) {
        let (_, mi_cols) = inputs.geometry.mi_dimensions();
        let units_per_row =
            core::num::NonZeroUsize::new(mi_cols.div_ceil(inputs.geometry.sb_h4().max(1)))
                .unwrap_or(core::num::NonZeroUsize::MIN);
        self.units_per_row = units_per_row;
        self.parse_budget = parse_unit_budget(self.threads, units_per_row);
        *self.frame_seq.get_mut() = self.buffers.register_commit();
        *self.motion.get_mut() = Some(inputs.motion.clone());
        let _ = self.entropy.set(core::mem::take(&mut inputs.entropy));
        let _ = self
            .motion_deps
            .set(core::mem::take(&mut inputs.motion_deps));
        let _ = self.parse_progress.set(Arc::clone(&inputs.parse_progress));
        self.stages[PARSE].reset(1);
        self.stages[PREPARE].reset(1);
        self.stages[ATTACH].reset(1);
        self.stages[OUTPUT].reset(1);
        *self.parse_state.get_mut() = Some(ParseState::Armed(inputs));
    }

    fn settle_commit(&self) -> bool {
        let seq = self.frame_seq.swap(UNSET_SEQ, Ordering::AcqRel);
        seq != UNSET_SEQ && self.buffers.complete_commit(seq)
    }

    fn parse_budget_allows(&self) -> bool {
        self.buffers
            .is_oldest_commit(self.frame_seq.load(Ordering::Acquire))
            || self.buffers.live_units() < self.parse_budget
    }

    fn notify(&self) {
        self.wake.notify();
    }

    fn recon_state(&self) -> Result<&ScheduledTileRecon<T>> {
        self.recon
            .get()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)
    }

    fn park_pending(&self, pending: Box<inter::PendingInterWalk>) -> bool {
        let mut slot = self.parse_state.lock();
        if self.failed.load(Ordering::Acquire) {
            drop(slot);
            drop(pending);
            self.notify();
            return true;
        }
        *slot = Some(ParseState::Pending(pending));
        false
    }

    fn parse(&self) -> Result<bool> {
        if self.failed.load(Ordering::Acquire) {
            return Ok(true);
        }
        let state = self
            .parse_state
            .lock()
            .take()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        match state {
            ParseState::Pending(mut pending) => {
                if !pending.parse_units_while(self.units_per_row, || {
                    !self.failed.load(Ordering::Acquire) && self.parse_budget_allows()
                })? {
                    return Ok(self.park_pending(pending));
                }
                self.parse_finished((*pending).finish()?)?;
                Ok(true)
            }
            ParseState::Armed(inputs) => {
                let SplitFrameInputs {
                    records,
                    candidate,
                    core,
                    sequence,
                    reference,
                    bit_depth,
                    geometry,
                    motion,
                    parse_progress,
                    quantizer,
                    products,
                    unit,
                    entropy: _,
                    motion_deps: _,
                    finish,
                } = inputs;
                *self.finish.lock() = Some(finish);
                let start = inter::InterFrameStart {
                    records,
                    candidate,
                    core,
                    sequence,
                    options: &self.options,
                    reference,
                    bit_depth,
                    geometry,
                    motion,
                    parse_progress,
                    quantizer,
                    products,
                };
                let (early, mut pending) = {
                    let mut workspace = self.workspace.lock();
                    start.run(unit, &mut workspace)?
                };
                *self.early.lock() = Some(early);
                self.early_ready.store(true, Ordering::Release);
                self.notify();
                if pending.tiles() > 1 {
                    let jobs = pending.into_tile_jobs()?;
                    let tiles = jobs.len();
                    {
                        let _guard = self.deferred.lock();
                        if self.failed.load(Ordering::Acquire) {
                            jobs.fail();
                            return Ok(true);
                        }
                        if self.tile_jobs.set(jobs).is_err() {
                            return Err(inter::invalid_inter_tile_scheduling_state());
                        }
                    }
                    self.tiles.set_rows(tiles);
                    self.notify();
                    return Ok(true);
                }
                if !pending.parse_units_while(self.units_per_row, || {
                    !self.failed.load(Ordering::Acquire) && self.parse_budget_allows()
                })? {
                    return Ok(self.park_pending(Box::new(pending)));
                }
                self.parse_finished(pending.finish()?)?;
                Ok(true)
            }
        }
    }

    fn parse_tile(&self, tile: usize) -> Result<bool> {
        if self.failed.load(Ordering::Acquire) {
            return Ok(true);
        }
        let jobs = self
            .tile_jobs
            .get()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        match jobs.parse_tile(tile, || {
            !self.failed.load(Ordering::Acquire) && self.parse_budget_allows()
        })? {
            inter::TileParseOutcome::Paused => Ok(false),
            inter::TileParseOutcome::TileDone => Ok(true),
            inter::TileParseOutcome::FrameDone(deferred) => {
                self.parse_finished(deferred)?;
                Ok(true)
            }
        }
    }

    fn parse_finished(&self, mut deferred: inter::DeferredInterWalk) -> Result<()> {
        let mut slot = self.deferred.lock();
        if self.failed.load(Ordering::Acquire) {
            drop(slot);
            drop(deferred);
            return Ok(());
        }
        deferred.publish_products()?;
        *slot = Some(deferred);
        self.parse_done.store(true, Ordering::Release);
        Ok(())
    }

    fn prepare(&self) -> Result<()> {
        let early = self
            .early
            .lock()
            .take()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        let finish = self.finish.lock();
        let progress = finish
            .as_ref()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?
            .progress_handle();
        drop(finish);
        let mut scratch = self.scratch.lock().take().unwrap_or_default();
        if let Some(buffers) = progress.buffers() {
            scratch.set_decode_buffers(buffers);
        }
        let (scheduled, pending_filters) = early.prepare_scheduled(
            scratch,
            &mut self.workspace.lock(),
            &mut self.temporal.lock(),
            Arc::clone(&self.workers),
            progress,
        )?;
        if scheduled.resolve_len() == 0 {
            self.resolved_batches
                .store(scheduled.len(), Ordering::Release);
        }
        self.stages[RESOLVE].set_rows(scheduled.resolve_len());
        self.project.set_rows(scheduled.resolve_len());
        self.precompute.set_rows(scheduled.len());
        self.stages[COMMIT].set_rows(scheduled.len());
        self.stages[FRONTIER].set_rows(scheduled.frontier_len());
        self.filter
            .remaining
            .store(scheduled.filter_count(), Ordering::Release);
        self.filter_jobs
            .lock()
            .resize_with(scheduled.filter_count(), || None);
        *self.pending_filters.lock() = Some(pending_filters);
        if self.recon.set(scheduled).is_err() {
            return Err(inter::invalid_inter_tile_scheduling_state());
        }
        self.prepared.store(true, Ordering::Release);
        Ok(())
    }

    fn attach(&self) -> Result<()> {
        let deferred = self
            .deferred
            .lock()
            .take()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        let pending = self
            .pending_filters
            .lock()
            .take()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        let shell = self
            .filter_shell
            .lock()
            .take()
            .unwrap_or_else(|| Arc::new(None));
        let reused_ccso = self
            .entropy
            .get()
            .map_or([None; 3], inter::EntropyDependencies::reused_ccso);
        deferred.attach_filters(pending, self.recon_state()?, shell, reused_ccso)?;
        self.attached.store(true, Ordering::Release);
        Ok(())
    }

    /// Whether frontier row `row` may run: its rows are committed, and the
    /// final row, which releases the frame's last stripes, also has the
    /// filter setup the finished parse attaches. Earlier rows deblock while
    /// the parse runs.
    fn frontier_ready(&self, row: usize) -> bool {
        row < self.closed_rows.load(Ordering::Acquire)
            && (row + 1 < self.stages[FRONTIER].rows() || self.attached.load(Ordering::Acquire))
    }

    /// Whether resolve band `band` may run: its band is projected and the
    /// parse reached the unit the last resolve run waited for.
    fn resolve_ready(&self, band: usize) -> bool {
        let awaiting = self.awaiting_units.load(Ordering::Acquire);
        (awaiting == 0
            || self
                .parse_progress
                .get()
                .is_some_and(|parse| parse.cell().current() >= awaiting))
            && band < self.project.next()
    }

    /// Claims the first resolved batch whose references are published.
    fn claim_precompute(&self, recon: &ScheduledTileRecon<T>) -> Option<usize> {
        self.precompute.claim(|batch| {
            batch < self.resolved_batches.load(Ordering::Acquire) && recon.batch_ready(batch)
        })
    }

    /// Resolves one temporal band; `false` when the parse has not reached
    /// every unit the band owes, so the row is claimed again later.
    pub fn resolve(&self, band: usize) -> Result<bool> {
        let recon = self.recon_state()?;
        let (batches, awaiting) = recon.resolve(band)?;
        self.resolved_batches
            .fetch_max(batches.end, Ordering::AcqRel);
        self.awaiting_units
            .store(awaiting.unwrap_or(0), Ordering::Release);
        Ok(awaiting.is_none())
    }

    fn precompute(&self, backend: SimdBackend, batch: usize, worker: usize) -> Result<()> {
        self.recon_state()?.precompute(backend, batch, worker)
    }

    fn commit(&self, backend: SimdBackend, batch: usize, worker: usize) -> Result<()> {
        let recon = self.recon_state()?;
        let progress = recon.commit(backend, batch, worker)?;
        let oldest_advanced = if progress.recon_complete {
            *self.scratch.lock() = Some(recon.take_scheduled_scratch()?);
            self.settle_commit()
        } else {
            false
        };
        self.closed_rows
            .fetch_max(progress.frontier_rows.end, Ordering::AcqRel);
        if oldest_advanced {
            self.notify();
        }
        Ok(())
    }

    fn frontier(&self, backend: SimdBackend, row: usize) -> Result<()> {
        let recon = self.recon_state()?;
        let mut progress = recon.frontier(backend, row)?;
        self.closed_rows
            .fetch_max(progress.handed_rows, Ordering::AcqRel);
        let mut outcome = Ok(());
        {
            let mut jobs = self.filter_jobs.lock();
            for filter in progress.filters.drain(..) {
                let stripe = filter.stripe();
                let Some(slot) = jobs.get_mut(stripe) else {
                    outcome = Err(super::unsupported(
                        "inter_admission_filter_index",
                        None,
                        "scheduled filter stripe index is out of range",
                    ));
                    break;
                };
                *slot = Some(filter);
                self.filter.publish(stripe);
            }
        }
        recon.recycle_filter_jobs(core::mem::take(&mut progress.filters));
        outcome?;
        if let Some(filter) = progress.output {
            *self.output_filter.lock() = Some(filter);
            self.output_ready.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn output(&self) -> Result<()> {
        if let Some(error) = self.filter_error.lock().take() {
            return Err(error);
        }
        let finish = self
            .finish
            .lock()
            .take()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        let filter = self
            .output_filter
            .lock()
            .take()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        *self.filter_shell.lock() = Some(finish.run_owned_finish(filter));
        Ok(())
    }

    /// Claims the frame's error before clearing rows or waking dependent workers.
    fn fail(&self, error: DecodeError) {
        if self.failed.swap(true, Ordering::AcqRel) {
            return;
        }
        let parse_state = self.parse_state.lock().take();
        let early = self.early.lock().take();
        let deferred = self.deferred.lock().take();
        let pending_filters = self.pending_filters.lock().take();
        let output_filter = self.output_filter.lock().take();
        let filter_jobs = core::mem::take(&mut *self.filter_jobs.lock());
        drop((
            parse_state,
            early,
            deferred,
            pending_filters,
            output_filter,
            filter_jobs,
        ));
        if let Some(jobs) = self.tile_jobs.get() {
            jobs.fail();
        }
        if let Some(parse) = self.parse_progress.get() {
            parse.fail();
        }
        if let Some(recon) = self.recon.get() {
            recon.fail_temporal();
        }
        if let Some(motion) = self.motion.lock().as_ref() {
            motion.fail();
        }
        if let Some(finish) = self.finish.lock().take() {
            finish.fail(error);
        }
        let _ = self.settle_commit();
        self.notify();
    }

    /// The parse and its tiles: the next frame's parse waits for its CDFs.
    fn claim_critical(&self) -> Option<Claim> {
        if self.failed.load(Ordering::Acquire) || !self.parse_budget_allows() {
            return None;
        }
        if let Some(row) = self.stages[PARSE].claim(|_| {
            self.early_ready.load(Ordering::Acquire)
                || self
                    .entropy
                    .get()
                    .is_none_or(inter::EntropyDependencies::is_settled)
        }) {
            return Some(Claim { stage: PARSE, row });
        }
        let row = self.tiles.claim(|_| true)?;
        Some(Claim { stage: TILE, row })
    }

    fn claim(&self) -> Option<Claim> {
        if self.failed.load(Ordering::Acquire) {
            return None;
        }
        let claim = |stage: usize, row: usize| Claim { stage, row };
        if let Some(row) = self.stages[PREPARE].claim(|_| {
            self.early_ready.load(Ordering::Acquire)
                && self.motion_deps.get().is_none_or(|deps| {
                    deps.iter()
                        .flatten()
                        .all(inter::MotionFieldHandle::metadata_settled)
                })
        }) {
            return Some(claim(PREPARE, row));
        }
        if let Some(row) = self.stages[ATTACH].claim(|_| {
            self.parse_done.load(Ordering::Acquire)
                && self.prepared.load(Ordering::Acquire)
                && self
                    .entropy
                    .get()
                    .is_none_or(inter::EntropyDependencies::ccso_settled)
        }) {
            return Some(claim(ATTACH, row));
        }
        let recon = self.recon.get()?;
        if let Some(row) = self
            .project
            .claim(|band| band <= self.stages[RESOLVE].next() + 1 && recon.resolve_ready(band))
        {
            return Some(claim(PROJECT, row));
        }
        if let Some(row) = self.stages[RESOLVE].claim(|band| self.resolve_ready(band)) {
            return Some(claim(RESOLVE, row));
        }
        if let Some(row) = self.stages[COMMIT].claim(|batch| self.precompute.is_done(batch)) {
            return Some(claim(COMMIT, row));
        }
        if let Some(row) = self.stages[FRONTIER].claim(|row| self.frontier_ready(row)) {
            return Some(claim(FRONTIER, row));
        }
        if let Some(stripe) = self.filter.claim() {
            return Some(claim(FILTER, stripe));
        }
        if let Some(row) = self.claim_precompute(recon) {
            return Some(claim(PRECOMPUTE, row));
        }
        if let Some(row) = self.stages[OUTPUT].claim(|_| {
            self.output_ready.load(Ordering::Acquire)
                && self.stages[FRONTIER].is_finished()
                && self.filter.remaining.load(Ordering::Acquire) == 0
        }) {
            return Some(claim(OUTPUT, row));
        }
        None
    }

    fn done(&self) -> bool {
        self.failed.load(Ordering::Acquire) || self.stages[OUTPUT].is_finished()
    }

    /// Runs the claimed row, then the row it released when that one is next
    /// (a projected band's resolve, a resolved band's first batch or the next
    /// band, a batch's commit, a commit's frontier row or the next commit),
    /// without a scan or a wake.
    fn run_with_backend(&self, backend: SimdBackend, mut claim: Claim, worker: usize) {
        loop {
            let outcome = match claim.stage {
                PARSE => self.parse(),
                PREPARE => self.prepare().map(|()| true),
                ATTACH => self.attach().map(|()| true),
                RESOLVE => self.resolve(claim.row),
                COMMIT => self.commit(backend, claim.row, worker).map(|()| true),
                FRONTIER => self.frontier(backend, claim.row).map(|()| true),
                PRECOMPUTE => self.precompute(backend, claim.row, worker).map(|()| true),
                TILE => self.parse_tile(claim.row),
                PROJECT => self
                    .recon_state()
                    .and_then(|recon| recon.project(backend, claim.row))
                    .map(|()| true),
                FILTER => {
                    run_filter_stripe(backend, &self.filter_jobs, &self.filter_error, claim.row)
                        .map(|()| true)
                }
                _ => self.output().map(|()| true),
            };
            match claim.stage {
                PRECOMPUTE => self.precompute.finish(claim.row),
                TILE => match outcome {
                    Ok(false) => self.tiles.retry(claim.row),
                    Ok(true) | Err(_) => self.tiles.finish(claim.row),
                },
                PROJECT => self.project.finish(claim.row),
                FILTER => {
                    self.filter.remaining.fetch_sub(1, Ordering::AcqRel);
                }
                stage => match outcome {
                    Ok(false) => self.stages[stage].retry(claim.row),
                    Ok(true) | Err(_) => self.stages[stage].finish(claim.row),
                },
            }
            if let Err(error) = outcome {
                self.fail(error);
                break;
            }
            let next = match claim.stage {
                PROJECT => self.stages[RESOLVE]
                    .claim(|band| self.resolve_ready(band))
                    .map(|row| Claim {
                        stage: RESOLVE,
                        row,
                    }),
                RESOLVE => self
                    .recon
                    .get()
                    .and_then(|recon| self.claim_precompute(recon))
                    .map(|row| Claim {
                        stage: PRECOMPUTE,
                        row,
                    })
                    .or_else(|| {
                        self.stages[RESOLVE]
                            .claim(|band| self.resolve_ready(band))
                            .map(|row| Claim {
                                stage: RESOLVE,
                                row,
                            })
                    }),
                PRECOMPUTE => self.stages[COMMIT]
                    .claim(|batch| batch == claim.row)
                    .map(|row| Claim { stage: COMMIT, row }),
                COMMIT | FRONTIER => self.stages[FRONTIER]
                    .claim(|row| self.frontier_ready(row))
                    .map(|row| Claim {
                        stage: FRONTIER,
                        row,
                    })
                    .or_else(|| {
                        self.stages[COMMIT]
                            .claim(|batch| self.precompute.is_done(batch))
                            .map(|row| Claim { stage: COMMIT, row })
                    }),
                _ => None,
            };
            match next {
                Some(next) => {
                    self.notify();
                    claim = next;
                }
                None => break,
            }
        }
    }
}

/// The `D` reusable slots one decode runs its split inter frames through.
pub(crate) struct SplitFrames<T: SplitSample> {
    slots: Vec<Arc<SplitFrame<T>>>,
    parse: Vec<Arc<inter::ParseProgress>>,
    next: usize,
    depth: usize,
    threads: usize,
    workers: Arc<inter::InterReconScratchPool<T>>,
    buffers: Arc<DecodeBuffers>,
}

impl<T: SplitSample> SplitFrames<T> {
    pub fn new(depth: usize, threads: usize, buffers: &Arc<DecodeBuffers>) -> Self {
        let threads = threads.max(1);
        let workers = Arc::new(inter::InterReconScratchPool::new(threads));
        Self {
            slots: Vec::new(),
            parse: Vec::new(),
            next: 0,
            depth: depth.max(1),
            threads,
            workers,
            buffers: Arc::clone(buffers),
        }
    }

    /// Frees the next slot and its parse progress, waiting for its previous
    /// frame to finish and release the storage other frames borrowed from it.
    pub(crate) fn reserve(
        &mut self,
        rows: &DecoderRowScheduler,
        options: &DecodeOptions,
    ) -> (usize, Arc<inter::ParseProgress>) {
        let index = self.next;
        self.next = (index + 1) % self.depth;
        if index == self.slots.len() {
            self.slots.push(Arc::new(SplitFrame::new(
                rows.wake(),
                options,
                Arc::clone(&self.workers),
                Arc::clone(&self.buffers),
                self.threads,
            )));
            self.parse.push(Arc::default());
        }
        let slot = &mut self.slots[index];
        rows.wait(|| {
            Arc::get_mut(slot).is_some_and(|frame| {
                frame.options = *options;
                frame.reset()
            })
        });
        let (parse, buffers) = (&mut self.parse[index], &self.buffers);
        rows.wait(|| Arc::get_mut(parse).is_some_and(|parse| parse.reset(buffers)));
        (index, Arc::clone(parse))
    }

    /// Loads one frame into the slot [`Self::reserve`] freed and hands it to
    /// the scheduler.
    pub(crate) fn push(
        &mut self,
        rows: &DecoderRowScheduler,
        index: usize,
        inputs: SplitFrameInputs<T>,
    ) -> Result<()> {
        let slot = self
            .slots
            .get_mut(index)
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        Arc::get_mut(slot)
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?
            .arm(inputs);
        rows.push(T::split_work(Arc::clone(slot)));
        Ok(())
    }

    /// Waits for every slot's frame to finish.
    pub(crate) fn drain(&mut self, rows: &DecoderRowScheduler) {
        for slot in &mut self.slots {
            rows.wait(|| Arc::strong_count(slot) == 1);
        }
    }

    /// Resets every finished slot now instead of at its next reuse, so the
    /// reference handles it keeps stop pinning the driver's frame entries.
    /// A slot can hold storage another finished slot borrowed, so the passes
    /// repeat until one resets no more slots.
    fn retire_idle(&mut self) {
        let mut idle = 0;
        loop {
            let now = self
                .slots
                .iter_mut()
                .map(|slot| Arc::get_mut(slot).is_some_and(SplitFrame::reset))
                .filter(|reset| *reset)
                .count();
            if now == idle {
                return;
            }
            idle = now;
        }
    }
}

/// What the driver settles for one `TIP_FRAME_AS_OUTPUT` frame.
pub(crate) struct TipFrameInputs<T: SplitSample> {
    pub(crate) candidate: DecodePlannedObu,
    pub(crate) core: Arc<FrameHeaderCore>,
    pub(crate) sequence: Arc<SequenceHeader>,
    pub(crate) reference: inter::InterReferenceState<T>,
    pub(crate) geometry: inter::FrameDecodeGeometry,
    pub(crate) products: inter::FrameProductWriters,
    pub(crate) motion: inter::MotionFieldHandle,
    pub(crate) finish: PendingFinish<T>,
    pub(crate) entropy: inter::EntropyDependencies,
    pub(crate) motion_deps: RefSlots<Option<inter::MotionFieldHandle>>,
    pub(crate) offset: ByteOffset,
}

const TIP_INIT: usize = 0;
const TIP_FINISH: usize = 1;
const TIP_PROJECT: usize = 2;
const TIP_BAND: usize = 3;

/// One TIP output frame as row-scheduled stages: the header products, the
/// projection of each motion-field band once the references published that
/// band of their fields, the bands' motion (any order, concurrently, each
/// admitted once its band is projected and its references published the rows
/// it reads, each predicting its samples; the last band of a row publishes
/// that row of the field the next TIP frame projects), and the deblock plus
/// freeze.
pub(crate) struct TipFrame<T: SplitSample> {
    wake: RowWake,
    options: DecodeOptions,
    /// Set when the stages run on the driver, which predicts bands in place.
    inline: bool,
    spares: Arc<inter::TipSpares>,
    stages: [Stage; 3],
    bands: ParallelStage,
    failed: AtomicBool,
    inputs: Mutex<Option<TipFrameInputs<T>>>,
    core: OnceLock<Arc<FrameHeaderCore>>,
    sequence: OnceLock<Arc<SequenceHeader>>,
    /// Taken by the stage that last reads them, so the handles they share
    /// retire before the slot is reused.
    reference: RwLock<Option<inter::InterReferenceState<T>>>,
    entropy: Mutex<Option<inter::EntropyDependencies>>,
    motion_deps: Mutex<Option<RefSlots<Option<inter::MotionFieldHandle>>>>,
    /// Each band's reference rows, set when its motion-field band is
    /// projected; empty when the bands run in place.
    band_bounds: OnceLock<Vec<OnceLock<inter::RowReferenceBounds>>>,
    work: RwLock<Option<inter::TipOutputStages<T>>>,
    motion: Mutex<Option<inter::MotionFieldHandle>>,
    finish: Mutex<Option<PendingFinish<T>>>,
}

impl<T: SplitSample> TipFrame<T> {
    pub fn new(wake: RowWake, options: &DecodeOptions, spares: Arc<inter::TipSpares>) -> Self {
        Self {
            wake,
            options: *options,
            inline: false,
            spares,
            stages: core::array::from_fn(|_| Stage::new(0)),
            bands: ParallelStage::new(),
            failed: AtomicBool::new(false),
            inputs: Mutex::new(None),
            core: OnceLock::new(),
            sequence: OnceLock::new(),
            reference: RwLock::new(None),
            entropy: Mutex::new(None),
            motion_deps: Mutex::new(None),
            band_bounds: OnceLock::new(),
            work: RwLock::new(None),
            motion: Mutex::new(None),
            finish: Mutex::new(None),
        }
    }

    fn reset(&mut self) -> bool {
        for stage in &mut self.stages {
            stage.reset(0);
        }
        self.bands.reset();
        *self.failed.get_mut() = false;
        self.inputs.get_mut().take();
        self.core.take();
        self.sequence.take();
        self.reference.get_mut().take();
        self.entropy.get_mut().take();
        self.motion_deps.get_mut().take();
        self.band_bounds.take();
        self.work.get_mut().take();
        self.motion.get_mut().take();
        self.finish.get_mut().take();
        true
    }

    fn arm(&mut self, mut inputs: TipFrameInputs<T>) {
        let _ = self.core.set(Arc::clone(&inputs.core));
        let _ = self.sequence.set(Arc::clone(&inputs.sequence));
        *self.entropy.get_mut() = Some(core::mem::take(&mut inputs.entropy));
        *self.motion_deps.get_mut() = Some(core::mem::take(&mut inputs.motion_deps));
        *self.motion.get_mut() = Some(inputs.motion.clone());
        self.stages[TIP_INIT].reset(1);
        self.stages[TIP_FINISH].reset(1);
        self.stages[TIP_PROJECT].reset(0);
        *self.inputs.get_mut() = Some(inputs);
    }

    fn init(&self, backend: SimdBackend) -> Result<()> {
        self.entropy.lock().take();
        self.motion_deps.lock().take();
        let TipFrameInputs {
            candidate,
            core,
            sequence,
            reference,
            geometry,
            mut products,
            motion,
            finish,
            entropy: _,
            motion_deps: _,
            offset,
        } = self
            .inputs
            .lock()
            .take()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        let progress = finish.progress_handle();
        *self.finish.lock() = Some(finish);
        let (cdfs, segments) = inter::tip_output_products(
            &core,
            &candidate,
            offset,
            &sequence,
            &self.options,
            &reference,
            &geometry,
            &mut products,
        )?;
        let _ = products.settle(cdfs, None, segments);
        let work = inter::TipOutputStages::init(
            backend,
            &self.spares,
            progress,
            &sequence,
            &core,
            &reference,
            geometry,
            offset,
            (!self.inline).then_some(motion),
        )?;
        self.bands.set_rows(work.band_count());
        let gated = if work.projected_bands() == 0 {
            0
        } else {
            work.band_count()
        };
        let _ = self
            .band_bounds
            .set((0..gated).map(|_| OnceLock::new()).collect());
        self.stages[TIP_PROJECT].set_rows(work.projected_bands());
        *self.work.write() = Some(work);
        *self.reference.write() = Some(reference);
        Ok(())
    }

    fn band(&self, backend: SimdBackend, index: usize) -> Result<()> {
        let (Some(core), Some(sequence)) = (self.core.get(), self.sequence.get()) else {
            return Err(inter::invalid_inter_tile_scheduling_state());
        };
        let reference = self.reference.read();
        let reference = reference
            .as_ref()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        let work = self.work.read();
        let work = work
            .as_ref()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        if let Some(field) = work.band(backend, index, sequence, core, reference)?
            && let Some(motion) = self.motion.lock().take()
        {
            motion.publish(field);
        }
        Ok(())
    }

    /// Projects motion-field band `index` and records the reference rows of
    /// the bands in it.
    fn project(&self, backend: SimdBackend, index: usize) -> Result<()> {
        let (Some(core), Some(bounds)) = (self.core.get(), self.band_bounds.get()) else {
            return Err(inter::invalid_inter_tile_scheduling_state());
        };
        let reference = self.reference.read();
        let reference = reference
            .as_ref()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        self.work
            .read()
            .as_ref()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?
            .project(backend, index, core, reference, |band, needs| {
                if let Some(slot) = bounds.get(band) {
                    let _ = slot.set(needs);
                }
            })
    }

    fn finish_frame(&self, backend: SimdBackend) -> Result<()> {
        let (Some(core), Some(sequence)) = (self.core.get(), self.sequence.get()) else {
            return Err(inter::invalid_inter_tile_scheduling_state());
        };
        let work = self
            .work
            .write()
            .take()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        let finish = self
            .finish
            .lock()
            .take()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        let (output, temporal) = work.finish()?;
        self.reference.write().take();
        if let Some(motion) = self.motion.lock().take() {
            motion.fail();
        }
        finish.freeze_written(|workspace| {
            inter::deblock_tip_output(backend, workspace, sequence, core)
        })?;
        self.spares.give(temporal, output);
        Ok(())
    }

    /// Claims the first band [`band_admitted`] admits.
    fn claim_band(&self) -> Option<Claim> {
        let (Some(core), Some(bounds)) = (self.core.get(), self.band_bounds.get()) else {
            return None;
        };
        let ref_frame_idx = core
            .inter
            .as_ref()
            .map_or(&[][..], |inter| inter.ref_frame_idx.as_slice());
        let row = self
            .bands
            .claim(|band| band_admitted(&self.reference, bounds, band, core, ref_frame_idx))?;
        Some(Claim {
            stage: TIP_BAND,
            row,
        })
    }

    fn claim_finish(&self) -> Option<Claim> {
        let row = self.stages[TIP_FINISH].claim(|_| self.bands.is_finished())?;
        Some(Claim {
            stage: TIP_FINISH,
            row,
        })
    }

    fn fail(&self, error: DecodeError) {
        if self.failed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.inputs.lock().take();
        self.reference.write().take();
        if let Some(motion) = self.motion.lock().take() {
            motion.fail();
        }
        if let Some(finish) = self.finish.lock().take() {
            finish.fail(error);
        }
        self.wake.notify();
    }

    /// The init, which settles the CDFs the next frame's parse loads.
    fn claim_critical(&self) -> Option<Claim> {
        if self.failed.load(Ordering::Acquire) || self.stages[TIP_INIT].is_finished() {
            return None;
        }
        let row = self.stages[TIP_INIT].claim(|_| {
            self.entropy.try_lock().is_some_and(|entropy| {
                entropy
                    .as_ref()
                    .is_none_or(inter::EntropyDependencies::is_settled)
            }) && self.motion_deps.try_lock().is_some_and(|deps| {
                deps.as_ref().is_none_or(|deps| {
                    deps.iter()
                        .flatten()
                        .all(inter::MotionFieldHandle::metadata_settled)
                })
            })
        })?;
        Some(Claim {
            stage: TIP_INIT,
            row,
        })
    }

    fn claim(&self) -> Option<Claim> {
        if let Some(init) = self.claim_critical() {
            return Some(init);
        }
        if self.failed.load(Ordering::Acquire) || self.band_bounds.get().is_none() {
            return None;
        }
        if let Some(row) = self.stages[TIP_PROJECT].claim(|band| {
            let (Some(work), Some(reference)) = (self.work.try_read(), self.reference.try_read())
            else {
                return false;
            };
            work.as_ref()
                .zip(reference.as_ref())
                .is_some_and(|(work, reference)| work.projection_ready(band, reference))
        }) {
            return Some(Claim {
                stage: TIP_PROJECT,
                row,
            });
        }
        self.claim_band().or_else(|| self.claim_finish())
    }

    fn done(&self) -> bool {
        self.failed.load(Ordering::Acquire) || self.stages[TIP_FINISH].is_finished()
    }

    /// Runs the claimed row, then a band the projection admitted or the
    /// finish the last band released, without a scan or a wake.
    fn run_with_backend(&self, backend: SimdBackend, mut claim: Claim, _worker: usize) {
        loop {
            let outcome = match claim.stage {
                TIP_INIT => self.init(backend),
                TIP_PROJECT => self.project(backend, claim.row),
                TIP_BAND => self.band(backend, claim.row),
                _ => self.finish_frame(backend),
            };
            match claim.stage {
                TIP_BAND => self.bands.finish(claim.row),
                stage => self.stages[stage].finish(claim.row),
            }
            if let Err(error) = outcome {
                self.fail(error);
                break;
            }
            let next = match claim.stage {
                TIP_PROJECT => self.claim_band(),
                TIP_BAND => self.claim_finish(),
                _ => None,
            };
            match next {
                Some(next) => {
                    self.wake.notify();
                    claim = next;
                }
                None => break,
            }
        }
    }
}

/// Whether TIP band `band` may run: its motion-field band is projected and
/// the references published every row it reads. Bands that run in place have
/// no bounds and are always admitted.
fn band_admitted<T: SplitSample>(
    reference: &RwLock<Option<inter::InterReferenceState<T>>>,
    bounds: &[OnceLock<inter::RowReferenceBounds>],
    band: usize,
    core: &FrameHeaderCore,
    ref_frame_idx: &[u32],
) -> bool {
    if bounds.is_empty() {
        return true;
    }
    let Some(bound) = bounds.get(band).and_then(OnceLock::get) else {
        return false;
    };
    reference.try_read().is_some_and(|reference| {
        reference
            .as_ref()
            .is_some_and(|reference| inter::bounds_satisfied(reference, core, ref_frame_idx, bound))
    })
}

/// Reserves the pending frame and product handles published by one TIP job.
pub(crate) fn reserve_tip_output<T: SpareFramePlanes>(
    core: &FrameHeaderCore,
    sequence: &SequenceHeader,
    bit_depth: BitDepth,
    erase: fn(RefFrameSlot<T>) -> PipelineFrameSlot,
    frames: &mut super::FrameStore,
    ring: &mut super::inflight::InflightRing,
    frame_index: usize,
) -> Result<(
    PipelineFrameSlot,
    PendingFinish<T>,
    inter::FrameDecodeGeometry,
    inter::FrameProductWriters,
    inter::MotionFieldHandle,
)> {
    let geometry = inter::FrameDecodeGeometry::new(core, sequence, bit_depth, false)?;
    let motion = frames.reserve_motion(geometry.motion_layout())?;
    let (slot, finish) =
        super::inflight::reserve_pending_slot(geometry.info(), erase, ring, frames, frame_index)?;
    let products = frames.reserve_products()?;
    Ok((slot, finish, geometry, products, motion))
}

const FINISH_INIT: usize = 0;
const FINISH_ADVANCE: usize = 1;
const FINISH_OUTPUT: usize = 2;
const FINISH_FILTER: usize = 3;

/// The filter phase of a frame the driver walked itself: the setup, the
/// deblock advancing one stripe at a time and releasing that stripe's filter
/// job, the filter stripes (any order, concurrently), and the freeze.
pub(crate) struct FinishFrame<T: SplitSample> {
    wake: RowWake,
    stages: [Stage; 3],
    filter: FilterStripes,
    started: AtomicBool,
    failed: AtomicBool,
    job: Mutex<
        Option<(
            PendingFinish<T>,
            super::frame_engine::finish::WalkedFrame<T>,
        )>,
    >,
    finish: Mutex<Option<PendingFinish<T>>>,
    frontier: Mutex<Option<OwnedFilterFrontier<T>>>,
    filter_jobs: Mutex<Vec<Option<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>>>,
    filter_error: Mutex<Option<DecodeError>>,
    /// The emptied setup shell of the last frame, reused by the next.
    filter_shell: Mutex<Option<crate::filters::wienerns_lr::recon::OwnedFilterShell<T>>>,
}

impl<T: SplitSample> FinishFrame<T> {
    pub fn new(wake: RowWake) -> Self {
        Self {
            wake,
            stages: core::array::from_fn(|_| Stage::new(0)),
            filter: FilterStripes::default(),
            started: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            job: Mutex::new(None),
            finish: Mutex::new(None),
            frontier: Mutex::new(None),
            filter_jobs: Mutex::new(Vec::new()),
            filter_error: Mutex::new(None),
            filter_shell: Mutex::new(None),
        }
    }

    fn reset(&mut self) -> bool {
        for stage in &mut self.stages {
            stage.reset(0);
        }
        self.filter = FilterStripes::default();
        *self.started.get_mut() = false;
        *self.failed.get_mut() = false;
        self.job.get_mut().take();
        self.finish.get_mut().take();
        self.frontier.get_mut().take();
        self.filter_jobs.get_mut().clear();
        self.filter_error.get_mut().take();
        true
    }

    fn arm(
        &mut self,
        finish: PendingFinish<T>,
        walked: super::frame_engine::finish::WalkedFrame<T>,
    ) {
        *self.job.get_mut() = Some((finish, walked));
        self.stages[FINISH_INIT].reset(1);
        self.stages[FINISH_OUTPUT].reset(1);
    }

    fn init(&self) -> Result<()> {
        let (finish, walked) = self
            .job
            .lock()
            .take()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        let progress = finish.progress_handle();
        *self.finish.lock() = Some(finish);
        let frontier = walked.into_frontier(progress, self.filter_shell.lock().take())?;
        let stripes = frontier.stripes();
        self.filter_jobs.lock().resize_with(stripes, || None);
        self.filter.remaining.store(stripes, Ordering::Release);
        self.stages[FINISH_ADVANCE].set_rows(stripes);
        *self.frontier.lock() = Some(frontier);
        self.started.store(true, Ordering::Release);
        Ok(())
    }

    fn advance(&self, backend: SimdBackend, stripe: usize) -> Result<()> {
        let job = self
            .frontier
            .lock()
            .as_mut()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?
            .advance(backend)?
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        *self
            .filter_jobs
            .lock()
            .get_mut(stripe)
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)? = Some(job);
        self.filter.publish(stripe);
        Ok(())
    }

    fn output(&self) -> Result<()> {
        if let Some(error) = self.filter_error.lock().take() {
            return Err(error);
        }
        let finish = self
            .finish
            .lock()
            .take()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        let frontier = self
            .frontier
            .lock()
            .take()
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        let filter = frontier.finish()?;
        *self.filter_shell.lock() = Some(finish.run_owned_finish(filter));
        Ok(())
    }

    fn fail(&self, error: DecodeError) {
        if self.failed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.job.lock().take();
        self.frontier.lock().take();
        if let Some(finish) = self.finish.lock().take() {
            finish.fail(error);
        }
        self.wake.notify();
    }
    fn run_with_backend(&self, backend: SimdBackend, claim: Claim, _worker: usize) {
        let outcome = match claim.stage {
            FINISH_INIT => self.init(),
            FINISH_ADVANCE => self.advance(backend, claim.row),
            FINISH_FILTER => {
                run_filter_stripe(backend, &self.filter_jobs, &self.filter_error, claim.row)
            }
            _ => self.output(),
        };
        if claim.stage == FINISH_FILTER {
            self.filter.remaining.fetch_sub(1, Ordering::AcqRel);
        } else {
            self.stages[claim.stage].finish(claim.row);
        }
        if let Err(error) = outcome {
            self.fail(error);
        }
    }

    fn claim(&self) -> Option<Claim> {
        if self.failed.load(Ordering::Acquire) {
            return None;
        }
        let claim = |stage: usize, row: usize| Claim { stage, row };
        if let Some(row) = self.stages[FINISH_INIT].claim(|_| true) {
            return Some(claim(FINISH_INIT, row));
        }
        if let Some(row) =
            self.stages[FINISH_ADVANCE].claim(|_| self.started.load(Ordering::Acquire))
        {
            return Some(claim(FINISH_ADVANCE, row));
        }
        if let Some(stripe) = self.filter.claim() {
            return Some(claim(FINISH_FILTER, stripe));
        }
        if let Some(row) = self.stages[FINISH_OUTPUT].claim(|_| {
            self.started.load(Ordering::Acquire)
                && self.stages[FINISH_ADVANCE].is_finished()
                && self.filter.remaining.load(Ordering::Acquire) == 0
        }) {
            return Some(claim(FINISH_OUTPUT, row));
        }
        None
    }

    fn done(&self) -> bool {
        self.failed.load(Ordering::Acquire) || self.stages[FINISH_OUTPUT].is_finished()
    }
}

/// A growable pool of reusable frame slots, bounded by the in-flight ring.
pub(crate) struct WorkPool<W> {
    slots: Vec<Arc<W>>,
}

impl<W> Default for WorkPool<W> {
    fn default() -> Self {
        Self { slots: Vec::new() }
    }
}

impl<W> WorkPool<W> {
    /// The index of an idle slot reset for reuse, or of a new one.
    fn reserve(&mut self, make: impl FnOnce() -> W, reset: impl Fn(&mut W) -> bool) -> usize {
        let idle = self
            .slots
            .iter_mut()
            .position(|slot| Arc::get_mut(slot).is_some_and(&reset));
        idle.unwrap_or_else(|| {
            self.slots.push(Arc::new(make()));
            self.slots.len() - 1
        })
    }

    fn arm(&mut self, index: usize, arm: impl FnOnce(&mut W)) -> Result<&Arc<W>> {
        let slot = self
            .slots
            .get_mut(index)
            .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
        arm(Arc::get_mut(slot).ok_or_else(inter::invalid_inter_tile_scheduling_state)?);
        Ok(slot)
    }

    fn drain(&mut self, rows: &DecoderRowScheduler) {
        for slot in &mut self.slots {
            rows.wait(|| Arc::strong_count(slot) == 1);
        }
    }
}

/// The decode state of one sample type: the driver's inter scratch, the split
/// inter frames, and the reusable TIP output and finish works.
pub(crate) struct SamplePools<T: SplitSample> {
    pub(super) scratch: inter::InterDecodeScratch<T>,
    pub(super) split: SplitFrames<T>,
    tip: WorkPool<TipFrame<T>>,
    tip_spares: Arc<inter::TipSpares>,
    finish: WorkPool<FinishFrame<T>>,
    inline_filter_shell: Option<crate::filters::wienerns_lr::recon::OwnedFilterShell<T>>,
}

impl<T: SplitSample> SamplePools<T> {
    pub fn new(depth: usize, threads: usize, buffers: &Arc<DecodeBuffers>) -> Self {
        let mut scratch = inter::InterDecodeScratch::default();
        scratch.set_decode_buffers(buffers);
        Self {
            scratch,
            split: SplitFrames::new(depth, threads, buffers),
            tip: WorkPool::default(),
            tip_spares: Arc::default(),
            finish: WorkPool::default(),
            inline_filter_shell: None,
        }
    }

    fn drain(&mut self, rows: &DecoderRowScheduler) {
        self.split.drain(rows);
        self.tip.drain(rows);
        self.finish.drain(rows);
    }

    fn release_idle(&mut self) {
        self.split.retire_idle();
        release_idle(&mut self.tip.slots, TipFrame::reset);
        release_idle(&mut self.finish.slots, FinishFrame::reset);
    }
}

fn release_idle<W>(slots: &mut [Arc<W>], reset: impl Fn(&mut W) -> bool) {
    for work in slots.iter_mut().filter_map(Arc::get_mut) {
        reset(work);
    }
}

/// The per-sample-type decode state of one decode, initialized on demand per bit depth.
pub(crate) struct RowPools {
    depth: usize,
    threads: usize,
    buffers: Arc<DecodeBuffers>,
    eight: Option<SamplePools<u8>>,
    ten: Option<SamplePools<u16>>,
}

impl RowPools {
    pub fn new(depth: usize, threads: usize, buffers: &Arc<DecodeBuffers>) -> Self {
        Self {
            depth,
            threads,
            buffers: Arc::clone(buffers),
            eight: None,
            ten: None,
        }
    }

    /// Returns a harvested frame's filter records to the scratch of its
    /// sample type.
    pub(crate) fn recycle_frame_filter_records(
        &mut self,
        slot: &PipelineFrameSlot,
        records: FrameFilterRecords,
    ) {
        match slot {
            PipelineFrameSlot::Eight(_) => {
                if let Some(eight) = &mut self.eight {
                    eight.scratch.recycle_frame_filter_records(records);
                }
            }
            PipelineFrameSlot::Ten(_) => {
                if let Some(ten) = &mut self.ten {
                    ten.scratch.recycle_frame_filter_records(records);
                }
            }
        }
    }

    /// Releases what the finished split frames of initialized sample types still hold.
    pub(crate) fn retire_idle(&mut self) {
        if let Some(eight) = &mut self.eight {
            eight.release_idle();
        }
        if let Some(ten) = &mut self.ten {
            ten.release_idle();
        }
    }

    /// Hands one TIP output frame to the scheduler, or decodes it inline.
    pub(crate) fn push_tip<T: SplitSample>(
        &mut self,
        backend: SimdBackend,
        rows: Option<&DecoderRowScheduler>,
        options: &DecodeOptions,
        inputs: TipFrameInputs<T>,
    ) -> Result<()> {
        let SamplePools {
            tip, tip_spares, ..
        } = T::pools(self);
        let spares = Arc::clone(tip_spares);
        let index = tip.reserve(
            || {
                TipFrame::new(
                    rows.map_or_else(RowWake::detached, DecoderRowScheduler::wake),
                    options,
                    spares,
                )
            },
            TipFrame::reset,
        );
        let slot = tip.arm(index, |work| {
            work.options = *options;
            work.inline = rows.is_none();
            work.arm(inputs);
        })?;
        if let Some(rows) = rows {
            rows.push(T::tip_work(Arc::clone(slot)));
            return Ok(());
        }
        while let Some(claim) = slot.claim() {
            slot.run_with_backend(backend, claim, 0);
        }
        if slot.done() {
            Ok(())
        } else {
            Err(inter::invalid_inter_tile_scheduling_state())
        }
    }

    /// Hands one walked frame's filter phase to the scheduler, or runs it inline.
    pub(crate) fn push_finish<T: SplitSample>(
        &mut self,
        backend: SimdBackend,
        rows: Option<&DecoderRowScheduler>,
        finish: PendingFinish<T>,
        walked: super::frame_engine::finish::WalkedFrame<T>,
    ) -> Result<()> {
        let pools = T::pools(self);
        let Some(rows) = rows else {
            let frontier =
                walked.into_frontier(finish.progress_handle(), pools.inline_filter_shell.take());
            match frontier.and_then(|frontier| frontier.run_inline(backend)) {
                Ok(filter) => pools.inline_filter_shell = Some(finish.run_owned_finish(filter)),
                Err(error) => finish.fail(error),
            }
            return Ok(());
        };
        let index = pools
            .finish
            .reserve(|| FinishFrame::new(rows.wake()), FinishFrame::reset);
        let slot = pools.finish.arm(index, |work| work.arm(finish, walked))?;
        rows.push(T::finish_work(Arc::clone(slot)));
        Ok(())
    }

    /// Waits for every work in every initialized pool to finish.
    pub(crate) fn drain(&mut self, rows: &DecoderRowScheduler) {
        if let Some(eight) = &mut self.eight {
            eight.drain(rows);
        }
        if let Some(ten) = &mut self.ten {
            ten.drain(rows);
        }
    }

    #[cfg(test)]
    pub(crate) fn buffers(&self) -> Arc<DecodeBuffers> {
        Arc::clone(&self.buffers)
    }
}

/// Runs filter stripe `stripe` of `jobs`; the first stripe error is kept in
/// `error` to fail the frame's output.
fn run_filter_stripe<T: SplitSample>(
    backend: SimdBackend,
    jobs: &Mutex<Vec<Option<crate::filters::wienerns_lr::recon::OwnedFilterJob<T>>>>,
    error: &Mutex<Option<DecodeError>>,
    stripe: usize,
) -> Result<()> {
    let job = jobs
        .lock()
        .get_mut(stripe)
        .and_then(Option::take)
        .ok_or_else(inter::invalid_inter_tile_scheduling_state)?;
    if let Err(failure) = job.run(backend) {
        error.lock().get_or_insert(failure);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::decoded_frame;
    use splot_core::bitio::BitReader;
    use splot_core::headers::frame::{
        FrameHeaderParseInput, FrameReferenceStateView, parse_frame_header_core,
    };
    use splot_core::types::ObuType;
    use splot_recon::{ReferenceSlot, SharedFrame};

    #[test]
    fn workers_claim_each_published_stripe_once() {
        let stripes = FilterStripes::default();
        assert_eq!(stripes.claim(), None);
        stripes.publish(0);
        assert_eq!(stripes.claim(), Some(0));
        assert_eq!(stripes.claim(), None);

        for stripe in 1..64 {
            stripes.publish(stripe);
        }
        let start = std::sync::Barrier::new(2);
        let mut claimed = std::thread::scope(|scope| {
            let claim = || {
                let first = stripes.claim().expect("each worker has a stripe");
                start.wait();
                std::iter::once(first)
                    .chain(std::iter::from_fn(|| stripes.claim()))
                    .collect::<Vec<_>>()
            };
            let other = scope.spawn(claim);
            let mut rows = claim();
            rows.extend(other.join().unwrap());
            rows
        });
        claimed.sort_unstable();
        assert_eq!(claimed, (1..64).collect::<Vec<_>>());
    }

    #[test]
    fn release_idle_frees_the_references_a_finished_split_frame_pins() {
        let data = [0xA0];
        let input = FrameHeaderParseInput {
            obu_type: ObuType::ClosedLoopKey,
            obu_mlayer_id: splot_core::types::EmbeddedLayerId::BASE,
            obu_tlayer_id: splot_core::types::TemporalLayerId::BASE,
            first_picture_in_tu: true,
            active_sequence: None,
            mfh_record: None,
            reference_state: FrameReferenceStateView::unknown(),
        };
        let mut reader = BitReader::new(&data, ByteOffset::new(0));
        let core = parse_frame_header_core(&mut reader, &input).expect("key core");
        let pinned = RefFrameSlot::<u8>::completed(SharedFrame::new(decoded_frame(8, 8)));
        let mut state = inter::InterReferenceState::<u8>::empty().expect("reference state");
        let slot = ReferenceSlot::new(0).expect("slot");
        state.put(slot, pinned.share()).expect("store reference");
        let mut pools = RowPools::new(1, 1, &DecodeBuffers::new());
        let split = &mut u8::pools(&mut pools).split;
        let workers = Arc::clone(&split.workers);
        let buffers = Arc::clone(&split.buffers);
        let mut frame = SplitFrame::new(
            RowWake::detached(),
            &DecodeOptions::default(),
            workers,
            buffers,
            1,
        );
        let workspace = frame.workspace.get_mut();
        let _ = workspace
            .install_identities(Arc::new(core), state)
            .expect("identities");
        split.slots.push(Arc::new(frame));
        assert!(!pinned.is_sole_handle());

        pools.retire_idle();

        assert!(pinned.is_sole_handle());
    }

    #[test]
    fn each_sample_type_resets_its_own_parse_progress_after_readers_release() {
        let rows = DecoderRowScheduler::new(core::num::NonZeroUsize::MIN).expect("rows");
        let mut pools = RowPools::new(2, 1, &DecodeBuffers::new());
        let options = DecodeOptions::default();
        let (index, first) = u8::pools(&mut pools).split.reserve(&rows, &options);
        assert_eq!(index, 0);
        first.cell().publish(1);
        let (_, second) = u8::pools(&mut pools).split.reserve(&rows, &options);
        let (_, ten) = u16::pools(&mut pools).split.reserve(&rows, &options);
        assert!(!Arc::ptr_eq(&ten, &first), "the sample types share no slot");
        drop(ten);
        let (pointer, wake) = (Arc::as_ptr(&first) as usize, rows.wake());
        let reader = splot_parallel::spawn_thread("reader", move || {
            for _ in 0..1024 {
                assert_eq!(first.cell().current(), 1);
                std::thread::yield_now();
            }
            drop(first);
            wake.notify();
        })
        .expect("reader thread");
        let (index, reused) = u8::pools(&mut pools).split.reserve(&rows, &options);
        assert_eq!((index, Arc::as_ptr(&reused) as usize), (0, pointer));
        assert_eq!(reused.cell().current(), 0);
        reader.join().expect("reader joins");
        drop((reused, second));
        for _ in 0..128 {
            drop(u8::pools(&mut pools).split.reserve(&rows, &options));
        }
        assert_eq!(u8::pools(&mut pools).split.parse.len(), 2);
    }

    #[test]
    fn finish_advance_is_not_claimable_until_init_publishes_the_frontier() {
        let frame = FinishFrame::<u8>::new(RowWake::detached());
        frame.stages[FINISH_ADVANCE].set_rows(1);
        assert!(frame.claim().is_none());
        frame.started.store(true, Ordering::Release);
        assert!(
            frame
                .claim()
                .is_some_and(|claim| claim.stage == FINISH_ADVANCE)
        );
    }

    #[test]
    fn decoder_work_size_and_typed_row_scheduler() {
        assert!(core::mem::size_of::<DecoderWork>() <= 2 * core::mem::size_of::<usize>());
        let backend = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto)
            .expect("auto backend");
        assert!(
            crate::pipeline::row_scheduler(core::num::NonZeroUsize::MIN, backend)
                .expect("single-thread scheduler")
                .is_none()
        );
        let rows = crate::pipeline::row_scheduler(
            core::num::NonZeroUsize::new(3).expect("non-zero worker count"),
            backend,
        )
        .expect("typed scheduler")
        .expect("multi-thread scheduler");
        let frame = Arc::new(FinishFrame::<u8>::new(rows.wake()));
        frame.stages[FINISH_ADVANCE].set_rows(1);
        frame.started.store(true, Ordering::Release);
        rows.push(DecoderWork::Finish8(Arc::clone(&frame)));
        rows.wait(|| Arc::strong_count(&frame) == 1);
        assert!(frame.done());
        assert!(frame.failed.load(Ordering::Acquire));
    }

    #[test]
    fn row_pools_initialize_each_bit_depth_lazily() {
        let rows = DecoderRowScheduler::new(core::num::NonZeroUsize::MIN).expect("rows");
        let mut pools = RowPools::new(2, 2, &DecodeBuffers::new());
        assert!(pools.eight.is_none());
        assert!(pools.ten.is_none());

        pools.retire_idle();
        pools.drain(&rows);
        let eight_slot = PipelineFrameSlot::Eight(RefFrameSlot::<u8>::completed(SharedFrame::new(
            decoded_frame(8, 8),
        )));
        let ten_slot = PipelineFrameSlot::Ten(RefFrameSlot::<u16>::completed(SharedFrame::new(
            crate::test_support::yuv420_workspace_with(BitDepth::Ten, 8, 8, 0)
                .freeze()
                .expect("ten frame"),
        )));
        pools.recycle_frame_filter_records(&eight_slot, FrameFilterRecords::default());
        pools.recycle_frame_filter_records(&ten_slot, FrameFilterRecords::default());
        assert!(pools.eight.is_none());
        assert!(pools.ten.is_none());

        let _ = u8::pools(&mut pools);
        assert!(pools.eight.is_some());
        assert!(pools.ten.is_none());

        let _ = u16::pools(&mut pools);
        assert!(pools.ten.is_some());
    }

    #[test]
    fn parse_backpressure_pauses_later_frame_exempts_oldest_and_resumes_on_return() {
        let buffers = DecodeBuffers::new();
        let workers = Arc::new(inter::InterReconScratchPool::<u8>::new(4));
        let mut oldest = SplitFrame::new(
            RowWake::detached(),
            &DecodeOptions::default(),
            Arc::clone(&workers),
            Arc::clone(&buffers),
            4,
        );
        let mut later = SplitFrame::new(
            RowWake::detached(),
            &DecodeOptions::default(),
            workers,
            Arc::clone(&buffers),
            4,
        );
        *oldest.frame_seq.get_mut() = buffers.register_commit();
        oldest.parse_budget = 2;
        oldest.stages[PARSE].reset(1);

        *later.frame_seq.get_mut() = buffers.register_commit();
        later.parse_budget = 2;
        later.stages[PARSE].reset(1);
        later.tiles.set_rows(3);

        let mut leased = Vec::new();
        leased.push(buffers.checkout_unit_buffers());
        leased.push(buffers.checkout_unit_buffers());
        assert_eq!(buffers.live_units(), 2);

        assert_eq!(
            oldest.claim_critical(),
            Some(Claim {
                stage: PARSE,
                row: 0
            }),
            "oldest uncommitted frame must stay exempt from parse backpressure"
        );
        assert!(
            later.claim_critical().is_none(),
            "later frame must pause PARSE and TILE when live_units >= parse_budget"
        );

        let (returned, lease) = leased.pop().expect("leased unit");
        buffers.give_unit_buffers(returned);
        drop(lease);
        assert_eq!(buffers.live_units(), 1);
        assert_eq!(
            later.claim_critical(),
            Some(Claim {
                stage: PARSE,
                row: 0
            }),
            "later frame must resume PARSE once returned buffers drop live_units below budget"
        );

        later.stages[PARSE].finish(0);
        assert_eq!(
            later.claim_critical(),
            Some(Claim {
                stage: TILE,
                row: 0
            })
        );
        leased.push(buffers.checkout_unit_buffers());
        assert_eq!(buffers.live_units(), 2);
        assert!(
            later.claim_critical().is_none(),
            "remaining tiles must pause once live_units reaches parse_budget"
        );

        let (returned, lease) = leased.pop().expect("leased unit");
        buffers.give_unit_buffers(returned);
        drop(lease);
        assert_eq!(
            later.claim_critical(),
            Some(Claim {
                stage: TILE,
                row: 1
            }),
            "remaining tiles must resume once returned buffers free budget"
        );

        leased.push(buffers.checkout_unit_buffers());
        assert!(later.claim_critical().is_none());
        oldest.fail(inter::invalid_inter_tile_scheduling_state());
        assert_eq!(
            later.claim_critical(),
            Some(Claim {
                stage: TILE,
                row: 2
            }),
            "later frame must become exempt immediately when the oldest frame fails"
        );

        drop(leased);
        drop(later);
        drop(oldest);
        assert_eq!(buffers.live_units(), 0);
    }

    #[test]
    fn scheduled_decode_returns_live_units_to_zero_on_normal_and_failed_streams()
    -> core::result::Result<(), Box<dyn std::error::Error>> {
        const EIGHT_BIT_FIXTURE: &[u8] = include_bytes!(
            "../../../../tests/conformance/vectors/valid/\
             syn-3frame-derived-smvp-96x64-q100.ivf"
        );
        const TEN_BIT_FIXTURE: &[u8] = include_bytes!(
            "../../../../tests/conformance/vectors/valid/\
             syn-2frame-multirow-inter-64x256-10bit-q100.ivf"
        );
        const TWO_TILE_FIXTURE: &[u8] = include_bytes!(
            "../../../../tests/conformance/vectors/valid/\
             syn-4frame-bawp-tile-column-256x128.ivf"
        );

        let serial = crate::DecodeContext::new(crate::DecodeRuntimeConfig::new(
            splot_parallel::ThreadCount::from(1usize),
        ))?;
        let context = crate::DecodeContext::new(crate::DecodeRuntimeConfig::new(
            splot_parallel::ThreadCount::from(8usize),
        ))?;
        let live_units = |ctx: &crate::DecodeContext| {
            ctx.decode_buffers()
                .map_or(0, |buffers| buffers.live_units())
        };
        for fixture in [EIGHT_BIT_FIXTURE, TEN_BIT_FIXTURE, TWO_TILE_FIXTURE] {
            let expected = serial.decode_hash_report_bytes(fixture, DecodeOptions::default())?;
            let actual = context.decode_hash_report_bytes(fixture, DecodeOptions::default())?;
            assert_eq!(actual.frames.len(), expected.frames.len());
            for (got, want) in actual.frames.iter().zip(&expected.frames) {
                assert_eq!(got.hashes[0].digest_hex, want.hashes[0].digest_hex);
            }
            assert_eq!(live_units(&context), 0);
        }

        let buffers = context.decode_buffers().expect("retained decode buffers");
        let held: Vec<_> = (0..64).map(|_| buffers.checkout_unit_buffers()).collect();
        assert_eq!(buffers.live_units(), 64);
        for fixture in [EIGHT_BIT_FIXTURE, TEN_BIT_FIXTURE, TWO_TILE_FIXTURE] {
            let expected = serial.decode_hash_report_bytes(fixture, DecodeOptions::default())?;
            let actual = context.decode_hash_report_bytes(fixture, DecodeOptions::default())?;
            for (got, want) in actual.frames.iter().zip(&expected.frames) {
                assert_eq!(got.hashes[0].digest_hex, want.hashes[0].digest_hex);
            }
            assert_eq!(live_units(&context), 64);
        }
        drop(held);
        assert_eq!(live_units(&context), 0);

        let mut corrupted = TWO_TILE_FIXTURE.to_vec();
        let last = corrupted.len().saturating_sub(1);
        corrupted[last] ^= 0xff;
        assert!(
            context
                .decode_hash_report_bytes(&corrupted, DecodeOptions::default())
                .is_err()
        );
        assert_eq!(live_units(&context), 0);
        Ok(())
    }
}
