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

/// A monotonic parallel unit cursor: units `0..=unit` are published in order and claimed concurrently.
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

    /// Sets the total unit count expected for this frame.
    #[inline]
    pub fn set_total(&self, total: usize) {
        self.remaining.store(total, Ordering::Release);
    }

    /// Expects `extra` more units; call before publishing them, while one counted unit is still unpublished.
    #[inline]
    pub fn add_total(&self, extra: usize) {
        if extra > 0 {
            self.remaining.fetch_add(extra, Ordering::SeqCst);
        }
    }

    /// Publishes units up through `unit` (`0..=unit`).
    #[inline]
    pub fn publish(&self, unit: usize) {
        self.published.fetch_max(unit + 1, Ordering::Release);
    }

    /// Claims the next published unit, or `None` when all published units are claimed.
    #[inline]
    pub fn claim(&self) -> Option<usize> {
        let end = self.published.load(Ordering::Acquire);
        self.next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |row| {
                (row < end).then_some(row + 1)
            })
            .ok()
    }

    /// Marks one claimed unit finished.
    #[inline]
    pub fn finish(&self) {
        self.remaining.fetch_sub(1, Ordering::SeqCst);
    }

    /// Remaining unfinished units.
    #[must_use]
    #[inline]
    pub fn remaining(&self) -> usize {
        self.remaining.load(Ordering::SeqCst)
    }

    /// Whether every expected unit has finished.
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

    /// Clears the stage for a new frame. [`Self::set_rows`] initializes the masks before the next claim.
    pub fn reset(&mut self) {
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
        let words = rows.div_ceil(64);
        if rows <= INLINE_CAPACITY {
            Some((&self.claims.0.inline[..words], &self.done.0.inline[..words]))
        } else {
            let ov = self.overflow.get()?;
            Some((&ov.pending, &ov.done))
        }
    }

    /// Claims the lowest pending row below `end` for which `ready(row)` holds; pending rows that are not ready are passed over.
    #[inline]
    pub fn claim(&self, end: usize, ready: impl Fn(usize) -> bool) -> Option<usize> {
        if self.claims.0.count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let (pending_words, _) = self.word_slices()?;
        for (w, word) in pending_words.iter().enumerate() {
            let Some(mut bits) = below(end, w).map(|limit| word.load(Ordering::Acquire) & limit)
            else {
                break;
            };
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                let mask = 1u64 << bit;
                bits &= !mask;
                if ready(w * 64 + bit) && word.fetch_and(!mask, Ordering::AcqRel) & mask != 0 {
                    self.claims.0.count.fetch_sub(1, Ordering::AcqRel);
                    return Some(w * 64 + bit);
                }
            }
        }
        None
    }

    /// Counts, up to `limit`, the pending rows in `rows` for which `ready(row)` holds.
    pub fn count_ready(
        &self,
        rows: core::ops::Range<usize>,
        limit: usize,
        ready: impl Fn(usize) -> bool,
    ) -> usize {
        let Some((pending_words, _)) = self.word_slices() else {
            return 0;
        };
        rows.filter(|&row| {
            pending_words
                .get(row / 64)
                .is_some_and(|w| w.load(Ordering::Acquire) & (1u64 << (row % 64)) != 0)
                && ready(row)
        })
        .take(limit)
        .count()
    }

    /// Completes a still-pending `row` without running it; returns whether it was pending, so no other claim runs it.
    pub fn skip(&self, row: usize) -> bool {
        let Some((pending_words, _)) = self.word_slices() else {
            return false;
        };
        let mask = 1u64 << (row % 64);
        let taken = pending_words
            .get(row / 64)
            .is_some_and(|w| w.fetch_and(!mask, Ordering::AcqRel) & mask != 0);
        if taken {
            self.claims.0.count.fetch_sub(1, Ordering::AcqRel);
            self.finish(row);
        }
        taken
    }

    /// Whether `row` is still waiting to be claimed.
    #[must_use]
    pub fn is_pending(&self, row: usize) -> bool {
        self.word_slices()
            .and_then(|(pending_words, _)| pending_words.get(row / 64))
            .is_some_and(|w| w.load(Ordering::Acquire) & (1u64 << (row % 64)) != 0)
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
const fn below(end: usize, word: usize) -> Option<u64> {
    let rem = end.saturating_sub(word * 64);
    if rem == 0 {
        None
    } else if rem >= 64 {
        Some(u64::MAX)
    } else {
        Some((1u64 << rem) - 1)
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
    fn stage_stripe_and_parallel_cursors() {
        let mut s = Stage::new(0);
        assert_eq!(s.claim(|_| true), None);
        s.set_rows(2);
        assert!(s.claim(|_| true) == Some(0) && s.claim(|_| true).is_none());
        s.retry(0);
        assert_eq!(s.claim(|_| true), Some(0));
        s.finish(0);
        assert!(s.claim(|_| false).is_none() && s.claim(|_| true) == Some(1));
        s.finish(1);
        assert!(s.is_finished());
        s.reset(0);
        assert!(s.is_finished());

        let mut st = StripeStage::new();
        st.set_total(4);
        assert!(!st.is_finished() && st.claim().is_none());
        st.publish(1);
        assert!(st.claim() == Some(0) && st.claim() == Some(1) && st.claim().is_none());
        st.finish();
        st.finish();
        st.publish(3);
        assert!(st.claim() == Some(2) && st.claim() == Some(3));
        st.finish();
        assert!(!st.is_finished());
        st.finish();
        assert!(st.is_finished());
        st.reset();
        assert!(st.is_finished());

        let mut ps = ParallelStage::new();
        for count in [3usize, 64, 65, 256, 0, 1, 257, 65, 300] {
            assert!(ps.is_finished() && !ps.is_done(0));
            ps.set_rows(count);
            if count == 0 {
                assert!(ps.is_finished() && ps.claim(usize::MAX, |_| true).is_none());
                ps.reset();
                continue;
            }
            assert!(
                !ps.is_finished()
                    && ps.claim(1, |r| r != 0).is_none()
                    && ps.claim(usize::MAX, |_| true) == Some(0)
            );
            ps.retry(0);
            assert!(!ps.is_done(0));
            for i in 0..count {
                assert!(!ps.is_done(i) && ps.claim(usize::MAX, |_| true) == Some(i));
                ps.finish(i);
                assert!(ps.is_done(i));
            }
            assert!(ps.is_finished() && ps.claim(usize::MAX, |_| true).is_none());
            ps.reset();
            assert!(ps.is_finished());
        }
        ps.set_rows(130);
        assert!(ps.is_pending(1) && ps.skip(1) && !ps.skip(1) && !ps.is_pending(1));
        assert!(
            ps.is_done(1)
                && ps.claim(130, |r| r % 2 == 1) == Some(3)
                && ps.claim(65, |r| r > 64).is_none()
        );
        assert_eq!(
            (
                ps.count_ready(0..130, usize::MAX, |r| r > 63),
                ps.count_ready(0..130, 2, |r| r > 63)
            ),
            (66, 2)
        );
        assert_eq!(ps.claim(130, |r| r > 63), Some(64));
    }

    #[test]
    fn concurrent_claims_of_a_parallel_stage_hand_out_each_row_once() {
        let (stage, start) = (ParallelStage::new(), Barrier::new(4));
        stage.set_rows(300);
        let mut claimed: Vec<usize> = std::thread::scope(|sc| {
            let ws: Vec<_> = (0..4)
                .map(|_| {
                    sc.spawn(|| {
                        start.wait();
                        let mut mine = Vec::new();
                        while let Some(row) = stage.claim(usize::MAX, |_| true) {
                            stage.finish(row);
                            mine.push(row);
                        }
                        mine
                    })
                })
                .collect();
            ws.into_iter().flat_map(|w| w.join().unwrap()).collect()
        });
        claimed.sort_unstable();
        assert!(claimed == (0..300).collect::<Vec<_>>() && stage.is_finished());
    }
}
