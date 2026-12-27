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
use splot_core::types::ExtendedLayerId;
use splot_recon::PlaneId;

use crate::cancel::CancelToken;
use crate::config::{Config, ContentClass, RateControlMode};
use crate::error::{Error, Result, coding};
use crate::frame::{SourceFrame, by_depth};
use crate::gop::{self, GopFrame, GopPlanner, GopStep, ShowExistingFlags};
use crate::grain::GrainInput;
use crate::intra_frame::IntraFrameCoder;
use crate::lookahead::Lookahead;
use crate::preset::{FrameKind, PresetContext, PresetParams, ResolutionClass};
use crate::progress::Progress;
use crate::rate_control::{
    Cbr, ConstantQp, Crf, DecoderBuffer, FramePlanInfo, FrameType, RateController, Vbr, coarser,
    max_qindex,
};
use crate::stats::FrameStats;
use crate::tpl;
use crate::trace::{
    Capture, CommittedFrame, DecisionTrace, DecisionTraceRequest, DecisionTraceStop, FrameAttempt,
    FrameOutcome, FrameSpec, FrameTrace,
};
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

/// The output of a [`FrameCoder`] for one frame.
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
    /// What [`FrameCoder::commit`] stores.
    pub(crate) reference: Option<CodedReference>,
    /// What the slots keep of `reference`, which it took, when another frame of
    /// the wave coded against the frame.
    pub(crate) settled: Option<Arc<crate::coded_state::SlotFrame>>,
    /// The header of a `TIP_FRAME_AS_OUTPUT` frame, which
    /// [`FrameCoder::commit`] records in place of `reference`.
    pub(crate) tip_output: Option<FrameHeaderCore>,
    /// The header and layers of a whole-frame inactive BRU frame
    /// (`use_bru = 1, bru_inactive = 1`), committed in place of `reference`.
    pub(crate) bru_inactive: Option<crate::coded_state::StoredFrame>,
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

/// Codes the frames and show-existing frames of the plan, in coding order.
pub(crate) trait FrameCoder {
    /// Starts the sequence at coding index `next_frame` and `display_index`.
    fn set_sequence_start(&mut self, _next_frame: u64, _display_index: u64) {}
    /// Codes each `(source, plan, qp)` of one wave, in coding order, against the
    /// committed references and the frames before it in the wave; a frame starts
    /// when its references are coded.
    fn encode_wave(&self, wave: &[(&SourceFrame, GopFrame, u16)]) -> Result<Vec<CodedFrame>>;
    /// Stores a frame of [`Self::encode_wave`] in the references, in coding order.
    fn commit(&mut self, frame: &mut CodedFrame) -> Result<()>;
    /// A temporal delimiter (when `opens_temporal_unit`), the metadata OBUs of
    /// the output frame `display_index` and the show-existing frame that
    /// outputs the frame in `slot`, with the explicit `order_hint` when given,
    /// as an `OBU_LEADING_SEF` when `leading`.
    fn show_existing_frame(
        &mut self,
        slot: u32,
        order_hint: Option<u32>,
        flags: ShowExistingFlags,
        display_index: u64,
    ) -> Result<Vec<u8>>;
    /// Makes the reference changes the decoder makes at the header of
    /// `first`, the first frame of a wave, before the wave codes: the end of
    /// the leading frames of an open-loop key frame at a regular frame
    /// (§ 5.18.1) and the restricted references of a restricted switch frame
    /// (§ 5.18.2).
    fn start_wave(&mut self, first: &GopFrame) -> Result<()>;
    /// Emits `OBU_BRIDGE_FRAME`s (plus a leading temporal delimiter when
    /// `plan.opens_temporal_unit`) before coding a down-scaled inter frame.
    fn emit_bridges(
        &mut self,
        _plan: &mut GopFrame,
        _target: splot_core::headers::frame::FrameSize,
        _protected_slots: u32,
    ) -> Result<Vec<u8>> {
        Ok(Vec::new())
    }
    /// Fits the sequence to `first`, the first frame in display order, before
    /// any frame is coded.
    fn start_sequence(&mut self, _first: GrainInput<'_>) -> Result<()> {
        Ok(())
    }
    /// Clears any per-wave prepared film grain state before preparing the next
    /// wave's frames and show-existing outputs in bitstream order.
    fn start_grain_wave(&mut self) {}
    /// Fits film grain state for an unfiltered coded frame before its wave
    /// runs, so temporal filtering does not smooth the modelled noise and slot
    /// updates remain deterministic across thread counts.
    fn prepare_frame_grain(&mut self, _input: GrainInput<'_>, _plan: &GopFrame) -> Result<()> {
        Ok(())
    }
    /// Fits film grain state for an unfiltered show-existing frame before its
    /// wave runs, in bitstream order relative to the wave's coded frames.
    fn prepare_sef_grain(
        &mut self,
        _input: GrainInput<'_>,
        _slot: u32,
        _leading: bool,
    ) -> Result<()> {
        Ok(())
    }
    /// Receives the block importances of the next frames to code, which
    /// replace the previous ones.
    fn set_block_importance(&mut self, _importance: tpl::BlockImportance) {}
    /// Whether the coder codes global motion models.
    fn wants_global_motion(&self) -> bool {
        false
    }
    /// Receives the global motion models of the next frames to code, which
    /// replace the previous ones.
    fn set_global_motion(&mut self, _models: crate::global_motion::GlobalModels) {}
    /// Receives the open-loop motion of the next frames to code, which
    /// replaces the previous one.
    fn set_open_loop_motion(&mut self, _motion: crate::lookahead::OpenLoopMotion) {}
    /// Receives the display indices of the next frames to code that need no
    /// BAWP, which replace the previous ones.
    fn set_steady_frames(&mut self, _frames: Vec<u64>) {}
    /// The worker pool the coder runs on, which the lookahead shares.
    fn pool(&self) -> Option<splot_parallel::WorkerPool> {
        None
    }
    /// The coder that can start sections; `None` codes one section at a time.
    fn as_intra(&mut self) -> Option<&mut IntraFrameCoder> {
        None
    }
    /// Receives what the next frames collect for the decision trace.
    fn set_decision_trace(&mut self, _trace: Option<FrameSpec>) {}
}

/// The mini-GOPs in coding: [`Encoder::receive_packet`] codes them one wave at a
/// time. With [`RowSettings::overlap`] the frames after the last base frame code
/// in one wave with the next mini-GOPs. The steps of a whole mini-GOP go on the
/// line of [`flight`] where the frames code in the background; it stays here as
/// long as in the waves, so that the next plan is the same.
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

impl MiniGop {
    fn steps_left(&self) -> &[GopStep] {
        self.steps.get(self.position..).unwrap_or(&[])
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
    coder: Box<dyn FrameCoder + Send>,
    rate_control: Box<dyn RateController + Send>,
    custom_rate_control: bool,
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
    /// The global motion models of the planned frames.
    global_models: crate::global_motion::GlobalModels,
    /// The pairs of planned frames that the global motion search is done with.
    global_pairs: crate::global_motion::SearchedPairs,
    /// The [`Lookahead::steady_frames`] of the planned frames.
    steady_frames: Vec<u64>,
    /// The last frame qindex, which estimates the next ones.
    last_qindex: Option<u16>,
    /// The decoder buffer of [`RateControlMode::CappedCrf`] and [`RateControlMode::Cbr`].
    buffer: Option<DecoderBuffer>,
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
        config: Config,
        presets: &[PresetParams; 2],
        rate_control: Box<dyn RateController + Send>,
        custom_rate_control: bool,
    ) -> Result<Self> {
        let resized = config.resized();
        let handles = (CancelToken::default(), Progress::default());
        let rows = row_setups(
            crate::simd_backend(),
            (&config, resized.as_ref().unwrap_or(&config)),
            presets,
            0,
            custom_rate_control,
            &handles,
        )?;
        let rate_control = (rate_control, custom_rate_control);
        Ok(Self::with_rows(
            (config, *presets),
            resized,
            rows,
            rate_control,
            handles,
        ))
    }

    /// The encoder with `wrap` around the frame coder of each preset row.
    #[cfg(test)]
    pub(crate) fn with_wrapped_coders(
        mut self,
        wrap: impl Fn(Box<dyn FrameCoder + Send>) -> Box<dyn FrameCoder + Send>,
    ) -> Self {
        self.coder = wrap(self.coder);
        self.other = self.other.map(|mut row| {
            row.coder = wrap(row.coder);
            row
        });
        self
    }

    #[cfg(test)]
    pub(crate) fn with_coder(config: Config, coder: Box<dyn FrameCoder + Send>) -> Result<Self> {
        let params = config.override_preset(config.preset.params())?;
        let tpl_pyramid = effective_tpl_pyramid(&config, &params, false);
        Self::with_coder_tpl_pyramid(config, coder, tpl_pyramid)
    }

    #[cfg(test)]
    pub(crate) fn with_coder_tpl_pyramid(
        config: Config,
        coder: Box<dyn FrameCoder + Send>,
        tpl_pyramid: bool,
    ) -> Result<Self> {
        let rate_control = rate_controller(&config)?;
        let params = config.override_preset(config.preset.params())?;
        let resized = config.resized();
        let handles = (CancelToken::default(), Progress::default());
        let row = RowSetup::new(
            (&config, resized.as_ref().unwrap_or(&config)),
            &params,
            coder,
            (false, tpl_pyramid),
            &handles.0,
            crate::simd_backend(),
        )?;
        let rate_control = (rate_control, false);
        Ok(Self::with_rows(
            (config, [params; 2]),
            resized,
            (row, None),
            rate_control,
            handles,
        ))
    }

    #[cold]
    fn with_rows(
        (config, presets): (Config, [PresetParams; 2]),
        resized: Option<Config>,
        (row, other): (RowSetup, Option<Box<RowSetup>>),
        (rate_control, custom_rate_control): (Box<dyn RateController + Send>, bool),
        (cancel, progress): (CancelToken, Progress),
    ) -> Self {
        Self {
            rate_control,
            custom_rate_control,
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
            global_models: BTreeMap::new(),
            global_pairs: BTreeMap::new(),
            steady_frames: Vec::new(),
            last_qindex: None,
            buffer: DecoderBuffer::new(&config),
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
            trace: None,
        }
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
            frames: planner.max_delay(row.lookahead_frames as u64)
                + row.sections.delay(self.config.keyint.get().into()),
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
    /// not change the packets. The frames that code in the background, and the
    /// planned frames of [`Config::sections`], count as coded: only a capture
    /// that starts before the first frame does not depend on the number of
    /// threads. With a capture no other frames code there. See [`crate::trace`].
    pub fn start_decision_trace(&mut self, request: DecisionTraceRequest) {
        self.trace = Some(Capture::new(request));
    }

    /// Ends the capture and returns its trace; `None` without a capture. The
    /// encoder continues, and codes the next frames without a capture.
    pub fn take_decision_trace(&mut self) -> Option<DecisionTrace> {
        let capture = self.trace.take()?;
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
                let denoised = crate::grain::denoise(backend, &frame, level, &self.cancel)?;
                (denoised, Some(frame))
            } else {
                (frame, None)
            };
        if self.planner.next_display() + self.pending.len() as u64 == self.seq_display_base
            && self.shows_other_content(core::iter::once(&frame))
        {
            self.swap_rows();
        }
        let history = self.recent.each_ref().map(Option::as_deref);
        frame.activity = Some(Activity::new(
            backend,
            &frame,
            history,
            self.config.frame_rate,
        )?);
        let frame = Arc::new(frame);
        self.recent.rotate_right(1);
        self.recent[0] = Some(Arc::clone(&frame));
        self.queue(frame, original)
    }

    /// Whether the first of `frames` that shows its content shows the one of the
    /// other preset row.
    fn shows_other_content<'a>(&self, mut frames: impl Iterator<Item = &'a SourceFrame>) -> bool {
        self.other.is_some()
            && frames
                .find_map(|frame| crate::screen::is_screen_content(self.lookahead.backend, frame))
                == Some(!self.lookahead.is_screen)
    }

    /// Analyses `frame`, the next input frame, and queues it with its pre-denoise
    /// `original`.
    fn queue(&mut self, frame: Arc<SourceFrame>, original: Option<SourceFrame>) -> Result<()> {
        let display_index = self.planner.next_display() + self.pending.len() as u64;
        if let Some(change) = self.lookahead.push(&frame, display_index) {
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
        let new_rate_control = if self.custom_rate_control {
            None
        } else {
            Some(rate_controller(&config)?)
        };
        let resized = config.resized();
        let coded = resized.as_ref().unwrap_or(&config);
        let context = (self.cancel.clone(), self.progress.clone());
        let custom = self.custom_rate_control;
        let backend = self.backend();
        let setups = |id| row_setups(backend, (&config, coded), &presets, id, custom, &context);
        let mut seq_header_id = self.next_seq_header_id();
        let mut rows = setups(seq_header_id)?;
        let buffer = DecoderBuffer::new(&config);

        let mut flushed = Vec::new();
        self.state = State::Flushed;
        while let Some(packet) = self.receive_packet()? {
            flushed.push(packet);
        }
        self.state = State::Accepting;
        if self.next_seq_header_id() != seq_header_id {
            seq_header_id = self.next_seq_header_id();
            rows = setups(seq_header_id)?;
        }
        self.config = config;
        self.resized = resized;
        self.presets = presets;
        if let Some(rate_control) = new_rate_control {
            self.rate_control = rate_control;
        }
        self.last_qindex = None;
        self.buffer = buffer;
        self.start_sequence(seq_header_id, rows);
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
        self.global_models.clear();
        self.global_pairs.clear();
        self.seq_header_id = seq_header_id;
        self.seq_display_base = next_display;
    }

    /// Whether the next frame, the first one of a scene, and the frames after it
    /// up to the next key frame need the other preset row.
    fn needs_other_row(&self) -> bool {
        let frames = self.planner.key_distance().min(self.row.lookahead_frames);
        self.shows_other_content(self.pending.iter().take(frames).map(Arc::as_ref))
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
                self.custom_rate_control,
                &(self.cancel.clone(), self.progress.clone()),
            )?;
            self.start_sequence(seq_header_id, rows);
        }
        if to_screen != self.lookahead.is_screen {
            self.swap_rows();
        }
        for frame in queued {
            self.queue(frame, originals.next())?;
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
    /// due, or when three planned mini-GOPs wait, so the units that it returns
    /// do not depend on the speed. Returns `None` when no unit is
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
            self.output_sections(usize::MAX)?;
            if !self.ready.is_empty() {
                break;
            }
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
            if let Some(mini_gop) = self.coding.take() {
                self.coding = self.code_wave(mini_gop)?;
            } else {
                self.planner.set_window(self.row.lookahead_frames);
                let key = self.planner.next_key() == self.planner.next_display();
                let scene = self.planner.starts_scene();
                let any_scene = self.config.scene_cut && self.config.min_keyint.is_none();
                let change_row = (key || scene && any_scene) && self.needs_other_row();
                let ended = ended || change_row;
                let full = key && self.row.sections.is_full();
                let len = (!full && !change_row).then(|| self.planner.next_len(queued, ended));
                let Some(len) = len.flatten() else {
                    let sections = self.row.sections.len();
                    if sections > 0 && (full || ended) {
                        self.output_sections(sections - 1)?;
                        continue;
                    }
                    if ended && !self.row.flight.is_empty() {
                        self.land()?;
                        continue;
                    }
                    if ended
                        && let Some(GopStep::ShowExisting {
                            slot,
                            display_index,
                            order_hint,
                            leading,
                            opens_temporal_unit,
                        }) = self.planner.finish()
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
                            self.coder.start_grain_wave();
                            self.coder.prepare_sef_grain(
                                GrainInput::new(grain_prev, grain_orig),
                                slot,
                                leading,
                            )?;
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
        self.row.flight.is_due(self.row.lookahead_frames, received)
    }

    /// Stops the encoder after `error`; a cancelled encoder reports the cancel.
    fn fail(&mut self, error: Error) -> Error {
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
            if self.lookahead_left() <= self.planner.mini_gop_size() {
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
        let (mut planned, mut steps_count) = (0, 0usize);
        let dynamic = self.row.dynamic_mini_gop;
        let max_steps = if dynamic { 2 } else { usize::MAX };
        while steps_count < max_steps
            && let Some(mut len) = planner.next_span(remaining, true)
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
            let added = planner.plan(len)?;
            plan.extend(added.into_iter().filter_map(|step| match step {
                GopStep::Code(frame)
                    if frame.mlayer == splot_core::types::EmbeddedLayerId::BASE =>
                {
                    Some(frame)
                }
                _ => None,
            }));
            remaining -= len;
            planned += len;
        }
        let end_of_group = self.pending.len() < window && planned >= self.pending.len()
            || planner.window_ends_at_scene();
        let layered = self.planner.mini_gop_size() > 1;
        let goes_on = layered && !end_of_group;
        let group_end = if end_of_group {
            planner.next_display()
        } else {
            self.config
                .frame_count_hint
                .unwrap_or(u64::MAX)
                .min(planner.next_key())
        };
        let next = self.planner.next_display();
        let first = self.coding.as_ref().map_or(next, |run| run.first);
        let coded_before = (next > self.seq_display_base).then(|| next - 1);
        let dpb_multi_ref = self.row.tpl_pyramid;
        let extra_q = u16::from(self.config.bit_depth.bits() - 8) * 24;
        let base_q8 = self.base_qindex_estimate().saturating_sub(extra_q).min(255) as u8;
        let tpl_opts = tpl::TplOptions {
            dpb_multi_ref,
            base_q8: Some(base_q8),
            layered,
            goes_on,
            noise: tpl::quantization_noise(self.base_qindex_estimate(), self.config.bit_depth),
        };
        let model = tpl::analyze(&mut self.lookahead, &plan, coded_before, tpl_opts);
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
            let lambda = crate::rd::Lambda::from_qindex(
                u32::from(self.base_qindex_estimate()),
                self.config.bit_depth,
            )
            .map_err(crate::intra_frame::coding("global motion lambda"))?
            .with_scale_pct(u16::from(self.row.lambda_pct));
            let sad_per_bit = lambda.sse_per_bit_q16().isqrt();
            let models = crate::global_motion::estimate(
                &mut self.lookahead,
                &plan,
                (coded_before, self.row.global_motion, sad_per_bit),
                &sources,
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
                let is_screen = self.lookahead.is_screen;
                let source = self.pending.get((frame.display_index - next) as usize);
                let source = source.map(Arc::as_ref);
                let (complexity, min_complexity) = source
                    .filter(|_| is_screen && frame.is_intra())
                    .map_or((model.complexity, model.min_complexity), |source| {
                        crate::screen::key_complexity(self.lookahead.backend, source)
                    });
                FramePlanInfo {
                    frame_index: frame.frame_index,
                    display_index: frame.display_index,
                    frame_type: if frame.is_intra() {
                        FrameType::Key
                    } else {
                        FrameType::Inter
                    },
                    layer: frame.layer,
                    complexity,
                    min_complexity,
                    qindex_offset: if scaled { 0 } else { model.qindex_offset }
                        - if frame.is_intra() {
                            self.row.key_boost
                        } else {
                            0
                        },
                    bit_depth: self.config.bit_depth,
                    is_screen,
                    group_end,
                }
            })
            .collect();
        if self.row.tpl_delta_q > 0 {
            let (cols, rows) = self.lookahead.grid();
            self.coder.set_block_importance(tpl::BlockImportance {
                grid: (cols, rows, self.lookahead.block_luma()),
                strength: self.row.tpl_delta_q,
                frames: self.block_importance.clone(),
            });
        }
        self.rate_control.plan_window(&window);
        self.window
            .retain(|info| (first..next).contains(&info.display_index));
        self.window.extend(window);
        Ok(())
    }

    /// Plans the next `len` queued frames, the next frames of the plan, as
    /// the mini-GOP that [`Self::code_wave`] codes after the frames left in
    /// [`Self::coding`].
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
        self.output_show_existing(unit, order_hint, display_index)
    }

    /// Adds the show-existing `unit` to the packet of `display_index` and
    /// finishes it.
    fn output_show_existing(
        &mut self,
        unit: Vec<u8>,
        order_hint: Option<u32>,
        display_index: u64,
    ) -> Result<()> {
        let bits = unit.len() as u64 * 8;
        if let Some(buffer) = &mut self.buffer {
            buffer.add(bits);
        }
        match order_hint {
            Some(_) => self.rate_control.update_repeat(bits, display_index),
            None => self.rate_control.update_show_existing(bits),
        }
        self.tu_data.extend(unit);
        self.finish_temporal_unit(display_index)
    }

    /// Drains the decoder buffer, pads under CBR if needed, and pushes the
    /// finished temporal unit for `display_index` into [`Self::ready`].
    fn finish_temporal_unit(&mut self, display_index: u64) -> Result<()> {
        if let Some(buffer) = &mut self.buffer {
            let overflow = buffer.overflow();
            if self.config.cbr_padding && overflow > 0 {
                let padding = encode_padding_obu_in_xlayer(
                    overflow.div_ceil(8) as usize,
                    ExtendedLayerId::from_bits(self.config.extended_layer),
                )
                .map_err(|source| Error::Coding {
                    stage: "padding",
                    source: Box::new(source),
                })?;
                let bits = padding.len() as u64 * 8;
                buffer.add(bits);
                self.rate_control.update_padding(bits);
                self.tu_data.extend(padding);
            }
            buffer.drain();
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

    /// Codes the next wave of `mini_gop` into ready packets and returns the
    /// mini-GOP while it has more waves.
    fn code_wave(&mut self, mut mini_gop: MiniGop) -> Result<Option<MiniGop>> {
        if self.queue_wave(&mut mini_gop)? || self.launch(&mut mini_gop)? {
            return Ok(self.next_wave_of(mini_gop));
        }
        let MiniGop {
            frames,
            originals,
            first,
            steps,
            position,
            ..
        } = &mut mini_gop;
        let (frames, originals, first) = (frames.as_slice(), originals.as_slice(), *first);
        let source = |display_index: u64| {
            display_index
                .checked_sub(first)
                .and_then(|delta| usize::try_from(delta).ok())
                .and_then(|index| frames.get(index).map(Arc::as_ref))
                .ok_or(Error::Unsupported {
                    what: "a plan outside its mini-GOP",
                })
        };
        let original = |display_index: u64| -> Option<&SourceFrame> {
            if originals.is_empty() {
                return None;
            }
            display_index
                .checked_sub(first)
                .and_then(|delta| usize::try_from(delta).ok())
                .and_then(|index| originals.get(index))
        };
        let wave = gop::next_wave(steps.get(*position..).unwrap_or(&[]), self.row.overlap);
        let mut planned = Vec::new();
        for step in wave {
            if let GopStep::Code(plan) = *step {
                planned.push((plan, self.frame_qp(&plan)?));
            }
        }
        let mut filtered = self.temporal_filter(&planned, frames, first);
        self.cancel.check()?;
        let wave_resized = if self.config.resize_schedule.is_empty() {
            crate::resize::WaveResized::default()
        } else {
            let last_coded = self.last_coded.as_deref();
            let last_coded_original = self.last_coded_original.as_ref();
            let sef_source = |display_index: u64| {
                source(display_index).or_else(|err| {
                    if display_index + 1 == first
                        && let Some(prev) = last_coded
                    {
                        Ok(prev)
                    } else {
                        Err(err)
                    }
                })
            };
            let sef_original = |display_index: u64| {
                original(display_index).or_else(|| {
                    (display_index + 1 == first)
                        .then_some(last_coded_original)
                        .flatten()
                })
            };
            crate::resize::WaveResized::build(
                self.lookahead.backend,
                &self.config,
                wave,
                &planned,
                &mut filtered,
                sef_source,
                sef_original,
            )?
        };
        let raw_source = |display_index: u64| -> Result<&SourceFrame> {
            match wave_resized.raw(display_index) {
                Some(frame) => Ok(frame),
                None => source(display_index),
            }
        };
        let orig_source = |display_index: u64| -> Option<&SourceFrame> {
            wave_resized
                .original(display_index)
                .or_else(|| original(display_index))
        };
        if self.config.film_grain_enabled() {
            self.coder.start_grain_wave();
            for step in wave {
                match *step {
                    GopStep::Code(plan) => {
                        let input = GrainInput::new(
                            raw_source(plan.display_index)?,
                            orig_source(plan.display_index),
                        );
                        self.coder.prepare_frame_grain(input, &plan)?;
                    }
                    GopStep::ShowExisting {
                        slot,
                        display_index,
                        leading,
                        ..
                    } => {
                        let input = if let Some(frame) = wave_resized.raw(display_index) {
                            GrainInput::new(frame, wave_resized.original(display_index))
                        } else if display_index + 1 == first
                            && let Some(prev) = self.last_coded.as_ref()
                        {
                            GrainInput::new(prev, self.last_coded_original.as_ref())
                        } else {
                            GrainInput::new(source(display_index)?, original(display_index))
                        };
                        self.coder.prepare_sef_grain(input, slot, leading)?;
                    }
                }
            }
        }
        let mut jobs = Vec::new();
        for (&(plan, qp), filtered) in planned.iter().zip(&filtered) {
            let raw = raw_source(plan.display_index)?;
            let frame = filtered.as_ref().unwrap_or(raw);
            jobs.push((frame, plan, qp));
        }
        if let Some((_, first, _)) = jobs.first() {
            self.coder.start_wave(first)?;
        }
        self.coder
            .set_decision_trace(self.trace.as_ref().and_then(Capture::spec));
        let mut parallel_coded = if self.config.bridge_frames {
            None
        } else {
            Some(self.coder.encode_wave(&jobs)?.into_iter())
        };
        let mut next_job = 0usize;
        for step in wave {
            *position += 1;
            match *step {
                GopStep::Code(_) => {
                    let (coded_source, mut plan, qp) =
                        jobs.get(next_job).copied().ok_or(Error::Unsupported {
                            what: "a wave with fewer coded frames than planned",
                        })?;
                    next_job += 1;
                    let (bridge_prefix, coded) = if let Some(iter) = parallel_coded.as_mut() {
                        (
                            Vec::new(),
                            iter.next().ok_or(Error::Unsupported {
                                what: "a wave with fewer coded frames than planned",
                            })?,
                        )
                    } else {
                        let size = coded_source.plane_sizes()[0];
                        let protected = crate::bridge::protected_sef_slots(
                            plan.refresh_frame_flags,
                            steps.get(*position..).unwrap_or(&[]),
                            self.planner.pending_sef_slot(),
                        );
                        let bridges = self.coder.emit_bridges(
                            &mut plan,
                            splot_core::headers::frame::FrameSize::new(
                                size.width() as u32,
                                size.height() as u32,
                            ),
                            protected,
                        )?;
                        let mut coded = self
                            .coder
                            .encode_wave(&[(coded_source, plan, qp)])?
                            .pop()
                            .ok_or(Error::Unsupported {
                                what: "a wave with fewer coded frames than planned",
                            })?;
                        prepend_bytes(&bridges, &mut coded.temporal_unit);
                        (bridges, coded)
                    };
                    let (mut later, crosses) =
                        frames_later_in_unit(steps.get(*position - 1..).unwrap_or(&[]));
                    if crosses {
                        later.0 += self.planner.next_hidden_before_flush(
                            self.pending.len(),
                            self.state == State::Flushed,
                        );
                    }
                    let room = self.frame_room(&plan, later);
                    let (qp, mut coded) =
                        self.fit_room((coded_source, plan, qp), coded, room, &bridge_prefix)?;
                    let frame = raw_source(plan.display_index)?;
                    let committed = FrameOutcome::Committed(CommittedFrame {
                        frame_type: coded.frame_type,
                        packet: self.packets,
                        offset: self.tu_data.len(),
                        tip_output: coded.tip_output.is_some(),
                    });
                    self.coder.commit(&mut coded)?;
                    let coded_stats =
                        frame_stats(self.lookahead.backend, frame, &plan, qp, &coded)?;
                    if plan.mlayer == splot_core::types::EmbeddedLayerId::BASE {
                        self.last_qindex = Some(qp);
                    }
                    self.record(&plan, &coded_stats);
                    if let Some(capture) = &mut self.trace {
                        let attempt = |plan| FrameAttempt {
                            plan,
                            pts: frame.pts(),
                            attempt: 0,
                            qindex: u32::from(qp),
                            bits: coded_stats.bits,
                            buffer_room_bits: room,
                            outcome: committed,
                        };
                        let info = plan_info(&self.window, &plan);
                        capture.frame(info.map(attempt), coded.trace.take());
                    }
                    self.output_frame(step, coded_stats, coded.temporal_unit)?;
                }
                GopStep::ShowExisting {
                    slot,
                    display_index,
                    order_hint,
                    leading,
                    opens_temporal_unit,
                } => {
                    self.emit_show_existing(
                        slot,
                        order_hint,
                        ShowExistingFlags {
                            leading,
                            opens_temporal_unit,
                        },
                        display_index,
                    )?;
                }
            }
        }
        self.progress.set_frames(self.frames_coded);
        Ok(self.next_wave_of(mini_gop))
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
    /// shown frames follow in its unit: what fits the [`DecoderBuffer`] and the
    /// limit of the rate controller. `None` without either.
    fn frame_room(&self, plan: &GopFrame, later: (u64, u64)) -> Option<u64> {
        let buffer = self.buffer.as_ref().map(|buffer| buffer.room(later));
        let info = plan_info(&self.window, plan);
        let limit = info.and_then(|info| self.rate_control.frame_limit(&info));
        buffer.into_iter().chain(limit).min()
    }

    /// `coded`, the frame `plan` coded from `source` at `qp`, with its qindex;
    /// while it takes more than `room` bits below `MaxQ`, the frame coded again
    /// at a [`coarser`] qindex. A new coding reruns the frame coder only (mode
    /// decision, loop filters and entropy coding) with the lookahead motion,
    /// TPL and filtered source of the first.
    fn fit_room(
        &mut self,
        (source, plan, mut qp): (&SourceFrame, GopFrame, u16),
        mut coded: CodedFrame,
        room: Option<u64>,
        bridge_prefix: &[u8],
    ) -> Result<(u16, CodedFrame)> {
        let mut tries = vec![(qp, coded.temporal_unit.len() as u64 * 8)];
        while let Some(next) = room.and_then(|room| coarser(&tries, room, self.config.bit_depth)) {
            if let Some(capture) = &mut self.trace {
                let attempt = |plan| FrameAttempt {
                    plan,
                    pts: source.pts(),
                    attempt: 0,
                    qindex: u32::from(qp),
                    bits: coded.temporal_unit.len() as u64 * 8,
                    buffer_room_bits: room,
                    outcome: FrameOutcome::Recoded,
                };
                capture.frame(plan_info(&self.window, &plan).map(attempt), None);
                self.coder.set_decision_trace(capture.spec());
            }
            qp = next;
            self.progress.rewind_frame(self.frames_coded);
            coded =
                self.coder
                    .encode_wave(&[(source, plan, qp)])?
                    .pop()
                    .ok_or(Error::Unsupported {
                        what: "a frame coded again without its result",
                    })?;
            prepend_bytes(bridge_prefix, &mut coded.temporal_unit);
            tries.push((qp, coded.temporal_unit.len() as u64 * 8));
        }
        if let Some(buffer) = &mut self.buffer {
            buffer.add(coded.temporal_unit.len() as u64 * 8);
        }
        Ok((qp, coded))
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
        let noise = tpl::quantization_noise(self.base_qindex_estimate(), self.config.bit_depth);
        planned
            .iter()
            .map(|(plan, _)| {
                if plan.mlayer.get() > 0 {
                    return None;
                }
                crate::temporal_filter::filter_frame(
                    &self.lookahead,
                    &sources,
                    plan,
                    noise,
                    self.row.temporal_filter,
                    subsampling,
                    pool.as_ref(),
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

    /// The base qindex of a constant-qp or constant-quality configuration.
    fn config_qindex(&self) -> Option<u16> {
        match self.config.rate_control {
            RateControlMode::ConstantQp { qp } => Some(qp),
            RateControlMode::Crf { crf } | RateControlMode::CappedCrf { crf, .. } => {
                Some(Crf { crf }.base_qindex(self.config.bit_depth))
            }
            _ => None,
        }
    }

    /// The qindex that the frame offsets apply to.
    fn base_qindex_estimate(&self) -> u16 {
        self.config_qindex()
            .filter(|_| !self.custom_rate_control)
            .or_else(|| self.rate_control.window_base_qindex())
            .or(self.last_qindex)
            .or_else(|| self.config_qindex())
            .unwrap_or_else(|| max_qindex(self.config.bit_depth) / 2)
    }

    /// Counts a coded frame and reports its statistics to the rate controller
    /// and the stats sink.
    fn record(&mut self, plan: &GopFrame, stats: &FrameStats) {
        self.frames_coded += 1;
        if plan.mlayer == splot_core::types::EmbeddedLayerId::BASE {
            self.rate_control.update(stats);
        } else {
            self.rate_control.update_show_existing(stats.bits);
        }
        if let Some(sink) = &mut self.stats_sink {
            sink(stats);
        }
    }

    /// Adds the OBUs `unit` of the frame that `step` coded to the packet, and
    /// finishes the packet when the step outputs a frame.
    fn output_frame(&mut self, step: &GopStep, stats: FrameStats, unit: Vec<u8>) -> Result<()> {
        self.tu_stats.push(stats);
        if let GopStep::Code(plan) = step
            && plan.mlayer == splot_core::types::EmbeddedLayerId::BASE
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
        Quality::of_planes(backend, source.activity.as_ref(), source.bit_depth(), planes, recon)?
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
    lambda_pct: u8,
    tpl_pyramid: bool,
    dynamic_mini_gop: bool,
    /// Whether the waves of two mini-GOPs overlap; see [`overlaps`].
    overlap: bool,
    /// The key-frame sections that code at the same time.
    sections: Sections,
    /// The frames that code while the encoder plans.
    flight: Flight,
    /// The preset's `global_motion` estimator level.
    global_motion: u8,
    /// The preset's temporal filter frames and strengths of key and base frames.
    temporal_filter: [(u8, u8); 2],
    /// The [`PresetParams::key_qindex_boost`] of the coded size.
    key_boost: i16,
}

/// The parts of an [`Encoder`] that depend on the preset row of the sequence.
struct RowSetup {
    coder: Box<dyn FrameCoder + Send>,
    planner: GopPlanner,
    lookahead: Lookahead,
    settings: RowSettings,
}

impl RowSetup {
    #[cold]
    fn new(
        (config, coded): (&Config, &Config),
        params: &PresetParams,
        coder: Box<dyn FrameCoder + Send>,
        (custom_rate_control, tpl_pyramid): (bool, bool),
        cancel: &CancelToken,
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
        Ok(Self {
            coder,
            planner: gop_planner_with_pyramid(config, params, custom_rate_control, tpl_pyramid)?,
            lookahead,
            settings: RowSettings {
                lookahead_frames: lookahead_frames(
                    config,
                    params,
                    custom_rate_control,
                    tpl_pyramid,
                ),
                tpl_delta_q: params.tpl_delta_q,
                lambda_pct: params.lambda_pct,
                tpl_pyramid,
                dynamic_mini_gop: can_adapt_mini_gop(
                    config,
                    params,
                    custom_rate_control,
                    tpl_pyramid,
                ),
                overlap: overlaps(config, params, custom_rate_control),
                sections: Sections::new(
                    sections::limit(config, params, custom_rate_control),
                    cancel,
                    pool.clone(),
                ),
                flight: Flight::new(
                    flight::flies(config, params, custom_rate_control),
                    cancel,
                    pool,
                ),
                global_motion: params.global_motion,
                temporal_filter: [FrameKind::Key, FrameKind::Base].map(|frame| {
                    let context = PresetContext { frame, ..key };
                    (params.tf_frames.at(context), params.tf_strength.at(context))
                }),
                key_boost: i16::from(params.key_qindex_boost.at(key)),
            },
        })
    }
}

/// The setup of the first row of `presets` and, with [`ContentClass::Auto`], of
/// the screen-content row, on one worker pool.
#[cold]
fn row_setups(
    backend: Option<splot_core::simd::SimdBackend>,
    (config, coded): (&Config, &Config),
    [normal, screen]: &[PresetParams; 2],
    seq_header_id: u8,
    custom_rate_control: bool,
    (cancel, progress): &(CancelToken, Progress),
) -> Result<(RowSetup, Option<Box<RowSetup>>)> {
    let sections = Arc::<sections::Shared>::default();
    let parallel = [normal, screen]
        .iter()
        .any(|params| sections::limit(config, params, custom_rate_control) > 1);
    let flight = Arc::<flight::Shared>::default();
    let flies = [normal, screen]
        .iter()
        .any(|params| flight::flies(config, params, custom_rate_control));
    let background = if parallel {
        Some((config.threads, sections.background()))
    } else {
        flies.then(|| (flight::threads(config), flight.background()))
    };
    let pool = crate::intra_frame::worker_pool(config, background)?;
    let setup = |params: &PresetParams, is_screen| {
        let mut coder =
            IntraFrameCoder::from_preset(coded, params, pool.clone(), seq_header_id, backend)?;
        coder.cancel = cancel.clone();
        coder.progress = progress.clone();
        let tpl_pyramid = effective_tpl_pyramid(config, params, custom_rate_control);
        let rate_control = (custom_rate_control, tpl_pyramid);
        let mut setup = RowSetup::new(
            (config, coded),
            params,
            Box::new(coder),
            rate_control,
            cancel,
            backend,
        )?;
        setup.settings.sections.shared = Arc::clone(&sections);
        setup.settings.flight.shared = Arc::clone(&flight);
        setup.lookahead.is_screen = is_screen;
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
    gop_planner_with_pyramid(config, params, false, params.tpl_pyramid)
}

fn base_mini_gop_size(config: &Config, params: &PresetParams) -> u8 {
    if config.embedded_layers > 1 {
        1
    } else {
        match config.rate_control {
            RateControlMode::Vbr { .. } | RateControlMode::Cbr { .. } => {
                params.bitrate_mini_gop_size
            }
            _ => params.mini_gop_size,
        }
    }
}

fn effective_tpl_pyramid(
    config: &Config,
    params: &PresetParams,
    custom_rate_control: bool,
) -> bool {
    params.tpl_pyramid && !custom_rate_control && base_mini_gop_size(config, params) > 2
}

fn can_adapt_mini_gop(
    config: &Config,
    params: &PresetParams,
    custom_rate_control: bool,
    tpl_pyramid: bool,
) -> bool {
    !custom_rate_control
        && tpl_pyramid
        && !config.decoder_model
        && config.embedded_layers <= 1
        && params.intra_only == 0
        && params.switch_frames == 0
        && params.max_tlayer_id == 0
        && !params.sef_repeat
        && params.ref_slots() >= 6
}

/// The most frames that a mini-GOP grows to, `None` when it keeps the size of
/// the preset. A bitrate controller picks one base qindex per mini-GOP, so it
/// gets shorter ones.
fn longest_mini_gop(
    config: &Config,
    params: &PresetParams,
    custom_rate_control: bool,
    tpl_pyramid: bool,
) -> Option<u8> {
    let base = base_mini_gop_size(config, params);
    let longest = match config.rate_control {
        RateControlMode::Vbr { .. } | RateControlMode::Cbr { .. } => 16,
        _ => 32,
    };
    let longest = base.max(longest);
    (base > 2
        && can_adapt_mini_gop(config, params, custom_rate_control, tpl_pyramid)
        && params.ref_slots() >= params.required_slots(longest))
    .then_some(longest)
}

fn gop_planner_with_pyramid(
    config: &Config,
    params: &PresetParams,
    custom_rate_control: bool,
    tpl_pyramid: bool,
) -> Result<GopPlanner> {
    let longest = longest_mini_gop(config, params, custom_rate_control, tpl_pyramid);
    let mini_gop_size = longest.unwrap_or_else(|| base_mini_gop_size(config, params));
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
        .with_reference_layers(reference_layers(config, params))
        .with_free_siblings(overlaps(config, params, custom_rate_control))
        .with_adapt_ref_layers(longest.is_some())
        .with_bru(config.bru))
}

/// The [`PresetParams::reference_layers`] of a stream. A bitrate controller
/// needs the size of each mini-GOP before the next, temporal layers need the
/// whole pyramid, repeats have their own plan, and an open-loop key or a switch
/// frame ends the references of the frames that a run codes next to it: these
/// have no limit.
const fn reference_layers(config: &Config, params: &PresetParams) -> u8 {
    let quality = matches!(
        config.rate_control,
        RateControlMode::ConstantQp { .. } | RateControlMode::Crf { .. }
    );
    if quality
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
pub(crate) fn overlaps(config: &Config, params: &PresetParams, custom_rate_control: bool) -> bool {
    !custom_rate_control
        && params.warp < 3
        && !config.bridge_frames
        && reference_layers(config, params) != u8::MAX
}

/// The frames the encoder queues before it plans: the preset's
/// `lookahead_frames`, and at least two mini-GOPs under a limit of
/// [`reference_layers`]. When their waves overlap, one mini-GOP waits while the
/// next is planned: a short one then sees half a mini-GOP after its base frame.
fn lookahead_frames(
    config: &Config,
    params: &PresetParams,
    custom_rate_control: bool,
    tpl_pyramid: bool,
) -> usize {
    let overlap = overlaps(config, params, custom_rate_control);
    let mini_gop_size = usize::from(params.mini_gop_size);
    let run = if reference_layers(config, params) == u8::MAX {
        0
    } else if overlap && mini_gop_size <= 8 {
        2 * mini_gop_size + mini_gop_size / 2
    } else {
        2 * mini_gop_size
    };
    let mut frames = run.max(usize::from(params.lookahead_frames));
    if let Some(longest) = longest_mini_gop(config, params, custom_rate_control, tpl_pyramid) {
        let longest = usize::from(longest);
        frames = frames.max(longest + if overlap { longest } else { longest / 2 });
    }
    frames
}

fn rate_controller(config: &Config) -> Result<Box<dyn RateController + Send>> {
    Ok(match config.rate_control {
        RateControlMode::ConstantQp { qp } => Box::new(ConstantQp { qp }),
        RateControlMode::Crf { crf } | RateControlMode::CappedCrf { crf, .. } => {
            Box::new(Crf { crf })
        }
        RateControlMode::Vbr { bitrate_kbps } => {
            Box::new(Vbr::new(bitrate_kbps, config.frame_rate)?.with_first_pass(&config.first_pass))
        }
        RateControlMode::Cbr {
            bitrate_kbps,
            buffer_ms,
            initial_ms,
        } => Box::new(Cbr::new(
            bitrate_kbps,
            (buffer_ms, initial_ms),
            config.frame_rate,
        )?),
    })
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
#[path = "sections.rs"]
mod sections;
use flight::Flight;
use sections::Sections;

#[cfg(test)]
#[path = "encoder_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "encoder_sequence_change_tests.rs"]
mod sequence_change_tests;
