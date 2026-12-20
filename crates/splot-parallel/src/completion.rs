// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! A one-shot completion slot for pipeline hand-off.

use std::sync::OnceLock;
use std::sync::atomic::{Ordering, fence};

/// A write-once slot a driver or worker can observe. Publishing wakes any parked direct waiter and signals one idle worker on the bound row scheduler.
#[derive(Debug)]
pub struct CompletionCell<V> {
    value: OnceLock<V>,
}

impl<V> CompletionCell<V> {
    /// Creates an empty cell.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            value: OnceLock::new(),
        }
    }

    /// Borrows the value exclusively while no reader can access this cell.
    pub fn get_mut(&mut self) -> Option<&mut V> {
        self.value.get_mut()
    }

    /// Clears a retired publication while exclusive access excludes every reader.
    pub fn reset(&mut self) {
        self.value.take();
    }

    /// Creates an already completed cell.
    #[must_use]
    pub fn completed(value: V) -> Self {
        Self {
            value: OnceLock::from(value),
        }
    }

    /// Publishes a value and wakes every observer, including the bound row scheduler.
    ///
    /// # Errors
    /// Returns the given value unchanged if the cell was already set.
    pub fn set(&self, value: V) -> Result<(), V> {
        self.value.set(value)?;
        fence(Ordering::SeqCst);
        crate::wake::wake_bound_one(true, false);
        Ok(())
    }

    /// Returns the value without blocking.
    #[must_use]
    #[inline]
    pub fn get(&self) -> Option<&V> {
        self.value.get()
    }

    /// Whether the value was published.
    #[must_use]
    #[inline]
    pub fn is_set(&self) -> bool {
        self.value.get().is_some()
    }

    /// Parks the caller until the value is published.
    #[must_use]
    pub fn wait(&self) -> &V {
        self.value.wait()
    }
}

impl<V> Default for CompletionCell<V> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn set_wait_and_reset_semantics() {
        let mut cell = CompletionCell::new();
        assert!(!cell.is_set());
        assert_eq!(
            (cell.set(7), cell.get(), cell.set(8), *cell.wait()),
            (Ok(()), Some(&7), Err(8), 7)
        );
        cell.reset();
        assert!(!cell.is_set() && cell.get_mut().is_none() && cell.get().is_none());

        let shared = Arc::new(CompletionCell::new());
        let pub_cell = Arc::clone(&shared);
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            pub_cell.set(3).unwrap();
        });
        assert_eq!(*shared.wait(), 3);
        t.join().unwrap();

        let mut reuse = CompletionCell::completed(1);
        reuse.reset();
        for value in 1..=4 {
            let ready = std::sync::Barrier::new(5);
            std::thread::scope(|s| {
                for _ in 0..4 {
                    s.spawn(|| {
                        ready.wait();
                        assert_eq!(*reuse.wait(), value);
                    });
                }
                ready.wait();
                reuse.set(value).unwrap();
            });
            reuse.reset();
        }
    }
}
