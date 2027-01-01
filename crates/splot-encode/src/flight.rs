// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The line of the frames that the encoder planned and did not output.
//!
//! The free threads of the pool code the frames of a [`Line`], each one as soon as the
//! frames that it references are coded. The [`WarpGate`] of a frame can depend on more
//! frames: a thread that finds no other work codes it with the gate after the known ones,
//! and again when this gate decides otherwise. Without a pool the encoder codes the frames
//! itself.
//!
//! With [`independent`] frames no result of a frame changes a plan. So the encoder puts
//! each mini-GOP on the line when it is planned, reads and plans the next ones, and waits
//! for a frame only when its packet is due, which is when [`Encoder::packet_delay`] ends.
//! The plan of other frames needs the results of the waves before theirs, see
//! [`gop::next_wave`]: the encoder plans such a wave when these are committed.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use splot_core::headers::frame::FrameSize;
use splot_core::types::EmbeddedLayerId;
use splot_parallel::{AbortOnUnwind, Background, WorkerPool};

use super::{
    CodedFrame, Encoder, MiniGop, State, frame_stats, frames_later_in_unit, plan_info,
    prepend_bytes, recode_qindex,
};
use crate::cancel::CancelToken;
use crate::coded_state::{PastFrames, SlotFrame};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::frame::SourceFrame;
use crate::gop::{self, GopFrame, GopStep, ShowExistingFlags};
use crate::grain::GrainInput;
use crate::intra_frame::IntraFrameCoder;
use crate::preset::PresetParams;
use crate::progress::Progress;
use crate::rate_control::{FrameType, RateRequest};
use crate::resize::WaveResized;
use crate::stats::FrameStats;
use crate::trace::{Capture, CommittedFrame, FrameAttempt, FrameOutcome, FrameTrace};
use crate::warp::{WARP_LAYERS, WarpGate, WarpUse};

/// Whether a frame of `config` needs only its plan, its source, its references
/// and the [`WarpGate`]: no coded size and no frame before the last key frame.
pub(super) fn independent(config: &Config, params: &PresetParams, rc: &RateRequest) -> bool {
    rc.is_unconstrained_quality()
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
    rc: &RateRequest,
) -> Result<usize> {
    if params.mini_gop_size < 2
        || !independent(config, params, rc)
        || super::overlaps(config, params, rc)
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

/// A coded frame and its statistics.
type Coded = Box<(CodedFrame, FrameStats)>;

struct PlannedFrame {
    plan: GopFrame,
    qp: u16,
    source: Arc<SourceFrame>,
    filtered: Option<SourceFrame>,
}

impl PlannedFrame {
    /// The samples to code.
    fn input(&self) -> &SourceFrame {
        self.filtered.as_ref().unwrap_or(&self.source)
    }

    /// Codes the frame at `qp` with `coder`.
    fn code(&self, coder: &IntraFrameCoder, qp: u16) -> Result<Coded> {
        let coded = coder.code_planned(self.input(), &self.plan, qp)?;
        let backend = Some(coder.state.references.backend);
        let stats_qp = if coder.sequence.inter.enable_tip_explicit_qp {
            coded
                .tip_output
                .as_deref()
                .and_then(|c| c.quantization_params.as_ref())
                .map_or(qp, |q| q.base_q_idx as u16)
        } else {
            qp
        };
        let stats = frame_stats(backend, &self.source, &self.plan, stats_qp, &coded)?;
        Ok(Box::new((coded, stats)))
    }
}

/// A step on the line.
struct LineStep {
    step: GopStep,
    /// The hidden and the shown frames after the step in its unit; `None` for a step that the
    /// encoder planned ahead, whose size has no limit and which no decision trace reads.
    later: Option<(u64, u64)>,
    /// The bridge frames in front of the frame.
    bridges: Vec<u8>,
}

/// A planned mini-GOP, and a coder in the state before it, which lacks the
/// frames that were on the line then.
struct Flown {
    frames: Vec<PlannedFrame>,
    coder: IntraFrameCoder,
}

/// A frame of a [`Flown`] mini-GOP: its index there.
#[derive(Clone)]
struct Planned {
    mini_gop: Arc<Flown>,
    index: usize,
}

impl Planned {
    fn get(&self) -> &PlannedFrame {
        &self.mini_gop.frames[self.index]
    }

    fn plan(&self) -> &GopFrame {
        &self.get().plan
    }

    /// Codes the frame as `start` says.
    fn code(&self, start: &Start) -> Result<Coded> {
        let frame = self.get();
        let mut coder = self.mini_gop.coder.fork()?;
        if !start.before.is_empty() {
            coder.state = coder.state.after(start.before.iter().map(Arc::as_ref))?;
        }
        coder.state.warp_gate = start.gate.clone();
        coder.cancel = start.run.cancel.clone();
        coder.progress = start.run.progress.clone();
        let mut coded = frame.code(&coder, frame.qp)?;
        if coded.0.reference.is_some() {
            coded.0.settled = Some(Arc::new(coder.state.settle(&mut coded.0)?));
        }
        Ok(coded)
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
    /// What the frames that reference this one read of it; `None` for a failed frame and for one
    /// that refreshes no slot by itself.
    settled: Option<Arc<SlotFrame>>,
    /// `None` when the encoder took it.
    coded: Option<Result<Coded>>,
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
            #[cfg(test)]
            if mini_gop.coder.fake.is_some() {
                before.clear();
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
            frame: entry.frame.clone(), // splot-copy-ok: a handle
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
    fn finish(&mut self, start: Start, coded: Result<Coded>) {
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
            coded: Some(coded),
        });
        self.outcomes += 1;
        self.settle();
    }

    /// Takes the first frame that is not committed; `None` until it is final. A
    /// failed one ends the line.
    fn commit(&mut self) -> Result<Option<(Planned, Coded)>> {
        let next = self.entries.get_mut(self.committed - self.first);
        let entry = next.ok_or_else(missing)?;
        if !entry.is_final {
            return Ok(None);
        }
        let outcome = entry.outcomes.first_mut();
        let coded = outcome.and_then(|outcome| outcome.coded.take());
        let coded = coded.ok_or_else(missing)?;
        let frame = entry.frame.clone(); // splot-copy-ok: a handle
        if coded.is_err() {
            self.entries.clear();
        }
        self.committed += 1;
        Ok(Some((frame, coded?)))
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

/// The frames of an [`Encoder`] that are planned and not output.
pub(super) struct Flight {
    /// Whether the encoder plans frames before the ones on the line are committed; see
    /// [`independent`].
    ahead: bool,
    /// The frames after a frame in input order when its packet is due.
    delay: usize,
    pub(super) shared: Arc<Shared>,
    /// The steps on the line that are not output.
    steps: VecDeque<LineStep>,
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
        (shared, ahead, delay): (Arc<Shared>, bool, usize),
        cancel: &CancelToken,
        pool: Option<WorkerPool>,
    ) -> Self {
        Self {
            ahead,
            delay,
            shared,
            steps: VecDeque::new(),
            past: None,
            cancel: cancel.child(),
            pool,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    fn outputs(&self) -> impl Iterator<Item = u64> {
        self.steps.iter().filter_map(|step| step.step.output())
    }

    /// Whether the line has no room for the next planned mini-GOPs.
    pub(super) fn is_full(&self) -> bool {
        self.outputs().count() > self.delay
    }

    pub(super) const fn delay(&self) -> u64 {
        self.delay as u64
    }

    /// Whether a packet is due when the encoder has the frames before `received`.
    pub(super) fn is_due(&self, received: u64) -> bool {
        let first = self.outputs().min();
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
    /// past its next wave. When the plan needs earlier results, or a decision trace the order
    /// of the waves, only that wave goes on the line, and codes now.
    pub(super) fn launch(&mut self, mini_gop: &mut MiniGop) -> Result<()> {
        let ahead = self.row.flight.ahead && self.trace.is_none();
        if !ahead {
            self.land_all()?;
            mini_gop.position += core::mem::take(&mut mini_gop.launched);
        }
        let left = mini_gop.steps_left();
        let wave = if ahead && !self.row.overlap {
            left.len()
        } else {
            gop::next_wave(left, self.row.overlap).len()
        };
        if ahead {
            let start = self.row.flight.shared.line().end();
            for steps in left[mini_gop.launched..].chunk_by(|_, next| !next.is_base()) {
                let frames = self.plan_frames(mini_gop, steps)?;
                let steps = steps.iter().map(|&step| LineStep {
                    step,
                    later: None,
                    bridges: Vec::new(),
                });
                self.launch_frames(steps.collect(), frames, start)?;
            }
            mini_gop.launched = left.len() - wave;
        } else {
            self.code_wave(left, wave, mini_gop)?;
        }
        mini_gop.position += wave;
        Ok(())
    }

    /// Codes the first `wave` steps of `left`, the steps left of `mini_gop`, after the
    /// committed frames. A bridge frame changes the references of the frame after it, so with
    /// them each frame waits for the one before.
    fn code_wave(&mut self, left: &[GopStep], wave: usize, mini_gop: &MiniGop) -> Result<()> {
        let mut frames = self.plan_frames(mini_gop, &left[..wave])?.into_iter();
        self.cancel.check()?;
        if let Some(first) = frames.as_slice().first() {
            self.coder.start_wave(&first.plan)?;
        }
        let part = if self.config.bridge_frames {
            1
        } else {
            wave.max(1)
        };
        for at in (0..wave).step_by(part) {
            let mut steps = Vec::new();
            for at in at..at + part {
                let (mut later, crosses) = frames_later_in_unit(&left[at..]);
                if crosses {
                    let ended = self.state == State::Flushed;
                    let queued = self.pending.len();
                    later.0 += self.planner.next_hidden_before_flush(queued, ended);
                }
                steps.push(LineStep {
                    step: left[at],
                    later: Some(later),
                    bridges: Vec::new(),
                });
            }
            let codes = |step: &&LineStep| matches!(step.step, GopStep::Code(_));
            let count = steps.iter().filter(codes).count();
            let mut frames: Vec<_> = frames.by_ref().take(count).collect();
            if self.config.bridge_frames
                && let (Some(frame), Some(step)) = (frames.first_mut(), steps.first_mut())
            {
                let size = frame.input().plane_sizes()[0];
                let protected = crate::bridge::protected_sef_slots(
                    frame.plan.refresh_frame_flags,
                    &left[at + 1..],
                    self.planner.pending_sef_slot(),
                );
                let size = FrameSize::new(size.width() as u32, size.height() as u32);
                step.bridges = self.coder.emit_bridges(&mut frame.plan, size, protected)?;
            }
            let start = self.row.flight.shared.line().end();
            self.launch_frames(steps, frames, start)?;
            self.land_all()?;
        }
        self.progress.set_frames(self.frames_coded);
        Ok(())
    }

    /// Plans the frames of `steps`, which are of `mini_gop`.
    fn plan_frames(&mut self, mini_gop: &MiniGop, steps: &[GopStep]) -> Result<Vec<PlannedFrame>> {
        let mut planned = Vec::new();
        for step in steps {
            if let GopStep::Code(plan) = *step {
                planned.push((plan, self.frame_qp(&plan)?));
            }
        }
        let mut filtered = self.temporal_filter(&planned, &mini_gop.frames, mini_gop.first);
        let last = self.last_coded.as_ref();
        let last = last.map(|last| (last, self.last_coded_original.as_ref()));
        let resized = if self.config.resize_schedule.is_empty() {
            WaveResized::default()
        } else {
            let input = |display_index| mini_gop.input(display_index, last);
            WaveResized::build(
                self.lookahead.backend,
                &self.config,
                steps,
                &planned,
                &mut filtered,
                |display_index| Ok(input(display_index)?.0),
                |display_index| input(display_index).ok()?.1,
            )?
        };
        let source = |display_index| match resized.raw(display_index) {
            Some(frame) => Ok((frame, resized.original(display_index))),
            None => mini_gop.input(display_index, last),
        };
        if self.config.film_grain_enabled() {
            for step in steps {
                let (frame, original) = source(step.display_index())?;
                self.coder
                    .plan_grain(step, GrainInput::new(frame, original))?;
            }
        }
        planned
            .into_iter()
            .zip(filtered)
            .map(|((plan, qp), filtered)| {
                Ok(PlannedFrame {
                    plan,
                    qp,
                    source: Arc::clone(source(plan.display_index)?.0),
                    filtered,
                })
            })
            .collect()
    }

    /// Puts `steps`, whose coded ones are `frames`, on the line, with those from the coding
    /// position `start` on in one plan.
    fn launch_frames(
        &mut self,
        steps: Vec<LineStep>,
        frames: Vec<PlannedFrame>,
        start: usize,
    ) -> Result<()> {
        let flight = &mut self.row.flight;
        let trace = self.trace.as_ref().and_then(Capture::spec);
        self.coder.set_decision_trace(trace);
        let mut coder = self.coder.fork()?;
        coder.cancel = flight.cancel.clone();
        if let Some(past) = flight.past.take() {
            coder.past = past;
        }
        let mut past = coder.past.clone();
        let unconstrained = self.rc_request.is_unconstrained_quality();
        let frame_bps = self
            .rc_request
            .goal
            .bitrate_kbps()
            .map(|k| u64::from(k) * 1000);
        for frame in &frames {
            past.plan(&frame.plan);
            if !unconstrained {
                let reserve = frame_bps.map_or(0, |bps| {
                    i128::from(crate::rate_control::allocator::clock_interval(
                        frame
                            .plan
                            .display_index
                            .saturating_sub(self.seq_display_base),
                        bps,
                        self.rc_request.frame_rate,
                    ))
                });
                self.ledger
                    .admit(frame.plan.frame_index, reserve, 0, false)
                    .map_err(|_| Error::Unsupported {
                        what: "duplicate rate-control frame reservation",
                    })?;
            }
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

    /// Waits for all frames of the line, and commits them.
    fn land_all(&mut self) -> Result<()> {
        while !self.row.flight.is_empty() {
            self.land()?;
        }
        Ok(())
    }

    /// Waits for the next frame of the line in coding order, and commits it.
    pub(super) fn land(&mut self) -> Result<()> {
        self.cancel.check()?;
        let flight = &mut self.row.flight;
        let next = flight.steps.pop_front().ok_or_else(missing)?;
        match next.step {
            GopStep::Code(plan) => {
                let mut line = flight.shared.line();
                let (frame, coded) = loop {
                    if let Some(coded) = line.commit()? {
                        break coded;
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
                let room = next.later.and_then(|later| self.frame_room(&plan, later));
                let (mut coded, stats) = *self.fit_room(&frame, coded, room, &next.bridges)?;
                drop(frame);
                let outcome = FrameOutcome::Committed(CommittedFrame {
                    frame_type: coded.frame_type,
                    packet: self.packets,
                    offset: self.tu_data.len(),
                    tip_output: coded.tip_output.is_some(),
                });
                let is_tip_output = coded.tip_output.is_some();
                self.coder.commit(&mut coded)?;
                if plan.mlayer == EmbeddedLayerId::BASE {
                    self.last_qindex = Some(stats.qp);
                }
                self.record(&plan, &stats, is_tip_output)?;
                if next.later.is_some() {
                    self.trace_frame(&plan, &stats, (room, outcome), coded.trace.take());
                }
                self.output_frame(&next.step, stats, coded.temporal_unit)?;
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

    /// Tells the decision trace that `plan` is coded with `stats`.
    fn trace_frame(
        &mut self,
        plan: &GopFrame,
        stats: &FrameStats,
        (room, outcome): (Option<u64>, FrameOutcome),
        trace: Option<FrameTrace>,
    ) {
        let Some(capture) = &mut self.trace else {
            return;
        };
        let attempt = |plan| FrameAttempt {
            plan,
            pts: stats.pts,
            attempt: 0,
            qindex: u32::from(stats.qp),
            bits: stats.bits,
            buffer_room_bits: room,
            outcome,
        };
        capture.frame(plan_info(&self.window, plan).map(attempt), trace);
    }

    /// `coded`, the coding of `frame`, with the `bridges` in front of it. While it takes more
    /// than `room` bits below `MaxQ`, the frame coded again at a coarser qindex. With a
    /// decoder buffer a retry should also use half of `room`, as a full buffer loses the
    /// rest. A new coding reruns the frame coder only (mode decision, loop filters and entropy coding)
    /// with the lookahead motion, TPL and filtered source of the first.
    fn fit_room(
        &mut self,
        frame: &Planned,
        mut coded: Coded,
        room: Option<u64>,
        bridges: &[u8],
    ) -> Result<Coded> {
        let mut tries = Vec::new();
        let mut requested_qp = frame.get().qp;
        loop {
            let planned = frame.get();
            let (result, stats) = &mut *coded;
            prepend_bytes(bridges, &mut result.temporal_unit);
            stats.bits = result.temporal_unit.len() as u64 * 8;
            #[cfg(test)]
            if let Some(tap) = &mut self.tap {
                let coder = &frame.mini_gop.coder;
                tap(coder, planned.input(), &planned.plan, stats.qp, result);
            }
            tries.push((requested_qp, stats.bits));
            let depth = self.config.bit_depth;
            let has_buffer = self.reservoir.is_some();
            let sizes = |room| if has_buffer { room / 2 } else { 0 }..=room;
            let Some(qp) = room.and_then(|room| recode_qindex(&tries, sizes(room), depth)) else {
                break;
            };
            #[cfg(test)]
            self.clock.record_retry();
            if !self.rc_request.is_unconstrained_quality() {
                self.ledger
                    .attempt(
                        planned.plan.frame_index,
                        stats.bits as i128,
                        false,
                        false,
                        0,
                    )
                    .map_err(|_| Error::Unsupported {
                        what: "inconsistent rate-control retry accounting",
                    })?;
            }
            self.trace_frame(&planned.plan, stats, (room, FrameOutcome::Recoded), None);
            self.progress.rewind_frame(self.frames_coded);
            let urgent = planned.plan.refresh_frame_flags != 0;
            requested_qp = qp;
            let code = || WorkerPool::urgent(urgent, || planned.code(&self.coder, qp));
            coded = match self.coder.pool() {
                Some(pool) => pool.install(code),
                None => code(),
            }?;
        }
        if let Some(reservoir) = &mut self.reservoir {
            reservoir
                .add(coded.1.bits, false)
                .map_err(|_| Error::Unsupported {
                    what: "reservoir rejected coded frame",
                })?;
        }
        Ok(coded)
    }
}
