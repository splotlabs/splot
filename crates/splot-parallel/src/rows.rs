// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Row-ordered frame scheduling on dedicated worker threads.
//!
//! Workers scan live in-flight frames oldest first, trying [`FrameWork::claim_critical`] across
//! all frames before [`FrameWork::claim`]. Stages track readiness with lock-free atomics
//! ([`Stage`], [`ParallelStage`], [`StripeStage`]), and workers wake in parallel batches through
//! [`RowWake::notify_many`] without a shared pre-claim queue or per-worker snapshot locks.

use core::num::NonZeroUsize;
use std::cell::RefCell;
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
    ///
    /// Called from a job, it announces work of that job's own frame; elsewhere, of any frame.
    #[inline]
    pub fn notify(&self) {
        if let Some(target) = &self.0 {
            target.wake_workers(1, true);
            target.wake_driver();
        }
    }

    /// Parked workers that no wake is already reaching; a hint that may be stale by the time it is used.
    #[must_use]
    #[inline]
    pub fn idle_workers(&self) -> usize {
        self.0.as_ref().map_or(0, |target| target.idle_workers())
    }

    /// Claims and wakes up to `count` idle workers in one parallel batch, announcing work as [`RowWake::notify`] does; 0 only announces.
    #[inline]
    pub fn notify_many(&self, count: usize) {
        if let Some(target) = &self.0 {
            target.wake_workers(count, true);
        }
    }
}

#[derive(Default)]
struct FrameTracker {
    running: AtomicUsize,
    done: AtomicBool,
    events: Line<FrameEvents>,
}

/// Lets scans pass over a frame no event touched since a scan found both of its claims empty.
///
/// An event writes its state, then raises `last` (or the scheduler-wide `cross`) to a fresh
/// ticket, then wakes. A scan stamps `idle_at` with the ticket it loaded before reading frame
/// state, so an event it may have missed carries a newer ticket; one raised after a scanner
/// passed the frame is followed by a wake that makes that scanner rescan instead of parking.
#[derive(Default)]
struct FrameEvents {
    last: AtomicU64,
    idle_at: AtomicU64,
}

impl FrameTracker {
    #[inline]
    fn is_idle(&self, cross: u64) -> bool {
        let at = self.events.0.idle_at.load(Ordering::Acquire);
        at != 0 && at >= cross && at >= self.events.0.last.load(Ordering::Acquire)
    }

    #[inline]
    fn mark_idle(&self, ticket: u64) {
        if self.events.0.idle_at.load(Ordering::Relaxed) < ticket {
            self.events.0.idle_at.store(ticket, Ordering::Release);
        }
    }
}

#[derive(Clone)]
struct ActiveFrame<W> {
    work: W,
    tracker: Arc<FrameTracker>,
}

type LiveList<W> = Arc<Vec<ActiveFrame<W>>>;
type ParkedList<W> = Line<Mutex<(u64, Option<LiveList<W>>)>>;
type ClaimedJob<W> = (W, Claim, Arc<FrameTracker>);

struct FrameTable<W> {
    live: LiveList<W>,
    spare_lists: Vec<LiveList<W>>,
    spares: Vec<Arc<FrameTracker>>,
}

struct Core<W> {
    list_epoch: Line<AtomicU64>,
    ticket: Line<AtomicU64>,
    cross: Line<AtomicU64>,
    table: Line<Mutex<FrameTable<W>>>,
    handoff: Line<Mutex<VecDeque<ClaimedJob<W>>>>,
    handoff_len: Line<AtomicUsize>,
    parked_lists: Box<[ParkedList<W>]>,
    idle: IdleWake,
    driver: WaitSignal,
    #[cfg(test)]
    transit_hold: Mutex<()>,
}

thread_local! {
    /// The scheduler and frame of the job this worker runs, so its wakes raise only that frame.
    static RUNNING: RefCell<Option<(usize, Arc<FrameTracker>)>> = const { RefCell::new(None) };
}

impl<W: FrameWork + Clone + 'static> WakeTarget for Core<W> {
    #[inline]
    fn wake_workers(&self, count: usize, own_frame: bool) {
        let id = core::ptr::from_ref(self).addr();
        let raised = own_frame
            && RUNNING.with_borrow(|running| {
                let job = running.as_ref().filter(|(core, _)| *core == id);
                job.map(|(_, tracker)| self.raise_frame(tracker)).is_some()
            });
        if !raised {
            self.raise_cross();
        }
        if count == 0 {
            return;
        }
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
    fn idle_workers(&self) -> usize {
        self.idle.idle_workers()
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
            ticket: Line(AtomicU64::new(1)),
            cross: Line(AtomicU64::new(0)),
            table: Line(Mutex::new(FrameTable {
                live: Arc::new(Vec::with_capacity(workers.max(4))),
                spare_lists: Vec::new(),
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

    /// Raises an event any live frame may read: a wake not tied to one frame's own stages.
    #[inline]
    fn raise_cross(&self) {
        let ticket = self.ticket.0.fetch_add(1, Ordering::SeqCst) + 1;
        self.cross.0.fetch_max(ticket, Ordering::Release);
    }

    /// Raises an event only `tracker`'s frame reads, such as a finished job's own stage updates.
    #[inline]
    fn raise_frame(&self, tracker: &FrameTracker) {
        let ticket = self.ticket.0.fetch_add(1, Ordering::SeqCst) + 1;
        tracker.events.0.last.fetch_max(ticket, Ordering::Release);
    }

    fn take_tracker(spares: &mut Vec<Arc<FrameTracker>>) -> Arc<FrameTracker> {
        for index in (0..spares.len()).rev() {
            if let Some(inner) = Arc::get_mut(&mut spares[index]) {
                *inner.running.get_mut() = 0;
                *inner.done.get_mut() = false;
                *inner.events.0.idle_at.get_mut() = 0;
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
            self.table.0.lock().spare_lists.push(old);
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
        let ticket = self.ticket.0.load(Ordering::SeqCst);
        let cross = self.cross.0.load(Ordering::Acquire);
        let picked = live
            .iter()
            .filter(|entry| !entry.tracker.is_idle(cross))
            .find_map(|entry| entry.work.claim_critical().map(|c| (entry, c)))
            .or_else(|| {
                live.iter()
                    .filter(|entry| !entry.tracker.is_idle(cross))
                    .find_map(|entry| {
                        let claim = entry.work.claim().or_else(|| entry.work.claim_critical());
                        if claim.is_none() {
                            entry.tracker.mark_idle(ticket);
                        }
                        claim.map(|c| (entry, c))
                    })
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
            .spare_lists
            .pop()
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
                    table.spares.push(Arc::clone(&entry.tracker));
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
        self.raise_frame(&tracker);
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
                let id = core::ptr::from_ref(self).addr();
                RUNNING.with_borrow_mut(|running| *running = Some((id, Arc::clone(&tracker))));
                execute(&work, claim, index);
                RUNNING.with_borrow_mut(Option::take);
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

/// How long a debug-build driver waits before checking that parked workers left no claimable work behind.
#[cfg(debug_assertions)]
const STALL_CHECK: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(debug_assertions)]
impl<W: FrameWork + Clone + 'static> Core<W> {
    /// Fails when every worker is parked while a live frame holds claimable work no wake announced:
    /// a frame passed over as idle after an event that raised no ticket.
    fn check_stall(&self, threads: usize) {
        if self.idle.parked_workers() != threads || self.handoff_len.0.load(Ordering::Acquire) != 0
        {
            return;
        }
        let seen = self.idle.epoch();
        let live = Arc::clone(&self.table.0.lock().live);
        let found = live.iter().find_map(|entry| {
            let claim = entry.work.claim_critical().or_else(|| entry.work.claim());
            claim.map(|claim| (entry, claim))
        });
        if let Some((entry, claim)) = found {
            std::thread::sleep(STALL_CHECK / 8);
            debug_assert!(
                self.idle.epoch() != seen,
                "row scheduler stalled: every worker parked while live frame work {claim:?} was claimable and no wake announced it"
            );
            entry.tracker.running.fetch_add(1, Ordering::Relaxed);
            self.handoff.0.lock().push_back((
                entry.work.clone(),
                claim,
                Arc::clone(&entry.tracker),
            ));
            self.handoff_len.0.fetch_add(1, Ordering::Release);
            self.idle.unpark_direct(1);
        }
        self.drop_list(Some(live));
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
        self.core.wake_workers(self.workers.len(), false);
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
        #[cfg(debug_assertions)]
        while !ready() {
            if self.core.driver.wait_once_for(|| !ready(), STALL_CHECK) {
                self.core.check_stall(self.workers.len());
            }
        }
        #[cfg(not(debug_assertions))]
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
        table.spare_lists.clear();
    }
}

#[cfg(test)]
#[path = "rows_tests.rs"]
mod tests;
