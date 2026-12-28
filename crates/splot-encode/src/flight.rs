// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frames that code while the encoder reads and plans the next ones.
//!
//! With [`independent`] frames no result of a frame changes a plan. So the
//! encoder puts each mini-GOP on a [`Line`] when it is planned, and the free
//! threads of the pool code its frames, each one as soon as the frames that it
//! references are coded. The [`WarpGate`] of a frame can depend on more frames:
//! a thread that finds no other work codes it with the gate after the known ones,
//! and again when this gate decides otherwise. Without a pool the
//! encoder codes the frames itself. It waits for a frame only when its packet is
//! due, which is when [`Encoder::packet_delay`] ends.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use splot_parallel::{AbortOnUnwind, Background, WorkerPool};

use super::{CodedFrame, Encoder, FrameCoder, MiniGop, frame_stats};
use crate::cancel::CancelToken;
use crate::coded_state::{PastFrames, SlotFrame};
use crate::config::{Config, RateControlMode};
use crate::error::{Error, Result};
use crate::frame::SourceFrame;
use crate::gop::{self, GopFrame, GopStep, ShowExistingFlags};
use crate::intra_frame::IntraFrameCoder;
use crate::preset::PresetParams;
use crate::progress::Progress;
use crate::rate_control::FrameType;
use crate::resize::WaveResized;
use crate::stats::FrameStats;
use crate::warp::{WARP_LAYERS, WarpGate, WarpUse};

/// Whether a frame of `config` needs only its plan, its source, its references
/// and the [`WarpGate`]: no coded size and no frame before the last key frame.
pub(super) fn independent(
    config: &Config,
    params: &PresetParams,
    custom_rate_control: bool,
) -> bool {
    !custom_rate_control
        && matches!(
            config.rate_control,
            RateControlMode::ConstantQp { .. } | RateControlMode::Crf { .. }
        )
        && config.embedded_layers <= 1
        && config.resize_schedule.is_empty()
        && !config.bru
        && !config.bridge_frames
        && params.max_tlayer_id == 0
        && params.open_loop_key == 0
        && params.switch_frames == 0
}

/// The bytes of the input frames that [`held_frames`] lets wait.
const HELD_BYTES: usize = 1 << 30;

/// The frames that wait on the line beside the lookahead, so that the threads
/// find key frames, which need no other frame: those of four sections, each from
/// one key frame to the next, for each thread after the first, or of as many as fit in
/// [`HELD_BYTES`]. Where the plans of two mini-GOPs overlap, the lookahead has
/// enough frames.
pub(super) fn held_frames(
    config: &Config,
    params: &PresetParams,
    custom_rate_control: bool,
) -> Result<usize> {
    if params.mini_gop_size < 2
        || !independent(config, params, custom_rate_control)
        || super::overlaps(config, params, custom_rate_control)
    {
        return Ok(0);
    }
    let samples: usize = config
        .with_plane_sizes(|sizes| sizes.iter().map(|size| size.width() * size.height()).sum())?;
    let keyint = config.keyint.get() as usize;
    let section = samples
        .saturating_mul(usize::from(config.bit_depth.bits().div_ceil(8)))
        .saturating_mul(keyint);
    let sections = (HELD_BYTES / section.max(1)).min(4 * (config.threads.resolve().get() - 1));
    Ok(if sections > 1 { sections * keyint } else { 0 })
}

const fn missing() -> Error {
    Error::Unsupported {
        what: "a mini-GOP without its planned frames",
    }
}

struct PlannedFrame {
    plan: GopFrame,
    qp: u16,
    source: Arc<SourceFrame>,
    filtered: Option<SourceFrame>,
}

/// A planned mini-GOP, and a coder in the state before it, which lacks the
/// frames that were on the line then.
struct Flown {
    frames: Vec<PlannedFrame>,
    coder: IntraFrameCoder,
}

/// A frame of a [`Flown`] mini-GOP: its index there.
struct Planned {
    mini_gop: Arc<Flown>,
    index: usize,
}

impl Planned {
    fn plan(&self) -> &GopFrame {
        &self.mini_gop.frames[self.index].plan
    }

    /// Codes the frame as `start` says.
    fn code(&self, start: &Start) -> Result<(CodedFrame, FrameStats)> {
        let frame = &self.mini_gop.frames[self.index];
        let mut coder = self.mini_gop.coder.fork()?;
        if !start.before.is_empty() {
            coder.state = coder.state.after(start.before.iter().map(Arc::as_ref))?;
        }
        coder.state.warp_gate = start.gate.clone();
        coder.cancel = start.run.cancel.clone();
        coder.progress = start.run.progress.clone();
        let source = frame.filtered.as_ref().unwrap_or(&frame.source);
        let mut coded = coder.code_planned(&coder.state, source, &frame.plan, frame.qp)?;
        let stats = frame_stats(
            Some(coder.state.references.backend),
            &frame.source,
            &frame.plan,
            frame.qp,
            &coded,
        )?;
        if coded.reference.is_some() {
            coded.settled = Some(Arc::new(coder.state.settle(&mut coded)?));
        }
        let (columns, rows, _) = coder.superblock_grid(&frame.plan, source);
        coder.progress.end_frame(columns * rows);
        Ok((coded, stats))
    }
}

/// What the result of a frame depends on beside its plan and its source.
#[derive(Clone, Eq, PartialEq)]
struct Inputs {
    /// Whether the warp gate lets the frame warp.
    warps: bool,
    /// The [`Outcome::id`] of each frame that it reads.
    before: Vec<u64>,
}

/// The coding of a frame with some [`Inputs`].
#[derive(Clone)]
struct Run {
    inputs: Inputs,
    cancel: CancelToken,
    progress: Progress,
}

/// The result of a frame for some [`Inputs`].
struct Outcome {
    inputs: Inputs,
    id: u64,
    /// What the frames that reference this one read of it.
    settled: Option<Arc<SlotFrame>>,
    /// `None` when the encoder took it.
    coded: Option<Result<Box<(CodedFrame, FrameStats)>>>,
}

/// A frame on the line.
struct Entry {
    frame: Planned,
    /// The coding positions of the frames on the line that its state needs: those
    /// that it references, and the last key frame, which empties all slots.
    before: Vec<usize>,
    /// The coding position of the first frame that is not coded before this one
    /// when the frames of a mini-GOP code in waves, see [`gop::next_wave`].
    wave: usize,
    /// The warp gate after the frames before `wave`, for the layer of this frame.
    gate: WarpGate,
    /// Whether `gate` is of the final results of these frames, not of those so far.
    exact: bool,
    /// `None` while a frame that this one reads has no result.
    inputs: Option<Inputs>,
    /// The runs whose results the frame can still use.
    running: Vec<Run>,
    outcomes: Vec<Outcome>,
    /// Whether a thread coded the frame, also when no outcome is left.
    was_coded: bool,
    /// The index of the outcome for `inputs`.
    found: Option<usize>,
    /// Whether `inputs` are of final results, and the outcome is there.
    is_final: bool,
    /// What this frame adds to the warp gate.
    warp: Option<WarpUse>,
    /// Whether `warp` is final.
    counted: bool,
}

impl Entry {
    fn outcome(&self) -> Option<&Outcome> {
        self.outcomes.get(self.found?)
    }

    fn has_failed(&self) -> bool {
        self.outcome()
            .is_some_and(|outcome| matches!(outcome.coded, Some(Err(_))))
    }

    /// Whether a thread can start the frame.
    fn is_ready(&self) -> bool {
        let inputs = self.inputs.as_ref().filter(|_| self.found.is_none());
        inputs.is_some_and(|inputs| self.running.iter().all(|run| run.inputs != *inputs))
    }
}

/// A frame to code: its coding position, its warp gate and the frames that it
/// reads.
struct Start {
    position: usize,
    frame: Planned,
    run: Run,
    gate: WarpGate,
    before: Vec<Arc<SlotFrame>>,
}

/// The planned frames that are not committed, in coding order, after committed
/// ones that they reference.
#[derive(Default)]
struct Line {
    entries: VecDeque<Entry>,
    /// The coding position of the first of `entries`.
    first: usize,
    /// The warp gate after the frames before `first`.
    gate: WarpGate,
    /// The coding position of the first frame that is not committed.
    committed: usize,
    /// The number of threads that code a frame.
    running: usize,
    /// The number of outcomes so far.
    outcomes: u64,
}

impl Line {
    /// The coding position of the next frame that [`Self::push`] adds.
    fn end(&self) -> usize {
        self.first + self.entries.len()
    }

    /// Adds the frames of `mini_gop`, whose coder has the state after the
    /// committed frames, to those from the position `start` on, which the encoder
    /// planned with them.
    fn push(&mut self, mini_gop: &Arc<Flown>, start: usize) {
        if self.entries.is_empty() {
            self.gate = mini_gop.coder.state.warp_gate.clone();
        }
        for index in 0..mini_gop.frames.len() {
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
            let planned = self.entries.range(start - self.first..);
            let refreshes = |entry: &Entry| entry.frame.plan().refresh_frame_flags != 0;
            let wave = planned.clone().rposition(refreshes);
            let is_intra = frame.plan().is_intra();
            self.entries.push_back(Entry {
                frame,
                before,
                wave: wave.map_or(start, |last| start + last + 1),
                gate: WarpGate::default(),
                exact: false,
                inputs: None,
                running: Vec::new(),
                outcomes: Vec::new(),
                was_coded: false,
                found: None,
                is_final: false,
                warp: None,
                counted: is_intra,
            });
        }
        self.settle();
    }

    /// Finds the inputs of the frames from the results so far, and the results that
    /// are now final.
    fn settle(&mut self) {
        let mut gate = (self.gate.clone(), [true; WARP_LAYERS]);
        let mut before_wave = gate.clone();
        for index in 0..self.entries.len() {
            if self.entries[index].wave == self.first + index {
                before_wave.clone_from(&gate);
            }
            if !self.entries[index].is_final {
                self.settle_frame(index, &before_wave);
            }
            let entry = &self.entries[index];
            entry.warp.into_iter().for_each(|used| gate.0.record(used));
            gate.1[WarpGate::index(entry.frame.plan().layer)] &= entry.counted;
        }
    }

    /// [`Self::settle`] for the frame `index`, with the gate before its wave and the
    /// layers of it that are final. A frame that its exact gate does not let warp
    /// counts at once, unless it can become a TIP output, which does not count.
    fn settle_frame(&mut self, index: usize, (gate, exact): &(WarpGate, [bool; WARP_LAYERS])) {
        let entry = &self.entries[index];
        let plan = *entry.frame.plan();
        let before = |position: &usize| &self.entries[position - self.first];
        let read = entry.before.iter().map(|at| {
            let outcome = before(at).outcome()?;
            outcome.settled.as_ref().map(|_| outcome.id)
        });
        let read: Option<Vec<_>> = read.collect();
        let after_final = entry.before.iter().all(|at| before(at).is_final);
        let entry = &mut self.entries[index];
        if !entry.exact {
            let is_gated = entry.frame.mini_gop.coder.gates_warp() && !plan.is_intra();
            entry.exact = !is_gated || exact[WarpGate::index(plan.layer)];
            entry.gate.clone_from(gate);
        }
        let warps = entry.gate.allows(plan.layer);
        entry.inputs = read.map(|before| Inputs { warps, before });
        if entry.exact {
            let same = |inputs: &Inputs| Some(inputs) == entry.inputs.as_ref();
            let usable = |inputs: &Inputs| inputs.warps == warps && (!after_final || same(inputs));
            entry.outcomes.retain(|outcome| usable(&outcome.inputs));
            for run in entry.running.extract_if(.., |run| !usable(&run.inputs)) {
                run.cancel.cancel();
            }
        }
        let same = |outcome: &Outcome| Some(&outcome.inputs) == entry.inputs.as_ref();
        entry.found = entry.outcomes.iter().position(same);
        let coded = entry.outcome().and_then(|outcome| outcome.coded.as_ref());
        if let Some(Ok(coded)) = coded {
            entry.warp = coded.0.warp;
        }
        entry.is_final = entry.exact && after_final && entry.found.is_some();
        entry.counted |= entry.is_final;
        if entry.exact && !entry.counted && !warps && plan.refresh_frame_flags != 0 {
            entry.counted = true;
            entry.warp = Some(WarpUse {
                layer: plan.layer,
                ..WarpUse::default()
            });
        }
    }

    /// Takes the next frame to code of those before the coding position `end`: of
    /// those that can start the first one with final inputs, then of those without
    /// a result, and first of those that others can reference.
    fn next(&mut self, end: usize) -> Option<Start> {
        let before = |position: &usize| &self.entries[position - self.first];
        let rank = |entry: &Entry| {
            let after_final = entry.before.iter().all(|at| before(at).is_final);
            let guess = !(entry.exact && after_final);
            let again = guess && (entry.was_coded || !entry.running.is_empty());
            (guess, again, entry.frame.plan().refresh_frame_flags == 0)
        };
        let entries = self.entries.iter().take(end.saturating_sub(self.first));
        let (next, entry) = entries
            .take_while(|entry| !entry.has_failed())
            .enumerate()
            .filter(|(_, entry)| entry.is_ready())
            .min_by_key(|(_, entry)| rank(entry))?;
        let settled = |at| before(at).outcome()?.settled.clone();
        let coder = &entry.frame.mini_gop.coder;
        let start = Start {
            position: self.first + next,
            frame: Planned {
                mini_gop: Arc::clone(&entry.frame.mini_gop),
                index: entry.frame.index,
            },
            run: Run {
                inputs: entry.inputs.clone()?,
                cancel: coder.cancel.child(),
                progress: coder.progress.part(),
            },
            gate: entry.gate.clone(),
            before: entry.before.iter().filter_map(settled).collect(),
        };
        self.entries[next].running.push(start.run.clone());
        Some(start)
    }

    /// Adds the result of `start`, unless the frame cannot use it. Only the first
    /// result of a frame counts as progress.
    fn finish(&mut self, start: Start, coded: Result<(CodedFrame, FrameStats)>) {
        let Run {
            inputs, progress, ..
        } = start.run;
        let index = start.position.checked_sub(self.first);
        let entry = index.and_then(|index| self.entries.get_mut(index));
        let run = entry.and_then(|entry| {
            let run = entry.running.iter().position(|run| run.inputs == inputs)?;
            entry.running.swap_remove(run);
            Some(entry)
        });
        let Some(entry) = run else {
            progress.take_back();
            return;
        };
        if core::mem::replace(&mut entry.was_coded, true) {
            progress.take_back();
        }
        let settled = coded.as_ref().ok();
        entry.outcomes.push(Outcome {
            inputs,
            id: self.outcomes,
            settled: settled.and_then(|coded| coded.0.settled.clone()),
            coded: Some(coded.map(Box::new)),
        });
        self.outcomes += 1;
        self.settle();
    }

    /// Takes the first frame that is not committed; `None` until it is final. A
    /// failed one ends the line.
    fn commit(&mut self) -> Result<Option<Box<(CodedFrame, FrameStats)>>> {
        let next = self.entries.get_mut(self.committed - self.first);
        let entry = next.ok_or_else(missing)?;
        if !entry.is_final {
            return Ok(None);
        }
        let outcome = entry.outcomes.first_mut();
        let coded = outcome.and_then(|outcome| outcome.coded.take());
        let coded = coded.ok_or_else(missing)?;
        if coded.is_err() {
            self.entries.clear();
        }
        self.committed += 1;
        coded.map(Some)
    }

    /// Removes the committed frames before the first one that a frame can read.
    fn release(&mut self) -> Vec<Entry> {
        let read = self.entries.iter().filter(|entry| !entry.is_final);
        let read = read.filter_map(|entry| entry.before.first()).min();
        let first = read.map_or(self.committed, |&read| read.min(self.committed));
        let count = first - core::mem::replace(&mut self.first, first);
        let released: Vec<_> = self.entries.drain(..count).collect();
        for used in released.iter().filter_map(|entry| entry.warp) {
            self.gate.record(used);
        }
        released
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
        Arc::new(move || {
            let _abort = AbortOnUnwind;
            !shared.idle.load(Ordering::Acquire) && shared.code_frame(usize::MAX)
        })
    }

    /// Codes the next frame before the coding position `end`; `false` when none can
    /// start.
    fn code_frame(&self, end: usize) -> bool {
        let mut line = self.line();
        let Some(start) = line.next(end) else {
            self.idle.store(true, Ordering::Release);
            return false;
        };
        line.running += 1;
        drop(line);
        let frame = &start.frame;
        if let Some(pool) = frame.mini_gop.coder.pool() {
            pool.wake_background();
        }
        let urgent = frame.plan().refresh_frame_flags != 0;
        let coded = WorkerPool::urgent(urgent, || frame.code(&start));
        let mut line = self.line();
        line.finish(start, coded);
        line.running -= 1;
        self.idle.store(false, Ordering::Release);
        self.changed.notify_all();
        drop(line);
        true
    }

    /// Waits until no thread of the pool codes a frame.
    fn join(&self, mut line: MutexGuard<'_, Line>) {
        while line.running > 0 {
            line = self.wait(line);
        }
    }
}

/// The frames of an [`Encoder`] that code in the background.
pub(super) struct Flight {
    /// Whether the frames code on the line; see [`independent`].
    on: bool,
    /// The frames after a frame in input order when its packet is due.
    delay: usize,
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
    pub(super) fn new(
        (shared, delay): (Option<Arc<Shared>>, usize),
        cancel: &CancelToken,
        pool: Option<WorkerPool>,
    ) -> Self {
        Self {
            on: shared.is_some(),
            delay,
            shared: shared.unwrap_or_default(),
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
        self.steps.iter().filter_map(GopStep::output).count() > self.delay
    }

    pub(super) const fn delay(&self) -> u64 {
        self.delay as u64
    }

    /// Whether a packet is due when the encoder has the frames before `received`.
    pub(super) fn is_due(&self, received: u64) -> bool {
        let first = self.steps.iter().filter_map(GopStep::output).min();
        first.is_some_and(|first| first + self.delay() <= received)
    }
}

/// Stops the threads that code a frame, which is then of no line.
impl Drop for Flight {
    fn drop(&mut self) {
        self.cancel.cancel();
        let mut line = self.shared.line();
        let entries = core::mem::take(&mut line.entries);
        if self.pool.is_some() {
            self.shared.join(line);
        } else {
            drop(line);
        }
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
        let start = self.row.flight.shared.line().end();
        for steps in left[launched..].chunk_by(|_, next| !next.is_base()) {
            let frames = self.plan_frames(mini_gop, steps)?;
            self.launch_mini_gop(steps, frames, start)?;
        }
        let wave = if self.row.overlap {
            gop::next_wave(left, true).len()
        } else {
            left.len()
        };
        mini_gop.launched = left.len() - wave;
        mini_gop.position += wave;
        Ok(true)
    }

    /// Plans the frames of `steps`, which are of `mini_gop`.
    fn plan_frames(&mut self, mini_gop: &MiniGop, steps: &[GopStep]) -> Result<Vec<PlannedFrame>> {
        let mut planned = Vec::new();
        for step in steps {
            if let GopStep::Code(plan) = *step {
                planned.push((plan, self.frame_qp(&plan)?));
            }
        }
        self.plan_grain(mini_gop, steps, &WaveResized::default())?;
        let filtered = self.temporal_filter(&planned, &mini_gop.frames, mini_gop.first);
        planned
            .into_iter()
            .zip(filtered)
            .map(|((plan, qp), filtered)| {
                let index = plan.display_index.checked_sub(mini_gop.first);
                let source = index
                    .and_then(|index| mini_gop.frames.get(usize::try_from(index).ok()?))
                    .ok_or_else(missing)?;
                Ok(PlannedFrame {
                    plan,
                    qp,
                    source: Arc::clone(source),
                    filtered,
                })
            })
            .collect()
    }

    fn launch_mini_gop(
        &mut self,
        steps: &[GopStep],
        frames: Vec<PlannedFrame>,
        start: usize,
    ) -> Result<()> {
        let flight = &mut self.row.flight;
        let mut coder = self.coder.as_intra().ok_or_else(missing)?.fork()?;
        coder.cancel = flight.cancel.clone();
        if let Some(past) = flight.past.take() {
            coder.past = past;
        }
        let mut past = coder.past.clone();
        for frame in &frames {
            past.plan(&frame.plan);
        }
        flight.past = Some(past);
        flight.steps.extend(steps);
        let mut line = flight.shared.line();
        line.push(&Arc::new(Flown { frames, coder }), start);
        flight.shared.idle.store(false, Ordering::Release);
        drop(line);
        if let Some(pool) = &flight.pool {
            pool.wake_background();
        }
        Ok(())
    }

    /// Waits for the next frame of the line in coding order, and commits it.
    pub(super) fn land(&mut self) -> Result<()> {
        self.cancel.check()?;
        let flight = &mut self.row.flight;
        let step = flight.steps.pop_front().ok_or_else(missing)?;
        match step {
            GopStep::Code(plan) => {
                let mut line = flight.shared.line();
                let (mut coded, stats) = loop {
                    if let Some(coded) = line.commit()? {
                        break *coded;
                    }
                    line = if flight.pool.is_some() {
                        flight.shared.wait(line)
                    } else {
                        let end = line.committed + 1;
                        drop(line);
                        if !flight.shared.code_frame(end) {
                            return Err(missing());
                        }
                        flight.shared.line()
                    };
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
        let flight = &mut self.row.flight;
        if flight.is_empty() {
            flight.past = None;
            flight.shared.join(flight.shared.line());
        }
        Ok(())
    }
}
