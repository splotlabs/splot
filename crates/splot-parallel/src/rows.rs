// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Row-ordered frame scheduling on dedicated worker threads.
//!
//! Workers scan live in-flight frames oldest first, trying [`FrameWork::claim_critical`] across
//! all frames before [`FrameWork::claim`]. Stages track readiness with lock-free atomics
//! ([`Stage`], [`ParallelStage`], [`StripeStage`]), and workers wake in parallel batches through
//! [`RowWake::notify_many`] without a shared pre-claim queue or per-worker snapshot locks.

use core::num::NonZeroUsize;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;

use parking_lot::Mutex;

use crate::error::ParallelError;
pub use crate::stage::{ParallelStage, Stage, StripeStage};
use crate::wake::{IdleWake, Line, WaitOutcome, WaitSignal, WakeTarget, bind_waker};

/// One row of one stage, chosen by [`FrameWork::claim`] and run by [`FrameWork::run`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Claim {
    /// The frame's own stage index.
    pub stage: usize,
    /// The row of that stage.
    pub row: usize,
}

/// One in-flight frame whose stages advance row by row.
pub trait FrameWork: Send + Sync {
    /// Picks a row whose inputs are published, or `None` when nothing in this frame can run now.
    fn claim(&self) -> Option<Claim>;
    /// Picks a row on the decode's serial critical path, tried across all frames before [`FrameWork::claim`].
    fn claim_critical(&self) -> Option<Claim> {
        None
    }
    /// Runs the claimed row, publishes its progress, and finishes or retries its stage cursor.
    fn run(&self, claim: Claim, worker: usize);
    /// Whether every stage has finished, including after a failure.
    fn done(&self) -> bool;
}

impl<W: FrameWork + ?Sized> FrameWork for Arc<W> {
    fn claim(&self) -> Option<Claim> {
        (**self).claim()
    }

    fn claim_critical(&self) -> Option<Claim> {
        (**self).claim_critical()
    }

    fn run(&self, claim: Claim, worker: usize) {
        (**self).run(claim, worker);
    }

    fn done(&self) -> bool {
        (**self).done()
    }
}

/// Handle that wakes one scheduler's workers and its driver with claim-verified handoff.
#[derive(Clone)]
pub struct RowWake(Option<Arc<dyn WakeTarget>>);

impl core::fmt::Debug for RowWake {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("RowWake").field(&self.0.is_some()).finish()
    }
}

impl RowWake {
    /// A wake with no workers, for single-thread execution.
    #[must_use]
    pub const fn detached() -> Self {
        Self(None)
    }

    /// Wakes one idle worker when ready work exists, and notifies a parked driver.
    #[inline]
    pub fn notify(&self) {
        if let Some(target) = &self.0 {
            target.wake_workers(1);
            target.wake_driver();
        }
    }

    /// Claims and wakes up to `count` idle workers in one parallel batch.
    #[inline]
    pub fn notify_many(&self, count: usize) {
        if let Some(target) = &self.0 {
            target.wake_workers(count);
        }
    }
}

#[derive(Default)]
struct FrameTracker {
    running: AtomicUsize,
    done: AtomicBool,
}

#[derive(Clone)]
struct ActiveFrame<W> {
    work: W,
    tracker: Arc<FrameTracker>,
}

const MAX_SPARE_TRACKERS: usize = 64;

type LiveList<W> = Arc<Vec<ActiveFrame<W>>>;
type ParkedList<W> = Line<Mutex<(u64, Option<LiveList<W>>)>>;
type ClaimedJob<W> = (W, Claim, Arc<FrameTracker>);

struct FrameTable<W> {
    live: LiveList<W>,
    spare: Option<LiveList<W>>,
    spares: Vec<Arc<FrameTracker>>,
}

struct Core<W> {
    list_epoch: Line<AtomicU64>,
    table: Line<Mutex<FrameTable<W>>>,
    handoff: Line<Mutex<VecDeque<ClaimedJob<W>>>>,
    handoff_len: Line<AtomicUsize>,
    parked_lists: Box<[ParkedList<W>]>,
    idle: IdleWake,
    driver: WaitSignal,
    #[cfg(test)]
    transit_hold: Mutex<()>,
}

impl<W: FrameWork + Clone + 'static> WakeTarget for Core<W> {
    #[inline]
    fn wake_workers(&self, count: usize) {
        let (budget, in_transit) = self.idle.wake_budget(count);
        if budget == 0 {
            return;
        }
        let mut epoch = 0u64;
        let mut list = None;
        self.dispatch_ready(budget, in_transit, &mut epoch, &mut list);
        self.drop_list(list);
    }

    #[inline]
    fn wake_driver(&self) {
        self.driver.wake();
    }
}

impl<W> core::fmt::Debug for Core<W> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Core")
    }
}

impl<W: FrameWork + Clone> Core<W> {
    fn new(workers: usize) -> Self {
        Self {
            list_epoch: Line(AtomicU64::new(1)),
            table: Line(Mutex::new(FrameTable {
                live: Arc::new(Vec::with_capacity(workers.max(4))),
                spare: None,
                spares: Vec::with_capacity(workers.max(4)),
            })),
            handoff: Line(Mutex::new(VecDeque::with_capacity(workers.max(4)))),
            handoff_len: Line(AtomicUsize::new(0)),
            parked_lists: (0..workers).map(|_| Line(Mutex::new((0, None)))).collect(),
            idle: IdleWake::new(workers),
            driver: WaitSignal::default(),
            #[cfg(test)]
            transit_hold: Mutex::new(()),
        }
    }

    fn dispatch_ready(
        &self,
        budget: usize,
        in_transit: usize,
        epoch: &mut u64,
        cached: &mut Option<LiveList<W>>,
    ) {
        let queued = self.handoff_len.0.load(Ordering::Acquire);
        let unmatched_queued = queued.saturating_sub(in_transit);
        let need_scan = budget.saturating_sub(unmatched_queued);
        let mut claimed = 0usize;
        if need_scan == 1 {
            if let Some(job) = self.scan_live(epoch, cached) {
                self.handoff.0.lock().push_back(job);
                self.handoff_len.0.fetch_add(1, Ordering::Release);
                claimed = 1;
            }
        } else if need_scan > 1 {
            let mut ready = (0..need_scan)
                .map_while(|_| self.scan_live(epoch, cached))
                .fuse();
            while claimed < need_scan {
                let batch: [_; 8] = core::array::from_fn(|_| ready.next());
                let count = batch.iter().take_while(|job| job.is_some()).count();
                if count == 0 {
                    break;
                }
                self.handoff.0.lock().extend(batch.into_iter().flatten());
                self.handoff_len.0.fetch_add(count, Ordering::Release);
                claimed += count;
                if count < 8 {
                    break;
                }
            }
        }
        let to_wake = unmatched_queued.min(budget).saturating_add(claimed);
        if to_wake > 0 {
            self.idle.unpark_direct(to_wake);
        }
    }

    fn take_tracker(spares: &mut Vec<Arc<FrameTracker>>) -> Arc<FrameTracker> {
        for index in (0..spares.len()).rev() {
            if let Some(inner) = Arc::get_mut(&mut spares[index]) {
                *inner.running.get_mut() = 0;
                *inner.done.get_mut() = false;
                return spares.swap_remove(index);
            }
        }
        Arc::new(FrameTracker::default())
    }

    /// The last reader must wake the driver even if concurrent readers all saw a shared list.
    fn drop_list(&self, list: Option<LiveList<W>>) {
        let Some(mut old) = list else { return };
        if let Some(vec) = Arc::get_mut(&mut old) {
            vec.clear();
            let mut table = self.table.0.lock();
            if table.spare.is_none() {
                table.spare = Some(old);
            }
        } else if Arc::into_inner(old).is_none() {
            return;
        }
        self.driver.wake();
    }

    #[inline]
    fn take_handoff(&self) -> Option<ClaimedJob<W>> {
        if self.handoff_len.0.load(Ordering::Acquire) == 0 {
            return None;
        }
        let job = self.handoff.0.lock().pop_front()?;
        self.handoff_len.0.fetch_sub(1, Ordering::Release);
        Some(job)
    }

    fn scan(&self, epoch: &mut u64, cached: &mut Option<LiveList<W>>) -> Option<ClaimedJob<W>> {
        self.take_handoff()
            .or_else(|| self.scan_live(epoch, cached))
    }

    fn scan_live(
        &self,
        epoch: &mut u64,
        cached: &mut Option<LiveList<W>>,
    ) -> Option<ClaimedJob<W>> {
        let now = self.list_epoch.0.load(Ordering::Acquire);
        if *epoch != now || cached.is_none() {
            self.drop_list(cached.take());
            let table = self.table.0.lock();
            *epoch = self.list_epoch.0.load(Ordering::Acquire);
            if !table.live.is_empty() {
                *cached = Some(Arc::clone(&table.live));
            }
        }
        let live = cached.as_deref()?;
        let picked = live
            .iter()
            .find_map(|entry| entry.work.claim_critical().map(|c| (entry, c)))
            .or_else(|| {
                live.iter()
                    .find_map(|entry| entry.work.claim().map(|c| (entry, c)))
            })?;
        let (entry, claim) = picked;
        entry.tracker.running.fetch_add(1, Ordering::Relaxed);
        Some((entry.work.clone(), claim, Arc::clone(&entry.tracker)))
    }

    fn replace_live(
        &self,
        table: &mut FrameTable<W>,
        cap_extra: usize,
        build: impl FnOnce(&mut FrameTable<W>, &mut Vec<ActiveFrame<W>>),
    ) -> LiveList<W> {
        let cap = table.live.len() + cap_extra;
        let mut next = table
            .spare
            .take()
            .unwrap_or_else(|| Arc::new(Vec::with_capacity(cap)));
        build(table, Arc::make_mut(&mut next));
        let old = core::mem::replace(&mut table.live, next);
        self.list_epoch.0.fetch_add(1, Ordering::SeqCst);
        old
    }

    fn sweep_stale_parked(&self) {
        let now = self.list_epoch.0.load(Ordering::SeqCst);
        for slot in &self.parked_lists {
            let mut guard = slot.0.lock();
            if guard.0 != now && guard.1.is_some() {
                let stale = guard.1.take();
                guard.0 = 0;
                drop(guard);
                self.drop_list(stale);
            }
        }
    }

    fn push_frame(&self, frame: W) {
        let mut table = self.table.0.lock();
        let entry = ActiveFrame {
            work: frame,
            tracker: Self::take_tracker(&mut table.spares),
        };
        if let Some(live) = Arc::get_mut(&mut table.live) {
            live.push(entry);
            self.list_epoch.0.fetch_add(1, Ordering::SeqCst);
            drop(table);
            self.driver.wake();
            return;
        }
        let old = self.replace_live(&mut table, 4, |table, vec| {
            vec.extend_from_slice(&table.live);
            vec.push(entry);
        });
        drop(table);
        self.drop_list(Some(old));
    }

    fn retire_finished(&self) {
        let mut table = self.table.0.lock();
        if !Self::slice_has_retirable(&table.live) {
            return;
        }
        let old = self.replace_live(&mut table, 0, |table, vec| {
            for entry in table.live.iter() {
                if Self::entry_retirable(entry) {
                    if table.spares.len() < MAX_SPARE_TRACKERS {
                        table.spares.push(Arc::clone(&entry.tracker));
                    }
                } else {
                    vec.push(entry.clone());
                }
            }
        });
        drop(table);
        if Arc::strong_count(&old) > 1 {
            self.sweep_stale_parked();
        }
        self.drop_list(Some(old));
        self.driver.wake();
    }

    #[inline]
    fn finish_job(
        &self,
        work: W,
        tracker: Arc<FrameTracker>,
        epoch: &mut u64,
        cached: &mut Option<LiveList<W>>,
    ) {
        let done = work.done();
        if done {
            tracker.done.store(true, Ordering::Release);
        }
        drop(work);
        let prev = tracker.running.fetch_sub(1, Ordering::AcqRel);
        let finished = done || tracker.done.load(Ordering::Acquire);
        drop(tracker);
        if *epoch != self.list_epoch.0.load(Ordering::Acquire) {
            let old = cached.take();
            self.drop_list(old);
        }
        if prev == 1 && finished {
            let old = cached.take();
            self.drop_list(old);
            self.retire_finished();
        }
    }

    #[inline]
    fn entry_retirable(entry: &ActiveFrame<W>) -> bool {
        (entry.tracker.done.load(Ordering::Acquire) || entry.work.done())
            && entry.tracker.running.load(Ordering::Acquire) == 0
    }

    fn slice_has_retirable(live: &[ActiveFrame<W>]) -> bool {
        live.iter().any(Self::entry_retirable)
    }

    fn has_retirable(cached: Option<&LiveList<W>>) -> bool {
        cached.is_some_and(|live| Self::slice_has_retirable(live))
    }

    fn worker(&self, index: usize, execute: &mut impl FnMut(&W, Claim, usize)) {
        self.idle.register_current(index);
        let mut local_epoch = 0u64;
        let mut local_list: Option<LiveList<W>> = None;
        let mut from_wake = false;
        loop {
            let seen = self.idle.epoch();
            if from_wake {
                #[cfg(test)]
                drop(self.transit_hold.lock());
                self.idle.finish_transit();
            }
            let claimed = self.scan(&mut local_epoch, &mut local_list);
            let baton = if from_wake {
                from_wake = false;
                self.idle.take_baton(claimed.is_some())
            } else {
                0
            };
            if let Some((work, claim, tracker)) = claimed {
                if baton > 0 {
                    let (budget, in_transit) = self.idle.wake_budget(baton);
                    if budget > 0 {
                        self.dispatch_ready(budget, in_transit, &mut local_epoch, &mut local_list);
                    }
                }
                if local_epoch != self.list_epoch.0.load(Ordering::Relaxed) {
                    let old = local_list.take();
                    self.drop_list(old);
                }
                execute(&work, claim, index);
                self.finish_job(work, tracker, &mut local_epoch, &mut local_list);
                continue;
            }
            if Self::has_retirable(local_list.as_ref()) {
                let old = local_list.take();
                self.drop_list(old);
                self.retire_finished();
                continue;
            }
            if let Some(parked_slot) = self.parked_lists.get(index) {
                let mut guard = parked_slot.0.lock();
                if local_epoch == self.list_epoch.0.load(Ordering::SeqCst) {
                    *guard = (local_epoch, local_list.take());
                } else {
                    *guard = (0, None);
                    drop(guard);
                    let old = local_list.take();
                    self.drop_list(old);
                }
            } else {
                let old = local_list.take();
                self.drop_list(old);
            }
            let outcome = self.idle.wait_for_work(index, seen, || self.driver.wake());
            if let Some(parked_slot) = self.parked_lists.get(index) {
                let (saved_epoch, saved_list) = core::mem::take(&mut *parked_slot.0.lock());
                local_epoch = saved_epoch;
                local_list = saved_list;
            }
            match outcome {
                WaitOutcome::Spun => {}
                WaitOutcome::Woken => from_wake = true,
                WaitOutcome::Shutdown => {
                    let old = local_list.take();
                    self.drop_list(old);
                    break;
                }
            }
        }
    }
}

/// Worker-thread handle passed to [`RowScheduler::new_with`] so each worker can enter its own compile-time execution context before draining jobs.
pub struct WorkerLoop<W: FrameWork + Clone + 'static> {
    core: Arc<Core<W>>,
    index: usize,
}

impl<W> core::fmt::Debug for WorkerLoop<W>
where
    W: FrameWork + Clone + 'static,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WorkerLoop")
            .field("index", &self.index)
            .finish_non_exhaustive()
    }
}

impl<W: FrameWork + Clone + 'static> WorkerLoop<W> {
    /// Binds this thread to its scheduler and runs claimed work via `execute` until shutdown.
    #[inline]
    pub fn run(self, mut execute: impl FnMut(&W, Claim, usize)) {
        bind_waker(&self.core);
        self.core.worker(self.index, &mut execute);
    }
}

/// An oldest-frame-first superblock-row scheduler owning dedicated worker threads.
pub struct RowScheduler<W: FrameWork + Clone + 'static> {
    core: Arc<Core<W>>,
    workers: Vec<JoinHandle<()>>,
}

impl<W: FrameWork + Clone + 'static> core::fmt::Debug for RowScheduler<W> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RowScheduler")
            .field("workers", &self.workers.len())
            .finish_non_exhaustive()
    }
}

impl<W: FrameWork + Clone + 'static> RowScheduler<W> {
    /// Starts `threads` workers named `splot-row-{i}`.
    ///
    /// # Errors
    /// Returns [`ParallelError::ThreadSpawn`] when a thread cannot start.
    pub fn new(threads: NonZeroUsize) -> Result<Self, ParallelError> {
        Self::new_with(threads, |worker_loop| worker_loop.run(FrameWork::run))
    }

    /// Starts `threads` workers named `splot-row-{i}` and enters `start` on each worker thread.
    ///
    /// # Errors
    /// Returns [`ParallelError::ThreadSpawn`] when a thread cannot start.
    pub fn new_with<F>(threads: NonZeroUsize, start: F) -> Result<Self, ParallelError>
    where
        F: FnOnce(WorkerLoop<W>) + Clone + Send + 'static,
    {
        let core = Arc::new(Core::new(threads.get()));
        let workers = core
            .idle
            .spawn_workers(threads.get(), "splot-row", false, |index| {
                let core = Arc::clone(&core);
                let start = start.clone();
                Box::new(move || start(WorkerLoop { core, index }))
            })?;
        Ok(Self { core, workers })
    }

    /// Returns the handle frames use to wake this scheduler.
    #[must_use]
    #[inline]
    pub fn wake(&self) -> RowWake {
        RowWake(Some(Arc::clone(&self.core) as Arc<dyn WakeTarget>))
    }

    /// Adds the newest frame. Its rows run after every older frame's ready rows.
    pub fn push(&self, frame: W) {
        bind_waker(&self.core);
        self.core.push_frame(frame);
        self.core.wake_workers(self.workers.len());
    }

    #[cfg(test)]
    pub(crate) fn parked_workers(&self) -> usize {
        self.core.idle.parked_workers()
    }

    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> usize {
        self.core.table.0.lock().live.len()
    }

    /// Blocks the driver until `ready()` holds.
    pub fn wait(&self, mut ready: impl FnMut() -> bool) {
        bind_waker(&self.core);
        if ready() {
            return;
        }
        self.core.sweep_stale_parked();
        self.core.driver.wait_while(|| !ready());
    }

    /// The number of worker threads.
    #[must_use]
    #[inline]
    pub fn threads(&self) -> usize {
        self.workers.len()
    }
}

impl<W: FrameWork + Clone + 'static> Drop for RowScheduler<W> {
    fn drop(&mut self) {
        self.core.idle.stop(&self.workers);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        for slot in &self.core.parked_lists {
            slot.0.lock().1 = None;
        }
        self.core.handoff.0.lock().clear();
        self.core.handoff_len.0.store(0, Ordering::Release);
        let mut table = self.core.table.0.lock();
        table.live = Arc::new(Vec::new());
        table.spare = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WatermarkCell;
    use std::sync::Barrier;
    use std::time::{Duration, Instant};

    fn threads(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    struct BarrierBurst {
        stage: ParallelStage,
        barrier: Arc<Barrier>,
        ran: AtomicUsize,
    }

    impl FrameWork for BarrierBurst {
        fn claim(&self) -> Option<Claim> {
            self.stage
                .claim(|_| true)
                .map(|row| Claim { stage: 0, row })
        }
        fn run(&self, claim: Claim, _worker: usize) {
            self.barrier.wait();
            self.ran.fetch_add(1, Ordering::AcqRel);
            self.stage.finish(claim.row);
        }
        fn done(&self) -> bool {
            self.stage.is_finished()
        }
    }

    fn wait_until_parked<W: FrameWork + Clone + 'static>(sched: &RowScheduler<W>, target: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while sched.parked_workers() < target && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(sched.parked_workers(), target);
    }

    #[test]
    fn tracker_reuse_waits_for_the_last_reader() {
        let held = Arc::new(FrameTracker::default());
        held.done.store(true, Ordering::Relaxed);
        let free = Arc::new(FrameTracker::default());
        let free_ptr = Arc::as_ptr(&free);
        let held_ptr = Arc::as_ptr(&held);
        let mut spares = vec![free, Arc::clone(&held)];
        let first = Core::<Arc<BarrierBurst>>::take_tracker(&mut spares);
        assert_eq!(Arc::as_ptr(&first), free_ptr);
        assert!(held.done.load(Ordering::Relaxed));
        drop(held);
        let second = Core::<Arc<BarrierBurst>>::take_tracker(&mut spares);
        assert_eq!(Arc::as_ptr(&second), held_ptr);
        assert!(!second.done.load(Ordering::Relaxed));
        assert!(spares.is_empty());
    }

    #[test]
    fn ready_handoff_stops_at_the_last_claim_across_batches() {
        let core = Core::new(1);
        let work = Arc::new(BarrierBurst {
            stage: ParallelStage::new(),
            barrier: Arc::new(Barrier::new(1)),
            ran: AtomicUsize::new(0),
        });
        work.stage.set_rows(19);
        core.push_frame(work);
        core.dispatch_ready(23, 0, &mut 0, &mut None);
        assert_eq!(core.handoff_len.0.load(Ordering::Acquire), 19);
        for row in 0..19 {
            assert_eq!(core.take_handoff().unwrap().1.row, row);
        }
        assert!(core.take_handoff().is_none());
    }

    #[test]
    fn notify_many_wakes_all_parked_workers_concurrently() {
        let sched = RowScheduler::<Arc<BarrierBurst>>::new(threads(4)).unwrap();
        wait_until_parked(&sched, 4);
        let burst = Arc::new(BarrierBurst {
            stage: ParallelStage::new(),
            barrier: Arc::new(Barrier::new(4)),
            ran: AtomicUsize::new(0),
        });
        burst.stage.set_rows(4);
        sched.push(Arc::clone(&burst));
        sched.wake().notify_many(4);
        sched.wait(|| Arc::strong_count(&burst) == 1);
        assert_eq!(burst.ran.load(Ordering::Acquire), 4);
    }

    #[test]
    fn push_alone_fans_out_independent_rows_across_parked_workers() {
        let sched = RowScheduler::<Arc<BarrierBurst>>::new(threads(4)).unwrap();
        wait_until_parked(&sched, 4);
        let burst = Arc::new(BarrierBurst {
            stage: ParallelStage::new(),
            barrier: Arc::new(Barrier::new(4)),
            ran: AtomicUsize::new(0),
        });
        burst.stage.set_rows(4);
        sched.push(Arc::clone(&burst));
        sched.wait(|| Arc::strong_count(&burst) == 1);
        assert_eq!(burst.ran.load(Ordering::Acquire), 4);
    }

    #[test]
    fn overlapping_notify_many_wakes_all_four_workers() {
        let sched = RowScheduler::<Arc<BarrierBurst>>::new(threads(4)).unwrap();
        wait_until_parked(&sched, 4);
        let burst = Arc::new(BarrierBurst {
            stage: ParallelStage::new(),
            barrier: Arc::new(Barrier::new(4)),
            ran: AtomicUsize::new(0),
        });
        sched.push(Arc::clone(&burst));
        wait_until_parked(&sched, 4);
        burst.stage.set_rows(4);
        let wake = sched.wake();
        let hold = sched.core.transit_hold.lock();
        wake.notify_many(2);
        assert_eq!(sched.core.idle.in_transit_workers(), 2);
        assert_eq!(sched.parked_workers(), 2);
        wake.notify_many(4);
        assert_eq!(sched.core.idle.in_transit_workers(), 4);
        assert_eq!(sched.parked_workers(), 0);
        drop(hold);
        sched.wait(|| Arc::strong_count(&burst) == 1);
        assert_eq!(burst.ran.load(Ordering::Acquire), 4);
    }

    struct Chain {
        id: usize,
        stage: Stage,
        gate: Option<Arc<WatermarkCell>>,
        need: fn(usize) -> usize,
        done_rows: Arc<WatermarkCell>,
        log: Arc<Mutex<Vec<(usize, usize)>>>,
        fail_at: Option<usize>,
    }

    impl FrameWork for Chain {
        fn claim(&self) -> Option<Claim> {
            self.stage
                .claim(|row| {
                    self.gate
                        .as_ref()
                        .is_none_or(|gate| gate.current() >= (self.need)(row))
                })
                .map(|row| Claim { stage: 0, row })
        }
        fn run(&self, claim: Claim, _worker: usize) {
            self.log.lock().push((self.id, claim.row));
            if self.fail_at == Some(claim.row) {
                self.done_rows.publish(WatermarkCell::FAILED);
            } else {
                self.done_rows.publish(claim.row + 1);
            }
            self.stage.finish(claim.row);
        }
        fn done(&self) -> bool {
            self.stage.is_finished()
        }
    }

    fn chain(
        id: usize,
        rows: usize,
        gate: Option<Arc<WatermarkCell>>,
        need: fn(usize) -> usize,
        log: &Arc<Mutex<Vec<(usize, usize)>>>,
    ) -> Arc<Chain> {
        Arc::new(Chain {
            id,
            stage: Stage::new(rows),
            gate,
            need,
            done_rows: Arc::new(WatermarkCell::new()),
            log: Arc::clone(log),
            fail_at: None,
        })
    }

    #[test]
    fn wavefront_of_dependent_frames_retires_handles_and_propagates_failure() {
        let scheduler = RowScheduler::new(threads(4)).unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut frames: Vec<Arc<Chain>> = Vec::new();
        for id in 0..8 {
            let gate = frames.last().map(|p| Arc::clone(&p.done_rows));
            let frame = chain(id, 24, gate, |row| (row + 2).min(24), &log);
            scheduler.push(Arc::clone(&frame) as Arc<dyn FrameWork>);
            frames.push(frame);
        }
        scheduler.wait(|| frames.iter().all(|f| Arc::strong_count(f) == 1));
        assert_eq!(log.lock().len(), 8 * 24);
        assert_eq!(scheduler.in_flight(), 0);

        let fail_log = Arc::new(Mutex::new(Vec::new()));
        let first = Arc::new(Chain {
            id: 0,
            stage: Stage::new(3),
            gate: None,
            need: |_| 0,
            done_rows: Arc::new(WatermarkCell::new()),
            log: Arc::clone(&fail_log),
            fail_at: Some(1),
        });
        let second = chain(
            1,
            3,
            Some(Arc::clone(&first.done_rows)),
            |row| row + 2,
            &fail_log,
        );
        scheduler.push(Arc::clone(&first) as Arc<dyn FrameWork>);
        scheduler.push(Arc::clone(&second) as Arc<dyn FrameWork>);
        scheduler.wait(|| Arc::strong_count(&first) == 1 && Arc::strong_count(&second) == 1);
        assert_eq!(first.done_rows.current(), WatermarkCell::FAILED);
    }

    #[test]
    fn external_and_worker_cell_publications_wake_isolated_schedulers() {
        let sched_a = RowScheduler::<Arc<Chain>>::new(threads(2)).unwrap();
        let sched_b = RowScheduler::<Arc<Chain>>::new(threads(2)).unwrap();
        let log_a = Arc::new(Mutex::new(Vec::new()));
        let log_b = Arc::new(Mutex::new(Vec::new()));
        let gate_a = Arc::new(WatermarkCell::new());
        let gate_b = Arc::new(WatermarkCell::new());
        let frame_a = chain(0, 4, Some(Arc::clone(&gate_a)), |r| r + 1, &log_a);
        let frame_b = chain(1, 4, Some(Arc::clone(&gate_b)), |r| r + 1, &log_b);
        sched_a.push(Arc::clone(&frame_a));
        sched_b.push(Arc::clone(&frame_b));
        std::thread::sleep(Duration::from_millis(10));
        for v in 1..=4 {
            sched_a.wait(|| true);
            gate_a.publish(v);
            sched_b.wait(|| true);
            gate_b.publish(v);
        }
        sched_a.wait(|| Arc::strong_count(&frame_a) == 1);
        sched_b.wait(|| Arc::strong_count(&frame_b) == 1);
        assert_eq!(log_a.lock().len(), 4);
        assert_eq!(log_b.lock().len(), 4);
        assert!(sched_a.parked_workers() <= 2);
    }

    #[test]
    fn interrupted_startup_stops_already_spawned_workers() {
        use std::cell::Cell;
        struct StartOnce(Cell<Option<Arc<Mutex<()>>>>);
        impl Clone for StartOnce {
            fn clone(&self) -> Self {
                Self(Cell::new(Some(self.0.take().expect("second worker start"))))
            }
        }
        impl StartOnce {
            fn enter(self, worker: WorkerLoop<Arc<dyn FrameWork>>, done: &AtomicBool) {
                let g = self.0.into_inner().unwrap();
                if let Some(_released) = g.try_lock_for(Duration::from_secs(5)) {
                    worker.run(FrameWork::run);
                    done.store(true, Ordering::Release);
                }
            }
        }
        let gate = Arc::new(Mutex::new(()));
        let hold = gate.lock();
        let first = StartOnce(Cell::new(Some(Arc::clone(&gate))));
        let finished = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&finished);
        let startup = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            RowScheduler::<Arc<dyn FrameWork>>::new_with(threads(2), move |worker| {
                first.enter(worker, &done);
            })
        }));
        assert!(startup.is_err());
        drop(hold);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !finished.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(finished.load(Ordering::Acquire));
    }

    #[test]
    fn parking_workers_never_retain_stale_retired_frame_handles() {
        let scheduler = RowScheduler::<Arc<Chain>>::new(threads(4)).unwrap();
        let wake = scheduler.wake();
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut ring: Vec<Arc<Chain>> = (0..2).map(|id| chain(id, 2, None, |_| 0, &log)).collect();
        for step in 0..256usize {
            let slot = &mut ring[step % 2];
            scheduler.wait(|| Arc::strong_count(slot) == 1);
            *slot = chain(step, 2, None, |_| 0, &log);
            scheduler.push(Arc::clone(slot));
            wake.notify_many(4);
        }
        for slot in &ring {
            scheduler.wait(|| Arc::strong_count(slot) == 1);
        }
        assert_eq!(scheduler.in_flight(), 0);
    }

    #[test]
    fn driver_wait_wakes_on_completion_cell_with_empty_live_list() {
        let scheduler = Arc::new(RowScheduler::<Arc<Chain>>::new(threads(2)).unwrap());
        wait_until_parked(&scheduler, 2);
        let cell = Arc::new(crate::CompletionCell::<usize>::new());
        let sched_bg = Arc::clone(&scheduler);
        let cell_bg = Arc::clone(&cell);
        let setter = std::thread::spawn(move || {
            sched_bg.wait(|| true);
            std::thread::sleep(Duration::from_millis(10));
            assert!(cell_bg.set(7).is_ok());
        });
        scheduler.wait(|| cell.is_set());
        setter.join().unwrap();
        assert_eq!(cell.get().copied(), Some(7));
    }
}
