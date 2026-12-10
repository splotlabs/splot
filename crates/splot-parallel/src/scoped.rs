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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use parking_lot::{Condvar, Mutex};

/// Provenance-preserving type-erased pointer to a `Sync` stack closure `&F`.
#[derive(Clone, Copy)]
struct ClosurePtr(*const ());

// SAFETY: `ClosurePtr` is only constructed from `&F` where `F: Fn(usize) + Sync`, so `&F: Send + Sync`.
unsafe impl Send for ClosurePtr {}
// SAFETY: Shared access across worker threads invokes `F::call(&F, usize)`, which `F: Sync` permits.
unsafe impl Sync for ClosurePtr {}

unsafe fn call_indexed<F: Fn(usize) + Sync>(data: ClosurePtr, index: usize) {
    // SAFETY: `data` preserves the provenance of `core::ptr::from_ref(f)`, and `CloseGuard` keeps
    // `f` alive on the caller's stack until `runners` reaches its absorbing `0` state.
    let f = unsafe { &*data.0.cast::<F>() };
    f(index);
}

/// A stack-borrowed `Fn(usize) + Sync` guarded by an absorbing active-runner latch.
pub(crate) struct ScopedTask {
    data: ClosurePtr,
    call: unsafe fn(ClosurePtr, usize),
    /// Starts at `1` while open; `0` is absorbing and excludes all future entrants.
    runners: AtomicUsize,
    panicked: AtomicBool,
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
            data: ClosurePtr(core::ptr::from_ref(f).cast::<()>()),
            call: call_indexed::<F>,
            runners: AtomicUsize::new(1),
            panicked: AtomicBool::new(false),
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
        if self.panicked() {
            return false;
        }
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
            // cannot return until `leave()` below decrements `runners` to `0`.
            unsafe { (self.call)(self.data, index) };
        }));
        if let Err(payload) = outcome {
            let mut slot = self.panic.lock();
            if slot.is_none() {
                *slot = Some(payload);
            }
            self.panicked.store(true, Ordering::Release);
        }
        let ok = !self.panicked();
        self.leave();
        ok
    }

    #[inline]
    pub(crate) fn panicked(&self) -> bool {
        self.panicked.load(Ordering::Acquire)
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
