// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frames that code while the encoder reads and plans the next ones.
//!
//! With [`overlaps`](super::overlaps) no result of a frame changes a plan. So
//! the encoder puts each mini-GOP on a [`Line`] when it is planned, and the free
//! threads of the pool code its frames, each one as soon as the frames that it
//! references are coded. The encoder waits for a frame only when its packet is
//! due, which is when [`Encoder::packet_delay`] ends.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use splot_parallel::{AbortOnUnwind, Background, ThreadCount, WorkerPool};

use super::sections::PlannedWave;
use super::{CodedFrame, Encoder, FrameCoder, MiniGop, frame_stats};
use crate::cancel::CancelToken;
use crate::coded_state::{PastFrames, SlotFrame};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::gop::{self, GopFrame, GopStep, ShowExistingFlags};
use crate::intra_frame::IntraFrameCoder;
use crate::preset::PresetParams;
use crate::rate_control::FrameType;
use crate::stats::FrameStats;

/// The most mini-GOPs on the line when the encoder plans the next ones.
const MINI_GOPS: usize = 2;

/// The fewest threads with which background frames save time: one of them does
/// not start frames, see [`WorkerPool::with_background`].
const MIN_THREADS: usize = 4;

/// Whether the frames of `config` code in the background: where they need only
/// their plan, their source and their references, and [`Config::sections`] does
/// not have its own way to do it.
pub(super) fn flies(config: &Config, params: &PresetParams, custom_rate_control: bool) -> bool {
    super::overlaps(config, params, custom_rate_control)
        && config.threads.resolve().get() >= MIN_THREADS
        && super::sections::limit(config, params, custom_rate_control) == 1
        && config.resize_schedule.is_empty()
        && !config.film_grain_enabled()
        && !config.bru
}

/// The threads that code frames in the background: one less than the threads of
/// `config`, because the pool has one more.
pub(super) fn threads(config: &Config) -> ThreadCount {
    ThreadCount::from(config.threads.resolve().get() - 1)
}

const fn missing() -> Error {
    Error::Unsupported {
        what: "a mini-GOP without its planned frames",
    }
}

/// A planned mini-GOP, and a coder in the state before it, which lacks the
/// frames that were on the line then.
struct Flown {
    planned: PlannedWave,
    coder: IntraFrameCoder,
}

/// A frame of a [`Flown`] mini-GOP: its index there.
struct Planned {
    mini_gop: Arc<Flown>,
    index: usize,
}

impl Planned {
    fn plan(&self) -> &GopFrame {
        &self.mini_gop.planned.frames[self.index].plan
    }

    /// Codes the frame after `before`, the frames that it references which the
    /// state of the coder lacks.
    fn code(&self, before: &[Arc<SlotFrame>]) -> Result<(CodedFrame, FrameStats)> {
        let Flown { planned, coder } = &*self.mini_gop;
        let frame = &planned.frames[self.index];
        let source = frame.filtered.as_ref().unwrap_or(&frame.source);
        let after = (!before.is_empty())
            .then(|| coder.state.after(before.iter().map(Arc::as_ref)))
            .transpose()?;
        let state = after.as_ref().unwrap_or(&coder.state);
        let mut coded = coder.code_planned(state, source, &frame.plan, frame.qp)?;
        let stats = frame_stats(
            Some(state.references.backend),
            &frame.source,
            &frame.plan,
            frame.qp,
            &coded,
        )?;
        if coded.reference.is_some() {
            coded.settled = Some(Arc::new(state.settle(&mut coded)?));
        }
        let (columns, rows, _) = coder.superblock_grid(&frame.plan, source);
        coder.progress.end_frame(columns * rows);
        Ok((coded, stats))
    }
}

enum Coding {
    Waiting,
    Running,
    Done(Box<(CodedFrame, FrameStats)>),
    /// No later frame starts.
    Failed(Error),
    /// The encoder took the coded frame.
    Committed,
}

/// A frame on the line.
struct Entry {
    frame: Planned,
    /// The coding positions of the frames on the line that its state needs: those
    /// that it references, and the last key frame, which empties all slots.
    before: Vec<usize>,
    coding: Coding,
    /// What the frames that reference this one read of it, when it is coded.
    settled: Option<Arc<SlotFrame>>,
}

/// The planned frames that are not committed, in coding order, after committed
/// ones that they reference.
#[derive(Default)]
struct Line {
    entries: VecDeque<Entry>,
    /// The coding position of the first of `entries`.
    first: usize,
    /// The coding position of the first frame that is not committed.
    committed: usize,
    /// The number of threads that code a frame.
    running: usize,
}

impl Line {
    /// Adds the frames of `mini_gop`, whose coder has the state after the
    /// committed frames.
    fn push(&mut self, mini_gop: &Arc<Flown>) {
        for index in 0..mini_gop.planned.frames.len() {
            let frame = Planned {
                mini_gop: Arc::clone(mini_gop),
                index,
            };
            let earlier = self.entries.range(self.committed - self.first..);
            let earlier = earlier.map(|entry| entry.frame.plan());
            let is_key = |plan: &GopFrame| plan.frame_type == FrameType::Key;
            let key = earlier.clone().rposition(is_key);
            let mut before = gop::frames_before(earlier, frame.plan());
            if let Some(key) = key
                && !is_key(frame.plan())
                && before.first() != Some(&key)
            {
                before.insert(0, key);
            }
            for at in &mut before {
                *at += self.committed;
            }
            self.entries.push_back(Entry {
                frame,
                before,
                coding: Coding::Waiting,
                settled: None,
            });
        }
    }

    /// Takes the next frame to code with its coding position and the frames that
    /// it reads: of those whose references are coded the first one that others
    /// can reference, else the first one.
    fn next(&mut self) -> Option<(usize, Planned, Vec<Arc<SlotFrame>>)> {
        let settled = |&position: &usize| self.entries[position - self.first].settled.as_ref();
        let started = || {
            let failed = |entry: &&Entry| matches!(entry.coding, Coding::Failed(_));
            self.entries.iter().take_while(move |entry| !failed(entry))
        };
        let ready = |entry: &Entry| {
            matches!(entry.coding, Coding::Waiting)
                && entry
                    .before
                    .iter()
                    .all(|position| settled(position).is_some())
        };
        let refreshes = |entry: &Entry| entry.frame.plan().refresh_frame_flags != 0;
        let next = started()
            .position(|entry| refreshes(entry) && ready(entry))
            .or_else(|| started().position(ready))?;
        let entry = &self.entries[next];
        let before = entry.before.iter().filter_map(settled).cloned().collect();
        let frame = Planned {
            mini_gop: Arc::clone(&entry.frame.mini_gop),
            index: entry.frame.index,
        };
        self.entries[next].coding = Coding::Running;
        Some((self.first + next, frame, before))
    }

    /// Takes the first frame that is not committed; `None` until it is coded. A
    /// failed one ends the line.
    fn commit(&mut self) -> Result<Option<Box<(CodedFrame, FrameStats)>>> {
        let next = self.entries.get_mut(self.committed - self.first);
        let entry = next.ok_or_else(missing)?;
        match core::mem::replace(&mut entry.coding, Coding::Committed) {
            Coding::Done(coded) => {
                self.committed += 1;
                Ok(Some(coded))
            }
            Coding::Failed(error) => {
                self.entries.clear();
                Err(error)
            }
            other => {
                entry.coding = other;
                Ok(None)
            }
        }
    }

    /// Removes the committed frames before the first one that a frame waits for.
    fn release(&mut self) -> Vec<Entry> {
        let waiting = |entry: &&Entry| matches!(entry.coding, Coding::Waiting);
        let read = self.entries.iter().filter(waiting);
        let read = read.filter_map(|entry| entry.before.first()).min();
        let first = read.map_or(self.committed, |&read| read.min(self.committed));
        let count = first - core::mem::replace(&mut self.first, first);
        self.entries.drain(..count).collect()
    }
}

/// What the encoder and the threads of its pool share.
#[derive(Default)]
pub(super) struct Shared {
    line: Mutex<Line>,
    /// A thread changed `line`.
    changed: Condvar,
    /// No frame can start until `line` changes.
    idle: AtomicBool,
}

impl Shared {
    fn line(&self) -> MutexGuard<'_, Line> {
        self.line.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, line: MutexGuard<'a, Line>) -> MutexGuard<'a, Line> {
        let line = self.changed.wait(line);
        line.unwrap_or_else(PoisonError::into_inner)
    }

    /// The background work of the pool: codes the next frame.
    pub(super) fn background(self: &Arc<Self>) -> Background {
        let shared = Arc::clone(self);
        Arc::new(move || !shared.idle.load(Ordering::Acquire) && shared.code_frame())
    }

    fn code_frame(&self) -> bool {
        let _abort = AbortOnUnwind;
        let mut line = self.line();
        let Some((position, frame, before)) = line.next() else {
            self.idle.store(true, Ordering::Release);
            return false;
        };
        line.running += 1;
        drop(line);
        if let Some(pool) = frame.mini_gop.coder.pool() {
            pool.wake_background();
        }
        let urgent = frame.plan().refresh_frame_flags != 0;
        let coded = WorkerPool::urgent(urgent, || frame.code(&before));
        drop((frame, before));
        let mut line = self.line();
        let index = position - line.first;
        if let Some(entry) = line.entries.get_mut(index) {
            entry.coding = match coded {
                Ok(coded) => {
                    entry.settled.clone_from(&coded.0.settled);
                    Coding::Done(Box::new(coded))
                }
                Err(error) => Coding::Failed(error),
            };
        }
        line.running -= 1;
        self.idle.store(false, Ordering::Release);
        self.changed.notify_all();
        true
    }
}

/// The frames of an [`Encoder`] that code in the background.
pub(super) struct Flight {
    /// See [`flies`].
    on: bool,
    pub(super) shared: Arc<Shared>,
    /// The steps on the line that are not output.
    steps: VecDeque<GopStep>,
    /// What the planned frames leave for the next mini-GOP; `None` when no frame
    /// is on the line.
    past: Option<PastFrames>,
    /// Stops the frames on the line.
    cancel: CancelToken,
    /// Each coder holds the pool too, but its last owner must not be one of its
    /// threads.
    pool: Option<WorkerPool>,
}

impl Flight {
    pub(super) fn new(on: bool, cancel: &CancelToken, pool: Option<WorkerPool>) -> Self {
        Self {
            on,
            shared: Arc::default(),
            steps: VecDeque::new(),
            past: None,
            cancel: cancel.child(),
            pool,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// Whether the line has no room for the next planned mini-GOPs.
    pub(super) fn is_full(&self) -> bool {
        self.steps.iter().filter(|step| step.is_base()).count() > MINI_GOPS
    }

    /// Whether a frame waits for its packet since `lookahead` frames, when the
    /// encoder has the frames before `received`.
    pub(super) fn is_due(&self, lookahead: usize, received: u64) -> bool {
        let first = self.steps.iter().filter_map(GopStep::output).min();
        first.is_some_and(|first| first + lookahead as u64 <= received)
    }
}

/// Stops the threads that code a frame, which is then of no line.
impl Drop for Flight {
    fn drop(&mut self) {
        self.cancel.cancel();
        let mut line = self.shared.line();
        let entries = core::mem::take(&mut line.entries);
        while line.running > 0 {
            line = self.shared.wait(line);
        }
        drop(line);
        drop(entries);
    }
}

impl Encoder {
    /// Puts the steps of `mini_gop` that are not there on the line, and moves it
    /// past its next wave; `false` when that wave codes now.
    pub(super) fn launch(&mut self, mini_gop: &mut MiniGop) -> Result<bool> {
        if !self.row.flight.on {
            return Ok(false);
        }
        let launched = core::mem::take(&mut mini_gop.launched);
        if self.trace.is_some() || self.coder.as_intra().is_none() {
            while !self.row.flight.is_empty() {
                self.land()?;
            }
            mini_gop.position += launched;
            return Ok(mini_gop.steps_left().is_empty());
        }
        let left = mini_gop.steps_left();
        for steps in left[launched..].chunk_by(|_, next| !next.is_base()) {
            let planned = self.plan_wave(mini_gop, steps)?;
            self.launch_mini_gop(planned)?;
        }
        let wave = gop::next_wave(left, true).len();
        mini_gop.launched = left.len() - wave;
        mini_gop.position += wave;
        Ok(true)
    }

    fn launch_mini_gop(&mut self, planned: PlannedWave) -> Result<()> {
        let flight = &mut self.row.flight;
        let mut coder = self.coder.as_intra().ok_or_else(missing)?.fork()?;
        coder.window = planned.window.clone();
        coder.cancel = flight.cancel.clone();
        if let Some(past) = flight.past.take() {
            coder.past = past;
        }
        let mut past = coder.past.clone();
        planned
            .frames
            .iter()
            .for_each(|frame| past.plan(&coder.sequence.general, &frame.plan));
        flight.past = Some(past);
        flight.steps.extend(&planned.steps);
        let mut line = flight.shared.line();
        line.push(&Arc::new(Flown { planned, coder }));
        flight.shared.idle.store(false, Ordering::Release);
        drop(line);
        let pool = flight.pool.as_ref();
        pool.ok_or_else(missing)?.wake_background();
        Ok(())
    }

    /// Waits for the next frame of the line in coding order, and commits it.
    pub(super) fn land(&mut self) -> Result<()> {
        let flight = &mut self.row.flight;
        let step = flight.steps.pop_front().ok_or_else(missing)?;
        match step {
            GopStep::Code(plan) => {
                let mut line = flight.shared.line();
                let (mut coded, stats) = loop {
                    if let Some(coded) = line.commit()? {
                        break *coded;
                    }
                    line = flight.shared.wait(line);
                };
                let released = line.release();
                drop(line);
                drop(released);
                self.coder.commit(&mut coded)?;
                self.record(&plan, &stats);
                self.output_frame(&step, stats, coded.temporal_unit)?;
            }
            GopStep::ShowExisting {
                slot,
                display_index,
                order_hint,
                leading,
                opens_temporal_unit,
            } => {
                let flags = ShowExistingFlags {
                    leading,
                    opens_temporal_unit,
                };
                self.emit_show_existing(slot, order_hint, flags, display_index)?;
            }
        }
        if self.row.flight.is_empty() {
            self.row.flight.past = None;
        }
        Ok(())
    }
}
