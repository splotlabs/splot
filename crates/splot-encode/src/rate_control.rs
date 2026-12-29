// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Rate control: picks the quantizer of each frame before it is coded.
//!
//! [`ConstantQp`] codes every frame at one `base_q_idx`. [`Crf`] starts from a
//! quality level and adds each frame's lookahead offset, so frames that later
//! frames predict from get a finer quantizer. [`Vbr`] and [`Cbr`] pick a base
//! qindex per lookahead window so that the predicted bits of the window meet
//! the budget, and add the same offsets. Their frame-size model is
//! `bits = k * complexity / divisor`. The divisor follows the quantizer step,
//! with a correction for weak residuals in higher layers. Screen keys and
//! still pages use the square root of the step. Each class learns separate
//! values of `k` for flat and detailed frames. All decisions use integers.

mod blend;
mod domain;
mod ledger;
mod opening;
pub(crate) mod probe;
mod tail;
mod value;
use opening::{Carry, Entry, Exit, Opening, Page};
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::ops::RangeInclusive;

use splot_recon::{BitDepth, max_quantizer_index, quantizer_value};

use crate::config::RateControlMode;
use crate::error::{Error, Result};
use crate::stats::FrameStats;

/// The kind of frame the encoder will code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FrameType {
    /// A key frame: intra only, resets references.
    Key,
    /// An inter frame that predicts from earlier frames.
    Inter,
}

/// What the encoder has decided about a frame before it picks its quantizer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct FramePlanInfo {
    /// Zero-based coding-order index.
    pub frame_index: u64,
    /// Zero-based input (display) index.
    pub display_index: u64,
    /// Frame type; an intra-only frame counts as a key frame.
    pub frame_type: FrameType,
    /// Depth in the mini-GOP hierarchy; `0` for key frames and the last frame
    /// of each mini-GOP.
    pub layer: u8,
    /// Lookahead estimate of the frame's coding cost: the sum of its blocks'
    /// best SATD on the downscaled luma, each at least a floor. For an intra
    /// frame of screen content, the contrast between its luma samples.
    pub complexity: u64,
    /// The complexity of a frame whose blocks all cost the floor. Below
    /// twice this value, the controller uses the model for flat frames.
    pub min_complexity: u64,
    /// The complexity without references, which bounds what a coarse reference adds.
    pub(crate) intra_complexity: u64,
    /// The lookahead's suggested change to the base qindex: lower for frames
    /// that later frames predict from, and above zero for frames that few or no
    /// frames predict from.
    pub qindex_offset: i16,
    /// Sample bit depth; it sets the qindex range `1..=`[`max_qindex`].
    pub bit_depth: BitDepth,
    /// Whether the encoder uses the screen-content row of its preset.
    pub is_screen: bool,
    /// Most luma rows repeat in all planned frames of the screen key's scene.
    pub(crate) repeated_rows: bool,
    /// Exclusive display index of the next key, scene boundary or input end.
    pub(crate) group_end: u64,
}

/// Picks per-frame quantizers and learns from the coded result.
///
/// The encoder codes the input as a sequence of steps: the first frame of a
/// scene alone, or a mini-GOP. Before each step it calls [`Self::plan_window`] once. Then it
/// codes the frames of that step in waves of frames that read the same
/// references: [`Self::frame_qp`] for each frame of the wave in coding order,
/// then [`Self::update`] for each frame and [`Self::update_show_existing`] for
/// each show-existing frame, in coding order. Then the next step starts with
/// the next `plan_window` call.
pub trait RateController {
    #[doc(hidden)]
    fn admit(&mut self, _start: u64, _len: usize, _end: u64) -> bool {
        true
    }
    #[doc(hidden)]
    fn bill_packet(&mut self, _bytes: usize) {}
    #[doc(hidden)]
    fn reconciled(&self) -> bool {
        true
    }
    #[doc(hidden)]
    fn sample_screen_rows(&self) -> bool {
        false
    }
    #[doc(hidden)]
    fn estimate(&self, _frame: &FramePlanInfo, _q: u16) -> (u64, u64) {
        (0, 0)
    }
    /// Receives the planned frames of the lookahead window in coding order:
    /// the frames of the next step first, then the frames planned after them,
    /// covering at least `lookahead_frames` input frames (or the full next
    /// step when `sef_repeat` spans repeats past `lookahead_frames`; fewer at
    /// the end of the input). The default ignores them.
    fn plan_window(&mut self, _window: &[FramePlanInfo]) {}
    /// Returns the `base_q_idx` for the planned frame. The encoder clamps it
    /// to `1..=`[`max_qindex`] of the bit depth.
    fn frame_qp(&mut self, info: &FramePlanInfo) -> u16;
    /// The most bits that the planned frame may take. The encoder asks after
    /// [`Self::update`] for the frames before it, and codes a larger frame again
    /// at a coarser qindex, up to [`max_qindex`], before the `update` for it.
    /// The default, `None`, sets no limit.
    fn frame_limit(&self, _info: &FramePlanInfo) -> Option<u64> {
        None
    }
    /// The qindex to which [`Self::frame_qp`] adds the offsets of the last
    /// planned window. The encoder estimates the quantization noise of the
    /// next window from it. With the default, `None`, it uses the qindex of
    /// the last frame, which includes the offset of that frame.
    fn window_base_qindex(&self) -> Option<u16> {
        None
    }
    /// Whether a decoder buffer holds the planned frames above the qindex that they
    /// would have without it. The encoder then plans mini-GOPs that the buffer can
    /// hold. The default has no buffer.
    fn is_buffer_limited(&self) -> bool {
        false
    }
    /// Records the statistics of the frame just coded.
    fn update(&mut self, stats: &FrameStats);
    /// Records the size in bits of a show-existing temporal unit, which codes
    /// no frame. The default ignores it.
    fn update_show_existing(&mut self, _bits: u64) {}
    /// Records the size in bits of the show-existing temporal unit that
    /// repeats an earlier frame as input frame `display_index`, which no
    /// window planned. The default takes it as [`Self::update_show_existing`].
    fn update_repeat(&mut self, bits: u64, _display_index: u64) {
        self.update_show_existing(bits);
    }
    /// Records the size in bits of the padding OBU that ends a temporal
    /// unit: bits spent against no budget. The default takes it as
    /// [`Self::update_show_existing`].
    fn update_padding(&mut self, bits: u64) {
        self.update_show_existing(bits);
    }
}

/// Uses the same quantizer for every frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConstantQp {
    /// The `base_q_idx` of every frame.
    pub qp: u16,
}

impl RateController for ConstantQp {
    fn frame_qp(&mut self, _info: &FramePlanInfo) -> u16 {
        self.qp
    }

    fn update(&mut self, _stats: &FrameStats) {}
}

/// The largest `base_q_idx` at `bit_depth`: `MaxQ` of § 6.4.1 Table 6.3, 255
/// at 8 bits and 303 at 10 bits.
#[must_use]
pub fn max_qindex(bit_depth: BitDepth) -> u16 {
    max_quantizer_index(bit_depth) as u16
}

/// `base` moved by `offset`, clamped to `1..=max_qindex(bit_depth)`.
pub(crate) fn with_offset(base: u16, offset: i16, bit_depth: BitDepth) -> u16 {
    (i32::from(base) + i32::from(offset)).clamp(1, i32::from(max_qindex(bit_depth))) as u16
}

/// The highest base that still changes a frame of `window`. A frame with a
/// negative offset needs one above the maximum to reach the maximum itself.
fn highest_base(window: &[FramePlanInfo], bit_depth: BitDepth) -> u16 {
    let lowest = window.iter().map(|info| info.qindex_offset).min();
    max_qindex(bit_depth) + lowest.unwrap_or(0).min(0).unsigned_abs()
}

/// Constant quality: the base qindex is `4 * crf` at 8 bits, plus each
/// frame's offset.
///
/// The § 7.14.2 quantizer step doubles every 24 qindex, and 10-bit samples
/// are 4 times 8-bit ones, so 10 bits adds 48 (`MaxQ` 303 - 255): the same
/// `crf` gives the same step relative to the sample range, and about the same
/// quality, at both bit depths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crf {
    /// The rate factor, `1..=Crf::MAX`; higher means fewer bits.
    pub crf: u8,
}

impl Crf {
    /// The largest rate factor.
    pub const MAX: u8 = 63;

    /// The base qindex of `crf` at `bit_depth`.
    #[must_use]
    pub fn base_qindex(self, bit_depth: BitDepth) -> u16 {
        let extra = max_qindex(bit_depth) - max_qindex(BitDepth::Eight);
        (4 * u16::from(self.crf) + extra).min(max_qindex(bit_depth))
    }
}

impl RateController for Crf {
    fn frame_qp(&mut self, info: &FramePlanInfo) -> u16 {
        with_offset(
            self.base_qindex(info.bit_depth),
            info.qindex_offset,
            info.bit_depth,
        )
    }

    fn update(&mut self, _stats: &FrameStats) {}
}

/// Frames over which VBR spreads its overspend or underspend; VBR remembers
/// at most this many frame budgets of underspend.
const VBR_HORIZON_FRAMES: i64 = 8;
/// The fewest frame budgets of overspend that VBR remembers: a key frame can cost
/// more than [`VBR_HORIZON_FRAMES`] budgets, and its key-frame group repays it. A
/// longer plan can give more to its key, and VBR then remembers as many as it plans.
const VBR_DEBT_FRAMES: i64 = 32;
/// The fewest frames that share the cost of a screen key.
const OPENING_FRAMES: i64 = VBR_DEBT_FRAMES - VBR_HORIZON_FRAMES;
/// Largest frame budget in bits; it keeps the window sums far from overflow.
const MAX_FRAME_BITS: u64 = 1 << 40;
/// Largest bitrate of [`Vbr`] and [`Cbr`]: 1 Gbit/s.
pub const MAX_BITRATE_KBPS: u32 = 1_000_000;
/// Largest [`Cbr`] buffer: ten minutes.
pub const MAX_BUFFER_MS: u32 = 600_000;
/// Initial 8-bit `k` in Q8. Complexity stays in 8-bit units. Only this
/// prior needs to scale with sample depth, as observations use native steps.
const INITIAL_MODEL_Q8: [u64; CLASSES] = [40 << 8, 32 << 8, 17 << 8, 11 << 8];
/// Half a step octave without credit. A larger drop can spend the window budget
/// refining a coarse reference even when lookahead sees little motion.
const INTER_QINDEX_DROP: u16 = 12;
/// A screen key costs about `2 * complexity / sqrt(step)` bits in 8-bit
/// units. Single-pass VBR scales this prior with the square root of the step.
const INITIAL_SCREEN_MODEL_Q8: [u64; CLASSES] = [2 << 16, 12 << 8, 6 << 8, 4 << 8];
/// GOP-scale horizon over which screen content balances bitrate and banks
/// still-page credit.
const SCREEN_HORIZON_FRAMES: i64 = 120;
/// Maximum amortization and recode allowance for a screen key frame.
const SCREEN_KEY_HORIZON_FRAMES: u64 = 96;
/// Bound screen qindex changes because the size of a scroll hardly depends
/// on the step. New content after a still page needs a faster rise. A coarser
/// frame within a scroll breaks subsequent copies and saves no bits. A still page
/// keeps its qindex until small steps up just reach the next change.
const SCREEN_QINDEX_STEPS: (u16, u16) = (16, 32);
/// Model classes: key frames, then inter layers `0`, `1` and `2` or deeper.
const CLASSES: usize = 4;

/// Whether the lookahead sees a frame as flat: see
/// [`FramePlanInfo::min_complexity`].
fn is_flat(info: &FramePlanInfo) -> bool {
    info.complexity < info.min_complexity.saturating_mul(2)
}

fn detailed_inter(info: &FramePlanInfo) -> bool {
    info.frame_type == FrameType::Inter && !is_flat(info)
}

/// The complexity of a frame at `qindex`. The lookahead compares source frames. A
/// base frame with a finer step than its `reference` codes part of the quantization
/// error of the reference too: 0.7 of the difference in steps per block, until the
/// blocks cost less without the reference.
fn coded_complexity(info: &FramePlanInfo, qindex: u16, reference: Option<u16>) -> u64 {
    let own = step(qindex, info.bit_depth);
    let reference = reference.filter(|_| class(info) == 1);
    let finer = reference.map_or(0, |q| step(q, info.bit_depth).saturating_sub(own));
    let blocks = info.min_complexity / u64::from(crate::tpl::MIN_BLOCK_COMPLEXITY);
    let error = u128::from(finer) * u128::from(blocks) * 7 / 10;
    let error = u64::try_from(error >> (info.bit_depth.bits() - 8)).unwrap_or(u64::MAX);
    let highest = info.intra_complexity.max(info.complexity).max(1);
    info.complexity.saturating_add(error).clamp(1, highest)
}

/// The model class of a frame.
fn class(info: &FramePlanInfo) -> usize {
    match info.frame_type {
        FrameType::Key => 0,
        FrameType::Inter => 1 + usize::from(info.layer).min(CLASSES - 2),
    }
}

/// The § 7.14.2 luma AC quantizer step of `qindex`.
fn step(qindex: u16, bit_depth: BitDepth) -> u64 {
    u64::from(quantizer_value(u32::from(qindex), 0, bit_depth))
}

/// Blend a quarter of a quadratic term into the step for higher inter
/// layers. The terms agree when the 8-bit step equals the mean block SATD.
/// At the complexity floor only the cost of modes and vectors is known.
fn divisor(qindex: u16, info: &FramePlanInfo, screen: bool) -> u64 {
    let step = step(qindex, info.bit_depth);
    if screen {
        return (step << 16).isqrt();
    }
    if class(info) != CLASSES - 1 || info.complexity <= info.min_complexity {
        return step;
    }
    let unit = u128::from(crate::tpl::MIN_BLOCK_COMPLEXITY) << (info.bit_depth.bits() - 8);
    let activity = u128::from(info.complexity) * unit;
    let floor = u128::from(info.min_complexity);
    let s = u128::from(step);
    ((s * (3 * activity + s * floor) + 2 * activity) / (4 * activity)) as u64
}

fn first_fitting_qindex(mut lo: u16, mut hi: u16, fits: impl Fn(u16) -> bool) -> u16 {
    while lo < hi {
        let q = lo.midpoint(hi);
        if fits(q) {
            hi = q;
        } else {
            lo = q + 1;
        }
    }
    lo
}

/// Checks the settings of a bitrate mode; `buffer_ms` only for CBR.
pub(crate) fn check_bitrate(
    bitrate_kbps: u32,
    buffer_ms: Option<u32>,
    (numerator, denominator): (u32, u32),
) -> Result<()> {
    if numerator == 0 || denominator == 0 {
        return Err(Error::InvalidFrameRate {
            numerator,
            denominator,
        });
    }
    let limits = [
        ("bitrate_kbps", Some(bitrate_kbps), MAX_BITRATE_KBPS),
        ("buffer_ms", buffer_ms, MAX_BUFFER_MS),
    ];
    for (what, value, max) in limits {
        if let Some(value) = value.filter(|value| !(1..=max).contains(value)) {
            return Err(Error::InvalidBitrate { what, value, max });
        }
    }
    Ok(())
}

/// Checks the settings of CBR: the bitrate, the buffer and the initial
/// level, at most the buffer.
pub(crate) fn check_cbr(
    bitrate_kbps: u32,
    (buffer_ms, initial_ms): (u32, u32),
    frame_rate: (u32, u32),
) -> Result<()> {
    check_bitrate(bitrate_kbps, Some(buffer_ms), frame_rate)?;
    if initial_ms > buffer_ms {
        return Err(Error::InvalidInitialBuffer {
            initial_ms,
            buffer_ms,
        });
    }
    Ok(())
}

/// The budget of one frame: `bitrate_kbps * 1000 / frame_rate` bits.
fn frame_bits(bitrate_kbps: u32, (numerator, denominator): (u32, u32)) -> u64 {
    let bits =
        u128::from(bitrate_kbps) * 1000 * u128::from(denominator) / u128::from(numerator.max(1));
    bits.clamp(1, u128::from(MAX_FRAME_BITS)) as u64
}

/// Returns `floor(target * bits / total)` up to `MAX_FRAME_BITS`. When the
/// product exceeds 128 bits, compare both halves to determine each bit.
fn frame_share(target: u128, bits: u64, total: u128) -> u64 {
    let (lo, hi) = target.carrying_mul(u128::from(bits), 0);
    if hi == 0 {
        return (lo / total).min(u128::from(MAX_FRAME_BITS)) as u64;
    }
    let mut share = 0u64;
    for bit in (0..=MAX_FRAME_BITS.ilog2()).rev() {
        let next = share | (1 << bit);
        let (low, high) = total.carrying_mul(u128::from(next), 0);
        if (high, low) <= (hi, lo) {
            share = next;
        }
    }
    share.min(MAX_FRAME_BITS)
}

/// The last natural window and what its coded frames leave to the others.
#[derive(Debug, Clone, Default)]
struct OpenPlan {
    /// The frames in coding order.
    frames: Vec<FramePlanInfo>,
    budget: u64,
    /// Whether no later frame can repay what these frames overspend.
    is_last: bool,
    base: u16,
}

/// The least that a plan with the budget `target` gets while it repays a debt.
/// Later frames repay the rest, which the last plan of a clip has not.
fn least_budget(target: u64, is_last: bool) -> u64 {
    if is_last { 0 } else { target / 4 }
}

/// Variable bitrate: the average bitrate meets the target over a few
/// windows. [`Cbr`] uses the same model.
#[derive(Debug, Clone)]
pub struct Vbr {
    frame_bits: u64,
    /// Smallest number of frames that repay the drift.
    horizon: i64,
    /// Largest underspend and overspend the drift holds.
    drift_limits: (i64, i64),
    /// The models of natural and of screen content.
    model_q8: [[[Option<u64>; 2]; CLASSES]; 2],
    is_screen: bool,
    /// Detailed inter residuals in all planned frames of the screen key's group.
    screen_motion: bool,
    /// Cost of the first natural key, for the first inter projection.
    opening_complexity: u64,
    /// Until this display index, spread screen debt over more frames.
    debt_end: u64,
    /// Bits spent minus bits budgeted so far, within `drift_limits`.
    drift: i64,
    /// Bits spent minus bits budgeted so far, without limits.
    excess: i64,
    base: u16,
    /// The highest base qindex of the next screen windows without a new frame.
    ending_limit: u16,
    /// The display index after the last frame that a window has held.
    planned_end: u64,
    planned: VecDeque<(FramePlanInfo, u64)>,
    open: OpenPlan,
    /// The qindex of the last key or base frame, which the next base frame predicts from.
    base_reference: Option<u16>,
    budgets: Vec<u64>,
    ledger: Option<Box<ledger::Ledger>>,
    opening: Opening,
    screen_clock: bool,
    entry: Entry,
    exit: Exit,
    carry: Carry,
    after_page: bool,
    duration_left: u64,
    page: Page,
    key_room: bool,
    log_window: bool,
    screen_ref_qp: u16,
    screen_key_weight: u128,
    screen_inter_weight: u128,
    screen_inter_count: u64,
    moving_inter: bool,
    /// The most bits that the last plan of a screen window allows a key frame.
    screen_key_limit: u64,
}

impl Vbr {
    /// A VBR controller for `bitrate_kbps` at `frame_rate` frames per second.
    ///
    /// # Errors
    /// Returns [`Error::InvalidBitrate`] for a bitrate outside
    /// `1..=`[`MAX_BITRATE_KBPS`] and [`Error::InvalidFrameRate`] for a zero
    /// frame-rate term.
    pub fn new(bitrate_kbps: u32, frame_rate: (u32, u32)) -> Result<Self> {
        check_bitrate(bitrate_kbps, None, frame_rate)?;
        let frame_bits = frame_bits(bitrate_kbps, frame_rate);
        let limit = |frames: i64| frames.saturating_mul(frame_bits as i64);
        let limits = (limit(VBR_HORIZON_FRAMES), limit(VBR_DEBT_FRAMES));
        Ok(Self::with_limits(frame_bits, VBR_HORIZON_FRAMES, limits))
    }

    fn with_limits(frame_bits: u64, horizon: i64, drift_limits: (i64, i64)) -> Self {
        Self {
            frame_bits,
            horizon,
            drift_limits,
            model_q8: [[[None; 2]; CLASSES]; 2],
            is_screen: false,
            screen_motion: false,
            opening_complexity: 0,
            debt_end: 0,
            drift: 0,
            excess: 0,
            base: 128,
            ending_limit: 0,
            planned_end: 0,
            planned: VecDeque::new(),
            open: OpenPlan::default(),
            base_reference: None,
            budgets: Vec::new(),
            ledger: None,
            opening: Opening::Legacy,
            screen_clock: false,
            entry: Entry::Off,
            exit: Exit::Off,
            carry: Carry::Bounded,
            after_page: false,
            duration_left: 0,
            page: Page::None,
            key_room: false,
            log_window: false,
            screen_ref_qp: u16::MAX,
            screen_key_weight: 0,
            screen_key_limit: 0,
            screen_inter_weight: 0,
            screen_inter_count: 0,
            moving_inter: false,
        }
    }

    /// Allocates bits in proportion to the `first_pass` sizes. Frames past
    /// the end use the mean budget. All frames use it if the sum is zero.
    #[must_use]
    pub fn with_first_pass(mut self, first_pass: &[u64]) -> Self {
        let total: u128 = first_pass.iter().map(|&bits| u128::from(bits)).sum();
        let target = u128::from(self.frame_bits) * first_pass.len() as u128;
        self.budgets.clear();
        if total > 0 {
            let share = |&bits| frame_share(target, bits, total);
            self.budgets.extend(first_pass.iter().map(share));
        }
        self
    }

    pub(crate) fn experiment(mut self, config: &crate::Config, kbps: u32) -> Result<Self> {
        let raw = &config.first_pass;
        let prepared = blend::experiment(raw)?;
        let weights = prepared.as_deref().unwrap_or(raw);
        if weights.is_empty() {
            return Ok(self);
        }
        self.opening = Opening::from_source(config, self.frame_bits)?;
        self.screen_clock = match std::env::var("SPLOT_RND_SCREEN_TIME").as_deref() {
            Ok("probe") | Err(_) => false,
            Ok("clock") => true,
            _ => {
                return Err(Error::Unsupported {
                    what: "unknown screen time experiment",
                });
            }
        };
        self.entry = Entry::trial(self.screen_clock)?;
        self.exit = Exit::trial(self.screen_clock)?;
        self.carry = match std::env::var("SPLOT_RND_CARRY").as_deref() {
            Ok("bounded") | Err(_) => Carry::Bounded,
            Ok("credit") if self.screen_clock => Carry::Credit,
            Ok("guarded") if self.screen_clock => Carry::Guarded,
            Ok("reserve") if self.screen_clock => Carry::Reserve,
            _ => {
                return Err(Error::Unsupported {
                    what: "credit trial requires screen duration weights",
                });
            }
        };
        self.page = Page::trial()?;
        self.key_room = std::env::var_os("SPLOT_RND_KEY_ROOM").is_some();
        self.log_window = std::env::var_os("SPLOT_OBSERVE").is_some();
        let mean = match std::env::var("SPLOT_RND_ALLOC").as_deref() {
            Ok("book") => 0,
            Ok("floor") => self.frame_bits,
            Ok("legacy") | Err(_) => return Ok(self.with_first_pass(weights)),
            _ => {
                return Err(Error::Unsupported {
                    what: "unknown allocation test",
                });
            }
        };
        if self.screen_clock {
            return Err(Error::Unsupported {
                what: "duration charges cannot settle a weighted ledger",
            });
        }
        let floor = ledger::Floor {
            mean,
            period: config.keyint.get() as usize,
        };
        let trace = std::env::var_os("SPLOT_OBSERVE").is_some();
        let mut book = ledger::Ledger::new(weights, kbps, config.frame_rate, floor, trace).ok_or(
            Error::Unsupported {
                what: "unrepresentable title budget",
            },
        )?;
        if let Ok(value) = std::env::var("SPLOT_RND_REPAY") {
            book.horizon = Some(value.parse().ok().filter(|&v| v > 0).ok_or(
                Error::Unsupported {
                    what: "unknown repayment horizon",
                },
            )?);
        }
        self.budgets = prepared.unwrap_or_else(|| raw.clone());
        self.ledger = Some(Box::new(book));
        Ok(self)
    }
    fn budget(&self, display_index: u64) -> u64 {
        if self.clock_row() {
            return self.frame_bits;
        }
        if let Some(book) = &self.ledger {
            return book.grant(display_index).unwrap_or_default();
        }
        usize::try_from(display_index)
            .ok()
            .and_then(|i| self.budgets.get(i))
            .copied()
            .unwrap_or(self.frame_bits)
    }

    fn clock_row(&self) -> bool {
        self.screen_clock && self.is_screen
    }

    fn saved_credit(&self) -> bool {
        self.carry != Carry::Bounded
            && self.after_page
            && self.clock_row()
            && self.screen_motion
            && self.excess < 0
    }

    fn repayment(&self, frames: i64, drift: i128, horizon: i64) -> i128 {
        if !self.saved_credit() {
            return drift * i128::from(frames) / i128::from(horizon.max(1));
        }
        let n = i128::from(self.duration_left)
            .max(i128::from(frames))
            .max(1);
        let weighted = i128::from(self.excess) * i128::from(frames);
        let slice = weighted / n;
        if n == 1 {
            return slice;
        }
        match self.carry {
            Carry::Guarded => {
                let nominal = i128::from(self.frame_bits) * i128::from(frames);
                slice.max((weighted / (n + 1)).min(-nominal))
            }
            Carry::Reserve => weighted / (n + 1),
            Carry::Credit | Carry::Bounded => slice,
        }
    }

    fn settle(&self, target: i64, repaid: i128, ending: bool) -> i64 {
        let cap = if matches!(self.carry, Carry::Guarded | Carry::Reserve) && self.saved_credit() {
            target.saturating_sub(self.excess)
        } else {
            target.saturating_mul(2)
        };
        (i128::from(target) - repaid).clamp(
            i128::from(least_budget(target as u64, ending)),
            i128::from(cap),
        ) as i64
    }

    fn single_pass_vbr(&self) -> bool {
        self.horizon != 1
            && (self.budgets.is_empty() || self.clock_row() || self.opening == Opening::Shared)
    }

    fn screen_model(&self, info: &FramePlanInfo) -> bool {
        info.is_screen && (!self.screen_motion || info.frame_type == FrameType::Key)
    }

    /// The size of a frame after the coded ones.
    fn predict(&self, info: &FramePlanInfo, qindex: u16) -> u64 {
        self.predict_from(self.base_reference, info, qindex)
    }

    fn predict_from(&self, reference: Option<u16>, info: &FramePlanInfo, qindex: u16) -> u64 {
        let class = class(info);
        let screen = self.screen_model(info);
        let [detail, flat] = self.model_q8[usize::from(screen)][class];
        let depth = info.bit_depth.bits() - 8;
        let initial = if screen {
            let shift = if self.single_pass_vbr() { depth / 2 } else { 0 };
            INITIAL_SCREEN_MODEL_Q8[class] << shift
        } else {
            self.initial_model(class, is_flat(info), depth)
        };
        let k = flat.filter(|_| is_flat(info)).or(detail).unwrap_or(initial);
        let reference = reference.filter(|_| !screen);
        let bits = (u128::from(k) * u128::from(coded_complexity(info, qindex, reference))
            / u128::from(divisor(qindex, info, screen)))
            >> 8;
        u64::try_from(bits).unwrap_or(u64::MAX)
    }

    /// The coefficient of a class of natural frames before its first frame. An inter
    /// layer takes the error of the initial value in the layer below: the two errors
    /// have the same cause, the content.
    fn initial_model(&self, class: usize, is_flat: bool, depth: u8) -> u64 {
        let initial = INITIAL_MODEL_Q8[class];
        let lower = (1..class).rev().find_map(|lower| {
            let [detail, flat] = self.model_q8[0][lower];
            Some((lower, flat.filter(|_| is_flat).or(detail)?))
        });
        lower.map_or(initial << depth, |(lower, k)| {
            let k = u128::from(k) * u128::from(initial) / u128::from(INITIAL_MODEL_Q8[lower]);
            u64::try_from(k).unwrap_or(u64::MAX)
        })
    }

    /// Adds the frame to the drift, updates its rate model and returns its
    /// plan, if it had one.
    fn learn(&mut self, stats: &FrameStats) -> Option<FramePlanInfo> {
        let planned = self
            .planned
            .iter()
            .position(|(frame, _)| frame.frame_index == stats.frame_index)
            .and_then(|i| self.planned.remove(i));
        let Some((frame, budget)) = planned else {
            self.spend(stats.bits, self.frame_bits);
            return None;
        };
        self.spend(stats.bits, budget);
        self.open.budget = self.open.budget.saturating_sub(stats.bits);
        if frame.frame_index == 0 && frame.frame_type == FrameType::Key && !frame.is_screen {
            self.opening_complexity = frame.complexity;
        }
        let screen = self.screen_model(&frame);
        let reference = self.base_reference.filter(|_| !screen);
        if frame.layer == 0 {
            self.base_reference = Some(stats.qp);
        }
        let div = u128::from(divisor(stats.qp, &frame, screen));
        let weight = u128::from(stats.bits) * div;
        let flat = is_flat(&frame);
        if screen {
            if frame.frame_type == FrameType::Key {
                self.moving_inter = false;
            } else if !flat {
                self.moving_inter = true;
            }
            if frame.frame_type == FrameType::Key || !flat {
                self.screen_ref_qp = stats.qp;
            } else if stats.qp < self.screen_ref_qp {
                self.screen_ref_qp = stats.qp;
                return Some(frame);
            }
            if frame.frame_type == FrameType::Key {
                self.screen_key_weight = if self.screen_key_weight == 0 {
                    weight
                } else {
                    (3 * self.screen_key_weight + weight) / 4
                };
            } else {
                let cap = SCREEN_HORIZON_FRAMES as u64;
                if self.screen_inter_count >= cap {
                    self.screen_inter_weight =
                        self.screen_inter_weight * u128::from(cap - 1) / u128::from(cap);
                    self.screen_inter_count = cap - 1;
                }
                self.screen_inter_weight = self.screen_inter_weight.saturating_add(weight);
                self.screen_inter_count += 1;
            }
        }
        let complexity = coded_complexity(&frame, stats.qp, reference);
        let observed = (weight << 8) / u128::from(complexity);
        let model = &mut self.model_q8[usize::from(screen)][class(&frame)][usize::from(flat)];
        let blended = model.map_or(observed, |k| (3 * u128::from(k) + observed) / 4);
        *model = Some(u64::try_from(blended).unwrap_or(u64::MAX));
        Some(frame)
    }

    /// Adds `bits` spent against `budget` to the drift.
    fn spend(&mut self, bits: u64, budget: u64) {
        let bits = i64::try_from(bits).unwrap_or(i64::MAX);
        let budget = budget as i64;
        self.drift = self
            .drift
            .saturating_add(bits)
            .saturating_sub(budget)
            .clamp(-self.drift_limits.0, self.drift_limits.1);
        self.excess = self.excess.saturating_add(bits).saturating_sub(budget);
    }

    /// Charge the initial buffer deficit in full. An expensive first key can
    /// otherwise force coarse inter references that the refinement limit keeps
    /// for the whole clip. Leave a window for correction before the next key
    /// and keep the normal repayment for quiet or short plans.
    fn window_drift(&self, window: &[FramePlanInfo], ending: bool) -> i128 {
        let drift = i128::from(self.drift);
        let debt = drift.min(i128::from(self.excess).max(0));
        if ending {
            return debt;
        }
        let Some(first) = window.first() else {
            return drift;
        };
        if self.horizon != 1
            || debt <= 0
            || self.opening_complexity == 0
            || first.frame_index != 1
            || first.display_index < self.debt_end
            || window.len() <= VBR_HORIZON_FRAMES as usize
            || first.group_end.saturating_sub(self.planned_end) < VBR_HORIZON_FRAMES as u64
            || !window.iter().all(detailed_inter)
        {
            return drift;
        }
        let extra = if first.bit_depth == BitDepth::Ten {
            2
        } else {
            let anchors = window.iter().filter(|f| f.layer == 0).count() as u128;
            let load = anchors * u128::from(first.complexity) / u128::from(self.opening_complexity);
            load.min(2) as i128
        };
        drift - debt + debt * 2 / (2 + extra)
    }

    /// The bits that the budget of `window` pays for `info`. The frames up to the
    /// next key share the cost of a key ahead, as far as the drift can carry it, so
    /// those before the key do not pay it all.
    fn charge(&self, window: &[FramePlanInfo], info: &FramePlanInfo, bits: u64) -> u64 {
        let is_first = window.first().map(|f| f.frame_index) == Some(info.frame_index);
        if info.frame_type != FrameType::Key
            || is_first
            || !(self.budgets.is_empty() || self.clock_row())
        {
            return bits;
        }
        let group = info.display_index..info.group_end;
        let seen = window.iter().filter(|f| group.contains(&f.display_index));
        let seen = seen.count().max(1) as u64;
        let carried = self.drift_limits.1 as u64 / self.frame_bits.max(1);
        let frames = info.group_end.saturating_sub(info.display_index);
        let frames = frames.min(carried).max(seen);
        (u128::from(bits) * u128::from(seen) / u128::from(frames)) as u64
    }

    /// The lowest base at which the budget pays every [`Self::charge`].
    fn fit_window(&self, window: &[FramePlanInfo], budget: u64, max: u16) -> u16 {
        let picked = first_fitting_qindex(1, max, |base| {
            let mut sizes = window.iter().zip(self.plan_sizes(base, window));
            let debit = |left: u64, (info, bits)| left.checked_sub(self.charge(window, info, bits));
            sizes.try_fold(budget, debit).is_some()
        });
        if self.log_window && std::env::var_os("SPLOT_RND_DOMAIN").is_some() {
            domain::audit(self, window, budget, max, picked);
        }
        picked
    }

    /// The position of the frame in the open plan, if all frames before it are coded
    /// and there is one. The frames from there on can be fitted to actual sizes.
    fn next_layer(&self, info: &FramePlanInfo) -> Option<usize> {
        let is_next = |frame: &FramePlanInfo| frame.frame_index == info.frame_index;
        let at = self.open.frames.iter().position(is_next)?;
        (at > 0 && self.planned.is_empty()).then_some(at)
    }

    fn planned_qp(&mut self, info: &FramePlanInfo) -> u16 {
        if self.planned.len() >= 64 {
            self.planned.pop_front();
        }
        self.planned
            .push_back((*info, self.budget(info.display_index)));
        with_offset(self.base, info.qindex_offset, info.bit_depth)
    }

    /// The predicted sizes of the next frames in a plan with this base.
    fn plan_sizes<'a>(
        &'a self,
        base: u16,
        frames: impl IntoIterator<Item = &'a FramePlanInfo> + 'a,
    ) -> impl Iterator<Item = u64> + 'a {
        let mut reference = self.base_reference;
        frames.into_iter().map(move |info| {
            let qindex = with_offset(base, info.qindex_offset, info.bit_depth);
            let bits = self.predict_from(reference, info, qindex);
            if info.layer == 0 {
                reference = Some(qindex);
            }
            bits
        })
    }

    fn plan_screen_window(
        &mut self,
        window: &[FramePlanInfo],
        first: &FramePlanInfo,
        (is_first, ending): (bool, bool),
        frames: i64,
        target: i64,
    ) {
        let max = highest_base(window, first.bit_depth);
        let is_cbr = self.horizon == 1;
        let frame_bits = self.frame_bits.max(1) as i64;
        let buf_frames = (self.drift_limits.1.saturating_mul(2) / frame_bits).max(frames);
        let single_pass = self.single_pass_vbr();
        let key_h = SCREEN_KEY_HORIZON_FRAMES;
        let short_h = (OPENING_FRAMES.max(frames) as u64).min(key_h);
        let changes = |f: &FramePlanInfo| {
            f.frame_type == FrameType::Inter
                && if matches!(self.opening, Opening::Motion(_)) {
                    !is_flat(f)
                } else {
                    f.complexity > f.min_complexity
                }
        };
        let changing = window.iter().any(changes);
        let price_key = changing && self.opening == Opening::Charge;
        let guard = matches!(self.opening, Opening::Guard(_) | Opening::Motion(_));
        let initial = self.opening.lower_bound(
            changing,
            self.moving_inter && first.frame_type != FrameType::Key && !is_first,
            self.screen_inter_count != 0 && !is_first,
        );
        let (price, limit) = if self.page != Page::None && first.frame_type == FrameType::Key {
            let left = first
                .group_end
                .min(self.budgets.len() as u64)
                .saturating_sub(first.display_index);
            let funds = self
                .ledger
                .as_ref()
                .map_or(target as u64, |b| b.room(first.display_index));
            self.page.caps(
                self.frame_bits,
                self.budget(first.display_index),
                changing,
                left,
                funds,
            )
        } else {
            (u64::MAX, u64::MAX)
        };
        let room = if guard && first.frame_type == FrameType::Key {
            self.ledger
                .as_ref()
                .map_or(u64::MAX, |b| b.room(first.display_index))
                .min(limit)
        } else {
            limit
        };
        let reserve = if guard {
            self.ledger.as_ref().map_or(self.frame_bits, |b| b.pace())
        } else {
            self.frame_bits
        };
        let (entry_span, entry_price) = if is_first && self.clock_row() {
            self.entry.quote(window, &self.budgets, self.frame_bits)
        } else {
            (u64::MAX, u64::MAX)
        };
        let price = price.min(entry_price);
        let terminal =
            !is_first && self.clock_row() && self.exit.active(self.duration_left, window);
        let balance = if terminal {
            self.exit.balance(target, self.excess)
        } else {
            None
        };
        let win_bits = |base: u16| -> Option<u64> {
            window.iter().try_fold(0u64, |sum, info| {
                let q = with_offset(base, info.qindex_offset, info.bit_depth);
                let bits = self.predict(info, q);
                if bits > price && info.frame_index == first.frame_index {
                    return None;
                }
                let charge = if info.frame_type == FrameType::Key {
                    let span = if price_key || (terminal && info.display_index != 0) {
                        frames as u64
                    } else if single_pass {
                        info.group_end
                            .saturating_sub(info.display_index)
                            .clamp(short_h, key_h)
                    } else {
                        key_h
                    };
                    let span = if info.frame_index == first.frame_index {
                        span.min(entry_span)
                    } else {
                        span
                    };
                    u64::try_from(u128::from(bits) * frames as u128 / u128::from(span)).ok()?
                } else {
                    bits
                };
                sum.checked_add(charge)
            })
        };
        let key_limit = |budget: u64| {
            let bits = u128::from(budget) * u128::from(key_h) / frames as u128;
            u64::try_from(bits).unwrap_or(u64::MAX)
        };
        if is_first {
            let chosen = first_fitting_qindex(initial, max, |b| {
                win_bits(b).is_some_and(|bits| bits <= target as u64)
            });
            let prediction = win_bits(chosen);
            self.base = chosen;
            self.ending_limit = self.base;
            self.screen_key_limit = key_limit(target as u64).min(room);
            if self.log_window {
                eprintln!(
                    "screen start={} changing={changing} initial={initial} target={target} projected={:?} base={} key_room={} entry_span={entry_span} entry_price={entry_price}",
                    first.display_index, prediction, self.base, self.screen_key_limit
                );
            }
            return;
        }
        let proj = if ending {
            frames
        } else if is_cbr {
            frames.max(buf_frames.saturating_mul(2).min(SCREEN_HORIZON_FRAMES))
        } else {
            frames.max(SCREEN_HORIZON_FRAMES)
        };
        let cap = SCREEN_HORIZON_FRAMES.saturating_mul(frame_bits);
        let mut eff_excess = i128::from(if is_cbr {
            self.drift
        } else {
            self.excess.clamp(-cap, cap)
        });
        if ending {
            let tolerance = i128::from(first.display_index) * i128::from(self.frame_bits) / 50;
            eff_excess = eff_excess.min((i128::from(self.excess) - tolerance).max(0));
        }
        let has_key = window.iter().any(|f| f.frame_type == FrameType::Key);
        let all_flat = !has_key && window.iter().all(is_flat);
        if all_flat && eff_excess >= 0 && !ending {
            self.ending_limit = self.base;
            return;
        }
        let proj_target = i128::from(proj) * i128::from(reserve);
        let low_buffer = is_cbr && self.drift > self.drift_limits.1 * 3 / 4;
        let min_proj = proj_target / if low_buffer { 4 } else { 2 };
        let max_proj = proj_target + proj_target / if has_key { 4 } else { 2 };
        let proj_budget = (proj_target - eff_excess).clamp(min_proj, max_proj) as u128;
        let repay_h = if eff_excess < 0 {
            proj.min(frames.max(24))
        } else {
            proj
        };
        let repaid = eff_excess * i128::from(frames) / i128::from(repay_h.max(1));
        let local = target
            .saturating_sub(repaid as i64)
            .clamp(target / 2, target.saturating_mul(2)) as u64;
        let win_budget = balance.unwrap_or(local);
        let future = (proj - frames).max(0) as u128;
        let avg_inter = self.screen_inter_weight / u128::from(self.screen_inter_count.max(1));
        let key_reserve_w = if !has_key && eff_excess <= 0 {
            self.screen_key_weight / SCREEN_HORIZON_FRAMES as u128
        } else {
            0
        };
        let base = first_fitting_qindex(initial, max, |b| {
            let Some(wb_key) = win_bits(b).filter(|&bits| all_flat || bits <= win_budget) else {
                return false;
            };
            if balance.is_some() {
                return true;
            }
            let d = u128::from(divisor(b, first, true)).max(1);
            let future_bits = future.saturating_mul(avg_inter / d + key_reserve_w / d);
            u128::from(wb_key).saturating_add(future_bits) <= proj_budget
        });
        let projection = win_bits(base);
        self.screen_key_limit = key_limit(win_budget).min(room);
        if self.exit == Exit::Limit
            && let Some(funds) = balance
        {
            self.screen_key_limit = self.screen_key_limit.min(funds);
        }
        let (mut fall, mut rise) = SCREEN_QINDEX_STEPS;
        if all_flat {
            fall = 24;
            rise = 0;
        } else if first.frame_type == FrameType::Key {
            rise = max;
        } else if self.base < 64 {
            rise = 64;
        }
        if (single_pass || self.page == Page::Settle) && eff_excess > 0 {
            fall = 0;
        }
        let lowest = self.base.saturating_sub(fall);
        if !ending {
            self.ending_limit = base.max(lowest);
        }
        let highest = self.base.saturating_add(rise).min(self.ending_limit);
        let still = |f: &&FramePlanInfo| f.frame_type == FrameType::Inter && is_flat(f);
        let still = window.iter().take_while(still).count() as u16;
        let base = base.min(
            self.base
                .max(base.saturating_sub(still.saturating_mul(SCREEN_QINDEX_STEPS.0))),
        );
        self.base = base.clamp(lowest, highest.max(lowest));
        if self.log_window {
            eprintln!(
                "screen start={} changing={changing} initial={initial} target={target} projected={projection:?} wanted={base} base={} key_room={} mean={reserve}",
                first.display_index, self.base, self.screen_key_limit
            );
        }
    }
}

impl RateController for Vbr {
    fn admit(&mut self, start: u64, len: usize, end: u64) -> bool {
        self.duration_left = (self.budgets.len() as u64).saturating_sub(start);
        let Some(book) = &mut self.ledger else {
            return true;
        };
        let (Ok(start), Ok(end)) = (usize::try_from(start), usize::try_from(end)) else {
            return false;
        };
        self.drift = 0;
        self.excess = 0;
        book.prepare(&self.budgets, start, len, end)
    }
    fn bill_packet(&mut self, bytes: usize) {
        if let Some(book) = &mut self.ledger {
            book.packet(bytes);
        }
    }
    fn reconciled(&self) -> bool {
        self.ledger.as_deref().is_none_or(ledger::Ledger::settled)
    }
    fn sample_screen_rows(&self) -> bool {
        self.opening.sampling() && !self.screen_motion
    }
    fn estimate(&self, frame: &FramePlanInfo, q: u16) -> (u64, u64) {
        (self.budget(frame.display_index), self.predict(frame, q))
    }
    /// Fit a common base to the predicted window cost after drift repayment.
    /// In CBR, defer part of the opening debt without deferring any initial
    /// buffer deficit. Windows with no new frames settle up within the excess.
    /// Screen content has its own projection and step limits, and settles up in its
    /// last 8 frames only: a page can still change before those. The limit on how
    /// fast natural frames get finer keeps bits for later ones, so the last frame of
    /// a clip has none.
    /// A screen group with sustained motion uses the residual fit for inter frames.
    fn plan_window(&mut self, window: &[FramePlanInfo]) {
        let Some((first, rest)) = window.split_first() else {
            return;
        };
        if self.is_screen != first.is_screen {
            self.is_screen = first.is_screen;
            self.planned_end = 0;
            self.after_page = false;
        }
        let key = first.frame_type == FrameType::Key;
        if key || (first.is_screen && self.sample_screen_rows() && detailed_inter(first)) {
            let (start, end) = if !key && self.opening.forward() {
                let start = first.display_index.saturating_add(1);
                (start, start.saturating_add(VBR_HORIZON_FRAMES as u64))
            } else {
                let start = window
                    .iter()
                    .map(|f| f.display_index)
                    .min()
                    .unwrap_or(first.display_index);
                (
                    start,
                    start
                        .saturating_add(u64::from(key))
                        .saturating_add(self.opening.span()),
                )
            };
            let remaining = start..end.min(first.group_end);
            let in_group = |f: &&FramePlanInfo| remaining.contains(&f.display_index);
            let mut group = rest.iter().filter(in_group).peekable();
            self.screen_motion = first.is_screen
                && !first.repeated_rows
                && (self.single_pass_vbr()
                    || self.opening == Opening::Residual
                    || self.opening.sampling())
                && group.peek().is_some()
                && group.all(detailed_inter)
                && (key
                    || self.opening != Opening::Through
                    || rest.iter().filter(in_group).count() == VBR_HORIZON_FRAMES as usize);
            self.after_page = self.screen_motion && !key && self.planned_end != 0;
            if self.screen_motion && key {
                self.screen_key_limit = self.frame_bits * SCREEN_KEY_HORIZON_FRAMES;
            }
            if self.log_window && first.is_screen {
                eprintln!(
                    "screen-model index={} key={key} repeat={} residual={} n={}",
                    first.display_index,
                    first.repeated_rows,
                    self.screen_motion,
                    window.len()
                );
            }
        }
        let is_first = self.planned_end == 0;
        let (mut end, mut target) = (0, 0i64);
        for info in window {
            end = end.max(info.display_index.saturating_add(1));
            target = target.saturating_add(self.budget(info.display_index) as i64);
        }
        let is_page = first.is_screen && !self.screen_motion;
        let last = if is_page {
            VBR_HORIZON_FRAMES as usize
        } else {
            usize::MAX
        };
        let ending = end <= self.planned_end && window.len() <= last;
        self.planned_end = self.planned_end.max(end);
        let frames = i64::try_from(window.len()).unwrap_or(i64::MAX);
        let start = first.display_index;
        if is_page {
            self.debt_end = start.saturating_add(VBR_DEBT_FRAMES as u64);
            self.open.frames.clear();
            self.plan_screen_window(window, first, (is_first, ending), frames, target);
            return;
        }
        if self.horizon != 1 {
            let planned = frames.saturating_mul(self.frame_bits as i64);
            self.drift_limits.1 = self.drift_limits.1.max(planned);
        }
        let horizon = if ending {
            frames
        } else if start < self.debt_end {
            frames.max(VBR_DEBT_FRAMES)
        } else {
            frames.max(self.horizon)
        };
        let drift = self.window_drift(window, ending);
        let repaid = self.repayment(frames, drift, horizon);
        if self.log_window && self.clock_row() && self.after_page {
            eprintln!(
                "carry index={} frames={frames} left={} drift={drift} excess={} target={target} repaid={repaid}",
                first.display_index, self.duration_left, self.excess
            );
        }
        let budget = self.settle(target, repaid, ending);
        let max = highest_base(window, first.bit_depth);
        let mut desired = self.fit_window(window, budget as u64, max);
        if self.screen_motion && (key || self.open.frames.is_empty()) {
            desired = desired.max(self.opening.start().min(max));
        }
        let inter = first.frame_type == FrameType::Inter;
        let buffer_high = self.horizon == 1 && self.drift < -self.drift_limits.0 / 2;
        let is_last_frame = ending && frames == 1;
        if inter && !is_first && !buffer_high && !is_last_frame {
            let credit = -self.drift.min(0);
            let base_only = self.horizon == 1
                && frames > 1
                && self.excess < 0
                && window
                    .iter()
                    .all(|f| f.layer == 0 && f.frame_type == FrameType::Inter);
            let scale = if base_only {
                self.drift_limits.0.min(target)
            } else {
                self.drift_limits.0
            };
            let extra = credit.min(scale) * i64::from(INTER_QINDEX_DROP) / scale.max(1);
            let min = self.base.saturating_sub(INTER_QINDEX_DROP + extra as u16);
            self.base = desired.max(min.min(max));
        } else {
            self.base = desired;
        }
        self.open = OpenPlan {
            frames: window.to_vec(),
            budget: budget as u64,
            is_last: ending,
            base: self.base,
        };
    }

    /// The frames of a mini-GOP get their qindex layer by layer. Fit the base of the
    /// next layer to what the layers before it left of the window budget. Bits to
    /// spare are for the next base frame, which more frames predict from.
    fn frame_qp(&mut self, info: &FramePlanInfo) -> u16 {
        if let Some(at) = self.next_layer(info) {
            let window = &self.open.frames[at..];
            let target: u64 = window.iter().map(|f| self.budget(f.display_index)).sum();
            let least = least_budget(target, self.open.is_last);
            let budget = self.open.budget.max(least);
            let desired = self.fit_window(window, budget, highest_base(window, info.bit_depth));
            self.base = desired.max(self.open.base);
        }
        self.planned_qp(info)
    }

    /// Limit natural frames to their budget plus the largest repayable debt.
    /// On screens only keys have a limit. A noisy background can cost far
    /// more than predicted below the step that removes the noise.
    fn frame_limit(&self, info: &FramePlanInfo) -> Option<u64> {
        if self.key_room
            && info.frame_type == FrameType::Key
            && let Some(book) = &self.ledger
        {
            let cap = if info.is_screen {
                self.screen_key_limit
            } else {
                (self.drift_limits.1 as u64).saturating_add(self.budget(info.display_index))
            };
            return Some(cap.min(book.room(info.display_index)));
        }
        if info.is_screen {
            return (info.frame_type == FrameType::Key).then_some(self.screen_key_limit);
        }
        let overspend = self.drift_limits.1 as u64;
        Some(overspend.saturating_add(self.budget(info.display_index)))
    }

    fn window_base_qindex(&self) -> Option<u16> {
        (self.planned_end > 0).then_some(self.base)
    }

    /// Learns from the frame. A frame at a higher qindex than planned was
    /// coded again, and raises the base of the rest of the window as far.
    fn update(&mut self, stats: &FrameStats) {
        if let Some(book) = &mut self.ledger {
            book.commit(Some(stats.display_index), stats.bits);
        }
        let Some(frame) = self.learn(stats) else {
            return;
        };
        let planned = with_offset(self.base, frame.qindex_offset, frame.bit_depth);
        self.base += stats.qp.saturating_sub(planned);
    }

    fn update_show_existing(&mut self, bits: u64) {
        if let Some(book) = &mut self.ledger {
            book.commit(None, bits);
        }
        self.spend(bits, 0);
    }

    /// The repeat's own budget is credited, so later windows get the bits
    /// it saves.
    fn update_repeat(&mut self, bits: u64, display_index: u64) {
        self.spend(bits, self.budget(display_index));
        if let Some(book) = &mut self.ledger {
            book.commit(Some(display_index), bits);
        }
    }
}

/// Constant bitrate: every window meets the target, and no frame overflows
/// the encoder buffer, the buffer size minus the decoder buffer level. The
/// drift is the encoder level minus half the buffer, so it stays within half
/// the buffer either way; it starts from the initial decoder level, and the
/// windows steer it back to half the buffer.
#[derive(Debug, Clone)]
pub struct Cbr {
    vbr: Vbr,
    buffer_bits: u64,
    /// The lowest base qindex: 1, or that of the rate factor in capped CRF.
    floor: u16,
    /// See [`RateController::is_buffer_limited`].
    is_limited: bool,
    /// The predicted drift of the frames of this wave that have a qindex.
    pending: i64,
    key_reserve: u64,
    /// The lowest base qindex at which the next frames fit the buffer, and the highest
    /// one at which they do not run it empty. Both hold for one layer: the base of the
    /// budget does not remember them.
    buffer_range: (u16, u16),
    /// The drift before the open plan, and the sizes of its coded frames.
    plan_drift: i64,
    coded: Vec<u64>,
    /// Inter pictures after the anchor in a closing plan, in reverse coding order.
    tail: Vec<FramePlanInfo>,
}

impl Cbr {
    /// A CBR controller for `bitrate_kbps` with a decoder buffer of
    /// `buffer_ms` at that bitrate that holds `initial_ms` before the first
    /// frame, at `frame_rate` frames per second.
    ///
    /// # Errors
    /// Returns [`Error::InvalidBitrate`] for a bitrate outside
    /// `1..=`[`MAX_BITRATE_KBPS`] or a buffer outside `1..=`[`MAX_BUFFER_MS`],
    /// [`Error::InvalidInitialBuffer`] for an initial level above the buffer,
    /// and [`Error::InvalidFrameRate`] for a zero frame-rate term.
    pub fn new(
        bitrate_kbps: u32,
        (buffer_ms, initial_ms): (u32, u32),
        frame_rate: (u32, u32),
    ) -> Result<Self> {
        check_cbr(bitrate_kbps, (buffer_ms, initial_ms), frame_rate)?;
        let buffer_bits = u64::from(bitrate_kbps) * u64::from(buffer_ms);
        let initial_bits = u64::from(bitrate_kbps) * u64::from(initial_ms);
        let frame_bits = frame_bits(bitrate_kbps, frame_rate);
        let half = buffer_bits as i64 / 2;
        let mut vbr = Vbr::with_limits(frame_bits, 1, (half, half));
        vbr.drift = (half - initial_bits as i64).clamp(-half, half);
        Ok(Self {
            vbr,
            buffer_bits,
            floor: 1,
            is_limited: false,
            pending: 0,
            key_reserve: 0,
            buffer_range: (1, u16::MAX),
            plan_drift: 0,
            coded: Vec::new(),
            tail: Vec::new(),
        })
    }

    /// Capped CRF: the bitrate is a maximum, and frames get the base qindex `floor`
    /// while it pays for them.
    pub(crate) fn capped(mut self, floor: u16) -> Self {
        self.floor = floor;
        self.buffer_range.0 = floor;
        self
    }

    /// Whether the maximum bitrate and what more than half of the buffer holds pay for
    /// the window at the floor of capped CRF. A key costs the window's share of its whole
    /// group, unlike in [`Vbr::charge`]: the buffer limits it on its own.
    fn affords_floor(&self, window: &[FramePlanInfo]) -> bool {
        if self.floor == 1 {
            return false;
        }
        let share = |info: &FramePlanInfo| {
            let group = info.display_index..info.group_end;
            let seen = window.iter().filter(|f| group.contains(&f.display_index));
            let seen = seen.count().max(1) as u64;
            let frames = info.group_end.saturating_sub(info.display_index);
            (seen, frames.max(seen))
        };
        let sizes = self.vbr.plan_sizes(self.floor, window);
        let costs = window.iter().zip(sizes).map(|(info, bits)| {
            let is_key = info.frame_type == FrameType::Key;
            let (seen, frames) = if is_key { share(info) } else { (1, 1) };
            u128::from(bits) * u128::from(seen) / u128::from(frames)
        });
        let arrives = u128::from(self.vbr.frame_bits) * window.len() as u128;
        let saved = self.vbr.drift.min(0).unsigned_abs();
        costs.sum::<u128>() <= arrives + u128::from(saved)
    }

    /// Whether the plan needs a base above the floor. A limited one stays so until the
    /// buffer has room for all its frames at the floor: only then does a longer mini-GOP
    /// fit too, as most of its bits are in the first unit.
    fn is_limited_by(&self, window: &[FramePlanInfo]) -> bool {
        if self.vbr.base.max(self.buffer_range.0) > self.floor {
            return true;
        }
        let sizes = self.vbr.plan_sizes(self.floor, window);
        let room = self.vbr.drift_limits.1.saturating_sub(self.vbr.drift);
        self.is_limited && sizes.fold(0, u64::saturating_add) > room.max(0) as u64
    }

    fn base(&self) -> u16 {
        let (finest, coarsest) = self.buffer_range;
        self.vbr.base.min(coarsest).max(finest)
    }

    /// Charges `bits` outside a coded frame to the last frame of the plan with a size.
    fn add_to_last(&mut self, bits: u64) {
        match self.coded.last_mut() {
            Some(last) => *last = last.saturating_add(bits),
            None => self.plan_drift = self.plan_drift.saturating_add_unsigned(bits),
        }
    }

    /// The base qindices between which the frames of the plan without a size keep the
    /// encoder buffer neither full nor empty: a natural key and the mini-GOP after it, or
    /// the rest of a mini-GOP and the next one. The first of the two limits that a base
    /// reaches decides, since the frames after it do not depend on that base. Below the
    /// range a key takes the bits of the base frame that the whole mini-GOP copies, and
    /// the frames after a base frame those of the next one. Above it the plan saves bits
    /// for later frames that the buffer cannot hold. It drains when a frame is shown, so
    /// a hidden frame shares that with the next frame shown.
    fn fit_buffer(&self, frames: &[FramePlanInfo]) -> (u16, u16) {
        let at = self.coded.len();
        let rest = &frames[at..];
        let mut inter = rest.iter().filter(|f| f.frame_type == FrameType::Inter);
        let base = inter.clone().find(|f| f.layer == 0);
        let anchor = base.or_else(|| inter.next_back());
        let Some(anchor) = anchor.filter(|info| !info.is_screen) else {
            return (self.floor, u16::MAX);
        };
        let end = at + rest.partition_point(|f| f.display_index <= anchor.display_index);
        let mut shown: Vec<u64> = frames[..end].iter().map(|f| f.display_index).collect();
        shown.push(anchor.display_index.saturating_add(1));
        for i in (1..shown.len()).rev() {
            shown[i - 1] = shown[i - 1].min(shown[i]);
        }
        let (lowest, highest) = (-self.vbr.drift_limits.0, self.vbr.drift_limits.1);
        let max = highest_base(&frames[at..end], anchor.bit_depth);
        let first_limit = |base| {
            let mut drift = self.plan_drift;
            let mut before = shown[0];
            let planned = self.vbr.plan_sizes(base, &frames[at..end]);
            let sizes = self.coded.iter().copied().chain(planned).chain([0]);
            for (i, (bits, &shown)) in sizes.zip(&shown).enumerate() {
                let drained = self.vbr.frame_bits.saturating_mul(shown - before);
                before = shown;
                drift = drift.saturating_sub_unsigned(drained);
                if i > at && drift <= lowest {
                    return Ordering::Less;
                }
                drift = drift.clamp(lowest, highest).saturating_add_unsigned(bits);
                if i >= at && drift > highest {
                    return Ordering::Greater;
                }
            }
            Ordering::Equal
        };
        let finest = first_fitting_qindex(self.floor, max, |base| first_limit(base).is_le());
        let coarsest = first_fitting_qindex(finest, max, |base| first_limit(base + 1).is_lt());
        (finest, coarsest)
    }

    /// Coarse inter pictures with almost no residual can make a finer
    /// reference hierarchy look cheap. At a new key, use the next lower
    /// layer's calibration only when both it and the prior disagree.
    fn refresh_inter_models(&mut self, bit_depth: BitDepth) {
        let models = &mut self.vbr.model_q8[0];
        for i in 2..CLASSES {
            let (Some(lower), Some(detail)) = (models[i - 1][0], models[i][0]) else {
                continue;
            };
            let prior = INITIAL_MODEL_Q8[i] << (bit_depth.bits() - 8);
            let estimate = u128::from(lower) * u128::from(INITIAL_MODEL_Q8[i])
                / u128::from(INITIAL_MODEL_Q8[i - 1]);
            if detail < prior / 2 && u128::from(detail) * 4 < estimate {
                models[i][0] = Some(estimate as u64);
            }
        }
    }

    /// Reprice the remaining pictures after each wave. Count pictures in
    /// flight at their predicted size, then use actual bits as they arrive.
    /// A frame period on each side damps tiny remainders. Apply ten of the
    /// 24 qindex steps per doubling, capped at a third of an octave.
    fn tail_adjustment(&self) -> i16 {
        let frame = self.vbr.frame_bits;
        let spent = self.vbr.drift.saturating_add(self.pending);
        let budget = (self.tail.len() as i64)
            .saturating_mul(frame as i64)
            .saturating_sub(spent)
            .max(0) as u64;
        let sizes = self.vbr.plan_sizes(self.base(), self.tail.iter().rev());
        let estimate = sizes.fold(0, u64::saturating_add);
        let delta = log2_q8(estimate.saturating_add(frame)) - log2_q8(budget.saturating_add(frame));
        (delta * 10 / 256).clamp(-8, 8) as i16
    }
}

impl RateController for Cbr {
    fn plan_window(&mut self, window: &[FramePlanInfo]) {
        self.key_reserve = 0;
        if let [key, anchor, ..] = window
            && key.frame_type == FrameType::Key
            && !key.is_screen
        {
            if key.frame_index == 0 {
                if anchor.display_index > 1 && !is_flat(anchor) {
                    let hidden = window[1..].iter().take_while(|f| f.display_index > 1);
                    let reserve = (hidden.count() as u64).saturating_mul(256);
                    self.key_reserve = self.vbr.frame_bits.max(reserve);
                }
            } else if self.vbr.excess < 0 && window.iter().any(|f| f.layer > 0 && !is_flat(f)) {
                self.refresh_inter_models(key.bit_depth);
            }
        }
        self.vbr.plan_window(window);
        let is_affordable = self.affords_floor(window);
        if is_affordable {
            self.vbr.base = self.floor;
            self.key_reserve = 0;
        }
        self.plan_drift = self.vbr.drift;
        self.coded.clear();
        self.buffer_range = self.fit_buffer(window);
        self.is_limited = self.is_limited_by(window);
        self.tail.clear();
        let Some(first) = window.first() else {
            return;
        };
        let group = || window.iter().filter(|f| f.display_index < first.group_end);
        if !is_affordable
            && !first.is_screen
            && first.frame_index > 1
            && group().any(|f| f.display_index.saturating_add(1) >= first.group_end)
            && group().all(|f| f.frame_type == FrameType::Inter)
            && group().any(|f| f.layer > 0)
        {
            self.tail.extend(group().skip(1));
            self.tail.reverse();
        }
    }

    /// Adjust the closing plan before enforcing the decoder buffer limit. After each
    /// layer, fit the frames that are left to the room that the coded ones leave.
    fn frame_qp(&mut self, info: &FramePlanInfo) -> u16 {
        if self.vbr.next_layer(info) == Some(self.coded.len()) {
            self.buffer_range = self.fit_buffer(&self.vbr.open.frames);
        }
        let (finest, coarsest) = self.buffer_range;
        let limit = |base| with_offset(base, info.qindex_offset, info.bit_depth);
        let planned = self.vbr.planned_qp(info);
        let mut qindex = planned.min(limit(coarsest)).max(limit(finest));
        if self
            .tail
            .last()
            .is_some_and(|f| f.frame_index == info.frame_index)
        {
            qindex = qindex
                .saturating_add_signed(self.tail_adjustment())
                .clamp(limit(self.floor), max_qindex(info.bit_depth));
            self.tail.pop();
        }
        let level = (self.buffer_bits as i64 / 2)
            .saturating_add(self.vbr.drift)
            .saturating_add(self.pending)
            .max(0) as u64;
        let room = (self.buffer_bits + self.vbr.frame_bits)
            .saturating_sub(level)
            .min(self.buffer_bits);
        let max = max_qindex(info.bit_depth);
        let mut bits = self.vbr.predict(info, qindex);
        let [detail, flat] = self.vbr.model_q8[usize::from(info.is_screen)][class(info)];
        let modeled = !info.is_screen || flat.filter(|_| is_flat(info)).or(detail).is_some();
        if modeled && bits > room && qindex < max {
            qindex = first_fitting_qindex(qindex + 1, max, |q| self.vbr.predict(info, q) <= room);
            bits = self.vbr.predict(info, qindex);
        }
        let predicted =
            i64::try_from(if modeled { bits } else { bits.min(room) }).unwrap_or(i64::MAX);
        self.pending = self
            .pending
            .saturating_add(predicted.saturating_sub(self.vbr.frame_bits as i64));
        qindex
    }

    /// A bundled inter unit can need more than the first refill, even at
    /// MaxQ. Budget one extra period or 32 bytes per hidden picture for
    /// small streams where headers alone take much of the refill.
    fn frame_limit(&self, info: &FramePlanInfo) -> Option<u64> {
        (self.key_reserve > 0 && info.frame_index == 0).then(|| {
            let room = (self.vbr.drift_limits.0 - self.vbr.drift) as u64;
            (room - (room / 2).min(self.key_reserve)).max(1)
        })
    }

    fn window_base_qindex(&self) -> Option<u16> {
        (self.vbr.planned_end > 0).then(|| self.base())
    }

    fn is_buffer_limited(&self) -> bool {
        self.is_limited
    }

    fn update(&mut self, stats: &FrameStats) {
        self.pending = 0;
        let Some(frame) = self.vbr.learn(stats) else {
            return;
        };
        self.coded.push(stats.bits);
        if frame.is_screen {
            let planned = with_offset(self.vbr.base, frame.qindex_offset, frame.bit_depth);
            self.vbr.base += stats.qp.saturating_sub(planned);
        }
    }

    fn update_show_existing(&mut self, bits: u64) {
        self.add_to_last(bits);
        self.vbr.update_show_existing(bits);
    }

    fn update_repeat(&mut self, bits: u64, display_index: u64) {
        self.add_to_last(bits);
        self.vbr.update_repeat(bits, display_index);
    }
}

/// `log2(x)` in Q8, linear between powers of two; `0` for `x <= 1`.
fn log2_q8(x: u64) -> i64 {
    let k = x.max(1).ilog2();
    let mantissa = if k >= 8 { x >> (k - 8) } else { x << (8 - k) };
    i64::from(k) * 256 + (mantissa & 0xff) as i64
}

/// Retries of one frame that [`recode_qindex`] aims freely; each later retry rises
/// at least `2^k` qindex (`k` counting them), so a frame reaches `MaxQ` (255 or
/// 303) within eight more.
pub(crate) const MAX_RECODES: usize = 3;

/// The qindex to code a frame again at after `tries`, its `(qindex, bits)` so
/// far, or `None` when the last stays. While all tries are too large for `sizes`, the
/// retry is a [`coarser`] one. When a retry is too small, the next search between it
/// and the coarsest that is too large, with `log2(bits)` linear in qindex. After
/// [`MAX_RECODES`] the finest that fits stays.
pub(crate) fn recode_qindex(
    tries: &[(u16, u64)],
    sizes: RangeInclusive<u64>,
    bit_depth: BitDepth,
) -> Option<u16> {
    let &(_, last) = tries.last()?;
    if sizes.contains(&last) {
        return None;
    }
    let (least, room) = sizes.into_inner();
    let Some(&(high, small)) = tries.iter().filter(|t| t.1 <= room).min() else {
        return coarser(tries, room.max(1), bit_depth);
    };
    let &(low, large) = tries.iter().filter(|t| t.1 > room && t.0 < high).max()?;
    if tries.len() > MAX_RECODES || high - low < 2 {
        return (last > room).then_some(high);
    }
    let fall = log2_q8(large) - log2_q8(small);
    let need = log2_q8(large) - log2_q8(least.midpoint(room));
    let rise = i64::from(high - low) * need / fall.max(1);
    Some((low + rise as u16).clamp(low + 1, high - 1))
}

/// The first retry takes the step that fits when bits scale as `1 / step`;
/// later ones move `log2(bits)` linearly in qindex along the flattest falling
/// secant from an earlier try to the last, and past [`MAX_RECODES`] rise at
/// least `2^k`.
fn coarser(tries: &[(u16, u64)], room: u64, bit_depth: BitDepth) -> Option<u16> {
    let &(qindex, bits) = tries.last()?;
    let max = max_qindex(bit_depth);
    if qindex >= max {
        return None;
    }
    let flattest = tries[..tries.len() - 1]
        .iter()
        .map(|&(before, more)| {
            (
                i64::from(qindex.saturating_sub(before)),
                log2_q8(more) - log2_q8(bits),
            )
        })
        .filter(|&(apart, fall)| apart > 0 && fall > 0)
        .min_by(|&(a, fall), &(b, other)| (fall * b).cmp(&(other * a)));
    let next = if let Some((apart, fall)) = flattest {
        let need = log2_q8(bits) - log2_q8(room);
        let rise = (apart * need + fall - 1) / fall;
        u16::try_from(i64::from(qindex) + rise).unwrap_or(max)
    } else {
        let target = u128::from(step(qindex, bit_depth)) * u128::from(bits) / u128::from(room);
        first_fitting_qindex(qindex + 1, max, |q| {
            u128::from(step(q, bit_depth)) >= target
        })
    };
    let extra = tries.len().saturating_sub(MAX_RECODES).min(15);
    Some(next.max(qindex.saturating_add(1 << extra)).min(max))
}

/// The decoder buffer of [`RateControlMode::CappedCrf`] and
/// [`RateControlMode::Cbr`], kept as the encoder level (the buffer size less
/// the decoder level): each temporal unit adds its bits, then one frame
/// period at the bitrate drains, and a full decoder buffer takes no more. A
/// unit that would take the level past the size underflows the decoder.
#[derive(Debug, Clone)]
pub(crate) struct DecoderBuffer {
    size: u64,
    drain: u64,
    level: u64,
}

impl DecoderBuffer {
    /// The buffer of `config`, or `None` for a mode without one.
    pub(crate) fn new(config: &crate::Config) -> Option<Self> {
        let (kbps, (buffer_ms, initial_ms)) = match config.rate_control {
            RateControlMode::CappedCrf {
                max_bitrate_kbps,
                buffer_ms,
                initial_ms,
                ..
            } => (max_bitrate_kbps, (buffer_ms, initial_ms)),
            RateControlMode::Cbr {
                bitrate_kbps,
                buffer_ms,
                initial_ms,
            } => (bitrate_kbps, (buffer_ms, initial_ms)),
            _ => return None,
        };
        let size = u64::from(kbps) * u64::from(buffer_ms);
        Some(Self {
            size,
            drain: frame_bits(kbps, config.frame_rate),
            level: size.saturating_sub(u64::from(kbps) * u64::from(initial_ms)),
        })
    }

    /// The bits a frame coded before `later` hidden and shown frames of its
    /// unit may take. It leaves them one frame period per hidden (reference)
    /// frame and a quarter period per shown frame, at most half the room.
    pub(crate) fn room(&self, (hidden, shown): (u64, u64)) -> u64 {
        let room = self.size.saturating_sub(self.level);
        let reserve = hidden.saturating_mul(self.drain) + shown.saturating_mul(self.drain / 4);
        (room - reserve.min(room / 2)).max(1)
    }

    /// Adds the bits of a coded or show-existing frame.
    pub(crate) fn add(&mut self, bits: u64) {
        self.level = self.level.saturating_add(bits);
    }

    /// The bits by which the decoder buffer would overflow when the next frame
    /// period arrives: the arrival less the room the decoder has emptied.
    pub(crate) fn overflow(&self) -> u64 {
        self.drain.saturating_sub(self.level)
    }

    /// Ends a temporal unit: an underflow empties the decoder buffer, then
    /// one frame period arrives.
    pub(crate) fn drain(&mut self) {
        self.level = self.level.min(self.size).saturating_sub(self.drain);
    }
}

/// The first pass of a two-pass VBR encode. Send frames in input order and
/// use the result of [`Self::finish`] for [`crate::Config::first_pass`].
pub struct FirstPass {
    pub(crate) encoder: crate::Encoder,
    bits: Vec<u64>,
    costs: Option<probe::ReusedCosts>,
    tail: Option<tail::Tail>,
    value: Option<value::Value>,
}

impl FirstPass {
    /// A first pass of `config` ([`crate::Config::first_pass_config`]).
    ///
    /// # Errors
    /// Returns a configuration or encoder setup error.
    pub fn new(config: &crate::Config) -> Result<Self> {
        let costs = probe::ReusedCosts::new(config)?;
        let tail = tail::Tail::trial(costs.is_some())?;
        let value = value::Value::trial(costs.is_some() || tail.is_some())?;
        Ok(Self {
            encoder: crate::Encoder::analysis(config)?,
            bits: Vec::new(),
            tail,
            value,
            costs,
        })
    }

    /// The handle that reads this pass's progress; see [`crate::Encoder::progress`].
    #[must_use]
    pub fn progress(&self) -> crate::Progress {
        self.encoder.progress()
    }

    /// Sends a frame built for the second pass. Repeat key frame requests
    /// ([`crate::SourceFrame::with_key_frame`]) so budgets match frame types.
    ///
    /// # Errors
    /// Retry [`Error::FrameConfigMismatch`] with a matching frame.
    /// A coding error while draining accepted frames stops the pass.
    pub fn send_frame(&mut self, frame: crate::SourceFrame) -> Result<()> {
        self.encoder.send_frame(frame)?;
        self.bits
            .push(if self.costs.is_some() { u64::MAX } else { 0 });
        self.drain()
    }

    /// The bits of each accepted frame, in input order.
    ///
    /// # Errors
    /// Returns the encoder's error.
    pub fn finish(self) -> Result<Vec<u64>> {
        self.finish_observed().map(|(bits, _)| bits)
    }
    pub(crate) fn finish_observed(
        mut self,
    ) -> Result<(Vec<u64>, Option<Box<crate::observation::Observations>>)> {
        self.encoder.flush()?;
        self.drain()?;
        if self.costs.is_some() && self.bits.contains(&u64::MAX) {
            return Err(Error::Unsupported {
                what: "missing lookahead weight",
            });
        }
        let rows = self.encoder.observed()?;
        if let Some(rows) = &rows {
            rows.check_bits(&self.bits)?;
        }
        if let Some(tail) = self.tail {
            let change = tail.apply(&mut self.bits);
            if rows.is_some() {
                if let Some((at, weight)) = change {
                    eprintln!("terminal-key at={at} weight={weight}");
                } else {
                    eprintln!("terminal-key unchanged");
                }
            }
        }
        if let Some(value) = self.value {
            let applied = value.apply(&mut self.bits);
            if rows.is_some() {
                eprintln!("group-value applied={applied}");
            }
        }
        Ok((self.bits, rows))
    }

    fn drain(&mut self) -> Result<()> {
        if let Some(model) = &self.costs {
            return self
                .encoder
                .estimate_groups(model, &mut self.bits)
                .map_err(|error| self.encoder.fail(error));
        }
        while let Some(packet) = self.encoder.receive_packet()? {
            if packet.frame_type == FrameType::Key {
                if let Some(tail) = &mut self.tail {
                    tail.key(packet.display_index, packet.random_access);
                }
                if let Some(value) = &mut self.value {
                    value.key(packet.display_index, packet.random_access);
                }
            }
            for stats in packet.stats {
                let Some(bits) = usize::try_from(stats.display_index)
                    .ok()
                    .and_then(|at| self.bits.get_mut(at))
                else {
                    return Err(self.encoder.fail(Error::Unsupported {
                        what: "first-pass statistics outside the accepted input",
                    }));
                };
                if let Some(value) = &mut self.value {
                    value.sample(stats.display_index as usize, stats.xpsnr_y, *bits != 0);
                }
                *bits = bits.saturating_add(stats.bits);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "rate_control_tests.rs"]
mod tests;
