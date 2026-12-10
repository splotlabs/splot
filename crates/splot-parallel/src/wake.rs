// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared cache-line padding, 16 MiB thread spawners, and multi-worker idle bitmask wakeup.

use core::num::NonZeroUsize;
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{JoinHandle, Thread};

use crate::error::ParallelError;

/// Stack size for every splot worker and driver thread: recursive partition walks exceed platform defaults.
pub(crate) const WORKER_STACK_SIZE_BYTES: usize = 16 * 1024 * 1024;

const DEFAULT_SPIN_TRIES: usize = 16;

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
/// Returns [`ParallelError::ThreadSpawn`] when the thread cannot start.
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
        thread.join().map_err(|_| ParallelError::ThreadSpawn {
            message: "the thread panicked".to_owned(),
        })
    })
}

static LIVE_WAKES: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WaitOutcome {
    Spun,
    Woken,
    Shutdown,
}

/// Multi-worker idle bitmask and work-epoch park/unpark state shared by `WorkerPool` and `RowScheduler`.
#[derive(Debug)]
pub(crate) struct IdleWake {
    work_epoch: Line<AtomicU64>,
    parked_count: Line<AtomicUsize>,
    in_transit: Line<AtomicUsize>,
    baton: Line<AtomicUsize>,
    shutdown: Line<AtomicBool>,
    spin_tries: usize,
    idle: Box<[Line<AtomicU64>]>,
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
            parked_count: Line(AtomicUsize::new(0)),
            in_transit: Line(AtomicUsize::new(0)),
            baton: Line(AtomicUsize::new(0)),
            shutdown: Line(AtomicBool::new(false)),
            spin_tries,
            idle: (0..workers.div_ceil(64)).map(|_| Line::default()).collect(),
            threads: (0..workers).map(|_| OnceLock::new()).collect(),
        }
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
        let parked = self.parked_count.0.load(Ordering::SeqCst);
        if parked == 0 {
            return false;
        }
        if self.in_transit.0.load(Ordering::SeqCst) > 0 {
            let _ = self
                .baton
                .0
                .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    (cur < parked).then_some((cur + 1).min(parked))
                });
            return false;
        }
        true
    }

    /// Signals new work and unparks up to `count` additional parked workers beyond those already in transit.
    #[inline]
    pub(crate) fn wake_many(&self, count: usize) {
        if count == 0 {
            return;
        }
        self.work_epoch.0.fetch_add(1, Ordering::SeqCst);
        let parked = self.parked_count.0.load(Ordering::SeqCst);
        if parked == 0 {
            return;
        }
        let transit = self.in_transit.0.load(Ordering::SeqCst);
        if count > transit {
            let mut need = count - transit;
            self.unpark_up_to(&mut need);
        } else {
            let _ = self
                .baton
                .0
                .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    (cur < parked).then_some((cur + 1).min(parked))
                });
        }
    }

    #[inline]
    pub(crate) fn finish_transit(&self) {
        self.in_transit.0.fetch_sub(1, Ordering::SeqCst);
    }

    #[inline]
    pub(crate) fn complete_baton(&self, claimed_work: bool) {
        if claimed_work {
            let mut extra = self.baton.0.swap(0, Ordering::AcqRel);
            if extra > 0 && self.parked_count.0.load(Ordering::Acquire) > 0 {
                self.unpark_up_to(&mut extra);
            }
        } else if self.in_transit.0.load(Ordering::Acquire) == 0 {
            self.baton.0.store(0, Ordering::Release);
        }
    }

    #[cold]
    fn unpark_up_to(&self, count: &mut usize) {
        for (word_idx, word) in self.idle.iter().enumerate() {
            if *count == 0 {
                break;
            }
            let mut taken = 0u64;
            let _ = word
                .0
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |bits| {
                    if bits == 0 {
                        taken = 0;
                        return None;
                    }
                    taken = take_lowest_bits(bits, *count);
                    Some(bits & !taken)
                });
            if taken == 0 {
                continue;
            }
            let woken = taken.count_ones() as usize;
            self.in_transit.0.fetch_add(woken, Ordering::SeqCst);
            self.parked_count.0.fetch_sub(woken, Ordering::SeqCst);
            *count = count.saturating_sub(woken);
            let mut rem = taken;
            while rem != 0 {
                let bit = rem.trailing_zeros() as usize;
                rem &= rem - 1;
                if let Some(thread) = self
                    .threads
                    .get(word_idx * 64 + bit)
                    .and_then(OnceLock::get)
                {
                    thread.unpark();
                }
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
        let Some(word) = self.idle.get(worker / 64) else {
            return WaitOutcome::Shutdown;
        };
        let bit = 1u64 << (worker % 64);
        self.parked_count.0.fetch_add(1, Ordering::SeqCst);
        word.0.fetch_or(bit, Ordering::SeqCst);
        if self.work_epoch.0.load(Ordering::SeqCst) != seen
            || self.shutdown.0.load(Ordering::SeqCst)
        {
            let self_cleared = word.0.fetch_and(!bit, Ordering::SeqCst) & bit != 0;
            if self_cleared {
                self.parked_count.0.fetch_sub(1, Ordering::SeqCst);
                return if self.is_shutdown() {
                    WaitOutcome::Shutdown
                } else {
                    WaitOutcome::Spun
                };
            }
            return if self.is_shutdown() {
                self.finish_transit();
                WaitOutcome::Shutdown
            } else {
                WaitOutcome::Woken
            };
        }
        before_park();
        while word.0.load(Ordering::Acquire) & bit != 0 {
            if self.is_shutdown() {
                if word.0.fetch_and(!bit, Ordering::SeqCst) & bit != 0 {
                    self.parked_count.0.fetch_sub(1, Ordering::SeqCst);
                } else {
                    self.finish_transit();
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
        for word in &self.idle {
            let cleared = word.0.swap(0, Ordering::SeqCst).count_ones() as usize;
            if cleared != 0 {
                self.in_transit.0.fetch_add(cleared, Ordering::SeqCst);
                self.parked_count.0.fetch_sub(cleared, Ordering::SeqCst);
            }
        }
        for handle in handles {
            handle.thread().unpark();
        }
    }

    #[cfg(test)]
    pub(crate) fn parked_workers(&self) -> usize {
        self.idle
            .iter()
            .map(|word| word.0.load(Ordering::SeqCst).count_ones() as usize)
            .sum()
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
