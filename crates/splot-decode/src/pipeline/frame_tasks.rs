// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! In-flight frames as row-scheduled stages: `SplitFrame`, `TipFrame`, and `FinishFrame`.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_core::simd::SimdBackend;
use splot_parallel::{Claim, FrameWork, ParallelStage, RowScheduler, RowWake, Stage, StripeStage};
use splot_recon::BitDepth;

use super::PipelineFrame;
use super::frame_engine::finish::WalkedFrame;
use super::inflight::{PendingFinish, PipelineFrameSlot, RefFrameSlot, SpareFramePlanes};
use crate::bitstream::byte_stream::UnitBytes;
use crate::bitstream::tile_payload::FrameQuantizerSnapshot;
#[cfg(feature = "block-evidence")]
use crate::block_evidence::{DecoderStage as TimedStage, timing::FrameTimer};
use crate::error::DecodeError;
use crate::filters::wienerns_lr::FrameFilterRecords;
use crate::filters::wienerns_lr::recon::{
    OwnedFilterFinish, OwnedFilterFrontier, OwnedFilterJob, OwnedFilterShell,
};
use crate::prediction::inter::{
    self, ScheduledTileRecon, ScheduledTileWorkspace,
    invalid_inter_tile_scheduling_state as inv_sched,
};
use crate::reference::buffer::RefSlots;
use crate::support::decode_buffers::DecodeBuffers;
use crate::{DecodeOptions, DecodePlannedObu, Result};

type MotionDeps = RefSlots<Option<inter::MotionFieldHandle>>;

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
const TIP_INIT: usize = 0;
const TIP_FINISH: usize = 1;
const TIP_PROJECT: usize = 2;
const TIP_BAND: usize = 3;
const FINISH_INIT: usize = 0;
const FINISH_ADVANCE: usize = 1;
const FINISH_OUTPUT: usize = 2;
const FINISH_FILTER: usize = 3;

#[inline]
const fn mk_claim(stage: usize, row: usize) -> Claim {
    Claim { stage, row }
}

#[inline]
fn take_opt<V>(slot: &Mutex<Option<V>>) -> Result<V> {
    slot.lock().take().ok_or_else(inv_sched)
}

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
    ($s:ty, $d:ident, $slot:ident, $pool:ident, $sp:ident, $tp:ident, $fn:ident) => {
        impl SplitSample for $s {
            const BIT_DEPTH: BitDepth = BitDepth::$d;
            def_fns! {
                fn erase(slot: RefFrameSlot<Self>) -> PipelineFrameSlot => PipelineFrameSlot::$d(slot);
                fn slot(frame: &PipelineFrame) -> Result<RefFrameSlot<Self>> => frame.$slot();
                fn pools(pools: &mut RowPools) -> &mut SamplePools<Self> => { let (d, t, b) = (pools.depth, pools.threads, &pools.buffers); pools.$pool.get_or_insert_with(|| SamplePools::new(d, t, b)) };
                fn split_work(slot: Arc<SplitFrame<Self>>) -> DecoderWork => DecoderWork::$sp(slot);
                fn tip_work(slot: Arc<TipFrame<Self>>) -> DecoderWork => DecoderWork::$tp(slot);
                fn finish_work(slot: Arc<FinishFrame<Self>>) -> DecoderWork => DecoderWork::$fn(slot);
            }
        }
    };
}
impl_split_sample!(u8, Eight, slot_eight, eight, Split8, Tip8, Finish8);
impl_split_sample!(u16, Ten, slot_ten, ten, Split16, Tip16, Finish16);

pub_enums! {
    #[derive(Clone)]
    pub(crate) enum DecoderWork {
        Split8(Arc<SplitFrame<u8>>), Split16(Arc<SplitFrame<u16>>),
        Tip8(Arc<TipFrame<u8>>), Tip16(Arc<TipFrame<u16>>),
        Finish8(Arc<FinishFrame<u8>>), Finish16(Arc<FinishFrame<u16>>),
        Grain(Arc<GrainTask>),
    }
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
            DecoderWork::Grain($inner) => $body,
        }
    };
}

impl FrameWork for DecoderWork {
    def_fns! {
        fn claim(&self) -> Option<Claim> => delegate_work!(self, frame => frame.claim());
        fn claim_critical(&self) -> Option<Claim> => match self {
            Self::Split8(f) => f.claim_critical(), Self::Split16(f) => f.claim_critical(),
            Self::Tip8(f) => f.claim_critical(), Self::Tip16(f) => f.claim_critical(),
            Self::Finish8(_) | Self::Finish16(_) | Self::Grain(_) => None,
        };
        fn done(&self) -> bool => delegate_work!(self, frame => frame.done());
    }
}

impl DecoderWork {
    #[inline]
    pub(crate) fn run_with_backend(&self, backend: SimdBackend, claim: Claim, worker: usize) {
        delegate_work!(self, frame => frame.run_with_backend(backend, claim, worker));
    }
}

pub_structs! {
    struct GrainInput { source: PipelineFrameSlot, grain: super::ActiveFilmGrain, spare: Option<super::PipelineDecodedFrame> }
    pub(crate) struct GrainTask {
        stage: Stage, input: Mutex<Option<GrainInput>>, pool: Arc<splot_recon::PlanePool>,
        output: Mutex<Option<Result<super::PipelineDecodedFrame>>>,
    }
}

impl GrainTask {
    def_fns! {
        pub(super) fn schedule(
            rows: &DecoderRowScheduler, frame: &PipelineFrame, grain: &super::ActiveFilmGrain,
            display: &mut crate::output::film_grain::DisplayStorage,
        ) -> Arc<Self> => {
            let task = Arc::new(Self {
                stage: Stage::new(1),
                input: Mutex::new(Some(GrainInput { source: frame.frame.alias(), grain: grain.clone(), spare: display.spares.pop() })),
                pool: Arc::clone(&display.pool),
                output: Mutex::new(None),
            });
            rows.push(DecoderWork::Grain(Arc::clone(&task)));
            task
        };
        fn claim(&self) -> Option<Claim> => self.stage.claim(|_| self.input.lock().as_ref().is_some_and(|i| i.source.is_terminal())).map(|r| mk_claim(OUTPUT, r));
        fn run_with_backend(&self, backend: SimdBackend, claim: Claim, _: usize) => {
            let res = self.input.lock().take().ok_or_else(super::missing_display_frame)
                .and_then(|i| i.source.ready()?.apply_grain(backend, Some(&i.grain), &self.pool, i.spare));
            *self.output.lock() = Some(res);
            self.stage.finish(claim.row);
        };
        pub(super) fn done(&self) -> bool => self.stage.is_finished();
        pub(super) fn cancel_pending(&self) => {
            if let Some(row) = self.stage.claim(|_| true) { self.input.lock().take(); self.stage.finish(row); }
        };
        pub(super) fn take(&self) -> Option<Result<super::PipelineDecodedFrame>> => self.output.lock().take();
    }
}

gen_structs! {
    struct StripeFilterRunner[T: SplitSample] {
        stage: StripeStage, output_ready: AtomicBool, jobs: Mutex<Vec<Option<OwnedFilterJob<T>>>>,
        error: Mutex<Option<DecodeError>>, output: Mutex<Option<OwnedFilterFinish<T>>>, shell: Mutex<Option<OwnedFilterShell<T>>>,
    }
    pub(crate) struct SplitFrameInputs[T: SplitSample] {
        #[cfg(feature = "block-evidence")] pub(crate) timer: Option<FrameTimer>,
        pub(crate) records: FrameFilterRecords, pub(crate) candidate: DecodePlannedObu,
        pub(crate) core: Arc<FrameHeaderCore>, pub(crate) sequence: Arc<SequenceHeader>,
        pub(crate) reference: Arc<inter::InterReferenceState<T>>, pub(crate) bit_depth: BitDepth,
        pub(crate) geometry: inter::FrameDecodeGeometry, pub(crate) motion: inter::MotionFieldHandle,
        pub(crate) parse_progress: Arc<inter::ParseProgress>, pub(crate) quantizer: FrameQuantizerSnapshot,
        pub(crate) products: inter::FrameProductWriters, pub(crate) unit: UnitBytes,
        pub(crate) entropy: inter::EntropyDependencies, pub(crate) motion_deps: MotionDeps,
        pub(crate) finish: PendingFinish<T>,
    }
    struct SplitFinish[T: SplitSample] {
        finish: PendingFinish<T>, candidate: DecodePlannedObu, unit: UnitBytes,
        core: Arc<FrameHeaderCore>, sequence: Arc<SequenceHeader>,
        reference: Arc<inter::InterReferenceState<T>>, quantizer: FrameQuantizerSnapshot,
    }
    struct SplitFrameCore {
        #[cfg(feature = "block-evidence")] timer: Option<FrameTimer>,
        wake: RowWake, options: DecodeOptions, stages: [Stage; 7], precompute: ParallelStage,
        tiles: ParallelStage, project: ParallelStage, tile_jobs: OnceLock<inter::TileParseJobs>,
        early_ready: AtomicBool, multi_tile: AtomicBool, parse_done: AtomicBool, prepared: AtomicBool, attached: AtomicBool,
        resolved_batches: AtomicUsize, awaiting_units: AtomicUsize, closed_rows: AtomicUsize,
        failed: AtomicBool, skip_precompute: AtomicBool,
        motion: Mutex<Option<inter::MotionFieldHandle>>, entropy: inter::EntropyDependencies,
        motion_deps: MotionDeps, parse_progress: Option<Arc<inter::ParseProgress>>,
        deferred: Mutex<Option<inter::DeferredInterWalk>>,
        payload_scratch: Mutex<Option<crate::bitstream::tile_payload::TilePayloadScratch>>,
        temporal: Mutex<Arc<inter::TemporalMvContext>>, backend: OnceLock<SimdBackend>,
    }
    pub(crate) struct SplitFrame[T: SplitSample] {
        core: SplitFrameCore, filters: StripeFilterRunner<T>, inputs: Mutex<Option<SplitFrameInputs<T>>>,
        early: Mutex<Option<inter::InterWalkEarly<T>>>,
        pending_filters: Mutex<Option<inter::PendingFilterAttach<T>>>, finish: Mutex<Option<SplitFinish<T>>>,
        recon: OnceLock<ScheduledTileRecon<T>>, workspace: Mutex<ScheduledTileWorkspace<T>>,
        workers: Arc<inter::InterReconScratchPool<T>>,
    }
    pub(crate) struct SplitFrames[T: SplitSample] {
        slots: Vec<Arc<SplitFrame<T>>>, parse: Vec<Arc<inter::ParseProgress>>, next: usize,
        depth: usize, workers: Arc<inter::InterReconScratchPool<T>>, buffers: Arc<DecodeBuffers>,
    }
    pub(crate) struct TipFrameInputs[T: SplitSample] {
        #[cfg(feature = "block-evidence")] pub(crate) timer: Option<FrameTimer>,
        pub(crate) candidate: DecodePlannedObu, pub(crate) core: Arc<FrameHeaderCore>,
        pub(crate) sequence: Arc<SequenceHeader>, pub(crate) reference: inter::InterReferenceState<T>,
        pub(crate) geometry: inter::FrameDecodeGeometry, pub(crate) products: inter::FrameProductWriters,
        pub(crate) motion: inter::MotionFieldHandle, pub(crate) finish: PendingFinish<T>,
        pub(crate) entropy: inter::EntropyDependencies, pub(crate) motion_deps: MotionDeps,
    }
    struct TipWork[T: SplitSample] {
        core: Arc<FrameHeaderCore>, sequence: Arc<SequenceHeader>,
        reference: inter::InterReferenceState<T>, stages: inter::TipOutputStages<T>,
    }
    pub(crate) struct TipFrame[T: SplitSample] {
        #[cfg(feature = "block-evidence")] timer: Option<FrameTimer>,
        wake: RowWake, options: DecodeOptions, inline: bool, spares: Arc<inter::TipSpares>,
        stages: [Stage; 3], bands: ParallelStage, failed: AtomicBool, inputs: Mutex<Option<TipFrameInputs<T>>>,
        entropy: inter::EntropyDependencies, motion_deps: MotionDeps, work: OnceLock<TipWork<T>>,
        motion: Mutex<Option<inter::MotionFieldHandle>>, finish: Mutex<Option<PendingFinish<T>>>,
    }
    pub(crate) struct FinishFrame[T: SplitSample] {
        #[cfg(feature = "block-evidence")] timer: Option<FrameTimer>,
        wake: RowWake, stages: [Stage; 3], started: AtomicBool, failed: AtomicBool,
        job: Mutex<Option<(PendingFinish<T>, WalkedFrame<T>)>>, finish: Mutex<Option<PendingFinish<T>>>,
        frontier: Mutex<Option<OwnedFilterFrontier<T>>>, filters: StripeFilterRunner<T>,
    }
    pub(crate) struct WorkPool[W] { slots: Vec<Arc<W>> }
    pub(crate) struct SamplePools[T: SplitSample] {
        pub(super) scratch: inter::InterDecodeScratch<T>, pub(super) split: SplitFrames<T>,
        tip: WorkPool<TipFrame<T>>, tip_spares: Arc<inter::TipSpares>, finish: WorkPool<FinishFrame<T>>,
        inline_filter_shell: Option<OwnedFilterShell<T>>,
    }
}

pub_structs! {
    pub(crate) struct RowPools {
        depth: usize, threads: usize, buffers: Arc<DecodeBuffers>,
        eight: Option<SamplePools<u8>>, ten: Option<SamplePools<u16>>,
    }
}

trait SplitFrameTyped {
    fn parse_start(
        &self,
        be: SimdBackend,
    ) -> Result<(inter::PendingInterWalk, inter::FrameDecodeGeometry)>;
    fn prepare(&self) -> Result<(usize, usize, usize, bool, bool)>;
    fn attach(&self) -> Result<()>;
    fn resolve(&self, be: SimdBackend, band: usize) -> Result<(usize, bool)>;
    fn project(&self, be: SimdBackend, band: usize) -> Result<()>;
    fn precompute(&self, be: SimdBackend, batch: usize, worker: usize) -> Result<()>;
    fn commit(&self, be: SimdBackend, batch: usize) -> Result<()>;
    fn frontier(&self, be: SimdBackend, row: usize) -> Result<usize>;
    fn filter(&self, be: SimdBackend, stripe: usize) -> Result<()>;
    fn output(&self) -> Result<()>;
    fn fail_typed(&self, be: SimdBackend, err: DecodeError);
    fn recon_ready(&self, kind: u8, idx: usize) -> bool;
    fn filter_state(&self) -> (&StripeStage, &AtomicBool);
}

impl SplitFrameCore {
    def_fns! {
        fn new(wake: RowWake, options: &DecodeOptions) -> Self => Self {
            #[cfg(feature = "block-evidence")] timer: None,
            wake, options: *options, stages: core::array::from_fn(|_| Stage::new(0)), precompute: ParallelStage::new(), tiles: ParallelStage::new(), project: ParallelStage::new(),
            tile_jobs: OnceLock::new(), early_ready: AtomicBool::new(false), multi_tile: AtomicBool::new(false), parse_done: AtomicBool::new(false), prepared: AtomicBool::new(false), attached: AtomicBool::new(false),
            resolved_batches: AtomicUsize::new(0), awaiting_units: AtomicUsize::new(0), closed_rows: AtomicUsize::new(0), failed: AtomicBool::new(false), skip_precompute: AtomicBool::new(false),
            motion: Mutex::new(None), entropy: inter::EntropyDependencies::default(), motion_deps: RefSlots::default(), parse_progress: None, deferred: Mutex::new(None), payload_scratch: Mutex::new(None), temporal: Mutex::new(Arc::new(inter::TemporalMvContext::empty())), backend: OnceLock::new(),
        };
        fn reset_with(&mut self, check: impl FnOnce() -> bool) -> bool => {
            self.tile_jobs.take(); self.backend.take(); self.motion.get_mut().take(); self.entropy = inter::EntropyDependencies::default(); self.motion_deps = RefSlots::default(); self.parse_progress.take(); self.deferred.get_mut().take(); self.payload_scratch.get_mut().take();
            if Arc::get_mut(self.temporal.get_mut()).is_none() || !check() { return false; }
            for stage in &mut self.stages { stage.reset(0); }
            self.precompute.reset(); self.tiles.reset(); self.project.reset();
            for b in [&mut self.early_ready, &mut self.multi_tile, &mut self.parse_done, &mut self.prepared, &mut self.attached, &mut self.failed, &mut self.skip_precompute] { *b.get_mut() = false; }
            for n in [&mut self.resolved_batches, &mut self.awaiting_units, &mut self.closed_rows] { *n.get_mut() = 0; }
            true
        };
        fn arm(&mut self, motion: inter::MotionFieldHandle, entropy: inter::EntropyDependencies, motion_deps: MotionDeps, parse_progress: Arc<inter::ParseProgress>) => {
            (*self.motion.get_mut(), self.entropy, self.motion_deps, self.parse_progress) = (Some(motion), entropy, motion_deps, Some(parse_progress));
            for st in [PARSE, PREPARE, ATTACH, OUTPUT] { self.stages[st].reset(1); }
        };
        fn parse(&self, typed: &dyn SplitFrameTyped, be: SimdBackend) -> Result<()> => {
            if self.failed.load(Ordering::Acquire) { return Ok(()); }
            let (mut pending, geometry) = typed.parse_start(be)?;
            if pending.tiles() > 1 {
                let jobs = pending.into_tile_jobs()?;
                let tiles = jobs.len();
                { let _g = self.deferred.lock(); if self.failed.load(Ordering::Acquire) { jobs.fail(); return Ok(()); } else if self.tile_jobs.set(jobs).is_err() { return Err(inv_sched()); } }
                self.tiles.set_rows(tiles);
                self.multi_tile.store(true, Ordering::Release);
                self.early_ready.store(true, Ordering::Release);
                self.wake.notify_many(tiles);
                return Ok(());
            }
            self.early_ready.store(true, Ordering::Release);
            self.wake.notify_many(1);
            let upr = core::num::NonZeroUsize::new(geometry.mi_dimensions().1.div_ceil(geometry.sb_h4().max(1))).unwrap_or(core::num::NonZeroUsize::MIN);
            if pending.parse_units_while(upr, || !self.failed.load(Ordering::Acquire))? { self.parse_finished(pending.finish(be)?)?; }
            Ok(())
        };
        fn parse_tile(&self, be: SimdBackend, tile: usize) -> Result<()> => {
            if self.failed.load(Ordering::Acquire) { return Ok(()); }
            if let inter::TileParseOutcome::FrameDone(def) = self.tile_jobs.get().ok_or_else(inv_sched)?.parse_tile(be, tile, || !self.failed.load(Ordering::Acquire))? { self.parse_finished(def)?; }
            Ok(())
        };
        fn finalize_deferred(&self, def: inter::DeferredInterWalk) -> Result<()> => {
            let be = *self.backend.get().ok_or_else(inv_sched)?;
            let scratch = def.finalize_stream(be, self.entropy.reused_ccso())?;
            *self.payload_scratch.lock() = Some(scratch);
            self.parse_done.store(true, Ordering::SeqCst);
            Ok(())
        };
        fn parse_finished(&self, mut def: inter::DeferredInterWalk) -> Result<()> => {
            if self.failed.load(Ordering::Acquire) { return Ok(()); }
            def.publish_products()?;
            {
                let mut slot = self.deferred.lock();
                if self.failed.load(Ordering::Acquire) { return Ok(()); }
                if !self.entropy.ccso_settled() { *slot = Some(def); return Ok(()); }
            }
            self.finalize_deferred(def)?;
            if self.prepared.load(Ordering::SeqCst) { self.wake.notify_many(1); }
            Ok(())
        };
        fn commit_ready(&self, b: usize) -> bool => if self.skip_precompute.load(Ordering::Acquire) { b < self.resolved_batches.load(Ordering::Acquire) } else { self.precompute.is_done(b) };
        fn claim_precompute(&self, typed: &dyn SplitFrameTyped) -> Option<Claim> => {
            if self.skip_precompute.load(Ordering::Acquire) { return None; }
            let limit = self.resolved_batches.load(Ordering::Acquire);
            self.precompute.claim_until(limit, |b| typed.recon_ready(2, b) && typed.recon_ready(3, b))
                .or_else(|| self.precompute.claim_until(limit, |b| typed.recon_ready(2, b)))
                .map(|r| mk_claim(PRECOMPUTE, r))
        };
        fn attach_ready(&self) -> bool =>
            self.prepared.load(Ordering::SeqCst) && self.entropy.ccso_settled() && (!self.multi_tile.load(Ordering::Acquire) || self.tiles.is_finished());
        fn frontier_ready(&self, row: usize) -> bool => row < self.closed_rows.load(Ordering::SeqCst) && (row + 1 < self.stages[FRONTIER].rows() || self.attached.load(Ordering::SeqCst));
        fn claim_project(&self, typed: &dyn SplitFrameTyped) -> Option<Claim> =>
            self.project.claim_until(self.stages[RESOLVE].next() + 3, |b| typed.recon_ready(1, b)).map(|r| mk_claim(PROJECT, r));
        fn resolve_ready(&self, band: usize) -> bool => { let aw = self.awaiting_units.load(Ordering::SeqCst); (aw == 0 || self.parse_progress.as_ref().is_some_and(|p| p.cell().current() >= aw)) && self.project.is_done(band) };
        fn wake_ready_batch(&self, typed: &dyn SplitFrameTyped, batch: usize) => { if batch < self.resolved_batches.load(Ordering::Acquire) && !self.precompute.is_done(batch) && typed.recon_ready(2, batch) { self.wake.notify_many(1); } };
        fn fail(&self, typed: &dyn SplitFrameTyped, be: SimdBackend, err: DecodeError) => {
            if self.failed.swap(true, Ordering::AcqRel) { return; }
            drop(self.deferred.lock().take());
            drop(self.payload_scratch.lock().take());
            if let Some(jobs) = self.tile_jobs.get() { jobs.fail(); }
            if let Some(parse) = self.parse_progress.as_ref() { parse.fail(); }
            if let Some(motion) = self.motion.lock().as_ref() { motion.fail(); }
            typed.fail_typed(be, err); self.wake.notify();
        };
        fn claim_critical(&self) -> Option<Claim> => if self.failed.load(Ordering::Acquire) || (!self.early_ready.load(Ordering::Acquire) && !self.entropy.is_settled()) { None } else { self.stages[PARSE].claim(|_| true).map(|r| mk_claim(PARSE, r)).or_else(|| self.tiles.claim(|_| true).map(|r| mk_claim(TILE, r))) };
        fn claim(&self, typed: &dyn SplitFrameTyped) -> Option<Claim> => {
            if self.failed.load(Ordering::Acquire) || !self.early_ready.load(Ordering::Acquire) { return None; }
            if let Some(r) = self.stages[PREPARE].claim(|_| self.early_ready.load(Ordering::Acquire) && self.motion_deps.iter().flatten().all(inter::MotionFieldHandle::metadata_settled)) { return Some(mk_claim(PREPARE, r)); }
            if let Some(r) = self.stages[ATTACH].claim(|_| self.attach_ready()) { return Some(mk_claim(ATTACH, r)); }
            if !typed.recon_ready(0, 0) { return None; }
            if let Some(c) = self.claim_project(typed) { return Some(c); }
            if let Some(r) = self.stages[RESOLVE].claim(|b| self.resolve_ready(b)) { return Some(mk_claim(RESOLVE, r)); }
            if let Some(r) = self.stages[COMMIT].claim(|b| self.commit_ready(b)) { return Some(mk_claim(COMMIT, r)); }
            if let Some(r) = self.stages[FRONTIER].claim(|r| self.frontier_ready(r)) { return Some(mk_claim(FRONTIER, r)); }
            let (filter, output_ready) = typed.filter_state();
            if let Some(st) = filter.claim() { return Some(mk_claim(FILTER, st)); }
            if !self.skip_precompute.load(Ordering::Acquire) && let Some(c) = self.claim_precompute(typed) { return Some(c); }
            self.stages[OUTPUT].claim(|_| self.parse_done.load(Ordering::SeqCst) && output_ready.load(Ordering::Acquire) && self.stages[FRONTIER].is_finished() && filter.is_finished()).map(|r| mk_claim(OUTPUT, r))
        };
        fn done(&self) -> bool => self.failed.load(Ordering::Acquire) || self.stages[OUTPUT].is_finished();
        fn run_with_backend(&self, typed: &dyn SplitFrameTyped, be: SimdBackend, mut claim: Claim, worker: usize) => { let _ = self.backend.set(be); loop {
            if claim.stage == PRECOMPUTE && self.stages[COMMIT].claim(|b| b == claim.row).is_some() { self.precompute.finish(claim.row); claim.stage = COMMIT; self.wake_ready_batch(typed, claim.row + 1); }
            let mut unlocked = 0usize;
            #[cfg(feature = "block-evidence")] let interval = self.timer.as_ref().map(FrameTimer::start);
            let out = match claim.stage {
                PARSE => self.parse(typed, be).map(|()| true),
                PREPARE => typed.prepare().map(|(rlen, blen, flen, pr, skip)| {
                    self.skip_precompute.store(skip, Ordering::Release);
                    self.stages[RESOLVE].set_rows(rlen); self.project.set_rows(rlen); self.precompute.set_rows(if skip { 0 } else { blen }); self.stages[COMMIT].set_rows(blen);
                    self.stages[FRONTIER].set_rows(flen); self.prepared.store(true, Ordering::SeqCst);
                    unlocked = usize::from(pr) + usize::from(self.entropy.ccso_settled() && (!self.multi_tile.load(Ordering::Acquire) || self.tiles.is_finished())); true
                }),
                ATTACH => typed.attach().and_then(|()| {
                    self.attached.store(true, Ordering::SeqCst);
                    if let Some(def) = self.deferred.lock().take() { self.finalize_deferred(def)?; }
                    Ok(true)
                }),
                RESOLVE => typed.resolve(be, claim.row).map(|(ready, done)| {
                    let next_r = claim.row + 1;
                    unlocked = ready + usize::from(done && self.project.is_done(next_r)) + usize::from(done && next_r + 2 < self.stages[RESOLVE].rows() && typed.recon_ready(1, next_r + 2));
                    done
                }),
                COMMIT => typed.commit(be, claim.row).map(|()| true),
                FRONTIER => typed.frontier(be, claim.row).map(|n| { unlocked = n; true }),
                PRECOMPUTE => typed.precompute(be, claim.row, worker).map(|()| true),
                TILE => self.parse_tile(be, claim.row).map(|()| true),
                PROJECT => typed.project(be, claim.row).map(|()| true),
                FILTER => typed.filter(be, claim.row).map(|()| true),
                _ => typed.output().map(|()| true),
            };
            #[cfg(feature = "block-evidence")] if let Some((timer, start)) = interval { timer.record(start, match claim.stage { PARSE | TILE => TimedStage::Parse, PREPARE => TimedStage::Prepare, ATTACH => TimedStage::Attach, RESOLVE => TimedStage::Resolve, PROJECT => TimedStage::Project, COMMIT => TimedStage::Commit, FRONTIER => TimedStage::Frontier, PRECOMPUTE => TimedStage::Precompute, FILTER => TimedStage::Filter, _ => TimedStage::Output }); }
            let retry = matches!(out, Ok(false));
            match claim.stage { PRECOMPUTE => self.precompute.finish(claim.row), TILE => self.tiles.finish(claim.row), PROJECT => self.project.finish(claim.row), FILTER => typed.filter_state().0.finish(), RESOLVE if retry => self.stages[RESOLVE].retry(claim.row), st => self.stages[st].finish(claim.row) }
            if let Err(err) = out { self.fail(typed, be, err); break; }
            if retry { let wake = unlocked + usize::from(self.resolve_ready(claim.row)); if wake > 0 { self.wake.notify_many(wake); } break; }
            let (f, out) = typed.filter_state();
            if claim.stage == ATTACH { unlocked = usize::from(self.frontier_ready(self.stages[FRONTIER].next())); }
            else if claim.stage == PROJECT { let np = claim.row + 1; unlocked = usize::from(self.resolve_ready(self.stages[RESOLVE].next())) + usize::from(np <= self.stages[RESOLVE].next() + 2 && np < self.stages[RESOLVE].rows() && typed.recon_ready(1, np)); }
            else if claim.stage == FILTER && f.is_finished() { unlocked = usize::from(self.parse_done.load(Ordering::SeqCst) && out.load(Ordering::Acquire) && self.stages[FRONTIER].is_finished()); }
            let (claim_pre, claim_fr, claim_cm) = (|| self.claim_precompute(typed), || self.stages[FRONTIER].claim(|r| self.frontier_ready(r)).map(|r| mk_claim(FRONTIER, r)), || self.stages[COMMIT].claim(|b| self.commit_ready(b)).map(|r| mk_claim(COMMIT, r)));
            let next = match claim.stage {
                PARSE => self.tiles.claim(|_| true).map(|r| mk_claim(TILE, r)),
                TILE => self.tiles.claim(|_| true).map(|r| mk_claim(TILE, r)).or_else(|| self.stages[ATTACH].claim(|_| self.attach_ready()).map(|r| mk_claim(ATTACH, r))),
                ATTACH => claim_fr(),
                PROJECT => self.stages[RESOLVE].claim(|b| self.resolve_ready(b)).map(|r| mk_claim(RESOLVE, r)).or_else(|| self.claim_project(typed)),
                RESOLVE => if self.skip_precompute.load(Ordering::Acquire) { claim_cm() } else { claim_pre() },
                PRECOMPUTE => claim_cm().or_else(claim_pre),
                COMMIT => claim_fr().or_else(claim_cm),
                FRONTIER => claim_fr().or_else(|| (unlocked > 0).then(|| f.claim().map(|st| mk_claim(FILTER, st))).flatten()),
                FILTER => f.claim().map(|st| mk_claim(FILTER, st)).or_else(|| self.stages[OUTPUT].claim(|_| self.parse_done.load(Ordering::SeqCst) && f.is_finished() && out.load(Ordering::Acquire) && self.stages[FRONTIER].is_finished()).map(|r| mk_claim(OUTPUT, r))),
                _ => None,
            };
            if claim.stage == PRECOMPUTE && !matches!(next, Some(Claim { stage: PRECOMPUTE, row }) if row == claim.row + 1) { self.wake_ready_batch(typed, claim.row + 1); }
            let wake_others = match (claim.stage, next) { (FRONTIER, Some(c)) if c.stage == FRONTIER => unlocked, (PROJECT | RESOLVE | ATTACH | FRONTIER | FILTER, Some(_)) => unlocked.saturating_sub(1), (COMMIT, Some(c)) if c.stage == COMMIT => usize::from(self.frontier_ready(self.stages[FRONTIER].next())), (COMMIT, _) => usize::from(self.commit_ready(claim.row + 1)), _ => unlocked };
            if wake_others > 0 { self.wake.notify_many(wake_others); }
            match next { Some(n) => claim = n, None => break }
        } };
    }
}

impl<T: SplitSample> SplitFrame<T> {
    def_fns! {
        fn new(wake: RowWake, options: &DecodeOptions, workers: Arc<inter::InterReconScratchPool<T>>) -> Self => Self {
            core: SplitFrameCore::new(wake, options), filters: StripeFilterRunner::new(),
            inputs: Mutex::new(None), early: Mutex::new(None), pending_filters: Mutex::new(None),
            finish: Mutex::new(None), recon: OnceLock::new(),
            workspace: Mutex::new(ScheduledTileWorkspace::default()), workers,
        };
        fn reset(&mut self) -> bool => {
            self.inputs.get_mut().take(); self.early.get_mut().take(); self.pending_filters.get_mut().take();
            self.finish.get_mut().take();
            if let Some(recon) = self.recon.take() { recon.retire_into(self.workspace.get_mut()); }
            self.filters.reset();
            let ws = self.workspace.get_mut();
            self.core.reset_with(|| ws.producer_storage_reusable() && ws.retire_reference_handles())
        };
        fn arm(&mut self, mut inputs: SplitFrameInputs<T>) => {
            #[cfg(feature = "block-evidence")] { self.core.timer = inputs.timer.take(); }
            self.core.arm(inputs.motion.clone(), core::mem::take(&mut inputs.entropy), core::mem::take(&mut inputs.motion_deps), Arc::clone(&inputs.parse_progress));
            *self.inputs.get_mut() = Some(inputs);
        };
        fn recon_state(&self) -> Result<&ScheduledTileRecon<T>> => self.recon.get().ok_or_else(inv_sched);
        fn claim_critical(&self) -> Option<Claim> => self.core.claim_critical();
        fn claim(&self) -> Option<Claim> => self.core.claim(self);
        fn done(&self) -> bool => self.core.done();
        fn run_with_backend(&self, be: SimdBackend, claim: Claim, worker: usize) => self.core.run_with_backend(self, be, claim, worker);
    }
}

impl<T: SplitSample> SplitFrameTyped for SplitFrame<T> {
    def_fns! {
        fn parse_start(&self, be: SimdBackend) -> Result<(inter::PendingInterWalk, inter::FrameDecodeGeometry)> => {
            let SplitFrameInputs { records, candidate, core, sequence, reference, bit_depth, geometry, motion, parse_progress, quantizer, products, unit, finish, .. } = take_opt(&self.inputs)?;
            *self.finish.lock() = Some(SplitFinish {
                finish, candidate: candidate.clone(), unit: unit.clone(), core: Arc::clone(&core),
                sequence: Arc::clone(&sequence), reference: Arc::clone(&reference), quantizer: quantizer.clone(),
            });
            let start = inter::InterFrameStart { records, candidate, core, sequence, options: &self.core.options, reference, bit_depth, geometry, motion, parse_progress, quantizer, products };
            let (early, pending) = { let mut ws = self.workspace.lock(); start.run(be, unit, &mut ws)? };
            *self.early.lock() = Some(early);
            Ok((pending, geometry))
        };
        fn prepare(&self) -> Result<(usize, usize, usize, bool, bool)> => {
            let (early, progress) = (take_opt(&self.early)?, self.finish.lock().as_ref().ok_or_else(inv_sched)?.finish.progress_handle());
            let (sched, pf) = early.prepare_scheduled(&mut self.workspace.lock(), &mut self.core.temporal.lock(), Arc::clone(&self.workers), progress)?;
            let dims = (sched.resolve_len(), sched.len(), sched.frontier_len(), sched.resolve_ready(0), sched.skip_precompute());
            self.filters.prepare(sched.filter_count());
            *self.pending_filters.lock() = Some(pf);
            self.recon.set(sched).map_err(|_| inv_sched()).map(|()| dims)
        };
        fn attach(&self) -> Result<()> => {
            let (pf, shell) = (take_opt(&self.pending_filters)?, self.filters.take_shell().unwrap_or_else(|| Arc::new(None)));
            pf.attach_filters(self.recon_state()?, shell, self.core.entropy.reused_ccso())
        };
        fn resolve(&self, be: SimdBackend, band: usize) -> Result<(usize, bool)> => {
            let recon = self.recon_state()?;
            let (batches, awaiting) = recon.resolve(be, band)?;
            self.core.resolved_batches.fetch_max(batches.end, Ordering::AcqRel);
            let ready = batches.filter(|&b| recon.batch_ready(b)).count();
            self.core.awaiting_units.store(awaiting.unwrap_or(0), Ordering::Release);
            Ok((ready, awaiting.is_none()))
        };
        fn project(&self, be: SimdBackend, band: usize) -> Result<()> => self.recon_state()?.project(be, band);
        fn precompute(&self, be: SimdBackend, batch: usize, worker: usize) -> Result<()> => self.recon_state()?.precompute(be, batch, worker, &self.core.stages[COMMIT]);
        fn commit(&self, be: SimdBackend, batch: usize) -> Result<()> => {
            let handed = self.recon_state()?.commit(be, batch)?;
            self.core.closed_rows.fetch_max(handed, Ordering::SeqCst);
            Ok(())
        };
        fn frontier(&self, be: SimdBackend, row: usize) -> Result<usize> => {
            let recon = self.recon_state()?;
            let mut prog = recon.frontier(be, row)?;
            let res = self.filters.publish(prog.filters.drain(..), prog.output);
            recon.recycle_filter_jobs(prog.filters);
            res
        };
        fn filter(&self, be: SimdBackend, stripe: usize) -> Result<()> => self.filters.run_stripe(be, stripe);
        fn output(&self) -> Result<()> => {
            if let Some(scratch) = self.core.payload_scratch.lock().take() {
                self.recon_state()?.restore_payload_scratch(scratch)?;
            }
            self.filters.finish_output(|| Ok(take_opt(&self.finish)?.finish), || Ok(None))
        };
        fn fail_typed(&self, be: SimdBackend, err: DecodeError) => {
            drop((self.inputs.lock().take(), self.early.lock().take(), self.pending_filters.lock().take()));
            self.filters.clear();
            if let Some(recon) = self.recon.get() { recon.fail_temporal(); }
            let Some(SplitFinish { finish, candidate, unit, core, sequence, reference, quantizer }) = self.finish.lock().take() else { return };
            if !self.core.early_ready.load(Ordering::Acquire) { return finish.fail(err); }
            let options = self.core.options;
            finish.fail_with(Box::new(move |pools| {
                let _scopes = quantizer.install_frame();
                let Some(mut writers) = inter::FrameProductWriters::fresh() else { return err };
                match inter::walk_frame(be, &mut T::pools(pools).scratch, &candidate, unit.view(), core, &sequence, &options, Some(&reference), T::BIT_DEPTH, &mut writers) {
                    Err(first) => first,
                    Ok(_) => err,
                }
            }));
        };
        fn recon_ready(&self, kind: u8, idx: usize) -> bool => match (kind, self.recon.get()) {
            (0, Some(_)) => true, (1, Some(r)) => r.resolve_ready(idx), (2, Some(r)) => r.batch_ready(idx), (3, Some(r)) => r.precompute_row_free(idx), _ => false,
        };
        fn filter_state(&self) -> (&StripeStage, &AtomicBool) => (&self.filters.stage, &self.filters.output_ready);
    }
}

impl<T: SplitSample> SplitFrames<T> {
    def_fns! {
        pub(crate) fn new(depth: usize, threads: usize, buffers: &Arc<DecodeBuffers>) -> Self => Self {
            slots: Vec::new(), parse: Vec::new(), next: 0, depth: depth.max(1),
            workers: Arc::new(inter::InterReconScratchPool::new(threads.max(1))), buffers: Arc::clone(buffers),
        };
        pub(crate) fn reserve(&mut self, rows: &DecoderRowScheduler, options: &DecodeOptions) -> (usize, Arc<inter::ParseProgress>) => {
            let idx = self.next;
            self.next = (idx + 1) % self.depth;
            if idx == self.slots.len() {
                self.slots.push(Arc::new(SplitFrame::new(rows.wake(), options, Arc::clone(&self.workers))));
                self.parse.push(Arc::default());
            }
            let slot = &mut self.slots[idx];
            rows.wait(|| Arc::get_mut(slot).is_some_and(|f| { f.core.options = *options; f.reset() }));
            let (parse, bufs) = (&mut self.parse[idx], &self.buffers);
            rows.wait(|| Arc::get_mut(parse).is_some_and(|p| p.reset(bufs)));
            (idx, Arc::clone(parse))
        };
        pub(crate) fn push(
            &mut self, rows: &DecoderRowScheduler, idx: usize, reference: inter::InterReferenceState<T>,
            inputs: impl FnOnce(Arc<inter::InterReferenceState<T>>) -> SplitFrameInputs<T>,
        ) -> Result<()> => {
            let slot = self.slots.get_mut(idx).ok_or_else(inv_sched)?;
            let frame = Arc::get_mut(slot).ok_or_else(inv_sched)?;
            let reference = frame.workspace.get_mut().install_reference(reference)?;
            frame.arm(inputs(reference));
            rows.push(T::split_work(Arc::clone(slot)));
            Ok(())
        };
        pub(crate) fn drain(&mut self, rows: &DecoderRowScheduler) => {
            for slot in &mut self.slots { rows.wait(|| Arc::strong_count(slot) == 1); }
        };
        fn retire_idle(&mut self) => {
            let mut idle = 0;
            loop {
                let now: usize = self.slots.iter_mut().filter_map(Arc::get_mut).map(|f| usize::from(f.reset())).sum();
                if now == idle { return; }
                idle = now;
            }
        };
    }
}

impl<T: SplitSample> TipFrame<T> {
    def_fns! {
        fn new(wake: RowWake, options: &DecodeOptions, spares: Arc<inter::TipSpares>) -> Self => Self {
            #[cfg(feature = "block-evidence")] timer: None,
            wake, options: *options, inline: false, spares, stages: core::array::from_fn(|_| Stage::new(0)),
            bands: ParallelStage::new(), failed: AtomicBool::new(false), inputs: Mutex::new(None),
            entropy: inter::EntropyDependencies::default(), motion_deps: RefSlots::default(),
            work: OnceLock::new(), motion: Mutex::new(None), finish: Mutex::new(None),
        };
        fn reset(&mut self) => {
            for st in &mut self.stages { st.reset(0); }
            self.bands.reset(); *self.failed.get_mut() = false; self.inputs.get_mut().take();
            self.entropy = inter::EntropyDependencies::default(); self.motion_deps = RefSlots::default();
            if let Some(w) = self.work.take() { self.spares.lock().push(w.stages.into_spares()); }
            self.motion.get_mut().take(); self.finish.get_mut().take();
        };
        fn arm(&mut self, mut inputs: TipFrameInputs<T>) => {
            #[cfg(feature = "block-evidence")] { self.timer = inputs.timer.take(); }
            self.entropy = core::mem::take(&mut inputs.entropy);
            self.motion_deps = core::mem::take(&mut inputs.motion_deps);
            *self.motion.get_mut() = Some(inputs.motion.clone());
            self.stages[TIP_INIT].reset(1); self.stages[TIP_FINISH].reset(1); self.stages[TIP_PROJECT].reset(0);
            *self.inputs.get_mut() = Some(inputs);
        };
        fn init(&self, be: SimdBackend) -> Result<()> => {
            let TipFrameInputs { candidate, core, sequence, reference, geometry, mut products, motion, finish, .. } = take_opt(&self.inputs)?;
            let progress = finish.progress_handle();
            *self.finish.lock() = Some(finish);
            let (cdfs, segs) = inter::tip_output_products(be, &core, &candidate, &sequence, &self.options, &reference, &geometry, &mut products)?;
            let _ = products.settle(cdfs, None, segs);
            let spares = self.spares.lock().pop();
            let work = inter::TipOutputStages::init(be, spares, progress, &sequence, &core, &reference, geometry, candidate.offset(), (!self.inline).then_some(motion))?;
            self.bands.set_rows(work.band_count());
            self.stages[TIP_PROJECT].set_rows(work.projected_bands());
            let unlocked = if work.projected_bands() == 0 { work.band_count() } else { 1 };
            let _ = self.work.set(TipWork { core, sequence, reference, stages: work });
            if !self.inline && unlocked > 0 { self.wake.notify_many(unlocked); }
            Ok(())
        };
        fn work(&self) -> Result<&TipWork<T>> => self.work.get().ok_or_else(inv_sched);
        fn band(&self, be: SimdBackend, idx: usize) -> Result<()> => {
            let w = self.work()?;
            if let Some(field) = w.stages.band(be, idx, &w.sequence, &w.core, &w.reference)? && let Some(m) = self.motion.lock().take() {
                m.publish(field);
            }
            Ok(())
        };
        fn project(&self, be: SimdBackend, idx: usize) -> Result<()> => {
            let w = self.work()?;
            w.stages.project(be, idx, &w.core, &w.reference)
        };
        fn finish_frame(&self, be: SimdBackend) -> Result<()> => {
            let w = self.work()?;
            w.stages.check_complete()?;
            if let Some(m) = self.motion.lock().take() { m.fail(); }
            take_opt(&self.finish)?.freeze_written(|ws| inter::deblock_tip_output(be, ws, &w.sequence, &w.core));
            Ok(())
        };
        fn claim_band(&self) -> Option<Claim> => {
            let w = self.work.get()?;
            self.bands.claim(|b| w.stages.band_admitted(b, &w.core, &w.reference)).map(|r| mk_claim(TIP_BAND, r))
        };
        fn claim_finish(&self) -> Option<Claim> => self.stages[TIP_FINISH].claim(|_| self.bands.is_finished()).map(|r| mk_claim(TIP_FINISH, r));
        fn fail(&self, err: DecodeError) => {
            if self.failed.swap(true, Ordering::AcqRel) { return; }
            self.inputs.lock().take();
            if let Some(m) = self.motion.lock().take() { m.fail(); }
            if let Some(f) = self.finish.lock().take() { f.fail(err); }
            self.wake.notify();
        };
        fn claim_critical(&self) -> Option<Claim> => {
            if self.failed.load(Ordering::Acquire) || self.stages[TIP_INIT].is_finished() { return None; }
            self.stages[TIP_INIT].claim(|_| self.entropy.is_settled() && self.motion_deps.iter().flatten().all(inter::MotionFieldHandle::metadata_settled)).map(|r| mk_claim(TIP_INIT, r))
        };
        fn claim(&self) -> Option<Claim> => {
            if self.failed.load(Ordering::Acquire) { return None; }
            let w = self.work.get()?;
            if let Some(r) = self.stages[TIP_PROJECT].claim(|b| w.stages.projection_ready(b, &w.reference)) { return Some(mk_claim(TIP_PROJECT, r)); }
            self.claim_band().or_else(|| self.claim_finish())
        };
        fn done(&self) -> bool => self.failed.load(Ordering::Acquire) || self.stages[TIP_FINISH].is_finished();
        fn run_with_backend(&self, be: SimdBackend, mut claim: Claim, _: usize) => {
            loop {
                #[cfg(feature = "block-evidence")] let interval = self.timer.as_ref().map(FrameTimer::start);
                let out = match claim.stage {
                    TIP_INIT => self.init(be), TIP_PROJECT => self.project(be, claim.row),
                    TIP_BAND => self.band(be, claim.row), _ => self.finish_frame(be),
                };
                #[cfg(feature = "block-evidence")] if let Some((timer, start)) = interval { timer.record(start, match claim.stage {
                    TIP_INIT => TimedStage::TipInit, TIP_PROJECT => TimedStage::Project,
                    TIP_BAND => TimedStage::TipBand, _ => TimedStage::Output,
                }); }
                match claim.stage { TIP_BAND => self.bands.finish(claim.row), st => self.stages[st].finish(claim.row) }
                if let Err(err) = out { self.fail(err); break; }
                let next = match claim.stage { TIP_PROJECT => self.claim_band(), TIP_BAND => self.claim_finish(), _ => None };
                if claim.stage == TIP_PROJECT { self.wake.notify_many(1 + usize::from(next.is_some())); }
                else if claim.stage == TIP_BAND && next.is_none() && !self.bands.is_finished() { self.wake.notify_many(1); }
                match next { Some(n) => claim = n, None => break }
            }
        };
    }
}

def_fns! {
    pub(crate) fn reserve_tip_output[T: SpareFramePlanes](
        core: &FrameHeaderCore, seq: &SequenceHeader, bd: BitDepth, erase: fn(RefFrameSlot<T>) -> PipelineFrameSlot,
        frames: &mut super::FrameStore, ring: &mut super::inflight::InflightRing, fidx: usize,
    ) -> Result<(PipelineFrameSlot, PendingFinish<T>, inter::FrameDecodeGeometry, inter::FrameProductWriters, inter::MotionFieldHandle)> => {
        let geometry = inter::FrameDecodeGeometry::new(core, seq, bd, false)?;
        let motion = frames.reserve_motion(geometry.motion_layout())?;
        let (slot, finish) = super::inflight::reserve_pending_slot(geometry.info(), core.refresh_frame_flags != Some(0), erase, ring, frames, fidx)?;
        Ok((slot, finish, geometry, frames.reserve_products()?, motion))
    };
}

impl<T: SplitSample> FinishFrame<T> {
    def_fns! {
        fn new(wake: RowWake) -> Self => Self {
            #[cfg(feature = "block-evidence")] timer: None,
            wake, stages: core::array::from_fn(|_| Stage::new(0)), started: AtomicBool::new(false), failed: AtomicBool::new(false),
            job: Mutex::new(None), finish: Mutex::new(None), frontier: Mutex::new(None), filters: StripeFilterRunner::new(),
        };
        fn reset(&mut self) => {
            for st in &mut self.stages { st.reset(0); }
            *self.started.get_mut() = false; *self.failed.get_mut() = false;
            self.job.get_mut().take(); self.finish.get_mut().take(); self.frontier.get_mut().take();
            self.filters.reset();
        };
        fn arm(&mut self, finish: PendingFinish<T>, walked: WalkedFrame<T>, #[cfg(feature = "block-evidence")] timer: Option<FrameTimer>) => {
            #[cfg(feature = "block-evidence")] { self.timer = timer; }
            *self.job.get_mut() = Some((finish, walked));
            self.stages[FINISH_INIT].reset(1); self.stages[FINISH_OUTPUT].reset(1);
        };
        fn init(&self, be: SimdBackend) -> Result<()> => {
            let (finish, walked) = take_opt(&self.job)?;
            let progress = finish.progress_handle();
            *self.finish.lock() = Some(finish);
            let frontier = walked.into_frontier(be, progress, self.filters.take_shell())?;
            let stripes = frontier.stripes();
            self.filters.prepare(stripes);
            self.stages[FINISH_ADVANCE].set_rows(stripes);
            *self.frontier.lock() = Some(frontier);
            self.started.store(true, Ordering::Release);
            Ok(())
        };
        fn advance(&self, be: SimdBackend, _stripe: usize) -> Result<()> => {
            let job = self.frontier.lock().as_mut().ok_or_else(inv_sched)?.advance(be)?.ok_or_else(inv_sched)?;
            self.filters.publish(Some(job), None).map(|_| ())
        };
        fn output(&self) -> Result<()> => self.filters.finish_output(|| take_opt(&self.finish), || take_opt(&self.frontier)?.finish().map(Some));
        fn fail(&self, err: DecodeError) => {
            if self.failed.swap(true, Ordering::AcqRel) { return; }
            self.job.lock().take(); self.frontier.lock().take(); self.filters.clear();
            if let Some(f) = self.finish.lock().take() { f.fail(err); }
            self.wake.notify();
        };
        fn run_with_backend(&self, be: SimdBackend, claim: Claim, _: usize) => {
            #[cfg(feature = "block-evidence")] let interval = self.timer.as_ref().map(FrameTimer::start);
            let out = match claim.stage {
                FINISH_INIT => self.init(be),
                FINISH_ADVANCE => self.advance(be, claim.row),
                FINISH_FILTER => self.filters.run_stripe(be, claim.row),
                _ => self.output(),
            };
            #[cfg(feature = "block-evidence")] if let Some((timer, start)) = interval { timer.record(start, match claim.stage {
                FINISH_INIT | FINISH_ADVANCE => TimedStage::Frontier,
                FINISH_FILTER => TimedStage::Filter, _ => TimedStage::Output,
            }); }
            if claim.stage == FINISH_FILTER { self.filters.stage.finish(); } else { self.stages[claim.stage].finish(claim.row); }
            if let Err(err) = out { self.fail(err); return; }
            let notify = match claim.stage {
                FINISH_INIT => 1,
                FINISH_ADVANCE => 1 + usize::from(!self.stages[FINISH_ADVANCE].is_finished()),
                FINISH_FILTER => usize::from(self.filters.stage.is_finished() && self.stages[FINISH_ADVANCE].is_finished()),
                _ => 0,
            };
            if notify > 0 { self.wake.notify_many(notify); }
        };
        fn claim(&self) -> Option<Claim> => {
            if self.failed.load(Ordering::Acquire) { return None; }
            if let Some(r) = self.stages[FINISH_INIT].claim(|_| true) { return Some(mk_claim(FINISH_INIT, r)); }
            if let Some(r) = self.stages[FINISH_ADVANCE].claim(|_| self.started.load(Ordering::Acquire)) { return Some(mk_claim(FINISH_ADVANCE, r)); }
            if let Some(st) = self.filters.stage.claim() { return Some(mk_claim(FINISH_FILTER, st)); }
            self.stages[FINISH_OUTPUT].claim(|_| self.started.load(Ordering::Acquire) && self.stages[FINISH_ADVANCE].is_finished() && self.filters.stage.is_finished()).map(|r| mk_claim(FINISH_OUTPUT, r))
        };
        fn done(&self) -> bool => self.failed.load(Ordering::Acquire) || self.stages[FINISH_OUTPUT].is_finished();
    }
}

impl<W> Default for WorkPool<W> {
    fn default() -> Self {
        Self { slots: Vec::new() }
    }
}

impl<W> WorkPool<W> {
    def_fns! {
        fn arm(&mut self, make: impl FnOnce() -> W, reset: fn(&mut W), arm: impl FnOnce(&mut W)) -> Arc<W> => {
            for slot in &mut self.slots {
                if let Some(work) = Arc::get_mut(slot) { reset(work); arm(work); return Arc::clone(slot); }
            }
            let mut work = make();
            arm(&mut work);
            let slot = Arc::new(work);
            self.slots.push(Arc::clone(&slot));
            slot
        };
        fn drain(&mut self, rows: &DecoderRowScheduler) => {
            for slot in &mut self.slots { rows.wait(|| Arc::strong_count(slot) == 1); }
        };
    }
}

impl<T: SplitSample> SamplePools<T> {
    def_fns! {
        pub(crate) fn new(depth: usize, threads: usize, buffers: &Arc<DecodeBuffers>) -> Self => {
            let mut scratch = inter::InterDecodeScratch::default();
            scratch.set_decode_buffers(buffers);
            Self { scratch, split: SplitFrames::new(depth, threads, buffers), tip: WorkPool::default(), tip_spares: Arc::default(), finish: WorkPool::default(), inline_filter_shell: None }
        };
        fn drain(&mut self, rows: &DecoderRowScheduler) => { self.split.drain(rows); self.tip.drain(rows); self.finish.drain(rows); };
        fn release_idle(&mut self) => {
            self.split.retire_idle();
            for work in self.tip.slots.iter_mut().filter_map(Arc::get_mut) { work.reset(); }
            for work in self.finish.slots.iter_mut().filter_map(Arc::get_mut) { work.reset(); }
        };
    }
}

impl RowPools {
    def_fns! {
        pub(crate) fn new(depth: usize, threads: usize, buffers: &Arc<DecodeBuffers>) -> Self =>
            Self { depth, threads, buffers: Arc::clone(buffers), eight: None, ten: None };
        pub(crate) fn recycle_frame_filter_records(&mut self, slot: &PipelineFrameSlot, records: FrameFilterRecords) => {
            match slot {
                PipelineFrameSlot::Eight(_) => if let Some(p) = &mut self.eight { p.scratch.recycle_frame_filter_records(records); },
                PipelineFrameSlot::Ten(_) => if let Some(p) = &mut self.ten { p.scratch.recycle_frame_filter_records(records); },
            }
        };
        pub(crate) fn retire_idle(&mut self) => {
            if let Some(p) = &mut self.eight { p.release_idle(); }
            if let Some(p) = &mut self.ten { p.release_idle(); }
        };
        pub(crate) fn push_tip[T: SplitSample](&mut self, be: SimdBackend, rows: Option<&DecoderRowScheduler>, options: &DecodeOptions, inputs: TipFrameInputs<T>) -> Result<()> => {
            let SamplePools { tip, tip_spares, .. } = T::pools(self);
            let slot = tip.arm(
                || TipFrame::new(rows.map_or_else(RowWake::detached, DecoderRowScheduler::wake), options, Arc::clone(tip_spares)),
                TipFrame::reset,
                |work| { work.options = *options; work.inline = rows.is_none(); work.arm(inputs); },
            );
            if let Some(rows) = rows { rows.push(T::tip_work(slot)); return Ok(()); }
            while let Some(claim) = slot.claim_critical().or_else(|| slot.claim()) { slot.run_with_backend(be, claim, 0); }
            if slot.done() { Ok(()) } else { Err(inv_sched()) }
        };
        pub(crate) fn push_finish[T: SplitSample](&mut self, be: SimdBackend, rows: Option<&DecoderRowScheduler>, finish: PendingFinish<T>, walked: WalkedFrame<T>, #[cfg(feature = "block-evidence")] timer: Option<FrameTimer>) => {
            let pools = T::pools(self);
            let Some(rows) = rows else {
                #[cfg(feature = "block-evidence")] let interval = timer.as_ref().map(FrameTimer::start);
                match walked.into_frontier(be, finish.progress_handle(), pools.inline_filter_shell.take()).and_then(|f| f.run(be, None, None)) {
                    Ok(flt) => pools.inline_filter_shell = Some(finish.run_owned_finish(flt)),
                    Err(err) => finish.fail(err),
                }
                #[cfg(feature = "block-evidence")] if let Some((timer, start)) = interval { timer.record(start, TimedStage::InlineFinish); }
                return;
            };
            let slot = pools.finish.arm(|| FinishFrame::new(rows.wake()), FinishFrame::reset, |w| w.arm(finish, walked, #[cfg(feature = "block-evidence")] timer));
            rows.push(T::finish_work(slot));
        };
        pub(crate) fn drain(&mut self, rows: &DecoderRowScheduler) => {
            if let Some(p) = &mut self.eight { p.drain(rows); }
            if let Some(p) = &mut self.ten { p.drain(rows); }
        };
    }

    #[cfg(test)]
    pub(crate) fn buffers(&self) -> Arc<DecodeBuffers> {
        Arc::clone(&self.buffers)
    }
}

impl<T: SplitSample> StripeFilterRunner<T> {
    def_fns! {
        fn new() -> Self => Self { stage: StripeStage::new(), output_ready: AtomicBool::new(false), jobs: Mutex::new(Vec::new()), error: Mutex::new(None), output: Mutex::new(None), shell: Mutex::new(None) };
        fn reset(&mut self) => { self.stage.reset(); *self.output_ready.get_mut() = false; self.jobs.get_mut().clear(); self.error.get_mut().take(); self.output.get_mut().take(); };
        fn clear(&self) => { core::mem::take(&mut *self.jobs.lock()); self.output.lock().take(); self.error.lock().take(); };
        fn prepare(&self, stripes: usize) => { self.jobs.lock().resize_with(stripes, || None); self.stage.set_total(stripes); };
        fn take_shell(&self) -> Option<OwnedFilterShell<T>> => self.shell.lock().take();
        fn publish(&self, batch: impl IntoIterator<Item = OwnedFilterJob<T>>, output: Option<OwnedFilterFinish<T>>) -> Result<usize> => {
            let mut published = 0usize;
            let mut jobs = self.jobs.lock();
            for job in batch {
                let st = job.stripe();
                *jobs.get_mut(st).ok_or_else(|| super::invariant("a scheduled filter stripe index is out of range"))? = Some(job);
                self.stage.publish(st);
                published += 1;
            }
            drop(jobs);
            if let Some(flt) = output { *self.output.lock() = Some(flt); self.output_ready.store(true, Ordering::Release); published = published.max(1); }
            Ok(published)
        };
        fn run_stripe(&self, be: SimdBackend, stripe: usize) -> Result<()> => {
            let job = self.jobs.lock().get_mut(stripe).and_then(Option::take).ok_or_else(inv_sched)?;
            if let Err(failure) = job.run(be, None) { self.error.lock().get_or_insert(failure); }
            Ok(())
        };
        fn finish_output(&self, take_finish: impl FnOnce() -> Result<PendingFinish<T>>, take_flt: impl FnOnce() -> Result<Option<OwnedFilterFinish<T>>>) -> Result<()> => {
            if let Some(err) = self.error.lock().take() { return Err(err); }
            let flt = take_flt()?.or_else(|| self.output.lock().take()).ok_or_else(inv_sched)?;
            *self.shell.lock() = Some(take_finish()?.run_owned_finish(flt));
            Ok(())
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::decoded_frame;
    use crate::test_support::sha256::picture_digest;
    use splot_recon::{ReferenceSlot, SharedFrame};

    macro_rules! t_items { ($($i:item)*) => { $($i)* }; }
    t_items! {
    #[test]
    fn split_pools_finish_claims_and_scheduler_invariants() {
        let pinned = RefFrameSlot::<u8>::completed(SharedFrame::new(decoded_frame(8, 8)));
        let mut state = inter::InterReferenceState::<u8>::empty().expect("reference state");
        state.put(ReferenceSlot::new(0).expect("slot"), pinned.share()).expect("store reference");
        let mut pools = RowPools::new(1, 1, &DecodeBuffers::new());
        let split = &mut u8::pools(&mut pools).split;
        let mut frame = SplitFrame::new(RowWake::detached(), &DecodeOptions::default(), Arc::clone(&split.workers));
        let _ = frame.workspace.get_mut().install_reference(state).expect("install reference");
        split.slots.push(Arc::new(frame));
        assert!(!pinned.is_sole_handle());
        pools.retire_idle();
        assert!(pinned.is_sole_handle());

        let idle_rows = || DecoderRowScheduler::new(core::num::NonZeroUsize::MIN, |worker| worker.run(|_, _, _| {})).expect("rows");
        let rows = idle_rows();
        let (mut pools, options) = (RowPools::new(2, 1, &DecodeBuffers::new()), DecodeOptions::default());
        let (index, first) = u8::pools(&mut pools).split.reserve(&rows, &options);
        assert_eq!(index, 0);
        first.cell().publish(1);
        let (_, second) = u8::pools(&mut pools).split.reserve(&rows, &options);
        let (_, ten) = u16::pools(&mut pools).split.reserve(&rows, &options);
        assert!(!Arc::ptr_eq(&ten, &first), "the sample types share no slot");
        drop(ten);
        let (pointer, wake) = (Arc::as_ptr(&first) as usize, rows.wake());
        let reader = splot_parallel::spawn_thread("reader", move || {
            for _ in 0..1024 { assert_eq!(first.cell().current(), 1); std::thread::yield_now(); }
            drop(first);
            wake.notify();
        }).expect("reader thread");
        let (index, reused) = u8::pools(&mut pools).split.reserve(&rows, &options);
        assert_eq!((index, Arc::as_ptr(&reused) as usize, reused.cell().current()), (0, pointer, 0));
        reader.join().expect("reader joins");
        drop((reused, second));
        for _ in 0..128 { drop(u8::pools(&mut pools).split.reserve(&rows, &options)); }
        assert_eq!(u8::pools(&mut pools).split.parse.len(), 2);

        let frame = FinishFrame::<u8>::new(RowWake::detached());
        frame.stages[FINISH_ADVANCE].set_rows(1);
        assert!(frame.claim().is_none());
        frame.started.store(true, Ordering::Release);
        assert!(frame.claim().is_some_and(|c| c.stage == FINISH_ADVANCE));

        assert!(core::mem::size_of::<DecoderWork>() <= 2 * core::mem::size_of::<usize>());
        let backend = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).expect("auto backend");
        assert!(crate::pipeline::row_scheduler(core::num::NonZeroUsize::MIN, backend).expect("single-thread scheduler").is_none());
        let rows = crate::pipeline::row_scheduler(core::num::NonZeroUsize::new(3).expect("non-zero worker count"), backend).expect("typed scheduler").expect("multi-thread scheduler");
        let frame = Arc::new(FinishFrame::<u8>::new(rows.wake()));
        frame.stages[FINISH_ADVANCE].set_rows(1);
        frame.started.store(true, Ordering::Release);
        rows.push(DecoderWork::Finish8(Arc::clone(&frame)));
        rows.wait(|| Arc::strong_count(&frame) == 1);
        assert!(frame.done() && frame.failed.load(Ordering::Acquire));

        let (rows, mut pools) = (idle_rows(), RowPools::new(2, 2, &DecodeBuffers::new()));
        assert!(pools.eight.is_none() && pools.ten.is_none());
        pools.retire_idle();
        pools.drain(&rows);
        let eight_slot = PipelineFrameSlot::Eight(RefFrameSlot::<u8>::completed(SharedFrame::new(decoded_frame(8, 8))));
        let ten_slot = PipelineFrameSlot::Ten(RefFrameSlot::<u16>::completed(SharedFrame::new(crate::test_support::yuv420_workspace_with(BitDepth::Ten, 8, 8, 0).freeze(crate::test_support::test_backend()).expect("ten frame"))));
        pools.recycle_frame_filter_records(&eight_slot, FrameFilterRecords::default());
        pools.recycle_frame_filter_records(&ten_slot, FrameFilterRecords::default());
        assert!(pools.eight.is_none() && pools.ten.is_none());
        let _ = u8::pools(&mut pools);
        assert!(pools.eight.is_some() && pools.ten.is_none());
        let _ = u16::pools(&mut pools);
        assert!(pools.ten.is_some());

        let workers = Arc::new(inter::InterReconScratchPool::<u8>::new(4));
        let (mut first, mut later) = (SplitFrame::new(RowWake::detached(), &options, Arc::clone(&workers)), SplitFrame::new(RowWake::detached(), &options, workers));
        for f in [&mut first, &mut later] { f.core.stages[PARSE].reset(1); assert_eq!(f.claim_critical(), Some(Claim { stage: PARSE, row: 0 })); }
        later.core.stages[PARSE].finish(0);
        later.core.tiles.set_rows(3);
        assert_eq!(later.claim_critical(), Some(Claim { stage: TILE, row: 0 }));
        first.core.fail(&first, backend, inter::invalid_inter_tile_scheduling_state());
        assert!(first.claim_critical().is_none());
        for row in 1..3 { assert_eq!(later.claim_critical(), Some(Claim { stage: TILE, row })); }
        assert!(later.claim_critical().is_none());
    }

    #[test]
    fn scheduled_decode_returns_live_units_to_zero_on_normal_and_failed_streams() -> core::result::Result<(), Box<dyn std::error::Error>> {
        const FIXTURES: [&[u8]; 3] = [
            include_bytes!("../../../../tests/conformance/vectors/valid/syn-3frame-derived-smvp-96x64-q100.ivf"),
            include_bytes!("../../../../tests/conformance/vectors/valid/syn-2frame-multirow-inter-64x256-10bit-q100.ivf"),
            include_bytes!("../../../../tests/conformance/vectors/valid/syn-4frame-bawp-tile-column-256x128.ivf"),
        ];
        let serial = crate::DecodeContext::new(crate::DecodeRuntimeConfig::new(splot_parallel::ThreadCount::from(1usize)))?;
        let context = crate::DecodeContext::new(crate::DecodeRuntimeConfig::new(splot_parallel::ThreadCount::from(8usize)))?;
        let live_units = |ctx: &crate::DecodeContext| ctx.decode_buffers().map_or(0, |b| b.live_units());
        let check_all = |exp_live: usize| -> core::result::Result<(), Box<dyn std::error::Error>> {
            for fixture in FIXTURES {
                let expected = serial.decode_frame_report_bytes(fixture, DecodeOptions::default(), picture_digest)?;
                let actual = context.decode_frame_report_bytes(fixture, DecodeOptions::default(), picture_digest)?;
                assert_eq!(actual.frames.len(), expected.frames.len());
                for (got, want) in actual.frames.iter().zip(&expected.frames) { assert_eq!(got.value, want.value); }
                assert_eq!(live_units(&context), exp_live);
            }
            Ok(())
        };
        check_all(0)?;
        let buffers = context.decode_buffers().expect("retained decode buffers");
        let held: Vec<_> = (0..64).map(|_| buffers.checkout_unit_buffers()).collect();
        assert_eq!(buffers.live_units(), 64);
        check_all(64)?;
        drop(held);
        assert_eq!(live_units(&context), 0);

        let mut corrupted = FIXTURES[2].to_vec();
        let last = corrupted.len().saturating_sub(1);
        corrupted[last] ^= 0xff;
        assert!(context.decode_frame_report_bytes(&corrupted, DecodeOptions::default(), picture_digest).is_err());
        assert_eq!(live_units(&context), 0);
        context.decode_frame_report_bytes(FIXTURES[2], DecodeOptions::default(), picture_digest)?;
        assert_eq!(live_units(&context), 0);
        Ok(())
    }
    }
}
