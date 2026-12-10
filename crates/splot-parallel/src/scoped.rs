// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Lifetime-scoped closure dispatch with an absorbing countdown barrier.

#![allow(
    unsafe_code,
    reason = "scoped worker tasks erase stack lifetimes behind an absorbing active-runner countdown latch"
)]

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::{Condvar, Mutex};

unsafe fn call_indexed<F: Fn(usize) + Sync>(data: usize, index: usize) {
    // SAFETY: `CloseGuard` keeps `F` alive on the caller's stack until `runners`
    // reaches its absorbing `0` state and every active call has returned.
    let f = unsafe { &*(data as *const F) };
    f(index);
}

/// A stack-borrowed `Fn(usize) + Sync` guarded by an absorbing active-runner latch.
pub(crate) struct ScopedTask {
    data: usize,
    call: unsafe fn(usize, usize),
    /// Starts at `1` while open; `0` is absorbing and excludes all future entrants.
    runners: AtomicUsize,
    done_lock: Mutex<()>,
    done_cv: Condvar,
    panic: Mutex<Option<Box<dyn Any + Send + 'static>>>,
}

impl ScopedTask {
    /// Runs `body` with a shared `ScopedTask` bound to `f`, waiting before return until every entrant exits.
    pub(crate) fn with<F, R>(f: &F, body: impl FnOnce(&Arc<Self>) -> R) -> R
    where
        F: Fn(usize) + Sync,
    {
        let task = Arc::new(Self {
            data: core::ptr::from_ref(f).addr(),
            call: call_indexed::<F>,
            runners: AtomicUsize::new(1),
            done_lock: Mutex::new(()),
            done_cv: Condvar::new(),
            panic: Mutex::new(None),
        });
        let guard = CloseGuard(&task);
        let out = body(&task);
        guard.close_and_rethrow();
        out
    }

    /// Runs `index` if the scope is still open and no earlier entrant panicked.
    #[inline]
    pub(crate) fn run(&self, index: usize) -> bool {
        if self
            .runners
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n > 0).then_some(n + 1)
            })
            .is_err()
        {
            return false;
        }
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: `runners` was incremented from a non-zero open count, so `CloseGuard`
            // cannot return until the matching `leave()` below decrements `runners` to `0`.
            unsafe { (self.call)(self.data, index) };
        }));
        if let Err(payload) = outcome {
            let mut slot = self.panic.lock();
            if slot.is_none() {
                *slot = Some(payload);
            }
        }
        let ok = self.panic.lock().is_none();
        self.leave();
        ok
    }

    #[inline]
    pub(crate) fn panicked(&self) -> bool {
        self.panic.lock().is_some()
    }

    fn leave(&self) {
        if self.runners.fetch_sub(1, Ordering::AcqRel) == 1 {
            let lock = self.done_lock.lock();
            self.done_cv.notify_all();
            drop(lock);
        }
    }

    fn close_and_wait(&self) {
        let abort = AbortOnUnwind;
        self.leave();
        if self.runners.load(Ordering::Acquire) != 0 {
            let mut lock = self.done_lock.lock();
            while self.runners.load(Ordering::Acquire) != 0 {
                self.done_cv.wait(&mut lock);
            }
        }
        core::mem::forget(abort);
    }
}

struct CloseGuard<'a>(&'a ScopedTask);

impl CloseGuard<'_> {
    fn close_and_rethrow(self) {
        let task = self.0;
        core::mem::forget(self);
        task.close_and_wait();
        if let Some(payload) = task.panic.lock().take() {
            resume_unwind(payload);
        }
    }
}

impl Drop for CloseGuard<'_> {
    fn drop(&mut self) {
        self.0.close_and_wait();
    }
}

struct AbortOnUnwind;

impl Drop for AbortOnUnwind {
    fn drop(&mut self) {
        std::process::abort();
    }
}
