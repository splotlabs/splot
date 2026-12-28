// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Owned fork-join and wavefront-DAG worker pool ([`WorkerPool`]).

use core::num::NonZeroUsize;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};

use crate::error::ParallelError;
use crate::scoped::ScopedTask;
use crate::thread_count::ThreadCount;
use crate::wake::{IdleWake, Line, WaitOutcome, WaitSignal, on_worker_stack};

/// How long an idle thread spins before it parks: about the time to park and wake again.
const SPIN_TIME: Duration = Duration::from_micros(20);

thread_local! {
    static CURRENT_POOL: RefCell<Option<Weak<PoolCore>>> = const { RefCell::new(None) };
    /// Whether the jobs this thread starts are urgent.
    static URGENT: Cell<bool> = const { Cell::new(false) };
    /// The index of this thread in its pool.
    static WORKER: Cell<Option<usize>> = const { Cell::new(None) };
}

fn current_pool_core() -> Option<Arc<PoolCore>> {
    CURRENT_POOL.with_borrow(|slot| slot.as_ref().and_then(Weak::upgrade))
}

struct PoolWorkerGuard;

impl Drop for PoolWorkerGuard {
    fn drop(&mut self) {
        CURRENT_POOL.with_borrow_mut(|slot| *slot = None);
    }
}

enum JobKind {
    Linear {
        next: Line<AtomicUsize>,
        len: usize,
    },
    Dag {
        queue: Mutex<VecDeque<usize>>,
        queued: AtomicUsize,
        /// Whether the job also takes items later; the other jobs go before each of them.
        open: bool,
    },
}

struct PoolJob {
    /// See [`WorkerPool::urgent`].
    urgent: bool,
    /// See [`WorkerPool::own_items`].
    own_items: bool,
    kind: JobKind,
    task: Arc<ScopedTask>,
    /// Remaining items for `Linear`, or `queued + executing` nodes for `Dag`.
    in_flight: Line<AtomicUsize>,
    done: AtomicBool,
    finished: WaitSignal,
    caller_core: Option<Weak<PoolCore>>,
}

impl PoolJob {
    fn linear(
        (len, own_items): (usize, bool),
        task: Arc<ScopedTask>,
        caller_core: Option<Weak<PoolCore>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            urgent: URGENT.get(),
            own_items,
            kind: JobKind::Linear {
                next: Line(AtomicUsize::new(0)),
                len,
            },
            task,
            in_flight: Line(AtomicUsize::new(len)),
            done: AtomicBool::new(len == 0),
            finished: WaitSignal::default(),
            caller_core,
        })
    }

    /// A job of `roots`; one that is `open` also takes items after those are done.
    fn dag(
        (roots, open): (VecDeque<usize>, bool),
        task: Arc<ScopedTask>,
        caller_core: Option<Weak<PoolCore>>,
    ) -> Arc<Self> {
        let count = roots.len();
        Arc::new(Self {
            urgent: URGENT.get(),
            own_items: false,
            kind: JobKind::Dag {
                queue: Mutex::new(roots),
                queued: AtomicUsize::new(count),
                open,
            },
            task,
            in_flight: Line(AtomicUsize::new(count + usize::from(open))),
            done: AtomicBool::new(count == 0 && !open),
            finished: WaitSignal::default(),
            caller_core,
        })
    }

    #[inline]
    fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    #[inline]
    fn finish_n(&self, n: usize, core: &PoolCore) {
        if n != 0 && self.in_flight.0.fetch_sub(n, Ordering::AcqRel) == n {
            self.done.store(true, Ordering::Release);
            self.finished.wake();
            core.helpers.wake();
            if let Some(caller) = self.caller_core.as_ref().and_then(Weak::upgrade) {
                caller.helpers.wake();
            }
        }
    }

    /// Drains items from this job under one `ScopedTask` lease until exhausted, `jobs_epoch`
    /// changes, or an urgent job waits for help.
    fn drain(&self, core: &PoolCore, seen_jobs_epoch: Option<u64>) -> bool {
        if self.is_done() {
            return false;
        }
        WorkerPool::urgent(self.urgent, || self.drain_items(core, seen_jobs_epoch))
    }

    fn drain_items(&self, core: &PoolCore, seen_jobs_epoch: Option<u64>) -> bool {
        let yields = || !self.urgent && core.urgent.0.load(Ordering::Relaxed) > 0;
        match &self.kind {
            JobKind::Linear { next, len } => {
                let mut local_done = 0usize;
                let mut guard = self.task.enter();
                while !self.is_done() {
                    if let Some(expected) = seen_jobs_epoch
                        && local_done > 0
                        && core.jobs_epoch.0.load(Ordering::Relaxed) != expected
                    {
                        break;
                    }
                    if local_done > 0 && yields() {
                        break;
                    }
                    let cur = next.0.load(Ordering::Relaxed);
                    if cur >= *len {
                        break;
                    }
                    let idx = next.0.fetch_add(1, Ordering::Relaxed);
                    if idx >= *len {
                        break;
                    }
                    if self.own_items && local_done == 0 && idx + 1 < *len {
                        core.wake.wake_next(core.idle.0.load(Ordering::Relaxed));
                    }
                    local_done += 1;
                    let ok = guard.as_ref().is_some_and(|g| g.call(idx));
                    if !ok {
                        guard = None;
                        let skipped = next.0.fetch_max(*len, Ordering::AcqRel);
                        if skipped < *len {
                            local_done += *len - skipped;
                        }
                        break;
                    }
                }
                drop(guard);
                self.finish_n(local_done, core);
                local_done > 0
            }
            JobKind::Dag {
                queue,
                queued,
                open,
            } => {
                let mut ran = false;
                let guard = self.task.enter();
                while !self.is_done() {
                    if let Some(expected) = seen_jobs_epoch
                        && ran
                        && core.jobs_epoch.0.load(Ordering::Relaxed) != expected
                    {
                        break;
                    }
                    if queued.load(Ordering::Acquire) == 0 || (ran && (*open || yields())) {
                        break;
                    }
                    let Some(node) = ({
                        let mut q = queue.lock();
                        let popped = q.pop_front();
                        if popped.is_some() {
                            queued.fetch_sub(1, Ordering::Release);
                        }
                        popped
                    }) else {
                        break;
                    };
                    ran = true;
                    if let Some(g) = guard.as_ref() {
                        let _ = g.call(node);
                    }
                    self.finish_n(1, core);
                }
                drop(guard);
                ran
            }
        }
    }

    fn push_dag_ready(&self, node: usize) {
        if let JobKind::Dag { queue, queued, .. } = &self.kind {
            self.in_flight.0.fetch_add(1, Ordering::AcqRel);
            queue.lock().push_back(node);
            queued.fetch_add(1, Ordering::Release);
        }
    }

    fn wait_done(&self) {
        self.finished.wait_while(|| !self.is_done());
    }
}

/// Work that a thread of a [`WorkerPool`] does while it has no job. A call does one part of it,
/// or returns `false` when no part can start now.
pub type Background = Arc<dyn Fn() -> bool + Send + Sync>;

struct PoolCore {
    wake: Arc<IdleWake>,
    /// See [`WorkerPool::with_background`].
    background: Option<Background>,
    jobs_epoch: Line<AtomicU64>,
    /// The running jobs, the urgent ones last; helpers start from the end.
    jobs: RwLock<Vec<Arc<PoolJob>>>,
    /// The number of urgent `jobs`.
    urgent: Line<AtomicUsize>,
    /// The threads that wait for an item.
    idle: Line<AtomicUsize>,
    /// The threads that wait in [`WorkerPool::help_urgent_until`].
    waiting: Line<AtomicUsize>,
    helpers: WaitSignal,
}

impl PoolCore {
    fn drain_urgent(&self) -> bool {
        if self.urgent.0.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let urgent: Vec<Arc<PoolJob>> = {
            let jobs = self.jobs.read();
            jobs.iter()
                .rev()
                .take_while(|job| job.urgent)
                .cloned()
                .collect()
        };
        urgent.iter().any(|job| job.drain(self, None))
    }

    fn drain_any(&self) -> bool {
        let epoch = self.jobs_epoch.0.load(Ordering::Acquire);
        let first = {
            let jobs = self.jobs.read();
            if jobs.is_empty() {
                return false;
            }
            jobs.iter().rev().find(|job| !job.is_done()).cloned()
        };
        let Some(first_job) = first else {
            return false;
        };
        if first_job.drain(self, Some(epoch)) {
            return true;
        }
        let first_ptr = Arc::as_ptr(&first_job);
        let fallback_epoch = self.jobs_epoch.0.load(Ordering::Acquire);
        let snapshot: Vec<Arc<PoolJob>> = {
            let jobs = self.jobs.read();
            jobs.iter()
                .rev()
                .filter(|job| !job.is_done() && !core::ptr::eq(Arc::as_ptr(job), first_ptr))
                .cloned()
                .collect()
        };
        for job in snapshot {
            if job.drain(self, Some(fallback_epoch)) {
                return true;
            }
        }
        false
    }

    fn worker_loop(self: &Arc<Self>, index: usize) {
        CURRENT_POOL.with_borrow_mut(|slot| *slot = Some(Arc::downgrade(self)));
        let _worker_guard = PoolWorkerGuard;
        self.wake.register_current(index);
        WORKER.set(Some(index));
        let background = self.background.as_ref();
        let mut from_wake = false;
        loop {
            let seen = self.wake.epoch();
            if from_wake {
                self.wake.finish_transit();
            }
            let ran = self.drain_any();
            if core::mem::take(&mut from_wake) {
                self.wake.complete_baton(ran);
            }
            if ran || background.is_some_and(|part| part()) {
                continue;
            }
            self.idle.0.fetch_add(1, Ordering::Relaxed);
            let outcome = self.wake.wait_for_work(index, seen, || {});
            self.idle.0.fetch_sub(1, Ordering::Relaxed);
            match outcome {
                WaitOutcome::Spun => {}
                WaitOutcome::Woken => from_wake = true,
                WaitOutcome::Shutdown => break,
            }
        }
    }
}

struct PoolInner {
    core: Arc<PoolCore>,
    workers: Vec<JoinHandle<()>>,
}

impl core::fmt::Debug for PoolInner {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PoolInner")
            .field("workers", &self.workers.len())
            .finish_non_exhaustive()
    }
}

impl Drop for PoolInner {
    fn drop(&mut self) {
        self.core.wake.stop(&self.workers);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        self.core.jobs.write().clear();
    }
}

/// Starts runs of the task of a [`WorkerPool::with_tasks`].
#[derive(Clone)]
pub struct Tasks {
    core: Arc<PoolCore>,
    job: Arc<PoolJob>,
}

impl Tasks {
    /// Starts the task once more on a thread without another item.
    pub fn push(&self) {
        self.job.push_dag_ready(0);
        self.core.wake.wake_many(1);
        self.core.helpers.wake();
    }
}

/// Takes the job off the list of its pool when dropped.
struct Listed(Tasks);

impl Drop for Listed {
    fn drop(&mut self) {
        let Tasks { core, job } = &self.0;
        core.jobs.write().retain(|entry| !Arc::ptr_eq(entry, job));
    }
}

/// An owned local worker pool sized by a [`ThreadCount`].
///
/// Single-item and single-worker operations run inline when the caller is already on a 16 MiB
/// worker stack, and dispatch onto a pool worker thread otherwise.
#[derive(Clone, Debug)]
pub struct WorkerPool {
    inner: Arc<PoolInner>,
    threads: NonZeroUsize,
    /// See [`WorkerPool::own_items`].
    own_items: bool,
}

impl WorkerPool {
    /// Builds the pool with `thread_count` resolved against the machine.
    ///
    /// # Errors
    /// Returns [`ParallelError::ThreadSpawn`] when a worker thread cannot start.
    pub fn new(thread_count: ThreadCount) -> Result<Self, ParallelError> {
        Self::build(thread_count, None)
    }

    /// [`Self::new`] with threads that do `background` while they have no job; call
    /// [`Self::wake_background`] when a part of it can start. A thread that waits for a job does
    /// not start a part, and each thread takes a job before the next part.
    ///
    /// # Errors
    /// Returns [`ParallelError::ThreadSpawn`] when a worker thread cannot start.
    pub fn with_background(
        thread_count: ThreadCount,
        background: Background,
    ) -> Result<Self, ParallelError> {
        Self::build(thread_count, Some(background))
    }

    fn build(
        thread_count: ThreadCount,
        background: Option<Background>,
    ) -> Result<Self, ParallelError> {
        let threads = thread_count.resolve();
        let wake = Arc::new(IdleWake::new(threads.get(), SPIN_TIME));
        let core = Arc::new(PoolCore {
            wake: Arc::clone(&wake),
            background,
            jobs_epoch: Line(AtomicU64::new(1)),
            jobs: RwLock::new(Vec::with_capacity(4)),
            urgent: Line(AtomicUsize::new(0)),
            idle: Line(AtomicUsize::new(0)),
            waiting: Line(AtomicUsize::new(0)),
            helpers: WaitSignal::default(),
        });
        let workers = wake.spawn_workers(threads.get(), "splot-worker", true, |index| {
            let core = Arc::clone(&core);
            Box::new(move || core.worker_loop(index))
        })?;
        Ok(Self {
            inner: Arc::new(PoolInner { core, workers }),
            threads,
            own_items: false,
        })
    }

    /// This pool, for maps over short items that do not start jobs: a worker that starts one
    /// runs only its items and then waits. Otherwise it can take an item of another job, urgent
    /// or not, which can last longer and hold its memory on top of what this worker holds.
    /// Each thread that takes its first item wakes at most one more for the items left.
    #[must_use]
    pub fn own_items(&self) -> Self {
        Self {
            own_items: true,
            ..self.clone()
        }
    }

    /// Wakes a thread without a job for one part of the background work.
    pub fn wake_background(&self) {
        self.inner.core.wake.wake_many(1);
    }

    /// The index of the calling thread among the threads of its pool, for state that it reuses.
    #[must_use]
    #[inline]
    pub fn worker_index() -> Option<usize> {
        WORKER.get()
    }

    /// The threads that wait for an item now, so a caller can split its work only for them.
    #[must_use]
    #[inline]
    pub fn idle(&self) -> usize {
        let core = &self.inner.core;
        core.idle.0.load(Ordering::Relaxed) + core.waiting.0.load(Ordering::Relaxed)
    }

    /// The resolved worker count.
    #[must_use]
    #[inline]
    pub fn threads(&self) -> NonZeroUsize {
        self.threads
    }

    #[inline]
    fn is_pool_worker(&self) -> bool {
        CURRENT_POOL.with_borrow(|slot| {
            slot.as_ref()
                .is_some_and(|weak| core::ptr::eq(weak.as_ptr(), Arc::as_ptr(&self.inner.core)))
        })
    }

    fn foreign_caller_core(&self) -> Option<Weak<PoolCore>> {
        let caller = current_pool_core()?;
        (!Arc::ptr_eq(&caller, &self.inner.core)).then(|| Arc::downgrade(&caller))
    }

    #[inline]
    fn can_run_inline(&self, len: usize) -> bool {
        (len == 1 || self.threads.get() == 1) && (self.is_pool_worker() || on_worker_stack())
    }

    fn execute_job(&self, job: &Arc<PoolJob>, wake_hint: usize) {
        if job.is_done() {
            return;
        }
        let core = &self.inner.core;
        {
            let mut jobs = core.jobs.write();
            let at = if job.urgent {
                core.urgent.0.fetch_add(1, Ordering::Relaxed);
                jobs.len()
            } else {
                jobs.partition_point(|job| !job.urgent)
            };
            jobs.insert(at, Arc::clone(job));
        }
        core.jobs_epoch.0.fetch_add(1, Ordering::Release);
        let in_pool = self.is_pool_worker();
        let foreign_core = (!in_pool).then(current_pool_core).flatten();
        let to_wake = if in_pool {
            wake_hint.saturating_sub(1)
        } else {
            wake_hint
        }
        .min(self.threads.get());
        if !(in_pool && job.own_items) {
            core.wake.wake_many(to_wake);
        }
        core.helpers.wake();
        if in_pool && job.own_items {
            while job.drain(core, None) {}
            if !core.wake.spin_until(|| job.is_done()) {
                job.wait_done();
            }
        } else if in_pool {
            Self::help_until_done(job, core, Some(job));
        } else if let Some(own_core) = foreign_core {
            Self::help_until_done(job, &own_core, None);
        } else {
            job.wait_done();
        }
        let ptr = Arc::as_ptr(job);
        core.jobs
            .write()
            .retain(|entry| !core::ptr::eq(Arc::as_ptr(entry), ptr));
        if job.urgent {
            core.urgent.0.fetch_sub(1, Ordering::Relaxed);
        }
        core.jobs_epoch.0.fetch_add(1, Ordering::Release);
        core.helpers.wake();
    }

    /// Runs other items until `job` is done. The owner of an urgent job takes only urgent
    /// items, because one item of another job can take longer than the rest of its own.
    fn help_until_done(job: &PoolJob, help_core: &PoolCore, direct: Option<&PoolJob>) {
        let help = || {
            direct.is_some_and(|j| j.drain(help_core, None))
                || if job.urgent && direct.is_some() {
                    help_core.drain_urgent()
                } else {
                    help_core.drain_any()
                }
        };
        while !job.is_done() {
            if (!job.urgent && help_core.drain_urgent()) || help() {
                continue;
            }
            let seen = help_core.wake.epoch();
            let seen_jobs = help_core.jobs_epoch.0.load(Ordering::Acquire);
            let mut woke = false;
            for _ in 0..32 {
                std::hint::spin_loop();
                if job.is_done()
                    || help_core.wake.epoch() != seen
                    || help_core.jobs_epoch.0.load(Ordering::Acquire) != seen_jobs
                {
                    woke = true;
                    break;
                }
            }
            if woke || help() {
                continue;
            }
            help_core.helpers.wait_once_if(|| {
                !job.is_done()
                    && help_core.wake.epoch() == seen
                    && help_core.jobs_epoch.0.load(Ordering::Acquire) == seen_jobs
            });
        }
    }

    /// Runs `f` on this thread. When `urgent`, the jobs that `f` starts, and the jobs that
    /// those start, get free workers before all other jobs. It does not change results.
    pub fn urgent<R>(urgent: bool, f: impl FnOnce() -> R) -> R {
        let outer = URGENT.replace(urgent);
        let out = f();
        URGENT.set(outer);
        out
    }

    /// Runs `body` while the threads without another item run `task`, once for each
    /// [`Tasks::push`]. Returns when no thread runs `task`; a push without a run by then gets none.
    pub fn with_tasks<R>(&self, task: impl Fn() + Sync, body: impl FnOnce(&Tasks) -> R) -> R {
        ScopedTask::with(&|_| task(), |task| {
            let job = PoolJob::dag((VecDeque::new(), true), Arc::clone(task), None);
            let core = Arc::clone(&self.inner.core);
            core.jobs.write().insert(0, Arc::clone(&job));
            let listed = Listed(Tasks { core, job });
            body(&listed.0)
        })
    }

    /// Runs items of urgent jobs until `done`, after whose change the caller of the change calls
    /// [`Self::wake_waiting`]. The thread counts as [`Self::idle`] while it has no item.
    pub fn help_urgent_until(&self, done: impl Fn() -> bool) {
        let core = &self.inner.core;
        while !done() {
            let seen = core.jobs_epoch.0.load(Ordering::Acquire);
            if core.drain_urgent() {
                continue;
            }
            let changed = || done() || core.jobs_epoch.0.load(Ordering::Acquire) != seen;
            core.waiting.0.fetch_add(1, Ordering::Relaxed);
            if !core.wake.spin_until(changed) {
                core.helpers.wait_once_if(|| !changed());
            }
            core.waiting.0.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Wakes the threads in [`Self::help_urgent_until`].
    pub fn wake_waiting(&self) {
        self.inner.core.helpers.wake();
    }

    /// Runs `f` on a worker-sized stack owned by this pool.
    pub fn install<F, R>(&self, f: F) -> R
    where
        F: FnOnce() -> R + Send,
        R: Send,
    {
        if self.is_pool_worker() || (self.threads.get() == 1 && on_worker_stack()) {
            return f();
        }
        let input = Mutex::new(Some(f));
        let output: Mutex<Option<R>> = Mutex::new(None);
        let run = |_: usize| {
            let Some(f) = input.lock().take() else {
                return;
            };
            *output.lock() = Some(f());
        };
        ScopedTask::with(&run, |task| {
            let job = PoolJob::linear((1, false), Arc::clone(task), self.foreign_caller_core());
            self.execute_job(&job, 1);
        });
        let Some(res) = output.into_inner() else {
            std::process::abort();
        };
        res
    }

    /// Maps `0..len` in index order across the pool.
    pub fn map_range<R, F>(&self, len: usize, f: F) -> Vec<R>
    where
        R: Send,
        F: Fn(usize) -> R + Sync,
    {
        match self.try_map_range(len, |idx| Ok::<R, core::convert::Infallible>(f(idx))) {
            Ok(out) => out,
        }
    }

    /// Maps `items` in input order across the pool.
    pub fn map<T, R, F>(&self, items: Vec<T>, f: F) -> Vec<R>
    where
        T: Send,
        R: Send,
        F: Fn(T) -> R + Sync,
    {
        match self.try_map(items, |item| Ok::<R, core::convert::Infallible>(f(item))) {
            Ok(out) => out,
        }
    }

    /// Maps `0..len` fallibly in index order, returning the error with the lowest index.
    ///
    /// # Errors
    /// Returns the `Err` of the lowest index that fails.
    pub fn try_map_range<R, E, F>(&self, len: usize, f: F) -> Result<Vec<R>, E>
    where
        R: Send,
        E: Send,
        F: Fn(usize) -> Result<R, E> + Sync,
    {
        if len == 0 {
            return Ok(Vec::new());
        }
        if self.can_run_inline(len) {
            return (0..len).map(f).collect();
        }
        let min_err = AtomicUsize::new(usize::MAX);
        let slots: Vec<Mutex<Option<Result<R, E>>>> = (0..len).map(|_| Mutex::new(None)).collect();
        let run = |idx: usize| {
            if idx > min_err.load(Ordering::Acquire) {
                return;
            }
            let outcome = f(idx);
            if outcome.is_err() {
                min_err.fetch_min(idx, Ordering::AcqRel);
            }
            *slots[idx].lock() = Some(outcome);
        };
        ScopedTask::with(&run, |task| {
            let job = PoolJob::linear(
                (len, self.own_items),
                Arc::clone(task),
                self.foreign_caller_core(),
            );
            self.execute_job(&job, len);
        });
        let mut out = Vec::with_capacity(len);
        for slot in slots {
            match slot.into_inner() {
                Some(Ok(val)) => out.push(val),
                Some(Err(err)) => return Err(err),
                None => {}
            }
        }
        Ok(out)
    }

    /// Maps `items` fallibly in input order, returning the error with the lowest input index.
    ///
    /// # Errors
    /// Returns the `Err` of the lowest-index item that fails.
    pub fn try_map<T, R, E, F>(&self, mut items: Vec<T>, f: F) -> Result<Vec<R>, E>
    where
        T: Send,
        R: Send,
        E: Send,
        F: Fn(T) -> Result<R, E> + Sync,
    {
        let len = items.len();
        if len == 0 {
            return Ok(Vec::new());
        }
        if self.can_run_inline(len) {
            return items.into_iter().map(f).collect();
        }
        let inputs: Vec<Mutex<Option<T>>> = items.drain(..).map(|v| Mutex::new(Some(v))).collect();
        self.try_map_range(len, |idx| {
            let Some(item) = inputs[idx].lock().take() else {
                std::process::abort();
            };
            f(item)
        })
    }

    /// Executes a DAG whose node `i` starts with `in_degrees[i]` unmet predecessors and releases `succs_of(i)`.
    ///
    /// Each worker chains its first newly ready successor locally without re-queuing and pushes
    /// any additional ready successors to the shared pool queue.
    ///
    /// # Errors
    /// Returns the first recorded `Err`, or `on_cycle()` when a cycle or unreachable dependency
    /// prevents every node in `0..in_degrees.len()` from running.
    pub fn run_dag<E, S, I, N, A, C>(
        &self,
        in_degrees: &[usize],
        succs_of: S,
        node: N,
        after_node: A,
        on_cycle: C,
    ) -> Result<(), E>
    where
        E: Send,
        S: Fn(usize) -> I + Sync,
        I: IntoIterator<Item = usize>,
        N: Fn(usize) -> Result<(), E> + Sync,
        A: Fn() -> Result<(), E> + Sync,
        C: FnOnce() -> E,
    {
        let count = in_degrees.len();
        if count == 0 {
            return Ok(());
        }
        if self.can_run_inline(0) {
            let mut rem = in_degrees.to_vec();
            let mut ready: VecDeque<usize> = rem
                .iter()
                .enumerate()
                .filter_map(|(i, &d)| (d == 0).then_some(i))
                .collect();
            let mut completed = 0usize;
            while let Some(cur) = ready.pop_front() {
                node(cur)?;
                completed += 1;
                for succ in succs_of(cur) {
                    if let Some(deg) = rem.get_mut(succ)
                        && *deg > 0
                    {
                        *deg -= 1;
                        if *deg == 0 {
                            ready.push_back(succ);
                        }
                    }
                }
                after_node()?;
            }
            return if completed == count {
                Ok(())
            } else {
                Err(on_cycle())
            };
        }
        let roots: VecDeque<usize> = in_degrees
            .iter()
            .enumerate()
            .filter_map(|(i, &deg)| (deg == 0).then_some(i))
            .collect();
        let initial_roots = roots.len();
        if initial_roots == 0 {
            return Err(on_cycle());
        }
        let waiting: Vec<AtomicUsize> = in_degrees.iter().copied().map(AtomicUsize::new).collect();
        let completed = AtomicUsize::new(0);
        let stopped = AtomicBool::new(false);
        let first_err: Mutex<Option<E>> = Mutex::new(None);
        let job_slot: OnceLock<Arc<PoolJob>> = OnceLock::new();
        let record_err = |err: E| {
            stopped.store(true, Ordering::Release);
            let mut slot = first_err.lock();
            if slot.is_none() {
                *slot = Some(err);
            }
        };
        let run = |mut cur: usize| {
            loop {
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                if let Err(err) = node(cur) {
                    record_err(err);
                    return;
                }
                completed.fetch_add(1, Ordering::Relaxed);
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                let mut next_local = None;
                let mut spawned = 0usize;
                for succ in succs_of(cur) {
                    if let Some(cell) = waiting.get(succ)
                        && cell
                            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                            == Ok(1)
                    {
                        if next_local.is_none() {
                            next_local = Some(succ);
                        } else if let Some(job) = job_slot.get() {
                            job.push_dag_ready(succ);
                            spawned += 1;
                        }
                    }
                }
                if spawned > 0 {
                    self.inner.core.wake.wake_many(spawned);
                    self.inner.core.helpers.wake();
                }
                if !stopped.load(Ordering::Acquire)
                    && let Err(err) = after_node()
                {
                    record_err(err);
                    return;
                }
                match next_local {
                    Some(next) if !stopped.load(Ordering::Acquire) => cur = next,
                    _ => return,
                }
            }
        };
        ScopedTask::with(&run, |task| {
            let job = PoolJob::dag((roots, false), Arc::clone(task), self.foreign_caller_core());
            let _ = job_slot.set(Arc::clone(&job));
            self.execute_job(&job, initial_roots);
        });
        match first_err.into_inner() {
            Some(err) => Err(err),
            None if completed.into_inner() == count => Ok(()),
            None => Err(on_cycle()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    fn pool(t: usize) -> WorkerPool {
        WorkerPool::new(ThreadCount::from(t)).unwrap()
    }

    #[test]
    fn scope_waits_for_nested_spawns() {
        let p = pool(3);
        let count = AtomicUsize::new(0);
        let outer = p.map_range(4, |_| {
            count.fetch_add(1, Ordering::Relaxed);
            p.map_range(5, |j| {
                count.fetch_add(1, Ordering::Relaxed);
                j * 2
            })
        });
        assert!(outer.len() == 4 && outer[0] == [0, 2, 4, 6, 8] && count.into_inner() == 24);
    }

    #[test]
    fn multi_worker_wake_runs_barrier_concurrently() {
        let barrier = Barrier::new(4);
        assert_eq!(
            pool(4).map_range(4, |i| {
                barrier.wait();
                i + 10
            }),
            [10, 11, 12, 13]
        );
    }

    #[test]
    fn no_pushed_task_and_no_finished_task_is_missed() {
        let p = pool(3);
        let spin = |step: usize| {
            let start = std::time::Instant::now();
            while start.elapsed().as_nanos() < (step % 500 * 100) as u128 {
                core::hint::spin_loop();
            }
        };
        let ran = AtomicUsize::new(0);
        let task = || {
            spin(ran.load(Ordering::Relaxed) * 7);
            ran.fetch_add(1, Ordering::Release);
            p.wake_waiting();
        };
        p.with_tasks(task, |tasks| {
            for round in 1..=20_000 {
                spin(round);
                tasks.push();
                p.help_urgent_until(|| ran.load(Ordering::Acquire) == round);
            }
        });
        assert_eq!(ran.into_inner(), 20_000);
    }

    #[test]
    fn a_worker_leaves_its_own_job_for_an_urgent_one() {
        let p = pool(2);
        let (both, started, done) = (Barrier::new(2), Barrier::new(2), AtomicBool::new(false));
        let items = AtomicUsize::new(0);
        let before = p.map_range(2, |job| {
            started.wait();
            if job == 0 {
                p.map_range(1000, |_| {
                    if !done.load(Ordering::Acquire) {
                        std::thread::sleep(core::time::Duration::from_millis(1));
                    }
                    items.fetch_add(1, Ordering::Relaxed);
                });
                return 0;
            }
            while items.load(Ordering::Relaxed) == 0 {
                std::thread::yield_now();
            }
            WorkerPool::urgent(true, || p.map_range(2, |_| both.wait().is_leader()));
            done.store(true, Ordering::Release);
            items.load(Ordering::Relaxed)
        });
        let items = items.into_inner();
        assert!(before[1] < items && items == 1000, "{before:?} {items}");
    }

    #[test]
    fn the_owner_of_an_urgent_job_takes_no_other_item() {
        let p = pool(2);
        let (both, started, held) = (
            Barrier::new(2),
            AtomicBool::new(false),
            AtomicBool::new(false),
        );
        let late = p.map_range(3, |item| match item {
            0 => {
                let owner = std::thread::current().id();
                WorkerPool::urgent(true, || {
                    p.map_range(2, |_| {
                        started.store(true, Ordering::Release);
                        let other = std::thread::current().id() != owner;
                        held.fetch_or(other, Ordering::AcqRel);
                        both.wait();
                        if other {
                            std::thread::sleep(core::time::Duration::from_millis(20));
                            held.store(false, Ordering::Release);
                        }
                    })
                });
                false
            }
            1 => {
                while !started.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                false
            }
            _ => held.load(Ordering::Acquire),
        });
        assert_eq!(late, [false; 3]);
    }

    #[test]
    fn a_job_goes_before_the_next_part_of_the_background_work() {
        let (started, free) = (Arc::new(Barrier::new(3)), Arc::new(Barrier::new(3)));
        let parts = Arc::new(AtomicUsize::new(0));
        let part = {
            let (started, free, parts) = (started.clone(), free.clone(), parts.clone());
            move || {
                let is_first = parts.fetch_add(1, Ordering::AcqRel) < 2;
                if is_first {
                    started.wait();
                    free.wait();
                }
                is_first
            }
        };
        let p = WorkerPool::with_background(ThreadCount::from(2), Arc::new(part)).unwrap();
        p.wake_background();
        p.wake_background();
        started.wait();
        let both = Barrier::new(2);
        let epoch = || p.inner.core.jobs_epoch.0.load(Ordering::Acquire);
        let without_job = epoch();
        let item = |_| (parts.load(Ordering::Acquire), both.wait()).0;
        std::thread::scope(|scope| {
            let job = scope.spawn(|| p.map_range(2, item));
            while epoch() == without_job {
                std::thread::yield_now();
            }
            free.wait();
            assert_eq!(job.join().unwrap(), [2, 2]);
        });
    }

    #[test]
    fn a_wake_beside_jobs_does_not_lose_background_work() {
        let ready = Arc::new(AtomicBool::new(false));
        let flag = ready.clone();
        let part = move || flag.swap(false, Ordering::AcqRel);
        let p = WorkerPool::with_background(ThreadCount::from(2), Arc::new(part)).unwrap();
        for _ in 0..5_000 {
            p.map_range(2, |_| ());
            ready.store(true, Ordering::Release);
            p.wake_background();
            let start = std::time::Instant::now();
            while ready.load(Ordering::Acquire) {
                assert!(start.elapsed().as_secs() < 20, "the pool lost a wake");
                std::thread::yield_now();
            }
        }
    }

    #[test]
    fn the_owner_of_own_items_starts_no_other_item() {
        thread_local! {
            static DEPTH: Cell<usize> = const { Cell::new(0) };
        }
        let p = pool(2);
        let depths = p.map_range(16, |_| {
            DEPTH.set(DEPTH.get() + 1);
            let depth = DEPTH.get();
            let sums = p.own_items().map_range(3, |item| {
                std::thread::sleep(core::time::Duration::from_millis(item as u64));
                item
            });
            DEPTH.set(DEPTH.get() - 1);
            (depth, sums)
        });
        assert!(depths.iter().all(|got| *got == (1, vec![0, 1, 2])));
    }

    #[test]
    fn short_jobs_for_the_idle_threads_lose_no_wake() {
        for threads in [2, 3, 8] {
            let p = pool(threads);
            let count = |_| {
                assert!(p.idle() < threads);
                let round = |_| p.own_items().map_range(p.idle() + 1, |item| item + 1);
                (0..20_000)
                    .map(round)
                    .filter(|items| items.contains(&1))
                    .count()
            };
            assert_eq!(p.map_range(1, count), [20_000]);
            while p.idle() < threads {
                std::thread::yield_now();
            }
        }
    }

    #[test]
    fn map_try_map_and_cross_pool() {
        for t in [1usize, 2, 4, 8] {
            let p = pool(t);
            assert!(p.threads().get() == t && p.install(|| 42usize) == 42);
            assert_eq!(
                p.map((0..257usize).collect(), |x| x * 3 + 1),
                (0..257).map(|x| x * 3 + 1).collect::<Vec<_>>()
            );
            assert_eq!(
                p.map_range(129, |i| i * i),
                (0..129).map(|i| i * i).collect::<Vec<_>>()
            );
        }
        let res: Result<Vec<usize>, usize> = pool(4).try_map((0..16usize).collect(), |i| match i {
            3 => {
                std::thread::sleep(std::time::Duration::from_millis(15));
                Err(3)
            }
            7 => Err(7),
            _ => Ok(i),
        });
        assert_eq!(res, Err(3));
        let (pa, pb, gate) = (pool(2), pool(2), Barrier::new(2));
        assert_eq!(
            pa.map_range(2, |i| {
                gate.wait();
                pb.install(|| pa.install(|| i * 10 + 1))
            }),
            [1, 11]
        );
    }

    #[test]
    fn run_dag_ordering_errors_and_cycles() {
        let p = pool(4);
        let (rows, cols) = (4usize, 6usize);
        let n = rows * cols;
        let (mut in_deg, mut succs) = (vec![0usize; n], vec![Vec::new(); n]);
        for i in 0..n {
            let (r, c) = (i / cols, i % cols);
            if c > 0 {
                in_deg[i] += 1;
                succs[i - 1].push(i);
            }
            if r > 0 {
                in_deg[i] += 1;
                succs[(r - 1) * cols + (c + 1).min(cols - 1)].push(i);
            }
        }
        let done: Vec<AtomicUsize> = (0..n).map(|_| AtomicUsize::new(0)).collect();
        let (order, after) = (AtomicUsize::new(1), AtomicUsize::new(0));
        p.run_dag(
            &in_deg,
            |i| succs[i].iter().copied(),
            |i| -> Result<(), &'static str> {
                let (r, c) = (i / cols, i % cols);
                assert!(c == 0 || done[i - 1].load(Ordering::Acquire) != 0);
                assert!(
                    r == 0
                        || done[(r - 1) * cols + (c + 1).min(cols - 1)].load(Ordering::Acquire)
                            != 0
                );
                done[i].store(order.fetch_add(1, Ordering::AcqRel), Ordering::Release);
                Ok(())
            },
            || {
                after.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
            || "cycle",
        )
        .unwrap();
        assert!(
            done.iter().all(|d| d.load(Ordering::Acquire) > 0) && after.load(Ordering::Relaxed) > 0
        );
        assert_eq!(
            p.run_dag(
                &in_deg,
                |i| succs[i].iter().copied(),
                |i| if i == 2 { Err("boom") } else { Ok(()) },
                || Ok(()),
                || "cycle"
            ),
            Err("boom")
        );
        for t in [1usize, 4] {
            let q = pool(t);
            q.install(|| {
                assert_eq!(
                    q.run_dag(
                        &[1, 1],
                        |i| [1 - i],
                        |_| Ok::<(), &'static str>(()),
                        || Ok(()),
                        || "cycle"
                    ),
                    Err("cycle")
                );
                assert_eq!(
                    q.run_dag(
                        &[0, 2, 1],
                        |i| if i == 1 { [2] } else { [1] },
                        |_| Ok::<(), &'static str>(()),
                        || Ok(()),
                        || "cycle"
                    ),
                    Err("cycle")
                );
            });
        }
    }

    #[test]
    fn panics_propagate_and_leave_pool_usable() {
        struct PanicOnDrop(u8);
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                if self.0 > 0 {
                    std::panic::panic_any(PanicOnDrop(self.0 - 1));
                }
            }
        }
        let p = pool(3);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.map_range(8, |i| {
                assert_ne!(i, 5);
                i
            })))
            .is_err()
        );
        assert_eq!(p.map_range(4, |i| i + 1), [1, 2, 3, 4]);
        let (p2, gate) = (pool(2), Barrier::new(2));
        let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            p2.map_range(2, |_| {
                gate.wait();
                std::panic::panic_any(PanicOnDrop(2));
            })
        }))
        .expect_err("panic");
        if let Err(nested) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(payload)))
        {
            core::mem::forget(nested);
        }
        assert_eq!(p2.map_range(2, |i| i + 1), [1, 2]);
    }
}
