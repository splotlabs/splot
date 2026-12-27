// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Key-frame sections that code at the same time ([`Config::sections`]).
//!
//! No frame reads a frame before its closed-loop key frame, so a section, from
//! one key frame to the next, codes with a frame coder of its own. The encoder
//! plans all frames in order and puts the sections on a [`Board`]. The free
//! threads of the pool code their waves while the encoder plans the next
//! sections; the packets come out in order.
//!
//! One result crosses a key frame: the [`WarpGate`] of `warp = 3`. A section
//! codes from an estimate of it. Where the exact gate decides otherwise, the
//! section codes again from that wave; every coded wave stays, because the
//! gate can lead back to it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use splot_parallel::{AbortOnUnwind, Background, WorkerPool};

use super::{Encoder, FrameCoder, MiniGop, frame_stats};
use crate::cancel::CancelToken;
use crate::coded_state::{CodedState, PastFrames};
use crate::config::{Config, RateControlMode};
use crate::error::{Error, Result};
use crate::frame::SourceFrame;
use crate::gop::{self, GopFrame, GopStep, ShowExistingFlags};
use crate::intra_frame::{IntraFrameCoder, PlannedWindow};
use crate::preset::PresetParams;
use crate::rate_control::FrameType;
use crate::stats::FrameStats;
use crate::warp::{WarpGate, WarpUse};

/// The sections of `config` that code at the same time: `1` for a stream whose
/// frames depend on frames before their key frame, or on coded sizes.
pub(super) fn limit(config: &Config, params: &PresetParams, custom_rate_control: bool) -> usize {
    let independent = !custom_rate_control
        && matches!(
            config.rate_control,
            RateControlMode::ConstantQp { .. } | RateControlMode::Crf { .. }
        )
        && config.threads.resolve().get() > 1
        && config.embedded_layers <= 1
        && config.resize_schedule.is_empty()
        && !config.film_grain_enabled()
        && !config.bru
        && !config.bridge_frames
        && params.max_tlayer_id == 0
        && params.open_loop_key == 0
        && params.switch_frames == 0;
    if independent {
        usize::try_from(config.sections.get()).unwrap_or(usize::MAX)
    } else {
        1
    }
}

/// The planned frames from one closed-loop key frame to the next.
struct Section {
    coder: IntraFrameCoder,
    waves: Vec<Arc<PlannedWave>>,
}

/// The steps that code at the same time, and what their frames read.
pub(super) struct PlannedWave {
    pub(super) steps: Vec<GopStep>,
    pub(super) window: PlannedWindow,
    pub(super) frames: Vec<PlannedFrame>,
}

pub(super) struct PlannedFrame {
    pub(super) plan: GopFrame,
    pub(super) qp: u16,
    pub(super) source: Arc<SourceFrame>,
    pub(super) filtered: Option<SourceFrame>,
}

const fn missing() -> Error {
    Error::Unsupported {
        what: "a section without its planned frames",
    }
}

/// What the next frame of a section codes after.
type State = (CodedState, PastFrames);

/// A wave coded under the decisions `allowed` of the gate for its frames,
/// after the wave `parent` of [`Track::coded`].
struct CodedWave {
    parent: Option<usize>,
    allowed: Vec<bool>,
    /// The OBUs of each step, and the statistics of a coded frame.
    units: Vec<(Vec<u8>, Option<FrameStats>)>,
    warp: Vec<WarpUse>,
    /// The coder's state after the wave, when the gate can return to it.
    after: Option<State>,
}

impl PlannedWave {
    /// What `gate` decides for the frames of the wave.
    fn allowed(&self, gate: &WarpGate) -> Vec<bool> {
        let inter = |frame: &&PlannedFrame| !frame.plan.is_intra();
        let frames = self.frames.iter().filter(inter);
        frames.map(|frame| gate.allows(frame.plan.layer)).collect()
    }

    /// Codes the wave with `coder`, which has coded the waves before it.
    fn code(&self, coder: &mut IntraFrameCoder) -> Result<CodedWave> {
        coder.cancel.check()?;
        let allowed = self.allowed(&coder.past.warp_gate);
        coder.window = self.window.clone();
        let jobs: Vec<_> = self
            .frames
            .iter()
            .map(|frame| {
                let source = frame.filtered.as_ref().unwrap_or(&frame.source);
                (source, frame.plan, frame.qp)
            })
            .collect();
        if let Some((_, first, _)) = jobs.first() {
            coder.start_wave(first)?;
        }
        let mut frames = self.frames.iter().zip(coder.encode_wave(&jobs)?);
        let mut units = Vec::with_capacity(self.steps.len());
        let mut warp = Vec::new();
        for step in &self.steps {
            units.push(match *step {
                GopStep::Code(plan) => {
                    let (planned, mut frame) = frames.next().ok_or_else(missing)?;
                    coder.commit(&mut frame)?;
                    warp.extend(frame.warp);
                    let stats = frame_stats(
                        Some(coder.state.references.backend),
                        &planned.source,
                        &plan,
                        planned.qp,
                        &frame,
                    )?;
                    (frame.temporal_unit, Some(stats))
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
                    let unit = coder.show_existing_frame(slot, order_hint, flags, display_index)?;
                    (unit, None)
                }
            });
        }
        let gated = coder.gates_warp();
        let after = gated.then(|| Ok::<_, Error>((coder.state.fork()?, coder.past.clone())));
        Ok(CodedWave {
            parent: None,
            allowed: if gated { allowed } else { Vec::new() },
            units,
            warp,
            after: after.transpose()?,
        })
    }
}

/// The coding of one section.
struct Track {
    waves: Vec<Arc<PlannedWave>>,
    /// `None` while a thread codes a wave with it, and when no wave needs it.
    coder: Option<IntraFrameCoder>,
    /// The last wave that `coder` coded.
    at: Option<usize>,
    /// The waves coded so far under any gate.
    coded: Vec<CodedWave>,
    /// The number of different waves in `coded`.
    reached: usize,
}

impl Track {
    /// The coded waves that `gate`, the gate before the section, leads to.
    /// `gate` becomes the gate after them.
    fn follow(&self, gated: bool, gate: &mut WarpGate) -> Vec<usize> {
        let mut path = Vec::with_capacity(self.waves.len());
        for wave in &self.waves {
            let allowed = if gated {
                wave.allowed(gate)
            } else {
                Vec::new()
            };
            let parent = path.last().copied();
            let same = |coded: &CodedWave| coded.parent == parent && coded.allowed == allowed;
            let Some(next) = self.coded.iter().position(same) else {
                break;
            };
            self.coded[next]
                .warp
                .iter()
                .for_each(|&used| gate.record(used));
            path.push(next);
        }
        path
    }

    /// Takes the coder, in the state after the coded wave `parent`.
    fn resume(&mut self, parent: Option<usize>) -> Result<IntraFrameCoder> {
        let mut coder = self.coder.take().ok_or_else(missing)?;
        if self.at != parent {
            let after = parent.and_then(|parent| self.coded[parent].after.as_ref());
            let (state, past) = after.ok_or_else(missing)?;
            (coder.state, coder.past) = (state.fork()?, past.clone());
        }
        Ok(coder)
    }

    /// Drops the states that no later wave starts from, when the gate before
    /// the section is exact and leads to `path`.
    fn settle(&mut self, path: &[usize]) {
        for (index, coded) in self.coded.iter_mut().enumerate() {
            if path.last() != Some(&index) {
                coded.after = None;
            }
        }
    }
}

/// A wave to code: the number of its section, the coded waves before it, and a
/// coder in the state after them.
struct Task {
    section: usize,
    parent: Option<usize>,
    /// The number of waves before `wave`.
    position: usize,
    wave: Arc<PlannedWave>,
    coder: IntraFrameCoder,
}

/// The planned sections whose packets are not out.
#[derive(Default)]
struct Board {
    tracks: VecDeque<Track>,
    /// The number of the first of `tracks`.
    first: usize,
    /// Whether the coded blocks of a wave decide on the tools of later ones.
    gated: bool,
    /// The gate before the first of `tracks`.
    gate: WarpGate,
    /// The frames whose packets are out.
    frames: u64,
    /// The number of threads that code a wave.
    running: usize,
    /// The first error, after which no thread starts a wave.
    error: Option<Error>,
    failed: bool,
}

impl Board {
    /// The next wave to code: of the first section that is not done, whose gate
    /// is exact; else of a section that codes for the first time; else of one
    /// that an estimate of its gate sends to other decisions.
    fn next(&mut self) -> Result<Option<Task>> {
        if self.failed {
            return Ok(None);
        }
        let mut gate = self.gate.clone();
        let mut exact = true;
        let mut best: Option<(u8, usize, Vec<usize>, WarpGate)> = None;
        let count = self.tracks.len();
        for (index, track) in self.tracks.iter_mut().enumerate() {
            let path = track.follow(self.gated, &mut gate);
            if exact {
                track.settle(&path);
            }
            if path.len() == track.waves.len() {
                if exact && index + 1 < count {
                    track.coder = None;
                }
                continue;
            }
            let rank = match (exact, path.len() == track.coded.len()) {
                (true, _) => 0,
                (_, true) => 1,
                (_, false) => 2,
            };
            if track.coder.is_some() && best.as_ref().is_none_or(|&(other, ..)| rank < other) {
                best = Some((rank, index, path, gate.clone()));
            }
            exact = !self.gated;
        }
        let Some((_, index, path, gate)) = best else {
            return Ok(None);
        };
        let parent = path.last().copied();
        let track = &mut self.tracks[index];
        let wave = Arc::clone(&track.waves[path.len()]);
        let mut coder = track.resume(parent)?;
        coder.past.warp_gate = gate;
        if path.len() < track.reached {
            wave.frames
                .iter()
                .for_each(|_| coder.progress.rewind_frame(self.frames));
        }
        Ok(Some(Task {
            section: self.first + index,
            parent,
            position: path.len(),
            wave,
            coder,
        }))
    }

    /// Takes back the coder of `task` and the wave that it coded, unless the
    /// packets of the section are out without them.
    fn finish(&mut self, task: Task, coded: CodedWave) {
        let index = task.section.checked_sub(self.first);
        let Some(track) = index.and_then(|index| self.tracks.get_mut(index)) else {
            return;
        };
        track.reached = track.reached.max(task.position + 1);
        track.at = Some(track.coded.len());
        track.coder = Some(task.coder);
        track.coded.push(CodedWave {
            parent: task.parent,
            ..coded
        });
    }

    /// Takes the first section when it is done, and the coded waves that its
    /// gate leads to. The last section keeps its coder.
    fn pop(&mut self) -> Option<(Track, Vec<usize>)> {
        let track = self.tracks.front()?;
        let mut gate = self.gate.clone();
        let path = track.follow(self.gated, &mut gate);
        if path.len() < track.waves.len() || (self.tracks.len() == 1 && track.coder.is_none()) {
            return None;
        }
        self.gate = gate;
        self.first += 1;
        Some((self.tracks.pop_front()?, path))
    }

    fn fail(&mut self, error: Error) {
        if !self.failed {
            (self.failed, self.error) = (true, Some(error));
        }
    }
}

/// What the encoder and the threads of its pool share.
#[derive(Default)]
pub(super) struct Shared {
    board: Mutex<Board>,
    /// A thread changed `board`.
    changed: Condvar,
    /// No wave can start until `board` changes.
    idle: AtomicBool,
}

impl Shared {
    fn board(&self) -> MutexGuard<'_, Board> {
        self.board.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, board: MutexGuard<'a, Board>) -> MutexGuard<'a, Board> {
        let board = self.changed.wait(board);
        board.unwrap_or_else(PoisonError::into_inner)
    }

    /// The background work of the pool: codes the next wave.
    pub(super) fn background(self: &Arc<Self>) -> Background {
        let shared = Arc::clone(self);
        Arc::new(move || !shared.idle.load(Ordering::Acquire) && shared.code_wave())
    }

    fn code_wave(&self) -> bool {
        let _abort = AbortOnUnwind;
        let mut board = self.board();
        let mut task = match board.next() {
            Ok(Some(task)) => task,
            none => {
                self.idle.store(true, Ordering::Release);
                if let Err(error) = none {
                    board.fail(error);
                    self.changed.notify_all();
                }
                return false;
            }
        };
        board.running += 1;
        drop(board);
        if let Some(pool) = task.coder.pool() {
            pool.wake_background();
        }
        let coded = task.wave.code(&mut task.coder);
        let mut board = self.board();
        match coded {
            Ok(coded) => board.finish(task, coded),
            Err(error) => {
                drop(task);
                board.fail(error);
            }
        }
        board.running -= 1;
        self.idle.store(false, Ordering::Release);
        self.changed.notify_all();
        true
    }
}

/// The key-frame sections of an [`Encoder`].
pub(super) struct Sections {
    /// The most sections that wait or code; see [`limit`].
    limit: usize,
    /// The section whose waves the encoder plans.
    open: Option<Section>,
    pub(super) shared: Arc<Shared>,
    /// Stops the coders of the sections.
    cancel: CancelToken,
    /// Each coder holds the pool too, but its last owner must not be one of
    /// its threads.
    pool: Option<WorkerPool>,
}

impl Sections {
    pub(super) fn new(limit: usize, cancel: &CancelToken, pool: Option<WorkerPool>) -> Self {
        Self {
            limit,
            open: None,
            shared: Arc::default(),
            cancel: cancel.child(),
            pool,
        }
    }

    /// The most frames that wait here, with a key frame every `keyint` frames.
    pub(super) fn delay(&self, keyint: u64) -> u64 {
        if self.limit > 1 {
            self.limit as u64 * keyint
        } else {
            0
        }
    }

    /// The number of sections that wait or code.
    pub(super) fn len(&self) -> usize {
        self.shared.board().tracks.len() + usize::from(self.open.is_some())
    }

    pub(super) fn is_full(&self) -> bool {
        self.limit > 1 && self.len() >= self.limit
    }
}

/// Stops the threads that code a wave, which is then of no section.
impl Drop for Sections {
    fn drop(&mut self) {
        self.cancel.cancel();
        let mut board = self.shared.board();
        let tracks = core::mem::take(&mut board.tracks);
        while board.running > 0 {
            board = self.shared.wait(board);
        }
        drop(board);
        drop(tracks);
    }
}

impl Encoder {
    /// Puts the next wave of `mini_gop` in its section; `false` when the wave
    /// codes now.
    pub(super) fn queue_wave(&mut self, mini_gop: &mut MiniGop) -> Result<bool> {
        if self.row.sections.limit == 1 {
            return Ok(false);
        }
        if self.trace.is_some() {
            self.output_sections(0)?;
            return Ok(false);
        }
        let wave = gop::next_wave(mini_gop.steps_left(), self.row.overlap);
        if let Some(GopStep::Code(key)) = wave.first()
            && key.frame_type == FrameType::Key
        {
            self.close_section()?;
            let config = self.resized.as_ref().unwrap_or(&self.config);
            if let Some(coder) = self.coder.as_intra() {
                let mut coder = coder.start_section(config, key)?;
                coder.cancel = self.row.sections.cancel.clone();
                self.row.sections.open = Some(Section {
                    coder,
                    waves: Vec::new(),
                });
            }
        }
        if self.row.sections.open.is_none() {
            self.output_sections(0)?;
            return Ok(false);
        }
        let steps = wave.to_vec();
        mini_gop.position += steps.len();
        let wave = self.plan_wave(mini_gop, &steps)?;
        let open = self.row.sections.open.as_mut();
        open.ok_or_else(missing)?.waves.push(Arc::new(wave));
        Ok(true)
    }

    /// Plans the frames of `steps`, which are of `mini_gop`.
    pub(super) fn plan_wave(
        &mut self,
        mini_gop: &MiniGop,
        steps: &[GopStep],
    ) -> Result<PlannedWave> {
        let mut planned = Vec::new();
        for step in steps {
            if let GopStep::Code(plan) = *step {
                planned.push((plan, self.frame_qp(&plan)?));
            }
        }
        let filtered = self.temporal_filter(&planned, &mini_gop.frames, mini_gop.first);
        let frames = planned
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
            .collect::<Result<_>>()?;
        let window = &self.coder.as_intra().ok_or_else(missing)?.window;
        Ok(PlannedWave {
            steps: steps.to_vec(),
            window: window.clone(),
            frames,
        })
    }

    /// Lets the threads of the pool code the section in planning.
    pub(super) fn close_section(&mut self) -> Result<()> {
        let Some(section) = self.row.sections.open.take() else {
            return Ok(());
        };
        let coder = self.coder.as_intra().ok_or_else(missing)?;
        let shared = &self.row.sections.shared;
        let mut board = shared.board();
        board.gated = coder.gates_warp();
        if board.tracks.is_empty() {
            board.gate = coder.past.warp_gate.clone();
            board.frames = self.frames_coded;
        }
        board.tracks.push_back(Track {
            waves: section.waves,
            coder: Some(section.coder),
            at: None,
            coded: Vec::new(),
            reached: 0,
        });
        shared.idle.store(false, Ordering::Release);
        drop(board);
        let pool = self.row.sections.pool.as_ref();
        pool.ok_or_else(missing)?.wake_background();
        Ok(())
    }

    /// Makes the packets of the first sections that are done, and waits until
    /// at most `left` sections wait or code.
    pub(super) fn output_sections(&mut self, left: usize) -> Result<()> {
        if self.row.sections.limit == 1 {
            return Ok(());
        }
        if left < self.row.sections.limit {
            self.close_section()?;
        }
        loop {
            let shared = &self.row.sections.shared;
            let mut board = shared.board();
            let (mut track, path) = loop {
                if let Some(error) = board.error.take() {
                    return Err(error);
                }
                if let Some(done) = board.pop() {
                    break done;
                }
                if board.tracks.len() <= left {
                    return Ok(());
                }
                board = shared.wait(board);
            };
            let last = board.tracks.is_empty() && self.row.sections.open.is_none();
            let gate = board.gate.clone();
            drop(board);
            for (wave, &index) in track.waves.iter().zip(&path) {
                let units = core::mem::take(&mut track.coded[index].units);
                for (step, (unit, stats)) in wave.steps.iter().zip(units) {
                    match (step, stats) {
                        (GopStep::Code(plan), Some(stats)) => {
                            self.record(plan, &stats);
                            self.output_frame(step, stats, unit)?;
                        }
                        (
                            &GopStep::ShowExisting {
                                display_index,
                                order_hint,
                                ..
                            },
                            _,
                        ) => self.output_show_existing(unit, order_hint, display_index)?,
                        (GopStep::Code(_), None) => return Err(missing()),
                    }
                }
            }
            let coder = self.coder.as_intra().ok_or_else(missing)?;
            if last {
                let end = track.resume(path.last().copied())?;
                (coder.state, coder.past) = (end.state, end.past);
                self.progress.set_frames(self.frames_coded);
            }
            coder.past.warp_gate = gate;
            self.row.sections.shared.board().frames = self.frames_coded;
        }
    }
}
