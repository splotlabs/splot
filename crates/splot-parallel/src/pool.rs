// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Owned fork-join and wavefront-DAG worker pool ([`WorkerPool`]).

use core::cell::Cell;
use core::num::NonZeroUsize;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;

use parking_lot::{Condvar, Mutex, RwLock};

use crate::error::ParallelError;
use crate::scoped::ScopedTask;
use crate::thread_count::ThreadCount;
use crate::wake::{IdleWake, Line, WaitOutcome, on_worker_stack, spawn_thread};

thread_local! {
    static CURRENT_POOL: Cell<usize> = const { Cell::new(0) };
}

enum JobKind {
    Linear {
        next: Line<AtomicUsize>,
        len: usize,
    },
    Dag {
        queue: Mutex<VecDeque<usize>>,
        queued: AtomicUsize,
    },
}

struct PoolJob {
    kind: JobKind,
    task: Arc<ScopedTask>,
    /// Remaining items for `Linear`, or `queued + executing` nodes for `Dag`.
    in_flight: Line<AtomicUsize>,
    done: AtomicBool,
    done_lock: Mutex<()>,
    done_cv: Condvar,
}

impl PoolJob {
    fn linear(len: usize, task: Arc<ScopedTask>) -> Arc<Self> {
        Arc::new(Self {
            kind: JobKind::Linear {
                next: Line(AtomicUsize::new(0)),
                len,
            },
            task,
            in_flight: Line(AtomicUsize::new(len)),
            done: AtomicBool::new(len == 0),
            done_lock: Mutex::new(()),
            done_cv: Condvar::new(),
        })
    }

    fn dag(roots: VecDeque<usize>, task: Arc<ScopedTask>) -> Arc<Self> {
        let count = roots.len();
        Arc::new(Self {
            kind: JobKind::Dag {
                queue: Mutex::new(roots),
                queued: AtomicUsize::new(count),
            },
            task,
            in_flight: Line(AtomicUsize::new(count)),
            done: AtomicBool::new(count == 0),
            done_lock: Mutex::new(()),
            done_cv: Condvar::new(),
        })
    }

    #[inline]
    fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    fn mark_done(&self) {
        self.done.store(true, Ordering::Release);
        let lock = self.done_lock.lock();
        self.done_cv.notify_all();
        drop(lock);
    }

    fn finish_one(&self) {
        if self.in_flight.0.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.mark_done();
        }
    }

    fn step(&self) -> bool {
        if self.is_done() {
            return false;
        }
        match &self.kind {
            JobKind::Linear { next, len } => {
                let cur = next.0.load(Ordering::Relaxed);
                if cur >= *len {
                    return false;
                }
                let idx = next.0.fetch_add(1, Ordering::Relaxed);
                if idx >= *len {
                    return false;
                }
                if !self.task.run(idx) {
                    // Drain remaining unclaimed items on panic so `in_flight` reaches zero.
                    loop {
                        let skip = next.0.fetch_add(1, Ordering::Relaxed);
                        if skip >= *len {
                            break;
                        }
                        self.finish_one();
                    }
                }
                self.finish_one();
                true
            }
            JobKind::Dag { queue, queued } => {
                if queued.load(Ordering::Acquire) == 0 {
                    return false;
                }
                let Some(node) = ({
                    let mut q = queue.lock();
                    let popped = q.pop_front();
                    if popped.is_some() {
                        queued.fetch_sub(1, Ordering::Release);
                    }
                    popped
                }) else {
                    return false;
                };
                if !self.task.panicked() {
                    let _ = self.task.run(node);
                }
                self.finish_one();
                true
            }
        }
    }

    fn push_dag_ready(&self, node: usize) {
        if let JobKind::Dag { queue, queued } = &self.kind {
            self.in_flight.0.fetch_add(1, Ordering::AcqRel);
            queue.lock().push_back(node);
            queued.fetch_add(1, Ordering::Release);
        }
    }

    fn wait_done(&self) {
        if self.is_done() {
            return;
        }
        let mut lock = self.done_lock.lock();
        while !self.is_done() {
            self.done_cv.wait(&mut lock);
        }
    }
}

struct PoolCore {
    wake: Arc<IdleWake>,
    jobs: RwLock<Vec<Arc<PoolJob>>>,
    helper_lock: Mutex<()>,
    helper_cv: Condvar,
}

impl PoolCore {
    #[inline]
    fn notify_helpers(&self) {
        let lock = self.helper_lock.lock();
        self.helper_cv.notify_all();
        drop(lock);
    }
    fn step_any(&self) -> bool {
        let candidate = {
            let jobs = self.jobs.read();
            if jobs.is_empty() {
                return false;
            }
            jobs.iter().rev().find(|job| !job.is_done()).cloned()
        };
        if let Some(job) = candidate
            && job.step()
        {
            return true;
        }
        let all: Vec<Arc<PoolJob>> = {
            let jobs = self.jobs.read();
            jobs.iter()
                .rev()
                .filter(|j| !j.is_done())
                .cloned()
                .collect()
        };
        for job in all {
            if job.step() {
                return true;
            }
        }
        false
    }

    fn worker_loop(self: &Arc<Self>, index: usize) {
        CURRENT_POOL.set(Arc::as_ptr(self).addr());
        self.wake.register_current(index);
        let mut from_wake = false;
        loop {
            let seen = self.wake.epoch();
            if from_wake {
                self.wake.finish_transit();
            }
            let ran = self.step_any();
            if from_wake {
                self.wake.complete_baton(ran);
                from_wake = false;
            }
            if ran {
                continue;
            }
            match self.wake.wait_for_work(index, seen, || {}) {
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

struct StartingPool<'a> {
    wake: &'a IdleWake,
    workers: Vec<JoinHandle<()>>,
}

impl Drop for StartingPool<'_> {
    fn drop(&mut self) {
        if !self.workers.is_empty() {
            self.wake.stop(&self.workers);
            for worker in self.workers.drain(..) {
                let _ = worker.join();
            }
        }
    }
}

/// An owned local worker pool sized by a [`ThreadCount`].
#[derive(Clone, Debug)]
pub struct WorkerPool {
    inner: Arc<PoolInner>,
    threads: NonZeroUsize,
}

impl WorkerPool {
    /// Builds the pool with `thread_count` resolved against the machine.
    ///
    /// # Errors
    /// Returns [`ParallelError::ThreadSpawn`] when a worker thread cannot start.
    pub fn new(thread_count: ThreadCount) -> Result<Self, ParallelError> {
        let threads = thread_count.resolve();
        let wake = Arc::new(IdleWake::new(threads.get()));
        let core = Arc::new(PoolCore {
            wake: Arc::clone(&wake),
            jobs: RwLock::new(Vec::with_capacity(4)),
            helper_lock: Mutex::new(()),
            helper_cv: Condvar::new(),
        });
        let mut starting = StartingPool {
            wake: &wake,
            workers: Vec::with_capacity(threads.get()),
        };
        for index in 0..threads.get() {
            let core = Arc::clone(&core);
            starting
                .workers
                .push(spawn_thread(&format!("splot-worker-{index}"), move || {
                    core.worker_loop(index);
                })?);
        }
        let workers = core::mem::take(&mut starting.workers);
        drop(starting);
        Ok(Self {
            inner: Arc::new(PoolInner { core, workers }),
            threads,
        })
    }

    /// The resolved worker count.
    #[must_use]
    #[inline]
    pub fn threads(&self) -> NonZeroUsize {
        self.threads
    }

    #[inline]
    fn is_pool_worker(&self) -> bool {
        CURRENT_POOL.get() == Arc::as_ptr(&self.inner.core).addr()
    }

    fn execute_job(&self, job: &Arc<PoolJob>, wake_hint: usize) {
        if job.is_done() {
            return;
        }
        self.inner.core.jobs.write().push(Arc::clone(job));
        self.inner.core.notify_helpers();
        let in_pool = self.is_pool_worker();
        let to_wake = if in_pool {
            wake_hint.saturating_sub(1)
        } else {
            wake_hint
        }
        .min(self.threads.get());
        self.inner.core.wake.wake_many(to_wake);
        if in_pool {
            while !job.is_done() {
                if job.step() || self.inner.core.step_any() {
                    continue;
                }
                let seen = self.inner.core.wake.epoch();
                let mut woke = false;
                for _ in 0..32 {
                    std::hint::spin_loop();
                    if job.is_done() || self.inner.core.wake.epoch() != seen {
                        woke = true;
                        break;
                    }
                }
                if woke || job.step() || self.inner.core.step_any() {
                    continue;
                }
                let mut lock = self.inner.core.helper_lock.lock();
                if !job.is_done() && self.inner.core.wake.epoch() == seen {
                    let _ = self
                        .inner
                        .core
                        .helper_cv
                        .wait_for(&mut lock, core::time::Duration::from_micros(50));
                }
            }
        } else {
            job.wait_done();
        }
        let ptr = Arc::as_ptr(job);
        self.inner
            .core
            .jobs
            .write()
            .retain(|entry| !core::ptr::eq(Arc::as_ptr(entry), ptr));
        self.inner.core.notify_helpers();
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
            let job = PoolJob::linear(1, Arc::clone(task));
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
        if (len == 1 || self.threads.get() == 1) && (self.is_pool_worker() || on_worker_stack()) {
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
            let job = PoolJob::linear(len, Arc::clone(task));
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
        if (len == 1 || self.threads.get() == 1) && (self.is_pool_worker() || on_worker_stack()) {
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

    /// Maps `items` across the pool and sums their `u64` results deterministically.
    pub fn sum_u64<T, F>(&self, items: Vec<T>, f: F) -> u64
    where
        T: Send,
        F: Fn(T) -> u64 + Sync,
    {
        self.map(items, f).into_iter().sum()
    }

    /// Executes a DAG whose node `i` starts with `in_degrees[i]` unmet predecessors and releases `succs_of(i)`.
    ///
    /// Each worker chains its first newly ready successor locally without re-queuing and pushes
    /// any additional ready successors to the shared pool queue.
    ///
    /// # Errors
    /// Returns the first recorded `Err` and stops admitting further nodes.
    pub fn run_dag<E, S, I, N, A>(
        &self,
        in_degrees: &[usize],
        succs_of: S,
        node: N,
        after_node: A,
    ) -> Result<(), E>
    where
        E: Send,
        S: Fn(usize) -> I + Sync,
        I: IntoIterator<Item = usize>,
        N: Fn(usize) -> Result<(), E> + Sync,
        A: Fn() -> Result<(), E> + Sync,
    {
        let count = in_degrees.len();
        if count == 0 {
            return Ok(());
        }
        if self.threads.get() == 1 && (self.is_pool_worker() || on_worker_stack()) {
            let mut rem = in_degrees.to_vec();
            let mut ready: VecDeque<usize> = rem
                .iter()
                .enumerate()
                .filter_map(|(i, &d)| (d == 0).then_some(i))
                .collect();
            while let Some(cur) = ready.pop_front() {
                node(cur)?;
                for succ in succs_of(cur) {
                    rem[succ] -= 1;
                    if rem[succ] == 0 {
                        ready.push_back(succ);
                    }
                }
                after_node()?;
            }
            return Ok(());
        }
        let waiting: Vec<AtomicUsize> = in_degrees.iter().copied().map(AtomicUsize::new).collect();
        let roots: VecDeque<usize> = in_degrees
            .iter()
            .enumerate()
            .filter_map(|(i, &deg)| (deg == 0).then_some(i))
            .collect();
        let initial_roots = roots.len();
        if initial_roots == 0 {
            return Ok(());
        }
        let stopped = AtomicBool::new(false);
        let first_err: Mutex<Option<E>> = Mutex::new(None);
        let job_slot: std::sync::OnceLock<Arc<PoolJob>> = std::sync::OnceLock::new();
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
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                let mut next_local = None;
                let mut spawned = 0usize;
                for succ in succs_of(cur) {
                    if waiting[succ].fetch_sub(1, Ordering::AcqRel) == 1 {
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
                    self.inner.core.notify_helpers();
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
            let job = PoolJob::dag(roots, Arc::clone(task));
            let _ = job_slot.set(Arc::clone(&job));
            self.execute_job(&job, initial_roots);
        });
        match first_err.into_inner() {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn map_and_sum_preserve_order_across_thread_counts() {
        for t in [1usize, 2, 4, 8] {
            let pool = WorkerPool::new(ThreadCount::from(t)).unwrap();
            assert_eq!(pool.threads().get(), t);
            let mapped = pool.map((0..257usize).collect(), |x| x * 3 + 1);
            let expected: Vec<usize> = (0..257).map(|x| x * 3 + 1).collect();
            assert_eq!(mapped, expected);
            let ranged = pool.map_range(129, |i| i * i);
            assert_eq!(ranged, (0..129).map(|i| i * i).collect::<Vec<_>>());
            let total = pool.sum_u64((0..1000u64).collect(), |x| x);
            assert_eq!(total, 499_500);
            let installed = pool.install(|| 42usize);
            assert_eq!(installed, 42);
        }
    }

    #[test]
    fn try_map_returns_lowest_index_error_regardless_of_completion_order() {
        let pool = WorkerPool::new(ThreadCount::from(4usize)).unwrap();
        let res: Result<Vec<usize>, usize> = pool.try_map((0..16usize).collect(), |i| {
            if i == 3 {
                std::thread::sleep(std::time::Duration::from_millis(15));
                return Err(3);
            }
            if i == 7 {
                return Err(7);
            }
            Ok(i)
        });
        assert_eq!(res, Err(3));
    }

    #[test]
    fn scope_waits_for_nested_spawns() {
        let pool = WorkerPool::new(ThreadCount::from(3usize)).unwrap();
        let count = AtomicUsize::new(0);
        let outer = pool.map_range(4, |_| {
            count.fetch_add(1, Ordering::Relaxed);
            pool.map_range(5, |j| {
                count.fetch_add(1, Ordering::Relaxed);
                j * 2
            })
        });
        assert_eq!(outer.len(), 4);
        assert_eq!(outer[0], vec![0, 2, 4, 6, 8]);
        assert_eq!(count.into_inner(), 24);
    }

    #[test]
    fn run_dag_respects_predecessors_and_stops_on_error() {
        let pool = WorkerPool::new(ThreadCount::from(4usize)).unwrap();
        let (rows, cols) = (4usize, 6usize);
        let n = rows * cols;
        let mut in_deg = vec![0usize; n];
        let mut succs = vec![Vec::new(); n];
        for i in 0..n {
            let (r, c) = (i / cols, i % cols);
            if c > 0 {
                in_deg[i] += 1;
                succs[i - 1].push(i);
            }
            if r > 0 {
                let up = (r - 1) * cols + (c + 1).min(cols - 1);
                in_deg[i] += 1;
                succs[up].push(i);
            }
        }
        let done: Vec<AtomicUsize> = (0..n).map(|_| AtomicUsize::new(0)).collect();
        let order = AtomicUsize::new(1);
        let after_calls = AtomicUsize::new(0);
        pool.run_dag(
            &in_deg,
            |i| succs[i].iter().copied(),
            |i| -> Result<(), &'static str> {
                let (r, c) = (i / cols, i % cols);
                if c > 0 {
                    assert_ne!(done[i - 1].load(Ordering::Acquire), 0);
                }
                if r > 0 {
                    let up = (r - 1) * cols + (c + 1).min(cols - 1);
                    assert_ne!(done[up].load(Ordering::Acquire), 0);
                }
                done[i].store(order.fetch_add(1, Ordering::AcqRel), Ordering::Release);
                Ok(())
            },
            || {
                after_calls.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
        )
        .unwrap();
        assert!(done.iter().all(|d| d.load(Ordering::Acquire) > 0));
        assert!(after_calls.load(Ordering::Relaxed) > 0);

        let err = pool.run_dag(
            &in_deg,
            |i| succs[i].iter().copied(),
            |i| if i == 2 { Err("boom") } else { Ok(()) },
            || Ok(()),
        );
        assert_eq!(err, Err("boom"));
    }

    #[test]
    fn multi_worker_wake_runs_barrier_concurrently() {
        let pool = WorkerPool::new(ThreadCount::from(4usize)).unwrap();
        let barrier = Barrier::new(4);
        let out = pool.map_range(4, |i| {
            barrier.wait();
            i + 10
        });
        assert_eq!(out, vec![10, 11, 12, 13]);
    }

    #[test]
    fn worker_panic_propagates_cleanly_and_pool_remains_usable() {
        let pool = WorkerPool::new(ThreadCount::from(3usize)).unwrap();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pool.map_range(8, |i| {
                assert!(i != 5, "worker panic at 5");
                i
            })
        }));
        assert!(caught.is_err());
        assert_eq!(pool.map_range(4, |i| i + 1), vec![1, 2, 3, 4]);
    }
}
