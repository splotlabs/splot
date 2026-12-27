// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! How far a running encode has come, read from any thread.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// The count of one whole frame.
const FRAME: u64 = 1 << 20;

/// Reads the progress of an [`Encoder`](crate::Encoder) from any thread;
/// clones share one counter.
///
/// [`Encoder::progress`](crate::Encoder::progress) returns the encoder's
/// handle. The encoder only writes the counter, so reading it changes neither
/// the output nor the statistics.
#[derive(Debug, Clone, Default)]
pub struct Progress {
    count: Arc<AtomicU64>,
    /// The counter of which this one is a [`Self::part`].
    whole: Option<Arc<AtomicU64>>,
}

impl Progress {
    /// Frames coded so far, in coding order. Each frame being coded counts by
    /// the fraction of its superblocks searched, so the value rises while
    /// [`Encoder::receive_packet`](crate::Encoder::receive_packet) runs, and
    /// after it while frames code in the background; frames that are coded
    /// together all add to it. The lookahead
    /// and the loop filters of a frame do not move it. It is a whole
    /// number whenever no frame is being coded, and steps back by the frames
    /// that rate control or the warp gate codes again.
    #[must_use]
    pub fn frames(&self) -> f64 {
        self.count.load(Ordering::Relaxed) as f64 / FRAME as f64
    }

    /// A counter that also counts here, for a frame that may code again.
    pub(crate) fn part(&self) -> Self {
        Self {
            count: Arc::default(),
            whole: Some(Arc::clone(&self.count)),
        }
    }

    /// Takes what this [`Self::part`] counted back from the whole.
    pub(crate) fn take_back(&self) {
        if let Some(whole) = &self.whole {
            whole.fetch_sub(self.count.swap(0, Ordering::Relaxed), Ordering::Relaxed);
        }
    }

    fn add(&self, count: u64) {
        for counter in core::iter::once(&self.count).chain(&self.whole) {
            counter.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Counts one searched superblock of a frame of `superblocks`.
    pub(crate) fn superblock(&self, superblocks: usize) {
        self.add(FRAME / superblocks.max(1) as u64);
    }

    /// Counts the `superblocks` of a frame that codes without a search.
    pub(crate) fn superblocks(&self, superblocks: usize) {
        let whole = FRAME - FRAME % superblocks.max(1) as u64;
        self.add(whole);
    }

    /// Counts what [`Self::superblock`] left of a searched frame of `superblocks`.
    pub(crate) fn end_frame(&self, superblocks: usize) {
        let rest = FRAME % superblocks.max(1) as u64;
        self.add(rest);
    }

    /// Sets the count to `frames` whole frames, once no frame is being coded.
    pub(crate) fn set_frames(&self, frames: u64) {
        self.count.store(frames * FRAME, Ordering::Relaxed);
    }

    /// Takes back the frame that is coded again after `committed` frames.
    pub(crate) fn rewind_frame(&self, committed: u64) {
        let _ = self
            .count
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                Some(count.saturating_sub(FRAME).max(committed * FRAME))
            });
    }
}
