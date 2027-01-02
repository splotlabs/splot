// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The push/pull [`Encoder`]: frames go in with [`Encoder::send_frame`], and
//! [`Encoder::receive_packet`] returns one temporal unit per frame, in coding
//! order, which outputs the frames in send order. A call codes only as far as
//! its packet needs, but with four or more threads the frames of the mini-GOPs
//! that it plans code on until the next calls. [`Encoder::progress`] reports how
//! far the encoder has come.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::Arc;

use crate::encoder_syntax::{FrameStart, SharedRecon, TileEnd};
use crate::headers::encode_padding_obu_in_xlayer;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId};
use splot_recon::{BitDepth, PlaneId};

use crate::cancel::CancelToken;
#[cfg(test)]
use crate::config::RateControlMode;
use crate::config::{Config, ContentClass};
use crate::error::{Error, Result, coding};
use crate::frame::{SourceFrame, by_depth};
use crate::gop::{GopFrame, GopPlanner, GopStep, ShowExistingFlags};
use crate::grain::GrainInput;
use crate::intra_frame::IntraFrameCoder;
use crate::lookahead::Lookahead;
use crate::preset::{FrameKind, PresetContext, PresetParams, ResolutionClass};
use crate::progress::Progress;
use crate::rate_control::allocator::clock_total_u128;
use crate::rate_control::{
    ClockReconciliation, Crf, FramePlanInfo, FrameType, Ledger, RateController, RateGoal,
    RateRequest, Reservoir, StreamExtent, max_qindex, recode_qindex,
};
use crate::stats::FrameStats;
use crate::tpl;
#[cfg(test)]
use crate::trace::TraceReconciliation;
use crate::trace::{Capture, DecisionTrace, DecisionTraceRequest, DecisionTraceStop, FrameTrace};
use crate::xpsnr::{Activity, Quality};

/// One AV2 temporal unit.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Packet {
    /// One AV2 Annex B temporal unit: the hidden frames coded since the last
    /// packet and one output: a shown, implicit-output or show-existing frame.
    pub data: Vec<u8>,
    /// Identity of the output frame: the number of frames that
    /// [`Encoder::send_frame`] accepted before it. Each accepted frame has one
    /// packet. [`Encoder::reconfigure`] continues the count, and a new encoder
    /// starts at 0.
    pub display_index: u64,
    /// [`SourceFrame::pts`] of the output frame. It does not identify the frame.
    pub pts: u64,
    /// Frame type of the output frame.
    pub frame_type: FrameType,
    /// The unit starts with a sequence header and a closed-loop key frame: a
    /// decoder that starts here gives this frame and all frames after it. The
    /// key frame of an open-loop unit does not set this flag, because its
    /// leading frames need earlier frames.
    pub random_access: bool,
    /// Statistics of each frame coded in this temporal unit, in coding order;
    /// empty when the unit only shows an earlier hidden frame.
    pub stats: Vec<FrameStats>,
}

/// The delay and the order of the packets of an [`Encoder`], in frames.
///
/// The encoder gives no decoding timestamp. When `reorder` is 0, the packets
/// come in input order, and the PTS of a packet is also a valid DTS. If not, a
/// valid DTS for packet `n` of the stream is the PTS of input frame `n` minus
/// `reorder` frame periods, for a constant frame rate. If
/// [`Encoder::reconfigure`] can change `reorder`, use the highest value for the
/// full stream: a higher value that starts later makes the DTS decrease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PacketDelay {
    /// The most frames that [`Encoder::send_frame`] must accept after a frame
    /// before [`Encoder::receive_packet`] returns its packet. After
    /// [`Encoder::flush`], no more frames are necessary.
    pub frames: u64,
    /// The most packets that come before a packet and have a higher
    /// [`Packet::display_index`]. It is 0 without the preset's
    /// `implicit_output`.
    pub reorder: u32,
}

/// The header, initial CDFs, final tile CDFs, `ccso_blk` flags, layers and
/// source hashes of a coded frame, and its squared error against its source.
pub(crate) type CodedReference = (
    FrameHeaderCore,
    FrameStart,
    Vec<TileEnd>,
    Vec<Vec<u8>>,
    crate::coded_state::FrameLayers,
    Option<std::sync::Arc<crate::screen::SourceHashTables>>,
    Option<u64>,
);

/// The output of an [`IntraFrameCoder`] for one frame.
pub(crate) struct CodedFrame {
    /// The frame's OBUs, after a temporal delimiter when the plan opens a
    /// temporal unit; a key frame also repeats the sequence header.
    pub(crate) temporal_unit: Vec<u8>,
    /// The filtered reconstruction, whose visible planes have the source sizes.
    pub(crate) recon: SharedRecon,
    /// The frame type the coder used, which can differ from the planned one.
    pub(crate) frame_type: FrameType,
    /// The display index of the frame's plan.
    pub(crate) display_index: u64,
    /// What [`IntraFrameCoder::commit`] stores.
    pub(crate) reference: Option<Box<CodedReference>>,
    /// What the slots keep of `reference`, which it took.
    pub(crate) settled: Option<Arc<crate::coded_state::SlotFrame>>,
    /// The header of a `TIP_FRAME_AS_OUTPUT` frame, which
    /// [`IntraFrameCoder::commit`] records in place of `reference`.
    pub(crate) tip_output: Option<Box<FrameHeaderCore>>,
    /// The header and layers of a whole-frame inactive BRU frame
    /// (`use_bru = 1, bru_inactive = 1`), committed in place of `reference`.
    pub(crate) bru_inactive: Option<Box<crate::coded_state::StoredFrame>>,
    /// Source frame and base qindex cached for slot 0 when `Config::bru` is on.
    pub(crate) bru_source: Option<(std::sync::Arc<SourceFrame>, u32)>,
    /// How the inter frame used warped motion; `None` for key frames and for
    /// `TIP_FRAME_AS_OUTPUT` frames, which code no leaves.
    pub(crate) warp: Option<crate::warp::WarpUse>,
    /// The 8x8 cells the intra leaves of the coded trees cover, which later
    /// frames read from their primary reference; `None` without leaves.
    pub(crate) intra_cells: Option<std::sync::Arc<crate::coded_state::IntraCells>>,
    /// The block events of the coding, when the decision trace selects them.
    pub(crate) trace: Option<FrameTrace>,
    /// The `GLOBALMV` and `GLOBAL_GLOBALMV` leaves of the coded trees.
    #[cfg(test)]
    pub(crate) global_leaves: usize,
}

/// The mini-GOPs in coding: [`Encoder::receive_packet`] takes them one wave at a
/// time. With [`RowSettings::overlap`] the frames after the last base frame are
/// of one wave with the next mini-GOPs. The steps of a whole mini-GOP go on the
/// line of [`flight`] at once unless their plan needs earlier results.
struct MiniGop {
    frames: Vec<Arc<SourceFrame>>,
    /// Pre-denoise source frames matching `frames` when
    /// [`Config::denoise_noise_level`] is above 0; empty otherwise.
    originals: Vec<SourceFrame>,
    /// The display index of the first of `frames`.
    first: u64,
    steps: Vec<GopStep>,
    /// The number of `steps` done.
    position: usize,
    /// The number of steps after `position` that are on the line already.
    launched: usize,
}

/// An input frame and its original, if [`Config::denoise_noise_level`] is above 0.
type InputFrame<'a> = (&'a Arc<SourceFrame>, Option<&'a SourceFrame>);

impl MiniGop {
    fn steps_left(&self) -> &[GopStep] {
        self.steps.get(self.position..).unwrap_or(&[])
    }

    /// The input frame `display_index` and its original. A step can also output the frame
    /// before the mini-GOP again, which is `last`.
    fn input<'a>(
        &'a self,
        display_index: u64,
        last: Option<InputFrame<'a>>,
    ) -> Result<InputFrame<'a>> {
        if let Some(last) = last.filter(|_| display_index + 1 == self.first) {
            return Ok(last);
        }
        let index = display_index.checked_sub(self.first);
        let index = index.and_then(|index| usize::try_from(index).ok());
        let frame = index.and_then(|index| self.frames.get(index));
        let frame = frame.ok_or(Error::Unsupported {
            what: "a plan outside its mini-GOP",
        })?;
        let original = index.and_then(|index| self.originals.get(index));
        Ok((frame, original))
    }

    /// The first frame in display order that is not coded and output.
    fn first_left(&self) -> Option<u64> {
        self.steps_left().iter().map(GopStep::display_index).min()
    }
}

/// Callback that receives the statistics of every coded frame, in coding
/// order, once the frame is final: rate control has settled its quantizer, and
/// the encoder has committed it. For how far the encoder
/// has come, read [`Progress`].
pub type StatsSink = Box<dyn FnMut(&FrameStats) + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Accepting,
    Flushed,
    Failed,
}

/// The AV2 encoder. Output depends only on the input frames and the [`Config`];
/// [`Config::threads`] never changes it.
///
/// To finish a stream, call [`Self::flush`], then [`Self::receive_packet`]
/// until it returns `None`: each accepted frame gets its packet. To abandon a
/// stream, drop the encoder: the queued frames and the packets not received
/// are discarded. A [`CancelToken`] stops a call that is in progress.
pub struct Encoder {
    config: Config,
    /// [`Config::coded`] when the configuration resizes its frames.
    resized: Option<Config>,
    coder: IntraFrameCoder,
    rate_control: Box<dyn RateController + Send>,
    rc_request: RateRequest,
    stats_sink: Option<StatsSink>,
    pending: VecDeque<Arc<SourceFrame>>,
    /// Pre-denoise source frames matching `pending` when
    /// [`Config::denoise_noise_level`] is above 0; empty otherwise.
    pending_originals: VecDeque<SourceFrame>,
    /// The last two frames sent, the latest one first.
    recent: [Option<Arc<SourceFrame>>; 2],
    /// The last frame of the last coded mini-GOP, the past reference that the
    /// lookahead's motion search of the next window reads.
    last_coded: Option<Arc<SourceFrame>>,
    /// Pre-denoise original of [`Self::last_coded`] when
    /// [`Config::denoise_noise_level`] is above 0.
    last_coded_original: Option<SourceFrame>,
    planner: GopPlanner,
    lookahead: Lookahead,
    row: RowSettings,
    /// The preset rows of natural and of screen content.
    presets: [PresetParams; 2],
    /// The setup of the row that the sequence does not use, with
    /// [`ContentClass::Auto`].
    other: Option<Box<RowSetup>>,
    /// The planned frames of the current lookahead window.
    window: Vec<FramePlanInfo>,
    /// The [`tpl::BlockImportance::frames`] of the planned frames.
    block_importance: BTreeMap<u64, Vec<tpl::BlockLog>>,
    screen_maps: BTreeMap<u64, crate::screen::ScreenMap>,
    visibility_level: tpl::VisibilityLevel,
    /// The last planned inter frame of each layer of a low-delay cycle.
    cycle: [Option<FramePlanInfo>; 3],
    /// The global motion models of the planned frames.
    global_models: crate::global_motion::GlobalModels,
    /// The pairs of planned frames that the global motion search is done with.
    global_pairs: crate::global_motion::SearchedPairs,
    /// The [`Lookahead::steady_frames`] of the planned frames.
    steady_frames: Vec<u64>,
    /// The last frame qindex, which estimates the next ones.
    last_qindex: Option<u16>,
    /// The temporal-unit reservoir of [`RateControlMode::CappedCrf`] and [`RateControlMode::Cbr`].
    pub(crate) reservoir: Option<Reservoir>,
    pub(crate) ledger: Ledger,
    pub(crate) clock: ClockReconciliation,
    #[cfg(test)]
    tap: Option<crate::test_support::Tap>,
    /// The mini-GOP whose next wave [`Self::receive_packet`] codes.
    coding: Option<MiniGop>,
    /// The OBUs of the frames coded since the last emitted packet.
    tu_data: Vec<u8>,
    /// The statistics of the frames coded since the last emitted packet.
    tu_stats: Vec<FrameStats>,
    /// `(pts, frame_type, random_access)` of planned frames not yet emitted,
    /// by display index.
    pending_outputs: BTreeMap<u64, (u64, FrameType, bool)>,
    ready: VecDeque<Packet>,
    state: State,
    cancel: CancelToken,
    progress: Progress,
    /// The frames committed so far.
    frames_coded: u64,
    /// The packets made so far.
    packets: u64,
    /// The active `seq_header_id` (`0..MAX_SEQ_NUM`, § 5.4.1).
    seq_header_id: u8,
    /// First display index of the active coded video sequence.
    seq_display_base: u64,
    /// Spent/committed useful bits before the active coded video sequence.
    seq_budget_base: i128,
    /// The decision capture in progress.
    trace: Option<Capture>,
}

impl fmt::Debug for Encoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Encoder")
            .field("config", &self.config)
            .field("pending", &self.pending.len())
            .field("planner", &self.planner)
            .field("ready", &self.ready.len())
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Encoder {
    /// Creates an encoder with the rate controller of `config.rate_control`.
    ///
    /// # Errors
    /// Returns a configuration error from [`Config::validate`], or a coding
    /// error when the frame coder cannot be set up for `config`.
    #[cold]
    pub fn new(config: Config) -> Result<Self> {
        let presets = config.validated_presets(|_, _| {})?;
        let rate_control = rate_controller(&config)?;
        Self::open(config, &presets, rate_control, false)
    }

    #[cold]
    pub(crate) fn new_with_extent(config: Config, extent: StreamExtent) -> Result<Self> {
        let mut encoder = Self::new(config)?;
        encoder.rc_request.extent = extent;
        encoder.sync_ledger_extent(extent);
        Ok(encoder)
    }

    /// Creates an encoder whose quantizers come from `rate_control` instead
    /// of the controller that `config.rate_control` names. [`RateController`]
    /// says when the encoder calls it; the encoder clamps its qindex to
    /// `1..=`[`max_qindex`] of the bit depth.
    ///
    /// # Errors
    /// Returns a configuration error from [`Config::validate`], or a coding
    /// error when the frame coder cannot be set up for `config`.
    #[cold]
    pub fn with_rate_controller(
        config: Config,
        rate_control: Box<dyn RateController + Send>,
    ) -> Result<Self> {
        let presets = config.validated_presets(|_, _| {})?;
        Self::open(config, &presets, rate_control, true)
    }

    #[cold]
    #[inline(never)]
    fn open(
        mut config: Config,
        presets: &[PresetParams; 2],
        rate_control: Box<dyn RateController + Send>,
        custom_rate_control: bool,
    ) -> Result<Self> {
        let first_pass = core::mem::take(&mut config.first_pass);
        let resized = config.resized();
        config.first_pass = first_pass;
        let rc_request =
            RateRequest::from_config(&config).with_custom_controller(custom_rate_control);
        let handles = (CancelToken::default(), Progress::default());
        let rows = row_setups(
            crate::simd_backend(),
            (&config, resized.as_ref().unwrap_or(&config)),
            presets,
            0,
            &rc_request,
            &handles,
        )?;
        let rate_control = (rate_control, rc_request);
        Ok(Self::with_rows(
            (config, *presets),
            resized,
            rows,
            rate_control,
            handles,
        ))
    }

    #[cold]
    fn with_rows(
        (config, presets): (Config, [PresetParams; 2]),
        resized: Option<Config>,
        (row, other): (RowSetup, Option<Box<RowSetup>>),
        (rate_control, rc_request): (Box<dyn RateController + Send>, RateRequest),
        (cancel, progress): (CancelToken, Progress),
    ) -> Self {
        let reservoir = Reservoir::from_constraint(rc_request.buffer, rc_request.frame_rate);
        let mut encoder = Self {
            rate_control,
            rc_request,
            stats_sink: None,
            pending: VecDeque::new(),
            pending_originals: VecDeque::new(),
            recent: [None, None],
            last_coded: None,
            last_coded_original: None,
            planner: row.planner,
            lookahead: row.lookahead,
            row: row.settings,
            presets,
            other,
            window: Vec::new(),
            block_importance: BTreeMap::new(),
            screen_maps: BTreeMap::new(),
            visibility_level: tpl::VisibilityLevel::default(),
            cycle: [None; 3],
            global_models: BTreeMap::new(),
            global_pairs: BTreeMap::new(),
            steady_frames: Vec::new(),
            last_qindex: None,
            reservoir,
            ledger: Ledger::new(0),
            clock: ClockReconciliation::default(),
            #[cfg(test)]
            tap: None,
            resized,
            config,
            coder: row.coder,
            coding: None,
            tu_data: Vec::new(),
            tu_stats: Vec::new(),
            pending_outputs: BTreeMap::new(),
            ready: VecDeque::new(),
            state: State::Accepting,
            cancel,
            progress,
            frames_coded: 0,
            packets: 0,
            seq_header_id: 0,
            seq_display_base: 0,
            seq_budget_base: 0,
            trace: None,
        };
        encoder.sync_ledger_extent(encoder.rc_request.extent);
        encoder
    }

    fn sync_ledger_extent(&mut self, extent: StreamExtent) -> Option<i128> {
        if self.rc_request.custom_controller {
            return None;
        }
        let total_frames = extent.verified_total()?;
        let kbps = self.rc_request.goal.bitrate_kbps()?;
        let seq_frames = total_frames.saturating_sub(self.seq_display_base);
        let seq_budget = i128::try_from(clock_total_u128(
            seq_frames,
            u64::from(kbps) * 1000,
            self.rc_request.frame_rate,
        ))
        .unwrap_or(i128::MAX);
        self.ledger
            .reset_budget(self.seq_budget_base.saturating_add(seq_budget));
        Some(self.ledger.free() - i128::from(self.clock.show_existing + self.clock.repeat))
    }

    fn use_row(&mut self, row: RowSetup) {
        RowSetup {
            coder: self.coder,
            planner: self.planner,
            lookahead: self.lookahead,
            settings: self.row,
        } = row;
    }

    /// Changes the row of a sequence without frames.
    fn swap_rows(&mut self) {
        if let Some(other) = &mut self.other {
            core::mem::swap(&mut self.coder, &mut other.coder);
            core::mem::swap(&mut self.planner, &mut other.planner);
            core::mem::swap(&mut self.lookahead, &mut other.lookahead);
            core::mem::swap(&mut self.row, &mut other.settings);
        }
    }

    pub(crate) fn backend(&self) -> Option<splot_core::simd::SimdBackend> {
        self.lookahead.backend
    }

    /// Returns the configuration.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The token that stops this encoder from another thread; see
    /// [`CancelToken`].
    #[must_use]
    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    /// The handle that reads this encoder's progress from another thread; see
    /// [`Progress`].
    #[must_use]
    pub fn progress(&self) -> Progress {
        self.progress.clone()
    }

    /// The delay and the order of the packets, which [`Self::reconfigure`] can
    /// change: the highest values for natural and screen content.
    #[must_use]
    pub fn packet_delay(&self) -> PacketDelay {
        let delay = |planner: &GopPlanner, row: &RowSettings| PacketDelay {
            frames: planner.max_delay(row.flight.delay()),
            reorder: planner.reorder_depth(),
        };
        let active = delay(&self.planner, &self.row);
        self.other.as_ref().map_or(active, |row| {
            let other = delay(&row.planner, &row.settings);
            PacketDelay {
                frames: active.frames.max(other.frames),
                reorder: active.reorder.max(other.reorder),
            }
        })
    }

    /// Calls `sink` with the statistics of every frame coded from now on.
    pub fn set_stats_sink(&mut self, sink: StatsSink) {
        self.stats_sink = Some(sink);
    }

    /// Starts a capture of the decisions of the frames coded from now on that
    /// `request` selects; it replaces a capture in progress. A capture does
    /// not change the packets. The frames that are planned count as coded, and
    /// with a capture no frame codes in the background. See [`crate::trace`].
    pub fn start_decision_trace(&mut self, request: DecisionTraceRequest) {
        self.trace = Some(Capture::new(request));
    }

    /// Ends the capture and returns its trace; `None` without a capture. The
    /// encoder continues, and codes the next frames without a capture.
    pub fn take_decision_trace(&mut self) -> Option<DecisionTrace> {
        #[cfg(test)]
        let mut capture = self.trace.take()?;
        #[cfg(not(test))]
        let capture = self.trace.take()?;
        #[cfg(test)]
        capture.set_reconciliation(TraceReconciliation::from_state(&self.ledger, &self.clock));
        let first_left = self.coding.as_ref().and_then(MiniGop::first_left);
        let coded = first_left.unwrap_or(self.planner.next_display()) >= capture.end()
            || self.coding.is_none() && self.state == State::Flushed && self.pending.is_empty();
        let failed = self.state == State::Failed || self.cancel.is_cancelled();
        Some(capture.finish(match (failed, coded) {
            (true, _) => Some(DecisionTraceStop::EncodeFailed),
            (false, true) => None,
            (false, false) => Some(DecisionTraceStop::Unfinished),
        }))
    }

    /// Queues a frame for coding and analyses it in the lookahead; a scene cut
    /// makes it a key frame, as [`Config::min_keyint`] says. A frame of the input
    /// size is resized to the [`Config::coded`] size first. The encoder keeps every queued frame until
    /// [`Self::receive_packet`] codes it.
    ///
    /// # Errors
    /// Returns [`Error::Cancelled`] after [`CancelToken::cancel`],
    /// [`Error::SendAfterFlush`] after [`Self::flush`],
    /// [`Error::Failed`] after an earlier coding error, or
    /// [`Error::FrameConfigMismatch`] when the frame was built for another
    /// configuration, or [`Error::SecondSinglePicture`] for a second frame of
    /// [`Config::single_picture`].
    pub fn send_frame(&mut self, frame: SourceFrame) -> Result<()> {
        self.cancel.check()?;
        match self.state {
            State::Accepting => {}
            State::Flushed => return Err(Error::SendAfterFlush),
            State::Failed => return Err(Error::Failed),
        }
        if frame.bit_depth() != self.config.bit_depth
            || !self
                .config
                .with_plane_sizes(|sizes| sizes == frame.plane_sizes())?
        {
            return Err(Error::FrameConfigMismatch);
        }
        if self.config.single_picture && self.planner.next_display() + self.pending.len() as u64 > 0
        {
            return Err(Error::SecondSinglePicture);
        }
        let backend = self.lookahead.backend;
        let frame = match &self.resized {
            Some(coded) => frame.resized_with(backend, coded)?,
            None => frame,
        };
        let (mut frame, original) =
            if let Some(level) = core::num::NonZeroU8::new(self.config.denoise_noise_level) {
                let denoised = crate::grain::denoise_with_history(
                    backend,
                    &frame,
                    self.recent[0].as_deref(),
                    level,
                    &self.cancel,
                )?;
                (denoised, Some(frame))
            } else {
                (frame, None)
            };
        let cached_screen = if self.other.is_some()
            && self.planner.next_display() + self.pending.len() as u64 == self.seq_display_base
        {
            let classified = crate::screen::classify_frame(self.lookahead.backend, &frame);
            if classified.0 == Some(!self.lookahead.is_screen) {
                self.swap_rows();
            }
            Some(classified)
        } else {
            None
        };
        let history = self.recent.each_ref().map(Option::as_deref);
        let activity = Activity::new(backend, &frame, history, self.config.frame_rate)?;
        frame.activity = Some(Arc::new(activity));
        let frame = Arc::new(frame);
        self.recent.rotate_right(1);
        self.recent[0] = Some(Arc::clone(&frame));
        self.queue(frame, original, cached_screen)
    }

    /// Analyses `frame`, the next input frame, and queues it with its pre-denoise
    /// `original`.
    fn queue(
        &mut self,
        frame: Arc<SourceFrame>,
        original: Option<SourceFrame>,
        cached_screen: Option<(Option<bool>, crate::screen::ScreenMap)>,
    ) -> Result<()> {
        let display_index = self.planner.next_display() + self.pending.len() as u64;
        if let Some(change) = self
            .lookahead
            .push_with_screen(&frame, display_index, cached_screen)
        {
            self.planner.add_scene_change(change);
        }
        if frame.wants_key_frame() {
            self.planner.request_key(display_index);
        }
        let same_scheduled_size = self.config.resize_schedule.is_empty()
            || self.config.scheduled_dimensions(display_index)
                == self
                    .config
                    .scheduled_dimensions(display_index.saturating_sub(1));
        if self.planner.sef_repeat() && same_scheduled_size {
            let previous = self.pending.back().or_else(|| {
                self.coding
                    .as_ref()
                    .and_then(|mini_gop| mini_gop.frames.last())
                    .or(self.last_coded.as_ref())
            });
            if previous.is_some_and(|previous| previous.planes() == frame.planes()) {
                self.planner.repeat(display_index);
            }
        }
        if let Some(original) = original {
            self.pending_originals.push_back(original);
        }
        self.pending.push_back(frame);
        self.cancel.check()
    }

    /// Signals the end of input. Queued frames are still coded.
    ///
    /// # Errors
    /// Returns [`Error::Cancelled`] after [`CancelToken::cancel`], or
    /// [`Error::Failed`] after an earlier coding error.
    pub fn flush(&mut self) -> Result<()> {
        self.cancel.check()?;
        if self.state == State::Failed {
            return Err(Error::Failed);
        }
        self.state = State::Flushed;
        Ok(())
    }

    /// Starts a new coded video sequence with `config` (AV2 § 7.3.6).
    ///
    /// Pending frames of the current sequence are flushed and returned as
    /// completed temporal units; if no frame has been sent in the current
    /// sequence, `config` replaces the current configuration without advancing
    /// `seq_header_id` or emitting packets. Subsequent [`Self::send_frame`]
    /// calls open a new sequence at a `ClosedLoopKey` with the next
    /// `seq_header_id` modulo `MAX_SEQ_NUM` (16), a fresh reference buffer and
    /// `OrderHint` 0, while preserving [`Self::cancel_token`],
    /// [`Self::progress`], the stats sink, continuous `frame_index` and
    /// decision-trace display indices, any caller-supplied [`RateController`]
    /// from [`Self::with_rate_controller`], and packet counters.
    ///
    /// # Errors
    /// Returns [`Error::Cancelled`] after [`CancelToken::cancel`],
    /// [`Error::ReconfigureAfterFlush`] after [`Self::flush`],
    /// [`Error::Failed`] after an earlier coding error,
    /// [`Error::SinglePictureWith`] when the current or new configuration sets
    /// [`Config::single_picture`], a configuration error from
    /// [`Config::validate`], or a coding error while flushing the current
    /// sequence. If a coding error or cancellation occurs mid-flush, the
    /// encoder stays in the failed state and packets drained during that flush
    /// are not returned.
    #[cold]
    #[inline(never)]
    pub fn reconfigure(&mut self, config: Config) -> Result<Vec<Packet>> {
        self.cancel.check()?;
        match self.state {
            State::Accepting => {}
            State::Flushed => return Err(Error::ReconfigureAfterFlush),
            State::Failed => return Err(Error::Failed),
        }
        if self.config.single_picture || config.single_picture {
            return Err(Error::SinglePictureWith {
                what: "sequence change".to_owned(),
            });
        }
        let presets = config.validated_presets(|_, _| {})?;
        let rc_request = RateRequest::from_config(&config)
            .with_custom_controller(self.rc_request.custom_controller);
        let new_rate_control = if self.rc_request.custom_controller {
            None
        } else {
            Some(rc_request.build_controller(&config.first_pass)?)
        };
        let resized = config.resized();
        let coded = resized.as_ref().unwrap_or(&config);
        let context = (self.cancel.clone(), self.progress.clone());
        let backend = self.backend();
        let setups = |id| {
            row_setups(
                backend,
                (&config, coded),
                &presets,
                id,
                &rc_request,
                &context,
            )
        };
        let mut seq_header_id = self.next_seq_header_id();
        let mut rows = setups(seq_header_id)?;

        let mut flushed = Vec::new();
        self.state = State::Flushed;
        while let Some(packet) = self.receive_packet()? {
            flushed.push(packet);
        }
        if self.ledger.reserved_count() != 0
            || !self.clock.is_balanced()
            || !self.clock.matches_ledger(&self.ledger)
            || self.reservoir.as_ref().is_some_and(|r| r.pending() != 0)
        {
            return Err(Error::Unsupported {
                what: "unresolved rate-control accounting across sequence change",
            });
        }
        self.seq_budget_base =
            self.ledger.committed() + i128::from(self.clock.show_existing + self.clock.repeat);
        self.ledger.reset_budget(self.ledger.budget());
        let reservoir = match (self.reservoir.take(), rc_request.buffer) {
            (Some(mut prev), Some(constraint)) => {
                prev.reconfigure(constraint, rc_request.frame_rate);
                Some(prev)
            }
            (_, constraint) => Reservoir::from_constraint(constraint, rc_request.frame_rate),
        };
        self.state = State::Accepting;
        self.recent = Default::default();
        if self.next_seq_header_id() != seq_header_id {
            seq_header_id = self.next_seq_header_id();
            rows = setups(seq_header_id)?;
        }
        self.config = config;
        self.resized = resized;
        self.presets = presets;
        self.rc_request = rc_request;
        if let Some(rate_control) = new_rate_control {
            self.rate_control = rate_control;
        }
        self.last_qindex = None;
        self.reservoir = reservoir;
        self.start_sequence(seq_header_id, rows);
        self.sync_ledger_extent(self.rc_request.extent);
        Ok(flushed)
    }

    /// The `seq_header_id` of a sequence from the next frame on.
    fn next_seq_header_id(&self) -> u8 {
        let has_frames = self.planner.next_display() > self.seq_display_base
            || !self.pending.is_empty()
            || self.coding.is_some()
            || !self.ready.is_empty();
        if has_frames {
            (self.seq_header_id + 1) % (splot_core::headers::sequence::MAX_SEQ_NUM as u8)
        } else {
            self.seq_header_id
        }
    }

    /// Starts a coded video sequence of `rows` at the next frame, after all
    /// packets of the active one.
    fn start_sequence(&mut self, seq_header_id: u8, rows: (RowSetup, Option<Box<RowSetup>>)) {
        let (mut row, mut other) = rows;
        let next_frame = self.planner.next_frame();
        let next_display = self.planner.next_display();
        for setup in core::iter::once(&mut row).chain(other.as_deref_mut()) {
            setup.planner = setup.planner.clone().with_start(next_frame, next_display);
            setup.coder.set_sequence_start(next_frame, next_display);
        }
        self.use_row(row);
        self.other = other;
        self.last_coded = None;
        self.last_coded_original = None;
        self.window.clear();
        self.block_importance.clear();
        self.screen_maps.clear();
        self.visibility_level = tpl::VisibilityLevel::default();
        self.cycle = [None; 3];
        self.global_models.clear();
        self.global_pairs.clear();
        self.seq_header_id = seq_header_id;
        self.seq_display_base = next_display;
    }

    /// Whether the next frame, the first one of a scene, and the frames after it
    /// up to the next key frame need the other preset row.
    fn needs_other_row(&self) -> bool {
        if self.other.is_none() {
            return false;
        }
        let frames = self
            .planner
            .key_distance()
            .min(self.row.lookahead_frames)
            .min(self.pending.len());
        let first = self.planner.next_display();
        if self.lookahead.is_screen {
            let mut decided = (0..frames).filter_map(|i| {
                let d = first + i as u64;
                Some((d, self.lookahead.screen_decision(d)?))
            });
            let Some((_, to_screen)) = decided.next() else {
                return false;
            };
            !to_screen && !decided.any(|(_, s)| s)
        } else {
            let mut decided =
                self.pending
                    .iter()
                    .take(frames)
                    .enumerate()
                    .filter_map(|(i, frame)| {
                        let d = first + i as u64;
                        if let Some(decision) = self.lookahead.screen_decision(d) {
                            let class = self
                                .lookahead
                                .screen_map(d)
                                .map_or(crate::screen::FrameScreenClass::Natural, |m| m.class);
                            return Some((decision, class));
                        }
                        let (decision, map) =
                            crate::screen::classify_frame(self.lookahead.backend, frame);
                        decision.map(|is_screen| (is_screen, map.class))
                    });
            let Some((to_screen, class)) = decided.next() else {
                return false;
            };
            to_screen
                && (class == crate::screen::FrameScreenClass::ScreenPure
                    || frames <= 1
                    || decided.any(|(s, _)| s))
        }
    }

    /// Codes the next frame, the first one of a scene, and the frames after it
    /// with the other preset row, in a new coded video sequence unless it is the
    /// first frame of its sequence.
    fn change_row(&mut self) -> Result<()> {
        let to_screen = !self.lookahead.is_screen;
        let queued = core::mem::take(&mut self.pending);
        let mut originals = core::mem::take(&mut self.pending_originals).into_iter();
        if self.planner.next_display() > self.seq_display_base {
            let seq_header_id = self.next_seq_header_id();
            let coded = self.resized.as_ref().unwrap_or(&self.config);
            let rows = row_setups(
                self.backend(),
                (&self.config, coded),
                &self.presets,
                seq_header_id,
                &self.rc_request,
                &(self.cancel.clone(), self.progress.clone()),
            )?;
            self.start_sequence(seq_header_id, rows);
        }
        if to_screen != self.lookahead.is_screen {
            self.swap_rows();
        }
        for frame in queued {
            self.queue(frame, originals.next(), None)?;
        }
        Ok(())
    }

    /// Returns the next temporal unit. A mini-GOP starts once at least
    /// `lookahead_frames` frames are queued, with the planned frames that wait
    /// to code with it, and the planner has enough queued
    /// frames for its next step (under `sef_repeat`, a mini-GOP spanning
    /// repeated inputs can require more than `lookahead_frames` queued frames,
    /// up to half the order-hint window), or after [`Self::flush`]; a call
    /// codes its frames only until a unit is complete, so the units of a
    /// mini-GOP come out as they are coded. Where its frames code in the
    /// background, a call waits only for a unit that [`Self::packet_delay`] makes
    /// due, so the units that it returns do not depend on the speed. Returns `None` when no unit is
    /// ready: send more frames, or after [`Self::flush`] the stream is
    /// complete.
    ///
    /// # Errors
    /// Returns [`Error::Cancelled`] when [`CancelToken::cancel`] was called
    /// before or during the call, the coding error, after which the encoder
    /// stays failed, or [`Error::Failed`] after an earlier coding error.
    pub fn receive_packet(&mut self) -> Result<Option<Packet>> {
        self.cancel.check()?;
        if self.state == State::Failed {
            return Err(Error::Failed);
        }
        self.next_packet().map_err(|error| self.fail(error))
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        while self.ready.is_empty() {
            let ended = self.state == State::Flushed;
            let queued = self.pending.len();
            let waiting = if self.row.overlap {
                self.release_coded_frames()
            } else {
                None
            };
            if waiting.is_some() || self.coding.is_none() {
                let frames = queued + waiting.unwrap_or(0);
                let short = !ended && frames < self.row.lookahead_frames;
                if self.row.flight.is_full() || short && self.is_due() {
                    self.land()?;
                    continue;
                }
                if short {
                    break;
                }
            }
            if waiting.is_some() {
                self.extend_run(ended)?;
            }
            if let Some(mut mini_gop) = self.coding.take() {
                self.launch(&mut mini_gop)?;
                self.coding = self.next_wave_of(mini_gop);
            } else {
                self.planner.set_window(self.row.lookahead_frames);
                let is_limited = self.rate_control.is_buffer_limited();
                self.planner.set_mini_gop_limit(if is_limited {
                    self.rc_request.buffer_mini_gop_size()
                } else {
                    u8::MAX
                });
                let key = self.planner.next_key() == self.planner.next_display();
                let scene = self.planner.starts_scene();
                let any_scene = self.config.scene_cut && self.config.min_keyint.is_none();
                let change_row = (key || scene && any_scene) && self.needs_other_row();
                let ended = ended || change_row;
                let len = (!change_row).then(|| self.planner.next_len(queued, ended));
                let Some(len) = len.flatten() else {
                    if self.is_due() || ended && !self.row.flight.is_empty() {
                        self.land()?;
                        continue;
                    }
                    if ended
                        && let Some(step) = self.planner.finish()
                        && let GopStep::ShowExisting {
                            slot,
                            display_index,
                            order_hint,
                            leading,
                            opens_temporal_unit,
                        } = step
                    {
                        if self.config.film_grain_enabled() {
                            let prev = self.last_coded.as_ref().ok_or(Error::Unsupported {
                                what: "a show-existing frame without its source frame",
                            })?;
                            let (resized_prev, resized_orig) = if let Some((w, h)) = self
                                .config
                                .scheduled_dimensions(display_index)
                                .filter(|&dims| dims != (self.config.width, self.config.height))
                            {
                                let resize = |frame: &SourceFrame| {
                                    frame.resized_to(self.lookahead.backend, (w, h), &self.config)
                                };
                                (
                                    Some(resize(prev)?),
                                    self.last_coded_original.as_ref().map(resize).transpose()?,
                                )
                            } else {
                                (None, None)
                            };
                            let grain_prev = resized_prev.as_ref().unwrap_or(prev);
                            let grain_orig =
                                resized_orig.as_ref().or(self.last_coded_original.as_ref());
                            self.coder
                                .plan_grain(&step, GrainInput::new(grain_prev, grain_orig))?;
                        }
                        self.emit_show_existing(
                            slot,
                            order_hint,
                            ShowExistingFlags {
                                leading,
                                opens_temporal_unit,
                            },
                            display_index,
                        )?;
                        continue;
                    }
                    if change_row {
                        self.change_row()?;
                        continue;
                    }
                    if ended
                        && self.ready.is_empty()
                        && (self.ledger.reserved_count() != 0
                            || !self.clock.is_balanced()
                            || !self.clock.matches_ledger(&self.ledger)
                            || self.reservoir.as_ref().is_some_and(|r| r.pending() != 0))
                    {
                        return Err(Error::Unsupported {
                            what: "unresolved rate-control accounting at stream drain",
                        });
                    }
                    break;
                };
                if self.row.overlap && !scene {
                    self.extend_run(ended)?;
                } else {
                    self.start_mini_gop(len)?;
                }
            }
        }
        Ok(self.ready.pop_front())
    }

    /// Whether a frame on the line waits as long as [`Self::packet_delay`] says.
    fn is_due(&self) -> bool {
        let received = self.planner.next_display() + self.pending.len() as u64;
        self.row.flight.is_due(received)
    }

    /// Stops the encoder after `error`; a cancelled encoder reports the cancel.
    pub(crate) fn fail(&mut self, error: Error) -> Error {
        self.state = State::Failed;
        self.cancel.check().err().unwrap_or(error)
    }

    /// When no base frame of [`Self::coding`] is left, drops its coded frames
    /// before the first one left, and returns the number of frames it still holds.
    fn release_coded_frames(&mut self) -> Option<usize> {
        let run = self.coding.as_mut()?;
        if run.steps_left().iter().any(GopStep::is_base) {
            return None;
        }
        let first = run.first_left()?;
        run.steps.drain(..core::mem::take(&mut run.position));
        let done = usize::try_from(first.saturating_sub(run.first)).ok()?;
        if done > 0 {
            run.first = first;
            self.last_coded = run.frames.drain(..done).next_back();
            self.last_coded_original = if run.originals.is_empty() {
                None
            } else {
                run.originals.drain(..done).next_back()
            };
        }
        self.lookahead
            .retain_from(self.planner.next_display(), first);
        Some(run.frames.len())
    }

    /// The frames of the lookahead after those in [`Self::coding`].
    fn lookahead_left(&self) -> usize {
        let held = self.coding.as_ref().map_or(0, |run| run.frames.len());
        self.row.lookahead_frames.saturating_sub(held)
    }

    /// Plans the next mini-GOP before the next scene into
    /// [`Self::coding`], and more of them while the lookahead then has more
    /// frames left than the longest one. They code in one wave.
    fn extend_run(&mut self, ended: bool) -> Result<()> {
        loop {
            self.planner.set_window(self.lookahead_left());
            if self.planner.starts_scene() {
                return Ok(());
            }
            let Some(len) = self.planner.next_len(self.pending.len(), ended) else {
                return Ok(());
            };
            self.start_mini_gop(len)?;
            if self.lookahead_left() <= self.planner.mini_gop_size() + FRAMES_AFTER_BASE {
                return Ok(());
            }
        }
    }

    /// Plans at least `min_frames` (and at least `lookahead_frames`) queued
    /// frames, runs the temporal model over the plan, and hands the window to
    /// the rate controller. Coding starts only with a full window or after the
    /// flush, so the window does not depend on how the caller interleaves sends
    /// and receives.
    fn plan_window(&mut self, min_frames: usize) -> Result<()> {
        let mut planner = self.planner.clone();
        let window = self.planner.window().max(min_frames);
        let mut remaining = self.pending.len().min(window);
        let mut plan = Vec::new();
        let mut cuts = Vec::new();
        let (mut planned, mut steps_count) = (0, 0usize);
        let dynamic = self.row.dynamic_mini_gop;
        let plans_bits =
            self.rc_request.has_target_bitrate() || self.rate_control.is_buffer_limited();
        let two_steps = dynamic && !plans_bits;
        let few = usize::from(two_steps && self.pending.len() >= window) * FRAMES_AFTER_BASE;
        while (steps_count < 2 || !two_steps)
            && let Some(mut len) = planner.next_span(remaining, planned == 0 || remaining > few)
        {
            if planned == 0 {
                len = len.min(min_frames).max(usize::from(min_frames > 0));
                if len != min_frames && min_frames <= remaining {
                    len = min_frames;
                }
            } else {
                if dynamic && len > 4 && planner.next_key() != planner.next_display() {
                    len = self.choose_mini_gop_len(&planner, len);
                }
                len = planner.len_off_flash(len);
            }
            steps_count += usize::from(!planner.starts_scene());
            let next_at = planner.next_display();
            if planner.is_scene_cut(next_at) {
                cuts.push(next_at);
            }
            let added = planner.plan(len)?;
            plan.extend(added.into_iter().filter_map(|step| match step {
                GopStep::Code(frame) if frame.mlayer == EmbeddedLayerId::BASE => Some(frame),
                _ => None,
            }));
            remaining -= len;
            planned += len;
        }
        let drained = planned >= self.pending.len();
        let ended = planner.window_ends_at_scene() || (drained && self.pending.len() < window);
        let flushed = drained && self.state == State::Flushed;
        let layered = self.planner.mini_gop_size() > 1;
        let low_delay = self.planner.low_delay_hierarchy();
        let goes_on = !ended && (layered || (low_delay && !flushed));
        let is_verified = self.rc_request.extent.verified_total().is_some();
        let window_extent =
            if flushed && ended && (is_verified || self.pending.len() <= min_frames.max(1)) {
                StreamExtent::Drained(planner.next_display())
            } else {
                self.rc_request.extent
            };
        let conserved_budget = self.sync_ledger_extent(window_extent);
        let plan_end = planner.next_display();
        let queue_boundary = window_extent
            .verified_total()
            .map_or(!(flushed && drained), |total| plan_end < total);
        let end_of_group = planner.window_ends_at_scene() || (flushed && drained);
        let group_end = if end_of_group {
            plan_end
        } else {
            let key = planner.window_key();
            let cap = window_extent
                .verified_total()
                .or(self.config.frame_count_hint);
            cap.unwrap_or(key).min(key)
        };
        let next = self.planner.next_display();
        let first = self.coding.as_ref().map_or(next, |run| run.first);
        let coded_before = (next > self.seq_display_base).then(|| next - 1);
        let extra_q = u16::from(self.config.bit_depth.bits() - 8) * 24;
        let base = self.base_qindex_estimate();
        let base_q8 = base.saturating_sub(extra_q).min(255) as u8;
        let window_remaining = if ended {
            Some(0)
        } else {
            window_extent
                .verified_total()
                .map(|total| usize::try_from(total.saturating_sub(plan_end)).unwrap_or(usize::MAX))
        };
        let closed_loop_tpl = !self.lookahead.is_screen && self.row.closed_loop_tpl;
        let per_layer_noise = matches!(self.rc_request.goal, RateGoal::Quality { .. })
            || (closed_loop_tpl
                && self.row.tpl_pyramid
                && self.rate_control.window_base_qindex().is_some());
        let tpl_opts = tpl::TplOptions {
            dpb_multi_ref: self.row.tpl_pyramid,
            base_q8: Some(base_q8),
            base_q: Some(base),
            bit_depth: self.config.bit_depth,
            per_layer_noise,
            closed_loop_tpl,
            deep_block_tpl: self.row.deep_block_tpl,
            window_remaining,
            layered,
            low_delay,
            goes_on,
            noise: tpl::quantization_noise(base, self.config.bit_depth),
            xpsnr_aq: self.row.xpsnr_aq,
        };
        let mut model = tpl::analyze(&mut self.lookahead, &plan, coded_before, tpl_opts);
        if !self.rc_request.has_target_bitrate() && !self.lookahead.is_screen {
            self.visibility_level
                .move_frames(&mut model, self.row.xpsnr_aq);
        }
        self.cancel.check()?;
        if let Some(fields) = self.lookahead.fields() {
            self.coder.set_open_loop_motion(fields);
        }
        self.steady_frames
            .retain(|frame| (first..next).contains(frame));
        let steady = self.lookahead.steady_frames(&plan, coded_before);
        self.steady_frames.extend(steady);
        self.coder.set_steady_frames(self.steady_frames.clone());
        if self.coder.wants_global_motion() {
            let last_planned = self.coding.as_ref().and_then(|run| run.frames.last());
            let last_planned = last_planned.or(self.last_coded.as_ref()).map(Arc::as_ref);
            let pending = &self.pending;
            let sources = |display: u64| match display.checked_sub(next) {
                Some(index) => pending.get(usize::try_from(index).ok()?).map(Arc::as_ref),
                None => last_planned.filter(|_| display + 1 == next),
            };
            let lambda = crate::rd::Lambda::from_qindex(u32::from(base), self.config.bit_depth)
                .map_err(crate::intra_frame::coding("global motion lambda"))?
                .with_scale_pct(u16::from(self.row.lambda_pct));
            let sad_per_bit = lambda.sse_per_bit_q16().isqrt();
            let models = crate::global_motion::estimate(
                &mut self.lookahead,
                &plan,
                (
                    coded_before,
                    self.row.global_motion,
                    sad_per_bit,
                    self.row.global_motion_predict,
                ),
                &sources,
                &self.global_models,
                &mut self.global_pairs,
            );
            self.global_models.retain(|&(frame, _), _| frame >= first);
            self.global_pairs.retain(|&(frame, _), _| frame >= first);
            self.global_models.extend(models);
            self.coder.set_global_motion(self.global_models.clone());
            self.cancel.check()?;
        }
        self.block_importance
            .retain(|frame, _| (first..next).contains(frame));
        let max_size = (self.config.width, self.config.height);
        let is_screen = self.lookahead.is_screen;
        let scene = plan.first().map_or(0, |f| f.scene.end.saturating_sub(next));
        let scene = usize::try_from(scene).unwrap_or(usize::MAX);
        let mut sources = self.pending.iter().take(planned.min(scene));
        let repeated_rows = is_screen
            && matches!(self.rc_request.goal, RateGoal::Average { .. })
            && plan.first().is_some_and(GopFrame::is_intra)
            && sources.all(|f| f.mostly_repeated_rows());
        let window: Vec<FramePlanInfo> = plan
            .iter()
            .zip(model)
            .map(|(frame, model)| {
                let scaled = self
                    .config
                    .scheduled_dimensions(frame.display_index)
                    .is_some_and(|dims| dims != max_size);
                if !scaled && !model.block_importance.is_empty() {
                    self.block_importance
                        .insert(frame.display_index, model.block_importance);
                }
                let (frame_type, boost) = if frame.is_intra() {
                    (FrameType::Key, self.row.key_boost)
                } else {
                    (FrameType::Inter, 0)
                };
                let offset = if scaled { 0 } else { model.qindex_offset };
                let source = self.pending.get((frame.display_index - next) as usize);
                let (complexity, min_complexity) = source
                    .filter(|_| is_screen && frame_type == FrameType::Key)
                    .map_or((model.complexity, model.min_complexity), |source| {
                        crate::screen::key_complexity(self.lookahead.backend, source)
                    });
                let complexity = if scaled {
                    complexity
                } else {
                    let moved = u128::from(complexity) * u128::from(model.moved_complexity);
                    (moved / u128::from(model.complexity.max(1))) as u64
                };
                FramePlanInfo {
                    frame_index: frame.frame_index,
                    display_index: frame.display_index,
                    frame_type,
                    layer: frame.layer,
                    complexity,
                    min_complexity,
                    intra_complexity: model.intra_complexity,
                    qindex_offset: offset - boost,
                    bit_depth: self.config.bit_depth,
                    is_screen,
                    repeated_rows,
                    group_end: if frame.scene.end < planner.next_display() {
                        frame.scene.end
                    } else {
                        group_end
                    },
                    window_extent,
                    conserved_budget,
                    scene_cut: frame.is_intra() && cuts.contains(&frame.display_index),
                    queue_boundary,
                }
            })
            .collect();
        if self.row.tpl_delta_q > 0 || self.row.xpsnr_aq > 0 || self.row.psnr_aq > 0 {
            let (cols, rows) = self.lookahead.grid();
            self.coder.set_block_importance(tpl::BlockImportance {
                grid: (cols, rows, self.lookahead.block_luma()),
                strength: self.row.tpl_delta_q,
                xpsnr_aq: if self.row.xpsnr_aq > 0 {
                    self.row.xpsnr_aq
                } else {
                    self.row.psnr_aq
                },
                is_screen: self.lookahead.is_screen,
                deep_block_tpl: self.row.deep_block_tpl,
                frames: self.block_importance.clone(),
            });
        }
        let tip_hints: BTreeMap<u64, (u64, u64)> = plan
            .iter()
            .zip(&window)
            .filter(|(frame, _)| {
                !frame.is_intra() && frame.refresh_frame_flags == 0 && frame.show_frame
            })
            .map(|(frame, info)| {
                (
                    frame.display_index,
                    (info.complexity, info.intra_complexity),
                )
            })
            .collect();
        self.coder.set_tip_hints(tip_hints);
        self.screen_maps
            .retain(|&idx, _| (first..next).contains(&idx));
        if self.lookahead.is_screen {
            for frame in &plan {
                if let Some(map) = self.lookahead.screen_map(frame.display_index) {
                    self.screen_maps.insert(frame.display_index, map.clone());
                }
            }
        }
        self.coder.set_screen_maps(self.screen_maps.clone());
        let has_cycle = low_delay && self.rc_request.has_target_bitrate();
        if has_cycle && window.len() < LOW_DELAY_CYCLE {
            self.plan_cycle(planner, &window, !ended && !flushed)?;
        } else {
            self.rate_control.plan_window(&window);
        }
        self.window
            .retain(|info| (first..next).contains(&info.display_index));
        self.window.extend(window);
        Ok(())
    }

    /// Plans the bits of a whole low-delay cycle at its first frame. The later ones, which
    /// the window does not show yet, cost what the last frame of their layer did, and the
    /// plan of the cycle holds when they come.
    fn plan_cycle(
        &mut self,
        mut planner: GopPlanner,
        window: &[FramePlanInfo],
        goes_on: bool,
    ) -> Result<()> {
        for info in window.iter().filter(|f| f.frame_type == FrameType::Inter) {
            if let Some(last) = self.cycle.get_mut(usize::from(info.layer)) {
                *last = Some(*info);
            }
        }
        let Some(&first) = window.first().filter(|first| first.layer == 0) else {
            return Ok(());
        };
        planner.hide_beyond_window();
        let mut cycle = window.to_vec();
        while goes_on && cycle.len() < LOW_DELAY_CYCLE {
            let steps = planner.plan(1)?;
            let Some(frame) = steps.into_iter().find_map(|step| match step {
                GopStep::Code(frame) if frame.display_index < first.group_end => Some(frame),
                _ => None,
            }) else {
                break;
            };
            let like = self.cycle.get(usize::from(frame.layer)).copied().flatten();
            cycle.push(FramePlanInfo {
                frame_index: frame.frame_index,
                display_index: frame.display_index,
                layer: frame.layer,
                group_end: first.group_end,
                ..like.unwrap_or(FramePlanInfo {
                    frame_type: FrameType::Inter,
                    complexity: (first.complexity / 4).max(first.min_complexity),
                    qindex_offset: tpl::qindex_offset(0, &frame, 0, true, None) as i16,
                    ..first
                })
            });
        }
        self.rate_control.plan_window(&cycle);
        Ok(())
    }

    /// Plans the next `len` queued frames, the next frames of the plan, as
    /// the mini-GOP that codes after the frames left in [`Self::coding`].
    fn start_mini_gop(&mut self, mut len: usize) -> Result<()> {
        if self.row.dynamic_mini_gop
            && len > 4
            && self.planner.next_key() != self.planner.next_display()
        {
            let planner = self.planner.clone();
            len = planner.len_off_flash(self.choose_mini_gop_len(&planner, len));
        }
        self.plan_window(len)?;
        let first = self.planner.next_display();
        if first == self.seq_display_base
            && let Some(frame) = self.pending.front()
        {
            let original = self.pending_originals.front();
            self.coder
                .start_sequence(GrainInput::new(frame, original))?;
        }
        for (display_index, frame) in (first..).zip(self.pending.iter().take(len)) {
            self.pending_outputs
                .insert(display_index, (frame.pts(), FrameType::Inter, false));
        }
        let steps = self.planner.plan(len)?;
        let run = self.coding.get_or_insert_with(|| MiniGop {
            frames: Vec::new(),
            originals: Vec::new(),
            first,
            steps: Vec::new(),
            position: 0,
            launched: 0,
        });
        run.steps.extend(steps);
        run.frames.extend(self.pending.drain(..len));
        if self.config.denoise_noise_level > 0 {
            run.originals.extend(self.pending_originals.drain(..len));
        }
        Ok(())
    }

    /// `max_len` frames, or fewer when the base frame of such a mini-GOP is too
    /// far from the last one: the next smaller power of two while inter prediction
    /// loses against intra in too many of its blocks.
    fn choose_mini_gop_len(&mut self, planner: &GopPlanner, max_len: usize) -> usize {
        let anchor = planner.next_display().saturating_sub(1);
        let (shortest, max_intra_percent) = if self.lookahead.is_screen {
            (4, 15)
        } else {
            (8, 35)
        };
        let mut len = max_len;
        while len > shortest
            && let Some(percent) = self.lookahead.intra_percent(anchor + len as u64, anchor)
            && percent >= max_intra_percent
        {
            len = len.div_ceil(2).next_power_of_two();
        }
        len
    }

    /// Emits a show-existing frame step and finishes its temporal unit packet.
    fn emit_show_existing(
        &mut self,
        slot: u32,
        order_hint: Option<u32>,
        flags: ShowExistingFlags,
        display_index: u64,
    ) -> Result<()> {
        let unit = self
            .coder
            .show_existing_frame(slot, order_hint, flags, display_index)?;
        let bits = unit.len() as u64 * 8;
        if let Some(reservoir) = &mut self.reservoir {
            reservoir.add(bits, false).map_err(|_| Error::Unsupported {
                what: "reservoir rejected show-existing frame",
            })?;
        }
        match order_hint {
            Some(_) => self.rate_control.update_repeat(bits, display_index),
            None => self.rate_control.update_show_existing(bits),
        }
        self.clock.record_show_existing(order_hint.is_some(), bits);
        self.tu_data.extend(unit);
        self.finish_temporal_unit(display_index)
    }

    /// Drains the reservoir, pads under CBR if needed, and pushes the
    /// finished temporal unit for `display_index` into [`Self::ready`].
    fn finish_temporal_unit(&mut self, display_index: u64) -> Result<()> {
        if let Some(reservoir) = &mut self.reservoir {
            let overflow = reservoir.overflow_on_next_tick();
            let pad_bits = if self.rc_request.buffer.is_some_and(|b| b.padding) && overflow > 0 {
                let padding = encode_padding_obu_in_xlayer(
                    overflow.div_ceil(8) as usize,
                    ExtendedLayerId::from_bits(self.config.extended_layer),
                )
                .map_err(|source| Error::Coding {
                    stage: "padding",
                    source: Box::new(source),
                })?;
                let bits = padding.len() as u64 * 8;
                self.rate_control.update_padding(bits);
                self.clock.record_padding(bits);
                self.tu_data.extend(padding);
                bits
            } else {
                0
            };
            reservoir
                .finish_next(pad_bits, false)
                .map_err(|_| Error::Unsupported {
                    what: "reservoir failed to close temporal unit",
                })?;
        }
        let packet_bits = self.tu_data.len() as u64 * 8;
        if !self.clock.close_temporal_unit(packet_bits) {
            return Err(Error::Unsupported {
                what: "temporal unit payload diverged from accounting clock",
            });
        }
        let (pts, frame_type, random_access) =
            self.pending_outputs
                .remove(&display_index)
                .ok_or(Error::Unsupported {
                    what: "an output outside its planned frames",
                })?;
        self.packets += 1;
        self.ready.push_back(Packet {
            data: core::mem::take(&mut self.tu_data),
            display_index,
            pts,
            frame_type,
            random_access,
            stats: core::mem::take(&mut self.tu_stats),
        });
        Ok(())
    }

    /// `mini_gop` while it has more waves; else keeps what the next one reads.
    fn next_wave_of(&mut self, mut mini_gop: MiniGop) -> Option<MiniGop> {
        if mini_gop.position < mini_gop.steps.len() {
            return Some(mini_gop);
        }
        let next = self.planner.next_display();
        self.lookahead.retain_from(next, next);
        self.last_coded = mini_gop.frames.pop();
        self.last_coded_original = mini_gop.originals.pop();
        None
    }

    /// The most bits that the frame `plan` may take when `later` hidden and
    /// shown frames follow in its unit: what fits the [`Reservoir`] and the
    /// limit of the rate controller. `None` without either.
    fn frame_room(&self, plan: &GopFrame, later: (u64, u64)) -> Option<u64> {
        let buffer = self.reservoir.as_ref().map(|r| r.room(later));
        let info = plan_info(&self.window, plan);
        let limit = info.and_then(|info| self.rate_control.frame_limit(&info));
        buffer.into_iter().chain(limit).min()
    }

    /// The temporally filtered source of each `(plan, qp)` of a wave of the
    /// mini-GOP `frames`, whose first display index is `first`. The filter
    /// reads the frames of the lookahead window, so the output does not depend
    /// on how the caller interleaves sends and receives.
    fn temporal_filter(
        &self,
        planned: &[(GopFrame, u16)],
        frames: &[Arc<SourceFrame>],
        first: u64,
    ) -> Vec<Option<SourceFrame>> {
        let (pending, last_coded) = (&self.pending, &self.last_coded);
        let end = first + self.row.lookahead_frames.max(frames.len()) as u64;
        let sources = |display: u64| match display.checked_sub(first) {
            Some(index) if display < end => {
                let index = usize::try_from(index).ok()?;
                frames
                    .get(index)
                    .or_else(|| pending.get(index.checked_sub(frames.len())?))
                    .map(Arc::as_ref)
            }
            Some(_) => None,
            None => last_coded.as_deref().filter(|_| display + 1 == first),
        };
        let subsampling = [
            self.config.chroma.subsampling_x(),
            self.config.chroma.subsampling_y(),
        ];
        let pool = self.coder.pool();
        let boost = self.config.film_grain && self.config.denoise_noise_level == 0;
        planned
            .iter()
            .map(|(plan, qp)| {
                if plan.mlayer.get() > 0 {
                    return None;
                }
                let base_est = self.base_qindex_estimate();
                let eff_qp = (*qp).max(base_est);
                let noise = tpl::quantization_noise(eff_qp, self.config.bit_depth);
                crate::temporal_filter::filter_frame_boosted(
                    &self.lookahead,
                    &sources,
                    plan,
                    noise,
                    self.row.temporal_filter,
                    subsampling,
                    pool.as_ref(),
                    boost,
                )
            })
            .collect()
    }

    fn frame_qp(&mut self, gop_frame: &GopFrame) -> Result<u16> {
        if gop_frame.mlayer.get() > 0 {
            let base = self.last_qindex.unwrap_or(Config::DEFAULT_QP);
            let delta = (base / 4).clamp(1, 24);
            return Ok(base.saturating_sub(delta).max(1));
        }
        let plan = plan_info(&self.window, gop_frame).ok_or(Error::Unsupported {
            what: "a frame outside its lookahead window",
        })?;
        let qindex = self.rate_control.frame_qp(&plan).clamp(
            u16::from(!self.config.is_lossless()),
            max_qindex(self.config.bit_depth),
        );
        self.last_qindex = Some(qindex);
        Ok(qindex)
    }

    /// The qindex that the frame offsets apply to.
    pub(crate) fn base_qindex_estimate(&self) -> u16 {
        let previous = self.rate_control.window_base_qindex().or(self.last_qindex);
        let depth = self.config.bit_depth;
        let max = max_qindex(depth);
        let screen = self.lookahead.is_screen && !self.rc_request.custom_controller;
        match (self.rc_request.goal, self.rc_request.buffer, previous) {
            (_, _, Some(base)) if self.rc_request.custom_controller => base,
            (RateGoal::FixedQp { qp }, _, _) => qp,
            (RateGoal::Quality { crf }, None, _) | (RateGoal::Quality { crf }, Some(_), None) => {
                Crf { crf }.base_qindex(depth)
            }
            (_, _, Some(base)) => base.min(max),
            (RateGoal::Average { .. }, _, None) if screen => {
                let eight = max_qindex(BitDepth::Eight);
                max - eight + eight / 2
            }
            _ => max / 2,
        }
    }

    /// Counts a coded frame and reports its statistics to the rate controller
    /// and the stats sink.
    fn record(&mut self, plan: &GopFrame, stats: &FrameStats, is_tip_output: bool) -> Result<()> {
        self.frames_coded += 1;
        let is_base = plan.mlayer == EmbeddedLayerId::BASE;
        if self.rc_request.is_unconstrained_quality() {
            self.ledger
                .record_unreserved(plan.frame_index, stats.bits as i128);
        } else {
            self.ledger
                .attempt(plan.frame_index, stats.bits as i128, true, false, 0)
                .map_err(|_| Error::Unsupported {
                    what: "inconsistent rate-control commit accounting",
                })?;
        }
        self.clock.record_coded(is_base, stats.bits);
        if !self.clock.matches_ledger(&self.ledger) {
            return Err(Error::Unsupported {
                what: "coded bits diverged from ledger commits",
            });
        }
        if !is_base {
            self.rate_control.update_show_existing(stats.bits);
        } else if is_tip_output {
            self.rate_control.update_tip_output(stats);
        } else {
            self.rate_control.update(stats);
        }
        if let Some(sink) = &mut self.stats_sink {
            sink(stats);
        }
        Ok(())
    }

    /// Adds the OBUs `unit` of the frame that `step` coded to the packet, and
    /// finishes the packet when the step outputs a frame.
    fn output_frame(&mut self, step: &GopStep, stats: FrameStats, unit: Vec<u8>) -> Result<()> {
        self.tu_stats.push(stats);
        if let GopStep::Code(plan) = step
            && plan.mlayer == EmbeddedLayerId::BASE
            && let Some(entry) = self.pending_outputs.get_mut(&plan.display_index)
        {
            entry.1 = plan.frame_type;
            entry.2 = plan.frame_type == FrameType::Key && !plan.open_loop;
        }
        self.tu_data.extend(unit);
        match step.output() {
            Some(display_index) => self.finish_temporal_unit(display_index),
            None => Ok(()),
        }
    }
}

/// The statistics of `coded`, the frame `source` coded as `plan` at `qp`.
fn frame_stats(
    backend: Option<splot_core::simd::SimdBackend>,
    source: &SourceFrame,
    plan: &GopFrame,
    qp: u16,
    coded: &CodedFrame,
) -> Result<FrameStats> {
    let pair = source.depth_views().zip(coded.recon.as_ref());
    let quality = by_depth!(pair.map_err(coding("frame error"))?, (planes, recon) => {
        let recon = [PlaneId::Y, PlaneId::U, PlaneId::V].map(|id| Some(recon.plane(id)?.as_plane_ref()));
        Quality::of_planes(backend, source.activity.as_deref(), source.bit_depth(), planes, recon)?
    });
    let ([xpsnr_y, xpsnr_u, xpsnr_v], [psnr_y, psnr_u, psnr_v]) = (quality.xpsnr, quality.psnr);
    Ok(FrameStats {
        frame_index: plan.frame_index,
        display_index: plan.display_index,
        pts: source.pts(),
        qp,
        bits: coded.temporal_unit.len() as u64 * 8,
        xpsnr_y,
        xpsnr_u,
        xpsnr_v,
        psnr_y,
        psnr_u,
        psnr_v,
    })
}

/// The values that the encoder reads from the preset row of the sequence.
struct RowSettings {
    lookahead_frames: usize,
    /// The preset's `tpl_delta_q` strength in percent.
    tpl_delta_q: u8,
    /// The preset's `xpsnr_aq` strength in percent.
    xpsnr_aq: u8,
    /// The preset's `psnr_aq` strength in percent.
    psnr_aq: u8,
    lambda_pct: u8,
    tpl_pyramid: bool,
    closed_loop_tpl: bool,
    deep_block_tpl: bool,
    dynamic_mini_gop: bool,
    /// Whether the waves of two mini-GOPs overlap; see [`overlaps`].
    overlap: bool,
    /// The frames that are planned and not output.
    flight: Flight,
    /// The preset's `global_motion` estimator level.
    global_motion: u8,
    global_motion_predict: bool,
    /// The preset's temporal filter frames and strengths of key and base frames.
    temporal_filter: [(u8, u8); 2],
    /// The [`PresetParams::key_qindex_boost`] of the coded size.
    key_boost: i16,
}

/// The parts of an [`Encoder`] that depend on the preset row of the sequence.
struct RowSetup {
    coder: IntraFrameCoder,
    planner: GopPlanner,
    lookahead: Lookahead,
    settings: RowSettings,
}

impl RowSetup {
    /// The frames code on the line `shared`, whose background work the pool of `coder` does.
    #[cold]
    fn new(
        (config, coded): (&Config, &Config),
        params: &PresetParams,
        coder: IntraFrameCoder,
        (rc, tpl_pyramid): (&RateRequest, bool),
        (cancel, shared): (&CancelToken, Arc<flight::Shared>),
        backend: Option<splot_core::simd::SimdBackend>,
    ) -> Result<Self> {
        let key = PresetContext {
            frame: FrameKind::Key,
            resolution: ResolutionClass::of(coded.width, coded.height),
            ..PresetContext::default()
        };
        let pool = coder.pool();
        let mut lookahead = Lookahead::with_backend(coded, params, pool.clone(), backend);
        lookahead.cancel = cancel.clone();
        let lookahead_frames = lookahead_frames(rc, config, params, tpl_pyramid);
        let held = flight::held_frames(config, params, rc)?;
        let ahead = flight::independent(config, params, rc);
        Ok(Self {
            coder,
            planner: gop_planner_with_pyramid(rc, config, params, tpl_pyramid)?,
            lookahead,
            settings: RowSettings {
                lookahead_frames,
                tpl_delta_q: params.tpl_delta_q,
                xpsnr_aq: params.xpsnr_aq,
                psnr_aq: params.psnr_aq,
                lambda_pct: params.lambda_pct,
                tpl_pyramid,
                closed_loop_tpl: params.same_ref_modes,
                deep_block_tpl: params.delta_q_res <= 1 && params.mini_gop_size >= 16,
                dynamic_mini_gop: can_adapt_mini_gop(rc, config, params, tpl_pyramid),
                overlap: overlaps(config, params, rc),
                flight: Flight::new((shared, ahead, lookahead_frames + held), cancel, pool),
                global_motion: params.global_motion,
                global_motion_predict: params.global_motion_predict,
                temporal_filter: [FrameKind::Key, FrameKind::Base].map(|frame| {
                    let context = PresetContext { frame, ..key };
                    (params.tf_frames.at(context), params.tf_strength.at(context))
                }),
                key_boost: i16::from(params.key_qindex_boost.at(key)),
            },
        })
    }
}

/// The frames of a low-delay cycle.
const LOW_DELAY_CYCLE: usize = 4;

/// The setup of the first row of `presets` and, with [`ContentClass::Auto`], of
/// the screen-content row, on one worker pool.
#[cold]
fn row_setups(
    backend: Option<splot_core::simd::SimdBackend>,
    (config, coded): (&Config, &Config),
    [normal, screen]: &[PresetParams; 2],
    seq_header_id: u8,
    rc: &RateRequest,
    (cancel, progress): &(CancelToken, Progress),
) -> Result<(RowSetup, Option<Box<RowSetup>>)> {
    let flight = Arc::<flight::Shared>::default();
    let pool = crate::intra_frame::worker_pool(config, Some(flight.background()))?;
    let setup = |params: &PresetParams, is_screen| {
        let mut coder =
            IntraFrameCoder::from_preset(coded, params, pool.clone(), seq_header_id, backend)?;
        coder.cancel = cancel.clone();
        coder.progress = progress.clone();
        let tpl_pyramid = effective_tpl_pyramid(rc, config, params);
        let rate_control = (rc, tpl_pyramid);
        let mut setup = RowSetup::new(
            (config, coded),
            params,
            coder,
            rate_control,
            (cancel, Arc::clone(&flight)),
            backend,
        )?;
        setup.lookahead.is_screen = is_screen;
        let plans_frames_alone = rc.custom_controller || rc.evidence.has_differential_first_pass;
        if is_screen || rc.has_target_bitrate() && plans_frames_alone {
            setup.planner = setup.planner.with_low_delay_hierarchy(false);
        }
        Ok::<_, Error>(setup)
    };
    let first = setup(normal, config.content_class == ContentClass::Screen)?;
    let other = (config.content_class == ContentClass::Auto)
        .then(|| setup(screen, true).map(Box::new))
        .transpose()?;
    Ok((first, other))
}

/// The coding-order planner of `config` with the preset `params`.
pub(crate) fn gop_planner(config: &Config, params: &PresetParams) -> Result<GopPlanner> {
    let rc = RateRequest::from_config(config);
    gop_planner_with_pyramid(&rc, config, params, params.tpl_pyramid)
}

fn base_mini_gop_size_for(rc: &RateRequest, config: &Config, params: &PresetParams) -> u8 {
    if config.embedded_layers > 1 {
        1
    } else if rc.has_target_bitrate() {
        params.bitrate_mini_gop_size.min(rc.buffer_mini_gop_size())
    } else {
        params.mini_gop_size
    }
}

pub(crate) fn base_mini_gop_size(config: &Config, params: &PresetParams) -> u8 {
    base_mini_gop_size_for(&RateRequest::from_config(config), config, params)
}

fn effective_tpl_pyramid(rc: &RateRequest, config: &Config, params: &PresetParams) -> bool {
    params.tpl_pyramid && !rc.custom_controller && base_mini_gop_size_for(rc, config, params) > 2
}

fn can_adapt_mini_gop(
    rc: &RateRequest,
    config: &Config,
    params: &PresetParams,
    tpl_pyramid: bool,
) -> bool {
    !rc.custom_controller
        && tpl_pyramid
        && !config.decoder_model
        && config.embedded_layers <= 1
        && params.intra_only == 0
        && params.switch_frames == 0
        && params.max_tlayer_id == 0
        && !params.sef_repeat
        && params.ref_slots() >= 6
}

/// The most frames that a mini-GOP of VBR and CBR grows to. They pick one base
/// qindex per mini-GOP, so they get shorter ones than constant quality.
const BITRATE_MINI_GOP_FRAMES: u8 = 16;

/// The most frames that a mini-GOP grows to, `None` when it keeps the size of
/// the preset.
fn longest_mini_gop(
    rc: &RateRequest,
    config: &Config,
    params: &PresetParams,
    tpl_pyramid: bool,
) -> Option<u8> {
    let base = base_mini_gop_size_for(rc, config, params);
    let longest = base.max(if rc.has_target_bitrate() {
        BITRATE_MINI_GOP_FRAMES.min(rc.buffer_mini_gop_size())
    } else {
        32
    });
    (base > 2
        && can_adapt_mini_gop(rc, config, params, tpl_pyramid)
        && params.ref_slots() >= params.required_slots(longest))
    .then_some(longest)
}

fn gop_planner_with_pyramid(
    rc: &RateRequest,
    config: &Config,
    params: &PresetParams,
    tpl_pyramid: bool,
) -> Result<GopPlanner> {
    let longest = longest_mini_gop(rc, config, params, tpl_pyramid);
    let mini_gop_size = longest.unwrap_or_else(|| base_mini_gop_size_for(rc, config, params));
    let switch_kind = crate::gop::SwitchKind::from_preset(params.switch_type)?;
    let max_tlayer_id = if config.single_picture {
        0
    } else {
        params.max_tlayer_id
    };
    let order_hint_bits = crate::config::required_order_hint_bits(
        config.keyint.get(),
        max_tlayer_id,
        params.switch_type,
    );
    Ok(GopPlanner::new(config.keyint, mini_gop_size)
        .with_ref_slots(params.ref_slots())
        .with_order_hint_bits(order_hint_bits)?
        .with_intra_only(params.intra_only)
        .with_open_loop_key(params.open_loop_key)
        .with_switch_frames(params.switch_frames, switch_kind)
        .with_implicit_output(params.implicit_output)
        .with_sef_repeat(params.sef_repeat)
        .with_max_tlayer_id(max_tlayer_id)
        .with_min_keyint(if config.scene_cut {
            config.min_keyint
        } else {
            Some(config.keyint)
        })
        .with_embedded_layers(config.embedded_layers)
        .with_reference_layers(reference_layers(rc, config, params))
        .with_free_siblings(overlaps(config, params, rc))
        .with_adapt_ref_layers(longest.is_some())
        .with_bru(config.bru))
}

/// The [`PresetParams::reference_layers`] of a stream. A bitrate controller
/// needs the size of each mini-GOP before the next, temporal layers need the
/// whole pyramid, repeats have their own plan, and an open-loop key or a switch
/// frame ends the references of the frames that a run codes next to it: these
/// have no limit.
const fn reference_layers(rc: &RateRequest, config: &Config, params: &PresetParams) -> u8 {
    if rc.has_unbounded_quality_goal()
        && config.embedded_layers <= 1
        && params.mini_gop_size > 1
        && params.max_tlayer_id == 0
        && params.open_loop_key == 0
        && params.switch_frames == 0
        && !params.sef_repeat
    {
        params.reference_layers
    } else {
        u8::MAX
    }
}

/// Whether the waves of two mini-GOPs overlap, see [`MiniGop`], with
/// [`GopPlanner::with_free_siblings`]: under a limit of [`reference_layers`], unless
/// the result of a wave changes the next wave. It does for a custom rate
/// controller, for the [`crate::warp::WarpGate`] of `warp = 3` and for bridge
/// frames.
pub(crate) fn overlaps(config: &Config, params: &PresetParams, rc: &RateRequest) -> bool {
    !rc.custom_controller
        && params.warp < 3
        && !config.bridge_frames
        && reference_layers(rc, config, params) != u8::MAX
}

/// The lookahead of VBR and CBR at every key interval: three of their longest
/// mini-GOPs and ten more frames. Their rate controllers plan all of it.
fn bitrate_lookahead_frames(rc: &RateRequest, config: &Config, params: &PresetParams) -> usize {
    3 * usize::from(base_mini_gop_size_for(rc, config, params).max(BITRATE_MINI_GOP_FRAMES)) + 10
}

/// The frames after the last base frame that overlapping mini-GOPs show to the temporal
/// filter and the scene cuts. Only the end of the input makes them a mini-GOP.
const FRAMES_AFTER_BASE: usize = 4;

/// The frames the encoder queues before it plans: the preset's
/// `lookahead_frames`, and at least two mini-GOPs under a limit of
/// [`reference_layers`]. When their waves overlap, one mini-GOP waits while the
/// next is planned, which then sees [`FRAMES_AFTER_BASE`] too. With a target
/// bitrate and hidden frames, [`bitrate_lookahead_frames`] if that is more.
fn lookahead_frames(
    rc: &RateRequest,
    config: &Config,
    params: &PresetParams,
    tpl_pyramid: bool,
) -> usize {
    let overlap = overlaps(config, params, rc);
    let after_base = if overlap { FRAMES_AFTER_BASE } else { 0 };
    let mini_gop_size = usize::from(params.mini_gop_size);
    let run = if reference_layers(rc, config, params) == u8::MAX {
        0
    } else {
        2 * mini_gop_size + after_base
    };
    let mut frames = run.max(usize::from(params.lookahead_frames));
    if rc.has_target_bitrate() && mini_gop_size > 1 {
        frames = frames.max(bitrate_lookahead_frames(rc, config, params));
    }
    if let Some(longest) = longest_mini_gop(rc, config, params, tpl_pyramid) {
        let longest = usize::from(longest);
        let next = if overlap { longest } else { longest / 2 };
        frames = frames.max(longest + next + after_base);
    }
    frames
}

fn rate_controller(config: &Config) -> Result<Box<dyn RateController + Send>> {
    RateRequest::from_config(config).build_controller(&config.first_pass)
}

/// What `window` has planned about `frame`.
fn plan_info(window: &[FramePlanInfo], frame: &GopFrame) -> Option<FramePlanInfo> {
    window
        .iter()
        .find(|info| info.display_index == frame.display_index)
        .copied()
}

/// The hidden and the shown frames coded after `steps[0]` in its temporal
/// unit, plus whether the temporal unit continues past the end of `steps`.
fn frames_later_in_unit(steps: &[GopStep]) -> ((u64, u64), bool) {
    let mut later = (0, 0);
    let Some((first, rest)) = steps.split_first() else {
        return (later, false);
    };
    if first.output().is_some() {
        return (later, false);
    }
    for step in rest {
        match *step {
            GopStep::Code(frame) => {
                if frame.show_frame {
                    later.1 += 1;
                } else {
                    later.0 += 1;
                }
            }
            GopStep::ShowExisting { .. } => {
                later.1 += 1;
            }
        }
        if step.output().is_some() {
            return (later, false);
        }
    }
    later.1 += 1;
    (later, true)
}

fn prepend_bytes(prefix: &[u8], unit: &mut Vec<u8>) {
    if !prefix.is_empty() {
        let mut combined = Vec::with_capacity(prefix.len() + unit.len());
        combined.extend_from_slice(prefix);
        combined.extend_from_slice(unit);
        *unit = combined;
    }
}

#[path = "flight.rs"]
mod flight;
use flight::Flight;

#[cfg(test)]
#[path = "encoder_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "encoder_sequence_change_tests.rs"]
mod sequence_change_tests;
