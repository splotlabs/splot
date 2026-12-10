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
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;

use parking_lot::{Condvar, Mutex};

use crate::error::ParallelError;
use crate::wake::{BoundWaker, IdleWake, Line, WaitOutcome, bind_waker, spawn_thread};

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

/// The ordered row cursor of one stage: at most one row runs at a time.
#[derive(Debug)]
#[repr(align(128))]
pub struct Stage {
    state: AtomicUsize,
    rows: AtomicUsize,
}

impl Stage {
    const RUNNING: usize = 1;

    /// A stage of `rows` rows, none run yet.
    #[must_use]
    pub const fn new(rows: usize) -> Self {
        Self {
            state: AtomicUsize::new(0),
            rows: AtomicUsize::new(rows),
        }
    }

    /// Resets the cursor for a new frame of `rows` rows.
    pub fn reset(&mut self, rows: usize) {
        *self.state.get_mut() = 0;
        *self.rows.get_mut() = rows;
    }

    /// Sets the row count once the frame's geometry is known, before any row of this stage is claimed.
    pub fn set_rows(&self, rows: usize) {
        self.rows.store(rows, Ordering::Release);
    }

    /// Claims the next row when no row is running and `ready(row)` holds.
    #[inline]
    pub fn claim(&self, ready: impl FnOnce(usize) -> bool) -> Option<usize> {
        let state = self.state.load(Ordering::SeqCst);
        let row = state >> 1;
        if state & Self::RUNNING != 0 || row >= self.rows() || !ready(row) {
            return None;
        }
        self.state
            .compare_exchange(
                state,
                state | Self::RUNNING,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .ok()
            .map(|_| row)
    }

    /// Marks the claimed `row` as run, so the next row can be claimed.
    #[inline]
    pub fn finish(&self, row: usize) {
        self.state
            .store(row.saturating_add(1) << 1, Ordering::SeqCst);
    }

    /// Releases the claimed `row` unrun, so it can be claimed again once its inputs are published.
    #[inline]
    pub fn retry(&self, row: usize) {
        self.state.store(row << 1, Ordering::SeqCst);
    }

    /// The next row to run.
    #[must_use]
    #[inline]
    pub fn next(&self) -> usize {
        self.state.load(Ordering::SeqCst) >> 1
    }

    /// The rows this stage runs.
    #[must_use]
    #[inline]
    pub fn rows(&self) -> usize {
        self.rows.load(Ordering::Acquire)
    }

    /// Whether every row has run.
    #[must_use]
    #[inline]
    pub fn is_finished(&self) -> bool {
        let state = self.state.load(Ordering::SeqCst);
        state & Self::RUNNING == 0 && state >> 1 >= self.rows()
    }
}

/// A monotonic parallel stripe cursor: stripes `0..=stripe` are published in order and claimed concurrently.
#[derive(Debug, Default)]
#[repr(align(128))]
pub struct StripeStage {
    published: AtomicUsize,
    next: AtomicUsize,
    remaining: AtomicUsize,
}

impl StripeStage {
    /// Creates an empty stripe stage.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            published: AtomicUsize::new(0),
            next: AtomicUsize::new(0),
            remaining: AtomicUsize::new(0),
        }
    }

    /// Resets the cursor to empty.
    pub fn reset(&mut self) {
        *self.published.get_mut() = 0;
        *self.next.get_mut() = 0;
        *self.remaining.get_mut() = 0;
    }

    /// Sets the total stripe count expected for this frame.
    #[inline]
    pub fn set_total(&self, total: usize) {
        self.remaining.store(total, Ordering::Release);
    }

    /// Publishes stripes up through `stripe` (`0..=stripe`).
    #[inline]
    pub fn publish(&self, stripe: usize) {
        self.published.fetch_max(stripe + 1, Ordering::Release);
    }

    /// Claims the next published stripe, or `None` when all published stripes are claimed.
    #[inline]
    pub fn claim(&self) -> Option<usize> {
        let end = self.published.load(Ordering::Acquire);
        self.next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |row| {
                (row < end).then_some(row + 1)
            })
            .ok()
    }

    /// Marks one claimed stripe finished.
    #[inline]
    pub fn finish(&self) {
        self.remaining.fetch_sub(1, Ordering::SeqCst);
    }

    /// Remaining unfinished stripes.
    #[must_use]
    #[inline]
    pub fn remaining(&self) -> usize {
        self.remaining.load(Ordering::SeqCst)
    }

    /// Whether every expected stripe has finished.
    #[must_use]
    #[inline]
    pub fn is_finished(&self) -> bool {
        self.remaining() == 0
    }
}

const INLINE_WORDS: usize = 4;
const INLINE_CAPACITY: usize = INLINE_WORDS * 64;

const STAGE_UNINIT: u8 = 0;
const STAGE_INITING: u8 = 1;
const STAGE_READY: u8 = 2;

#[derive(Debug)]
struct WordBank {
    inline: [AtomicU64; INLINE_WORDS],
    count: AtomicUsize,
}

impl WordBank {
    const fn new() -> Self {
        Self {
            inline: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
            count: AtomicUsize::new(0),
        }
    }
}

impl Default for WordBank {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
struct OverflowWords {
    pending: Box<[AtomicU64]>,
    done: Box<[AtomicU64]>,
}

/// Bitmask-backed parallel stage whose ready rows run concurrently without per-frame heap allocation up to 256 rows.
///
/// Claim bitmasks and completion bitmasks sit on separate 128-byte cache lines so completing a row
/// does not invalidate the pending bitmask other cores read while claiming.
#[derive(Debug, Default)]
#[repr(align(128))]
pub struct ParallelStage {
    claims: Line<WordBank>,
    done: Line<WordBank>,
    rows: AtomicUsize,
    init: AtomicU8,
    overflow: OnceLock<OverflowWords>,
}

impl ParallelStage {
    /// Creates an empty stage with zero rows.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            claims: Line(WordBank::new()),
            done: Line(WordBank::new()),
            rows: AtomicUsize::new(0),
            init: AtomicU8::new(STAGE_UNINIT),
            overflow: OnceLock::new(),
        }
    }

    /// Sets the row count once the frame's geometry is known. Only the first call after [`Self::reset`] counts.
    pub fn set_rows(&self, rows: usize) {
        if self
            .init
            .compare_exchange(
                STAGE_UNINIT,
                STAGE_INITING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        self.rows.store(rows, Ordering::Relaxed);
        if rows == 0 {
            self.claims.0.count.store(0, Ordering::Release);
            self.done.0.count.store(0, Ordering::Release);
            self.init.store(STAGE_READY, Ordering::Release);
            return;
        }
        let words = rows.div_ceil(64);
        if rows <= INLINE_CAPACITY {
            for w in 0..words {
                let mask = word_mask(rows, w);
                self.claims.0.inline[w].store(mask, Ordering::Relaxed);
                self.done.0.inline[w].store(0, Ordering::Relaxed);
            }
        } else {
            let pending = (0..words)
                .map(|w| AtomicU64::new(word_mask(rows, w)))
                .collect();
            let done = (0..words).map(|_| AtomicU64::new(0)).collect();
            let _ = self.overflow.set(OverflowWords { pending, done });
        }
        self.done.0.count.store(rows, Ordering::Release);
        self.claims.0.count.store(rows, Ordering::Release);
        self.init.store(STAGE_READY, Ordering::Release);
    }

    /// Clears the stage for a new frame.
    pub fn reset(&mut self) {
        let rows = *self.rows.get_mut();
        if rows <= INLINE_CAPACITY {
            let words = rows.div_ceil(64);
            for w in 0..words {
                *self.claims.0.inline[w].get_mut() = 0;
                *self.done.0.inline[w].get_mut() = 0;
            }
        }
        self.overflow.take();
        *self.claims.0.count.get_mut() = 0;
        *self.done.0.count.get_mut() = 0;
        *self.rows.get_mut() = 0;
        *self.init.get_mut() = STAGE_UNINIT;
    }

    #[inline]
    fn word_slices(&self) -> Option<(&[AtomicU64], &[AtomicU64])> {
        if self.init.load(Ordering::Acquire) != STAGE_READY {
            return None;
        }
        let rows = self.rows.load(Ordering::Relaxed);
        if rows == 0 {
            return Some((&[], &[]));
        }
        let words = rows.div_ceil(64);
        if rows <= INLINE_CAPACITY {
            Some((&self.claims.0.inline[..words], &self.done.0.inline[..words]))
        } else {
            let ov = self.overflow.get()?;
            Some((&ov.pending, &ov.done))
        }
    }

    /// Claims the first pending row when `ready(row)` holds.
    #[inline]
    pub fn claim(&self, ready: impl Fn(usize) -> bool) -> Option<usize> {
        if self.claims.0.count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let (pending_words, _) = self.word_slices()?;
        for (w, word) in pending_words.iter().enumerate() {
            loop {
                let bits = word.load(Ordering::Acquire);
                if bits == 0 {
                    break;
                }
                let bit = bits.trailing_zeros() as usize;
                let row = w * 64 + bit;
                if !ready(row) {
                    return None;
                }
                let mask = 1u64 << bit;
                if word.fetch_and(!mask, Ordering::AcqRel) & mask != 0 {
                    self.claims.0.count.fetch_sub(1, Ordering::AcqRel);
                    return Some(row);
                }
            }
        }
        None
    }

    /// Returns a running `row` to pending so it can be claimed again.
    pub fn retry(&self, row: usize) {
        let Some((pending_words, done_words)) = self.word_slices() else {
            return;
        };
        if row >= self.rows.load(Ordering::Relaxed) {
            return;
        }
        let w = row / 64;
        let mask = 1u64 << (row % 64);
        if done_words[w].load(Ordering::Acquire) & mask != 0 {
            return;
        }
        if pending_words[w].fetch_or(mask, Ordering::SeqCst) & mask == 0 {
            self.claims.0.count.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Marks `row` completed.
    #[inline]
    pub fn finish(&self, row: usize) {
        let Some((_, done_words)) = self.word_slices() else {
            return;
        };
        if row >= self.rows.load(Ordering::Relaxed) {
            return;
        }
        let w = row / 64;
        let mask = 1u64 << (row % 64);
        if done_words[w].fetch_or(mask, Ordering::SeqCst) & mask == 0 {
            self.done.0.count.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Whether `row` has completed.
    #[must_use]
    #[inline]
    pub fn is_done(&self, row: usize) -> bool {
        let Some((_, done_words)) = self.word_slices() else {
            return false;
        };
        if row >= self.rows.load(Ordering::Relaxed) {
            return false;
        }
        done_words[row / 64].load(Ordering::SeqCst) & (1u64 << (row % 64)) != 0
    }

    /// Whether every row has completed.
    #[must_use]
    #[inline]
    pub fn is_finished(&self) -> bool {
        self.done.0.count.load(Ordering::SeqCst) == 0
    }
}

#[inline]
const fn word_mask(rows: usize, word: usize) -> u64 {
    let rem = rows.saturating_sub(word * 64);
    if rem >= 64 {
        u64::MAX
    } else {
        (1u64 << rem) - 1
    }
}

#[derive(Debug, Default)]
struct DriverWait {
    parked: AtomicBool,
    lock: Mutex<()>,
    changed: Condvar,
}

impl DriverWait {
    #[inline]
    fn wake(&self) {
        if self.parked.load(Ordering::Acquire) {
            let lock = self.lock.lock();
            self.changed.notify_all();
            drop(lock);
        }
    }

    fn wait(&self, ready: &mut dyn FnMut() -> bool) {
        while !ready() {
            let mut lock = self.lock.lock();
            self.parked.store(true, Ordering::SeqCst);
            fence(Ordering::SeqCst);
            if !ready() {
                self.changed.wait(&mut lock);
            }
            self.parked.store(false, Ordering::Release);
            drop(lock);
        }
    }
}

#[derive(Debug)]
struct WakeHandle {
    idle: Arc<IdleWake>,
    driver: Arc<DriverWait>,
}

/// Handle that wakes one scheduler's workers and its driver without dynamic dispatch.
#[derive(Clone, Debug)]
pub struct RowWake(Option<Arc<WakeHandle>>);

impl RowWake {
    /// A wake with no workers, for single-thread execution.
    #[must_use]
    pub const fn detached() -> Self {
        Self(None)
    }

    /// Wakes one idle worker, and notifies a parked driver.
    #[inline]
    pub fn notify(&self) {
        if let Some(handle) = &self.0 {
            handle.idle.wake_many(1);
            handle.driver.wake();
        }
    }

    /// Wakes up to `count` idle workers in one parallel batch.
    #[inline]
    pub fn notify_many(&self, count: usize) {
        if let Some(handle) = &self.0 {
            handle.idle.wake_many(count);
        }
    }

    #[cfg(test)]
    fn parked_workers(&self) -> usize {
        self.0.as_ref().map_or(0, |h| h.idle.parked_workers())
    }
}

#[derive(Default)]
struct FrameTracker {
    running: AtomicUsize,
    done: AtomicBool,
}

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
    wake: Arc<WakeHandle>,
}

impl<W: FrameWork + Clone + 'static> BoundWaker for Core<W> {
    #[inline]
    fn wake_on_publish(&self) {
        if !self.wake.idle.check_publish_wake() {
            return;
        }
        let mut epoch = 0u64;
        let mut list = None;
        let claimed = self.scan(&mut epoch, &mut list);
        self.drop_list(list);
        if let Some(job) = claimed {
            self.handoff.0.lock().push_back(job);
            self.handoff_len.0.fetch_add(1, Ordering::Release);
            self.wake.idle.wake_many(1);
        }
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
            wake: Arc::new(WakeHandle {
                idle: Arc::new(IdleWake::new(workers)),
                driver: Arc::new(DriverWait::default()),
            }),
        }
    }

    fn take_tracker(spares: &mut Vec<Arc<FrameTracker>>) -> Arc<FrameTracker> {
        if let Some(mut tracker) = spares.pop()
            && let Some(inner) = Arc::get_mut(&mut tracker)
        {
            *inner.running.get_mut() = 0;
            *inner.done.get_mut() = false;
            return tracker;
        }
        Arc::new(FrameTracker::default())
    }

    fn drop_list(&self, list: Option<LiveList<W>>) {
        if let Some(old) = list
            && let Some(mut vec) = Arc::into_inner(old)
        {
            vec.clear();
            let mut table = self.table.0.lock();
            if table.spare.is_none() {
                table.spare = Some(Arc::new(vec));
            }
            drop(table);
            fence(Ordering::SeqCst);
            self.wake.driver.wake();
        }
    }

    fn refresh_snapshot(
        &self,
        epoch: &mut u64,
        cached: &mut Option<LiveList<W>>,
    ) -> Option<LiveList<W>> {
        let now = self.list_epoch.0.load(Ordering::Acquire);
        if *epoch != now || cached.is_none() {
            let old = cached.take();
            self.drop_list(old);
            let table = self.table.0.lock();
            *epoch = self.list_epoch.0.load(Ordering::Acquire);
            if !table.live.is_empty() {
                *cached = Some(Arc::clone(&table.live));
            }
        }
        cached.clone()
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
        if let Some(job) = self.take_handoff() {
            return Some(job);
        }
        let live = self.refresh_snapshot(epoch, cached)?;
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

    fn edit_live(
        &self,
        cap_extra: usize,
        build: impl FnOnce(&mut FrameTable<W>, &mut Vec<ActiveFrame<W>>) -> bool,
    ) -> Option<LiveList<W>> {
        let mut table = self.table.0.lock();
        let cap = table.live.len() + cap_extra;
        let mut next = table
            .spare
            .take()
            .and_then(|mut s| (Arc::get_mut(&mut s).is_some()).then_some(s))
            .unwrap_or_else(|| Arc::new(Vec::with_capacity(cap)));
        let vec = Arc::get_mut(&mut next)?;
        vec.clear();
        if !build(&mut table, vec) {
            vec.clear();
            table.spare = Some(next);
            return None;
        }
        let old = core::mem::replace(&mut table.live, next);
        self.list_epoch.0.fetch_add(1, Ordering::SeqCst);
        Some(old)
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
        let old = self.edit_live(4, |table, vec| {
            let tracker = Self::take_tracker(&mut table.spares);
            vec.extend(table.live.iter().map(|e| ActiveFrame {
                work: e.work.clone(),
                tracker: Arc::clone(&e.tracker),
            }));
            vec.push(ActiveFrame {
                work: frame,
                tracker,
            });
            true
        });
        self.drop_list(old);
    }

    fn retire_finished(&self) {
        let mut retired_trackers: Vec<Arc<FrameTracker>> = Vec::new();
        let Some(old) = self.edit_live(0, |table, vec| {
            if !Self::slice_has_retirable(&table.live) {
                return false;
            }
            for entry in table.live.iter() {
                if Self::entry_retirable(entry) {
                    retired_trackers.push(Arc::clone(&entry.tracker));
                } else {
                    vec.push(ActiveFrame {
                        work: entry.work.clone(),
                        tracker: Arc::clone(&entry.tracker),
                    });
                }
            }
            true
        }) else {
            return;
        };
        if Arc::strong_count(&old) > 1 {
            self.sweep_stale_parked();
        }
        self.drop_list(Some(old));
        if !retired_trackers.is_empty() {
            let mut table = self.table.0.lock();
            for tracker in retired_trackers {
                if table.spares.len() < MAX_SPARE_TRACKERS && Arc::strong_count(&tracker) == 1 {
                    table.spares.push(tracker);
                }
            }
        }
        fence(Ordering::SeqCst);
        self.wake.driver.wake();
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
        self.wake.idle.register_current(index);
        let mut local_epoch = 0u64;
        let mut local_list: Option<LiveList<W>> = None;
        let mut from_wake = false;
        loop {
            let seen = self.wake.idle.epoch();
            if from_wake {
                self.wake.idle.finish_transit();
            }
            let claimed = self.scan(&mut local_epoch, &mut local_list);
            if from_wake {
                self.wake.idle.complete_baton(claimed.is_some());
                from_wake = false;
            }
            if let Some((work, claim, tracker)) = claimed {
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
            let outcome = self
                .wake
                .idle
                .wait_for_work(index, seen, || self.wake.driver.wake());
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

struct StartingWorkers<'a> {
    wake: &'a IdleWake,
    workers: Vec<JoinHandle<()>>,
}

impl Drop for StartingWorkers<'_> {
    fn drop(&mut self) {
        if !self.workers.is_empty() {
            self.wake.stop(&self.workers);
        }
    }
}

/// Dedicated worker threads that run [`FrameWork`] rows oldest frame first.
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
        let mut starting = StartingWorkers {
            wake: &core.wake.idle,
            workers: Vec::with_capacity(threads.get()),
        };
        for index in 0..threads.get() {
            let core = Arc::clone(&core);
            let start = start.clone();
            starting
                .workers
                .push(spawn_thread(&format!("splot-row-{index}"), move || {
                    start(WorkerLoop { core, index });
                })?);
        }
        let workers = core::mem::take(&mut starting.workers);
        drop(starting);
        Ok(Self { core, workers })
    }

    /// Returns the handle frames use to wake this scheduler.
    #[must_use]
    #[inline]
    pub fn wake(&self) -> RowWake {
        RowWake(Some(Arc::clone(&self.core.wake)))
    }

    /// Adds the newest frame. Its rows run after every older frame's ready rows.
    pub fn push(&self, frame: W) {
        bind_waker(&self.core);
        self.core.push_frame(frame);
        self.core.wake.idle.wake_many(1);
    }

    #[cfg(test)]
    pub(crate) fn parked_workers(&self) -> usize {
        self.core.wake.idle.parked_workers()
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
        self.core.wake.driver.wait(&mut ready);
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
        self.core.wake.idle.stop(&self.workers);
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

    #[test]
    fn stage_claims_one_row_at_a_time_in_order() {
        let mut stage = Stage::new(0);
        assert_eq!(stage.claim(|_| true), None);
        stage.set_rows(2);
        assert_eq!(stage.claim(|_| true), Some(0));
        assert_eq!(stage.claim(|_| true), None);
        stage.retry(0);
        assert_eq!(stage.claim(|_| true), Some(0));
        stage.finish(0);
        assert_eq!(stage.claim(|_| false), None);
        assert_eq!(stage.claim(|_| true), Some(1));
        stage.finish(1);
        assert!(stage.is_finished());
        stage.reset(0);
        assert!(stage.is_finished());
    }

    #[test]
    fn stripe_stage_claims_published_stripes_exactly_once() {
        let mut stage = StripeStage::new();
        stage.set_total(4);
        assert!(!stage.is_finished());
        assert_eq!(stage.claim(), None);
        stage.publish(1);
        assert_eq!(stage.claim(), Some(0));
        assert_eq!(stage.claim(), Some(1));
        assert_eq!(stage.claim(), None);
        stage.finish();
        stage.finish();
        stage.publish(3);
        assert_eq!(stage.claim(), Some(2));
        assert_eq!(stage.claim(), Some(3));
        stage.finish();
        assert!(!stage.is_finished());
        stage.finish();
        assert!(stage.is_finished());
        stage.reset();
        assert!(stage.is_finished());
    }

    #[test]
    fn bitmask_parallel_stage_handles_large_row_counts_and_retries() {
        for count in [3usize, 64, 65, 256, 300] {
            let mut stage = ParallelStage::new();
            assert!(stage.is_finished());
            stage.set_rows(count);
            assert!(!stage.is_finished());
            assert_eq!(stage.claim(|r| r != 0), None);
            assert_eq!(stage.claim(|_| true), Some(0));
            stage.retry(0);
            assert!(!stage.is_done(0));
            for expected in 0..count {
                assert_eq!(stage.claim(|_| true), Some(expected));
                stage.finish(expected);
                assert!(stage.is_done(expected));
            }
            assert!(stage.is_finished());
            assert_eq!(stage.claim(|_| true), None);
            stage.reset();
            assert!(stage.is_finished());
        }
    }

    #[test]
    fn concurrent_claims_of_a_parallel_stage_hand_out_each_row_once() {
        const ROWS: usize = 300;
        let stage = ParallelStage::new();
        stage.set_rows(ROWS);
        let start = Barrier::new(4);
        let mut claimed: Vec<usize> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        let mut mine = Vec::new();
                        while let Some(row) = stage.claim(|_| true) {
                            stage.finish(row);
                            mine.push(row);
                        }
                        mine
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|w| w.join().unwrap())
                .collect()
        });
        claimed.sort_unstable();
        assert_eq!(claimed, (0..ROWS).collect::<Vec<_>>());
        assert!(stage.is_finished());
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

    #[test]
    fn notify_many_wakes_all_parked_workers_concurrently() {
        let sched = RowScheduler::<Arc<BarrierBurst>>::new(threads(4)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while sched.parked_workers() < 4 && Instant::now() < deadline {
            std::thread::yield_now();
        }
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
            |r| r + 1,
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
        assert!(sched_a.wake().parked_workers() <= 2);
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
}
