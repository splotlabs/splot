// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Inclusive wall intervals for coded frame tasks. Parallel intervals can overlap.
//! Excludes scheduling between tasks, presentation, film grain and input reads.

use std::sync::Arc;
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::pipeline::frame_store::DecodeObserver;
use crate::{ObuLocation, Result};

/// Work inside one decoder invocation, including waits and retries within that call.
/// A serial walk combines setup, parsing and reconstruction. Inline filtering
/// includes the entire filter pass. Split tasks follow the scheduler boundaries.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum DecoderStage {
    /// Serial frame walk, including reference waits.
    Walk,
    /// Inline filter pass and output storage.
    InlineFinish,
    /// Parse frame data or a tile.
    Parse,
    /// Prepare reconstruction.
    Prepare,
    /// Attach deferred syntax.
    Attach,
    /// Resolve block dependencies.
    Resolve,
    /// Project motion vectors.
    Project,
    /// Precompute a reconstruction batch.
    Precompute,
    /// Commit a reconstruction batch.
    Commit,
    /// Initialize or advance the rolling filter frontier.
    Frontier,
    /// Process one filter stripe.
    Filter,
    /// Complete the frame and store the result.
    Output,
    /// Initialize a temporal interpolated prediction frame.
    TipInit,
    /// Process one temporal prediction band.
    TipBand,
}

/// A single invocation. The same stage can run many times for one coded frame.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct StageTiming {
    /// Coded OBU and caller's input token. Use unique tokens per temporal unit.
    pub coded: ObuLocation,
    /// Operation that ran.
    pub stage: DecoderStage,
    /// Executing thread. The identity only has meaning within this process.
    pub thread: ThreadId,
    /// Time since the decoder started its capture.
    pub start: Duration,
    /// Inclusive wall time, measured before the recorder takes its lock.
    pub elapsed: Duration,
}

/// Timing data for the first decoder session.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct StageTimingReport {
    /// Recorded tasks, in insertion order across threads.
    pub events: Vec<StageTiming>,
    /// Invocations omitted when the event budget was full.
    pub dropped: u64,
    /// The decoder finished draining successfully before capture stopped.
    pub drained: bool,
}

/// Handle to a bounded recording. Flush ends the recording.
pub struct StageTimingCapture(Arc<Recorder>);

pub(crate) struct Recorder {
    origin: Instant,
    limit: usize,
    state: Mutex<State>,
}

struct State {
    report: StageTimingReport,
    closed: bool,
}

pub(crate) struct FrameTimer {
    recorder: Arc<Recorder>,
    coded: ObuLocation,
}

impl StageTimingCapture {
    pub(crate) fn new(limit: usize) -> Result<(Self, Box<dyn DecodeObserver>)> {
        let mut report = StageTimingReport::default();
        report.events.try_reserve_exact(limit)?;
        let recorder = Arc::new(Recorder {
            limit,
            origin: Instant::now(),
            state: Mutex::new(State {
                report,
                closed: false,
            }),
        });
        Ok((Self(Arc::clone(&recorder)), Box::new(recorder)))
    }

    /// Stop recording and return all retained tasks. For complete coverage,
    /// drain the decoder and read pictures until it returns none before this call.
    #[must_use]
    pub fn finish(self) -> StageTimingReport {
        let mut state = self.0.state.lock();
        state.closed = true;
        std::mem::take(&mut state.report)
    }
}

impl DecodeObserver for Arc<Recorder> {
    fn timing(&self) -> Option<&Arc<Recorder>> {
        Some(self)
    }
}

impl Recorder {
    pub(crate) fn frame(self: &Arc<Self>, coded: ObuLocation) -> Option<FrameTimer> {
        (!self.state.lock().closed).then(|| FrameTimer {
            recorder: Arc::clone(self),
            coded,
        })
    }

    pub(crate) fn stop(&self, drained: bool) {
        let mut state = self.state.lock();
        if !state.closed {
            state.report.drained = drained;
            state.closed = true;
        }
    }
}

impl FrameTimer {
    pub(crate) fn start(&self) -> (&Self, Instant) {
        (self, Instant::now())
    }

    pub(crate) fn record(&self, start: Instant, stage: DecoderStage) {
        let elapsed = start.elapsed();
        let recorder = &self.recorder;
        let mut state = recorder.state.lock();
        if state.closed {
            return;
        }
        let report = &mut state.report;
        if report.events.len() == recorder.limit {
            report.dropped = report.dropped.saturating_add(1);
        } else {
            report.events.push(StageTiming {
                coded: self.coded,
                thread: std::thread::current().id(),
                stage,
                start: start.duration_since(recorder.origin),
                elapsed,
            });
        }
    }
}
