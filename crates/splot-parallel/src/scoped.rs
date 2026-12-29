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
use std::time::Duration;

use parking_lot::Mutex;

use crate::wake::WaitSignal;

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
    done: WaitSignal,
    panic: Mutex<Option<Box<dyn Any + Send + 'static>>>,
}

/// Active entrant lease keeping the caller's stack frame pinned until dropped.
pub(crate) struct RunGuard<'a>(&'a ScopedTask);

impl RunGuard<'_> {
    /// Invokes the scoped closure for `index`, returning `false` if this or an earlier call panicked.
    #[inline]
    pub(crate) fn call(&self, index: usize) -> bool {
        if self.0.panicked() {
            return false;
        }
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: `RunGuard` incremented `runners` from a non-zero open count, so `CloseGuard`
            // cannot return until `Drop` below decrements `runners` to `0`.
            unsafe { (self.0.call)(self.0.data, index) };
        }));
        if let Err(payload) = outcome {
            let discarded = {
                let mut slot = self.0.panic.lock();
                if slot.is_none() {
                    *slot = Some(payload);
                    None
                } else {
                    Some(payload)
                }
            };
            self.0.panicked.store(true, Ordering::Release);
            if let Some(extra) = discarded
                && let Err(nested) = catch_unwind(AssertUnwindSafe(move || drop(extra)))
            {
                core::mem::forget(nested);
            }
            return false;
        }
        !self.0.panicked()
    }
}

impl Drop for RunGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.leave();
    }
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
            done: WaitSignal::default(),
            panic: Mutex::new(None),
        });
        let guard = CloseGuard(&task);
        let out = body(&task);
        guard.close_and_rethrow();
        out
    }

    /// Acquires one active-runner lease if the scope is still open and has not panicked.
    #[inline]
    pub(crate) fn enter(&self) -> Option<RunGuard<'_>> {
        if self.panicked() {
            return None;
        }
        self.runners
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n > 0).then_some(n + 1)
            })
            .ok()?;
        Some(RunGuard(self))
    }

    #[inline]
    pub(crate) fn panicked(&self) -> bool {
        self.panicked.load(Ordering::Acquire)
    }

    #[inline]
    fn leave(&self) {
        if self.runners.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.done.wake();
        }
    }

    fn close_and_wait(&self) {
        let abort = AbortOnUnwind;
        self.panicked.store(true, Ordering::Release);
        self.leave();
        self.done
            .wait_while(Duration::MAX, || self.runners.load(Ordering::Acquire) != 0);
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

/// Aborts the process when a panic unwinds through its scope.
///
/// Hold it where unwinding would leave another thread waiting for ever or reading lent memory.
#[derive(Debug)]
pub struct AbortOnUnwind;

impl Drop for AbortOnUnwind {
    fn drop(&mut self) {
        if std::thread::panicking() {
            std::process::abort();
        }
    }
}
