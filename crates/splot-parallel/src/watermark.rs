// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! A monotonic progress watermark.

use std::sync::atomic::{AtomicUsize, Ordering};

/// A monotonic progress watermark readers poll. Raising it signals the bound row scheduler without waking its driver.
///
/// A failed producer publishes [`WatermarkCell::FAILED`] so every dependent is admitted and can observe the producer's failure state.
#[derive(Debug, Default)]
pub struct WatermarkCell {
    value: AtomicUsize,
}

impl WatermarkCell {
    /// The terminal value published by a failed producer.
    pub const FAILED: usize = usize::MAX;

    /// Creates a watermark at zero.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            value: AtomicUsize::new(0),
        }
    }

    /// Starts a new publication cycle after all readers have released the cell.
    pub fn reset(&mut self) {
        *self.value.get_mut() = 0;
    }

    /// Returns the highest published value without blocking.
    #[must_use]
    #[inline]
    pub fn current(&self) -> usize {
        self.value.load(Ordering::Acquire)
    }

    /// Raises the watermark and signals one idle worker on the bound row scheduler when claimable work exists.
    #[inline]
    pub fn publish(&self, value: usize) {
        if self.value.fetch_max(value, Ordering::SeqCst) < value {
            crate::wake::wake_bound_one(false, false);
        }
    }

    /// Raises the watermark like [`WatermarkCell::publish`] for a cell only its own frame's claims read.
    ///
    /// Published from a job of that frame, the wake passes over every other frame the row scheduler found idle.
    #[inline]
    pub fn publish_within_frame(&self, value: usize) {
        if self.value.fetch_max(value, Ordering::SeqCst) < value {
            crate::wake::wake_bound_one(false, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn publish_is_monotonic_and_reset_clears_a_failure() {
        let mut cell = WatermarkCell::new();
        cell.publish(3);
        assert_eq!(cell.current(), 3);
        cell.publish(2);
        assert_eq!(cell.current(), 3);
        cell.publish(WatermarkCell::FAILED);
        assert_eq!(cell.current(), WatermarkCell::FAILED);
        cell.reset();
        assert_eq!(cell.current(), 0);
    }
}
