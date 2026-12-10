// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared cache-line padding, 16 MiB thread spawners, and multi-worker idle bitmask wakeup.

use core::num::NonZeroUsize;
use std::cell::{Cell, RefCell};
use std::panic::resume_unwind;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{JoinHandle, Thread};

use parking_lot::Mutex;

use crate::error::ParallelError;

/// Stack size for every splot worker and driver thread: recursive partition walks exceed platform defaults.
pub(crate) const WORKER_STACK_SIZE_BYTES: usize = 16 * 1024 * 1024;

const DEFAULT_SPIN_TRIES: usize = 16;
const INLINE_UNPARK_BATCH: usize = 16;

/// Pads `T` to its own 128-byte cache line so neighbour writes do not invalidate it across cores.
#[derive(Debug, Default)]
#[repr(align(128))]
pub(crate) struct Line<T>(pub(crate) T);

pub(crate) trait BoundWaker: Send + Sync {
    fn wake_on_publish(&self);
}

thread_local! {
    static HAS_WORKER_STACK: Cell<bool> = const { Cell::new(false) };
    static BOUND_WAKE: RefCell<Option<(usize, Arc<dyn BoundWaker>)>> = const { RefCell::new(None) };
}

/// Whether the current thread runs on a worker-sized stack.
#[inline]
pub(crate) fn on_worker_stack() -> bool {
    HAS_WORKER_STACK.get()
}

fn worker_thread_builder(name: &str) -> std::thread::Builder {
    std::thread::Builder::new()
        .name(name.to_owned())
        .stack_size(WORKER_STACK_SIZE_BYTES)
}

/// Starts one named thread with the worker stack size.
///
/// # Errors
/// Returns [`ParallelError::ThreadSpawn`] when the thread cannot start.
pub fn spawn_thread(
    name: &str,
    body: impl FnOnce() + Send + 'static,
) -> Result<JoinHandle<()>, ParallelError> {
    worker_thread_builder(name)
        .spawn(move || {
            HAS_WORKER_STACK.set(true);
            body();
        })
        .map_err(|error| ParallelError::ThreadSpawn {
            message: error.to_string(),
        })
}

/// Runs `body` to completion on a thread with the worker stack size and returns its result.
///
/// # Errors
/// Returns [`ParallelError::ThreadSpawn`] when the thread cannot start. Panics thrown by `body`
/// unwind on the calling thread.
pub fn run_on_thread<R: Send>(
    name: &str,
    body: impl FnOnce() -> R + Send,
) -> Result<R, ParallelError> {
    if on_worker_stack() {
        return Ok(body());
    }
    std::thread::scope(|scope| {
        let thread = worker_thread_builder(name)
            .spawn_scoped(scope, move || {
                HAS_WORKER_STACK.set(true);
                body()
            })
            .map_err(|error| ParallelError::ThreadSpawn {
                message: error.to_string(),
            })?;
        match thread.join() {
            Ok(out) => Ok(out),
            Err(payload) => resume_unwind(payload),
        }
    })
}

static LIVE_WAKES: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WaitOutcome {
    Spun,
    Woken,
    Shutdown,
}

#[derive(Debug)]
struct WakeState {
    idle: Box<[u64]>,
    parked: usize,
    in_transit: usize,
    baton: usize,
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

/// Multi-worker idle bitmask and work-epoch park/unpark state shared by `WorkerPool` and `RowScheduler`.
#[derive(Debug)]
pub(crate) struct IdleWake {
    work_epoch: Line<AtomicU64>,
    parked_mirror: Line<AtomicUsize>,
    shutdown: Line<AtomicBool>,
    state: Line<Mutex<WakeState>>,
    spin_tries: usize,
    tickets: Box<[AtomicBool]>,
    threads: Box<[OnceLock<Thread>]>,
}

impl Drop for IdleWake {
    fn drop(&mut self) {
        LIVE_WAKES.fetch_sub(1, Ordering::Relaxed);
    }
}

impl IdleWake {
    pub(crate) fn new(workers: usize) -> Self {
        LIVE_WAKES.fetch_add(1, Ordering::Relaxed);
        let host = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
        let spin_tries = if workers <= host {
            DEFAULT_SPIN_TRIES
        } else {
            0
        };
        Self {
            work_epoch: Line(AtomicU64::new(1)),
            parked_mirror: Line(AtomicUsize::new(0)),
            shutdown: Line(AtomicBool::new(false)),
            state: Line(Mutex::new(WakeState {
                idle: vec![0u64; workers.div_ceil(64)].into_boxed_slice(),
                parked: 0,
                in_transit: 0,
                baton: 0,
            })),
            spin_tries,
            tickets: (0..workers).map(|_| AtomicBool::new(false)).collect(),
            threads: (0..workers).map(|_| OnceLock::new()).collect(),
        }
    }

    /// Spawns `threads` worker threads named `{prefix}-{index}`, stopping and joining already-started workers if any spawn fails or panics.
    pub(crate) fn spawn_workers(
        &self,
        threads: usize,
        prefix: &str,
        mut make_body: impl FnMut(usize) -> Box<dyn FnOnce() + Send>,
    ) -> Result<Vec<JoinHandle<()>>, ParallelError> {
        let mut starting = StartingWorkers {
            wake: self,
            workers: Vec::with_capacity(threads),
        };
        for index in 0..threads {
            let body = make_body(index);
            starting
                .workers
                .push(spawn_thread(&format!("{prefix}-{index}"), body)?);
        }
        Ok(core::mem::take(&mut starting.workers))
    }

    #[inline]
    pub(crate) fn register_current(&self, worker: usize) {
        if let Some(slot) = self.threads.get(worker) {
            let _ = slot.set(std::thread::current());
        }
    }

    #[inline]
    pub(crate) fn epoch(&self) -> u64 {
        self.work_epoch.0.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn is_shutdown(&self) -> bool {
        self.shutdown.0.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn check_publish_wake(&self) -> bool {
        self.work_epoch.0.fetch_add(1, Ordering::SeqCst);
        if self.parked_mirror.0.load(Ordering::SeqCst) == 0 {
            return false;
        }
        let mut st = self.state.0.lock();
        if st.parked == 0 {
            return false;
        }
        if st.in_transit > 0 {
            st.baton = (st.baton + 1).min(st.parked);
            return false;
        }
        true
    }

    #[inline]
    pub(crate) fn can_cascade(&self) -> bool {
        if self.parked_mirror.0.load(Ordering::Acquire) == 0 {
            return false;
        }
        let st = self.state.0.lock();
        st.parked > 0 && st.in_transit == 0
    }

    /// Signals new work and unparks up to `count` additional parked workers beyond those already in transit.
    #[inline]
    pub(crate) fn wake_many(&self, count: usize) {
        if count == 0 {
            return;
        }
        self.work_epoch.0.fetch_add(1, Ordering::SeqCst);
        if self.parked_mirror.0.load(Ordering::SeqCst) == 0 {
            return;
        }
        self.wake_slow(count);
    }

    #[cold]
    fn wake_slow(&self, count: usize) {
        let mut inline = [0usize; INLINE_UNPARK_BATCH];
        let mut inline_len = 0usize;
        let mut overflow = Vec::new();
        {
            let mut st = self.state.0.lock();
            if st.parked == 0 {
                return;
            }
            if count <= st.in_transit {
                st.baton = (st.baton + 1).min(st.parked);
                return;
            }
            let need = (count - st.in_transit).min(st.parked);
            Self::claim_idle_locked(
                &mut st,
                &self.tickets,
                &self.parked_mirror.0,
                need,
                &mut inline,
                &mut inline_len,
                &mut overflow,
            );
        }
        self.unpark_indices(&inline[..inline_len], &overflow);
    }

    #[inline]
    pub(crate) fn finish_transit(&self) {
        let mut st = self.state.0.lock();
        st.in_transit = st.in_transit.saturating_sub(1);
    }

    #[inline]
    pub(crate) fn complete_baton(&self, claimed_work: bool) {
        let mut inline = [0usize; INLINE_UNPARK_BATCH];
        let mut inline_len = 0usize;
        let mut overflow = Vec::new();
        {
            let mut st = self.state.0.lock();
            if claimed_work {
                let extra = core::mem::replace(&mut st.baton, 0);
                let need = extra.min(st.parked);
                if need > 0 {
                    Self::claim_idle_locked(
                        &mut st,
                        &self.tickets,
                        &self.parked_mirror.0,
                        need,
                        &mut inline,
                        &mut inline_len,
                        &mut overflow,
                    );
                }
            } else if st.in_transit == 0 {
                st.baton = 0;
            }
        }
        if inline_len > 0 {
            self.unpark_indices(&inline[..inline_len], &overflow);
        }
    }

    fn claim_idle_locked(
        st: &mut WakeState,
        tickets: &[AtomicBool],
        mirror: &AtomicUsize,
        mut count: usize,
        inline: &mut [usize; INLINE_UNPARK_BATCH],
        inline_len: &mut usize,
        overflow: &mut Vec<usize>,
    ) {
        let mut woken = 0usize;
        for (word_idx, word) in st.idle.iter_mut().enumerate() {
            if count == 0 {
                break;
            }
            if *word == 0 {
                continue;
            }
            let taken = take_lowest_bits(*word, count);
            *word &= !taken;
            let n = taken.count_ones() as usize;
            count -= n;
            woken += n;
            let mut rem = taken;
            while rem != 0 {
                let bit = rem.trailing_zeros() as usize;
                rem &= rem - 1;
                let idx = word_idx * 64 + bit;
                if let Some(ticket) = tickets.get(idx) {
                    ticket.store(false, Ordering::Release);
                }
                if *inline_len < INLINE_UNPARK_BATCH {
                    inline[*inline_len] = idx;
                    *inline_len += 1;
                } else {
                    overflow.push(idx);
                }
            }
        }
        st.parked -= woken;
        st.in_transit += woken;
        mirror.store(st.parked, Ordering::SeqCst);
    }

    fn unpark_indices(&self, inline: &[usize], overflow: &[usize]) {
        for &idx in inline.iter().chain(overflow.iter()) {
            if let Some(thread) = self.threads.get(idx).and_then(OnceLock::get) {
                thread.unpark();
            }
        }
    }

    /// Spins briefly on `work_epoch != seen` when not oversubscribed, then parks until woken or shut down.
    pub(crate) fn wait_for_work(
        &self,
        worker: usize,
        seen: u64,
        before_park: impl FnOnce(),
    ) -> WaitOutcome {
        for _ in 0..self.spin_tries {
            std::hint::spin_loop();
            if self.work_epoch.0.load(Ordering::Acquire) != seen || self.is_shutdown() {
                return if self.is_shutdown() {
                    WaitOutcome::Shutdown
                } else {
                    WaitOutcome::Spun
                };
            }
        }
        let Some(ticket) = self.tickets.get(worker) else {
            return WaitOutcome::Shutdown;
        };
        let word_idx = worker / 64;
        let bit = 1u64 << (worker % 64);
        {
            let mut st = self.state.0.lock();
            if word_idx >= st.idle.len() {
                return WaitOutcome::Shutdown;
            }
            st.parked += 1;
            self.parked_mirror.0.store(st.parked, Ordering::SeqCst);
            if self.work_epoch.0.load(Ordering::SeqCst) != seen
                || self.shutdown.0.load(Ordering::SeqCst)
            {
                st.parked -= 1;
                self.parked_mirror.0.store(st.parked, Ordering::SeqCst);
                return if self.is_shutdown() {
                    WaitOutcome::Shutdown
                } else {
                    WaitOutcome::Spun
                };
            }
            st.idle[word_idx] |= bit;
            ticket.store(true, Ordering::Release);
        }
        before_park();
        while ticket.load(Ordering::Acquire) {
            if self.is_shutdown() {
                let mut st = self.state.0.lock();
                if ticket.load(Ordering::Relaxed) {
                    if let Some(word) = st.idle.get_mut(word_idx) {
                        *word &= !bit;
                    }
                    st.parked = st.parked.saturating_sub(1);
                    self.parked_mirror.0.store(st.parked, Ordering::SeqCst);
                    ticket.store(false, Ordering::Release);
                } else {
                    st.in_transit = st.in_transit.saturating_sub(1);
                }
                return WaitOutcome::Shutdown;
            }
            std::thread::park();
        }
        if self.is_shutdown() {
            self.finish_transit();
            WaitOutcome::Shutdown
        } else {
            WaitOutcome::Woken
        }
    }

    pub(crate) fn stop(&self, handles: &[JoinHandle<()>]) {
        self.shutdown.0.store(true, Ordering::SeqCst);
        self.work_epoch.0.fetch_add(1, Ordering::SeqCst);
        {
            let mut st = self.state.0.lock();
            let mut cleared = 0usize;
            for (word_idx, word) in st.idle.iter_mut().enumerate() {
                let mut rem = core::mem::replace(word, 0);
                cleared += rem.count_ones() as usize;
                while rem != 0 {
                    let bit = rem.trailing_zeros() as usize;
                    rem &= rem - 1;
                    if let Some(ticket) = self.tickets.get(word_idx * 64 + bit) {
                        ticket.store(false, Ordering::Release);
                    }
                }
            }
            st.parked = st.parked.saturating_sub(cleared);
            st.in_transit += cleared;
            st.baton = 0;
            self.parked_mirror.0.store(st.parked, Ordering::SeqCst);
        }
        for handle in handles {
            handle.thread().unpark();
        }
    }

    #[cfg(test)]
    pub(crate) fn parked_workers(&self) -> usize {
        self.state.0.lock().parked
    }
}

#[inline]
fn take_lowest_bits(bits: u64, count: usize) -> u64 {
    if count == 1 {
        return bits.isolate_lowest_one();
    }
    if count >= bits.count_ones() as usize {
        return bits;
    }
    let mut rem = bits;
    let mut taken = 0u64;
    for _ in 0..count {
        let lowest = rem.isolate_lowest_one();
        taken |= lowest;
        rem ^= lowest;
    }
    taken
}

pub(crate) fn bind_waker<T: BoundWaker + 'static>(core: &Arc<T>) {
    let id = Arc::as_ptr(core).addr();
    BOUND_WAKE.with_borrow_mut(|slot| {
        if slot.as_ref().is_none_or(|(held_id, _)| *held_id != id) {
            let waker: Arc<dyn BoundWaker> = Arc::clone(core) as Arc<dyn BoundWaker>;
            *slot = Some((id, waker));
        }
    });
}

#[inline]
pub(crate) fn wake_bound_one() {
    if LIVE_WAKES.load(Ordering::Relaxed) == 0 {
        return;
    }
    BOUND_WAKE.with_borrow(|slot| {
        if let Some((_, waker)) = slot {
            waker.wake_on_publish();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_on_thread_propagates_body_panic_instead_of_spawn_error() {
        let caught = std::panic::catch_unwind(|| {
            let _ = run_on_thread("splot-panic-test", || -> () {
                panic!("boom-on-worker-stack");
            });
        });
        let err = caught.expect_err("panic must unwind out of run_on_thread");
        let msg = err
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| err.downcast_ref::<String>().map(String::as_str));
        assert_eq!(msg, Some("boom-on-worker-stack"));
    }
}
