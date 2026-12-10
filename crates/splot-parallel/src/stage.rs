// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Lock-free stage cursors ([`Stage`], [`StripeStage`], [`ParallelStage`]) for row-ordered frames.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

use crate::wake::Line;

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
        self.claims.0.count.fetch_add(1, Ordering::SeqCst);
        if pending_words[w].fetch_or(mask, Ordering::SeqCst) & mask != 0 {
            self.claims.0.count.fetch_sub(1, Ordering::SeqCst);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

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
}
