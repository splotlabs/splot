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
//! with a correction for weak residuals in higher layers and a square root
//! for screen content. Each class learns separate values of `k` for flat
//! and detailed frames. All decisions use integers.

use std::collections::VecDeque;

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
    /// The lookahead's suggested change to the base qindex: lower for frames
    /// that later frames predict from, and above zero for frames that few or no
    /// frames predict from.
    pub qindex_offset: i16,
    /// Sample bit depth; it sets the qindex range `1..=`[`max_qindex`].
    pub bit_depth: BitDepth,
    /// Whether the encoder uses the screen-content row of its preset.
    pub is_screen: bool,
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
/// Frame budgets of overspend VBR remembers: a key frame can cost more than
/// [`VBR_HORIZON_FRAMES`] budgets, and its key-frame group repays it.
const VBR_DEBT_FRAMES: i64 = 32;
/// Leave a prediction window for correcting the first rate observation.
const OPENING_FRAMES: i64 = VBR_DEBT_FRAMES - VBR_HORIZON_FRAMES;
/// Largest frame budget in bits; it keeps the window sums far from overflow.
const MAX_FRAME_BITS: u64 = 1 << 40;
/// Largest bitrate of [`Vbr`] and [`Cbr`]: 1 Gbit/s.
pub const MAX_BITRATE_KBPS: u32 = 1_000_000;
/// Largest [`Cbr`] buffer: ten minutes.
pub const MAX_BUFFER_MS: u32 = 600_000;
/// Initial 8-bit `k` in Q8. Complexity stays in 8-bit units. Only this
/// prior needs to scale with sample depth, as observations use native steps.
const INITIAL_MODEL_Q8: [u64; CLASSES] = [30 << 8, 36 << 8, 29 << 8, 22 << 8];
/// Half a step octave without credit. A larger drop can spend the window budget
/// refining a coarse reference even when lookahead sees little motion.
const INTER_QINDEX_DROP: u16 = 12;
/// [`INITIAL_MODEL_Q8`] of screen content, for its [`divisor`]: a key frame
/// costs about `2 * complexity / sqrt(step)` bits.
const INITIAL_SCREEN_MODEL_Q8: [u64; CLASSES] = [2 << 16, 12 << 8, 6 << 8, 4 << 8];
/// GOP-scale horizon over which screen content balances bitrate and banks
/// still-page credit.
const SCREEN_HORIZON_FRAMES: i64 = 120;
/// Amortization horizon for a screen key frame inside its window check.
const SCREEN_KEY_HORIZON_FRAMES: i64 = 96;
/// The most that the base qindex of screen content falls and rises from one
/// window to the next. Its size hardly depends on the qindex, so the model
/// alone would swing between the finest and the coarsest qindex. The rise is
/// larger: new content after a static part must not stay at a fine qindex.
/// Windows without a new frame do not rise at all: a coarser frame of a scroll
/// breaks the copies of the frames after it, so it saves no bits.
const SCREEN_QINDEX_STEPS: (u16, u16) = (16, 32);
/// Model classes: key frames, then inter layers `0`, `1` and `2` or deeper.
const CLASSES: usize = 4;

/// Whether the lookahead sees a frame as flat: see
/// [`FramePlanInfo::min_complexity`].
fn is_flat(info: &FramePlanInfo) -> bool {
    info.complexity < info.min_complexity.saturating_mul(2)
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
fn divisor(qindex: u16, info: &FramePlanInfo) -> u64 {
    let step = step(qindex, info.bit_depth);
    if info.is_screen {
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
    /// Whether the last window was screen content.
    is_screen: bool,
    /// Cost of the first natural key, for the first inter projection.
    opening_complexity: u64,
    /// Until this display index, spread opening or screen debt over more frames.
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
    budgets: Vec<u64>,
    screen_ref_qp: u16,
    screen_key_weight: u128,
    screen_inter_weight: u128,
    screen_inter_count: u64,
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
        Ok(Self::with_limits(
            frame_bits,
            VBR_HORIZON_FRAMES,
            (limit(VBR_HORIZON_FRAMES), limit(VBR_DEBT_FRAMES)),
        ))
    }

    fn with_limits(frame_bits: u64, horizon: i64, drift_limits: (i64, i64)) -> Self {
        Self {
            frame_bits,
            horizon,
            drift_limits,
            model_q8: [[[None; 2]; CLASSES]; 2],
            is_screen: false,
            opening_complexity: 0,
            debt_end: 0,
            drift: 0,
            excess: 0,
            base: 128,
            ending_limit: 0,
            planned_end: 0,
            planned: VecDeque::new(),
            budgets: Vec::new(),
            screen_ref_qp: u16::MAX,
            screen_key_weight: 0,
            screen_inter_weight: 0,
            screen_inter_count: 0,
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

    fn budget(&self, display_index: u64) -> u64 {
        usize::try_from(display_index)
            .ok()
            .and_then(|i| self.budgets.get(i))
            .copied()
            .unwrap_or(self.frame_bits)
    }

    fn predict(&self, info: &FramePlanInfo, qindex: u16) -> u64 {
        let class = class(info);
        let [detail, flat] = self.model_q8[usize::from(info.is_screen)][class];
        let initial = if info.is_screen {
            INITIAL_SCREEN_MODEL_Q8[class]
        } else {
            INITIAL_MODEL_Q8[class] << (info.bit_depth.bits() - 8)
        };
        let k = flat.filter(|_| is_flat(info)).or(detail).unwrap_or(initial);
        let bits = (u128::from(k) * u128::from(info.complexity.max(1))
            / u128::from(divisor(qindex, info)))
            >> 8;
        u64::try_from(bits).unwrap_or(u64::MAX)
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
        if std::env::var_os("SPLOT_RC_TRACE").is_some() {
            let prior = self.model_q8[usize::from(frame.is_screen)][class(&frame)];
            let planned = with_offset(self.base, frame.qindex_offset, frame.bit_depth);
            eprintln!("RCframe {} {} {:?} {} {} {} {} {} {} {} {} {} {} {:?}",
                stats.frame_index, frame.display_index, frame.frame_type, frame.layer,
                frame.complexity, frame.min_complexity, planned, stats.qp, budget,
                self.predict(&frame, planned), stats.bits, self.drift, self.excess, prior);
        }
        self.spend(stats.bits, budget);
        if frame.frame_index == 0 && frame.frame_type == FrameType::Key && !frame.is_screen {
            self.opening_complexity = frame.complexity;
        }
        let div = u128::from(divisor(stats.qp, &frame));
        let flat = is_flat(&frame);
        let mut learn_model = true;
        if frame.is_screen {
            let is_refine =
                frame.frame_type != FrameType::Key && flat && stats.qp < self.screen_ref_qp;
            self.screen_ref_qp = if frame.frame_type == FrameType::Key || !flat {
                stats.qp
            } else {
                self.screen_ref_qp.min(stats.qp)
            };
            let weight = u128::from(stats.bits).saturating_mul(div);
            if frame.frame_type == FrameType::Key {
                self.screen_key_weight = if self.screen_key_weight == 0 {
                    weight
                } else {
                    (3 * self.screen_key_weight + weight) / 4
                };
            } else if !is_refine {
                let cap = SCREEN_HORIZON_FRAMES as u64;
                if self.screen_inter_count >= cap {
                    self.screen_inter_weight =
                        self.screen_inter_weight * u128::from(cap - 1) / u128::from(cap);
                    self.screen_inter_count = cap - 1;
                }
                self.screen_inter_weight = self.screen_inter_weight.saturating_add(weight);
                self.screen_inter_count += 1;
            }
            learn_model = !is_refine;
        }
        if learn_model {
            let observed =
                ((u128::from(stats.bits) * div) << 8) / u128::from(frame.complexity.max(1));
            let models = &mut self.model_q8[usize::from(frame.is_screen)];
            let model = &mut models[class(&frame)][usize::from(flat)];
            let blended = model.map_or(observed, |k| (3 * u128::from(k) + observed) / 4);
            *model = Some(u64::try_from(blended).unwrap_or(u64::MAX));
        }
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
        let excess = i128::from(self.excess).max(0);
        if ending {
            return drift.min(excess);
        }
        let Some(first) = window.first() else {
            return drift;
        };
        let debt = drift.min(excess);
        if self.horizon != 1
            || debt <= 0
            || self.opening_complexity == 0
            || first.frame_index != 1
            || first.display_index < self.debt_end
            || window.len() <= VBR_HORIZON_FRAMES as usize
            || first.group_end.saturating_sub(self.planned_end) < VBR_HORIZON_FRAMES as u64
            || window
                .iter()
                .any(|f| f.frame_type != FrameType::Inter || is_flat(f))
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

    /// Extra bits available to a short opening plan and the largest predicted
    /// key that can borrow them. Reserve half the projection for a hierarchy
    /// and three quarters where every inter picture is a base picture. A key
    /// that already fits the original plan can still use that plan in full.
    fn opening_credit(&mut self, window: &[FramePlanInfo], frames: i64, end: u64) -> (u64, u64) {
        let span = if self.horizon == 1 && frames >= OPENING_FRAMES {
            VBR_DEBT_FRAMES
        } else {
            OPENING_FRAMES
        };
        let Some((key, rest)) = window.split_first() else {
            return (0, 0);
        };
        if key.frame_index != 0
            || key.frame_type != FrameType::Key
            || key.bit_depth != BitDepth::Ten
            || key.group_end <= end
            || key.group_end < VBR_DEBT_FRAMES as u64
            || !self.budgets.is_empty()
            || !(VBR_HORIZON_FRAMES..span).contains(&frames)
            || rest.iter().any(|f| f.frame_type != FrameType::Inter)
        {
            return (0, 0);
        }
        if frames < OPENING_FRAMES {
            self.debt_end = end;
        }
        let layered = rest.iter().any(|f| f.layer > 0);
        let share = if layered { 2 } else { 4 };
        let extra = (span - frames) as u64 * self.frame_bits;
        (extra, (span / share) as u64 * self.frame_bits)
    }

    fn plan_screen_window(
        &mut self,
        window: &[FramePlanInfo],
        (is_first, ending): (bool, bool),
        start: u64,
        frames: i64,
        target: i64,
    ) {
        let Some(first) = window.first() else {
            return;
        };
        let max = max_qindex(first.bit_depth);
        let is_cbr = self.horizon == 1;
        let frame_bits = self.frame_bits.max(1) as i64;
        let buf_frames = (self.drift_limits.1.saturating_mul(2) / frame_bits).max(frames);
        let key_h = SCREEN_KEY_HORIZON_FRAMES;
        let win_bits = |base: u16, key_horizon: i64| -> Option<u64> {
            window.iter().try_fold(0u64, |sum, info| {
                let q = with_offset(base, info.qindex_offset, info.bit_depth);
                let bits = self.predict(info, q);
                let charge = if info.frame_type == FrameType::Key {
                    (u128::from(bits) * frames as u128 / key_horizon as u128) as u64
                } else {
                    bits
                };
                sum.checked_add(charge)
            })
        };
        if is_first {
            self.base = first_fitting_qindex(1, max, |b| {
                win_bits(b, key_h).is_some_and(|bits| bits <= target as u64)
            });
            self.ending_limit = self.base;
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
            let tolerance = i128::from(start) * i128::from(self.frame_bits) / 50;
            eff_excess = eff_excess.min((i128::from(self.excess) - tolerance).max(0));
        }
        let all_flat = window
            .iter()
            .all(|f| f.frame_type != FrameType::Key && is_flat(f));
        if all_flat && eff_excess >= 0 && !ending {
            self.ending_limit = self.base;
            return;
        }
        let has_key = window.iter().any(|f| f.frame_type == FrameType::Key);
        let proj_target = i128::from(proj) * i128::from(self.frame_bits);
        let min_proj = if is_cbr && self.drift > self.drift_limits.1 * 3 / 4 {
            proj_target / 4
        } else {
            proj_target / 2
        };
        let max_proj = if has_key {
            proj_target * 5 / 4
        } else {
            proj_target * 3 / 2
        };
        let proj_budget = (proj_target - eff_excess).clamp(min_proj, max_proj) as u128;
        let repay_h = if eff_excess < 0 {
            proj.min(frames.max(24))
        } else {
            proj
        };
        let repaid = eff_excess * i128::from(frames) / i128::from(repay_h.max(1));
        let win_budget = target
            .saturating_sub(repaid as i64)
            .clamp(target / 2, target.saturating_mul(2)) as u64;
        let future = (proj - frames).max(0) as u128;
        let avg_inter = if self.screen_inter_count > 0 {
            self.screen_inter_weight / u128::from(self.screen_inter_count)
        } else {
            0
        };
        let key_reserve_w = if !has_key && self.screen_key_weight > 0 && eff_excess <= 0 {
            self.screen_key_weight / SCREEN_HORIZON_FRAMES as u128
        } else {
            0
        };
        let base = first_fitting_qindex(1, max, |b| {
            let Some(wb_key) = win_bits(b, key_h) else {
                return false;
            };
            if has_key && wb_key > win_budget {
                return false;
            }
            let non_key: u64 = window
                .iter()
                .filter(|f| f.frame_type != FrameType::Key)
                .map(|f| self.predict(f, with_offset(b, f.qindex_offset, f.bit_depth)))
                .fold(0u64, u64::saturating_add);
            if !all_flat && !has_key && non_key > win_budget {
                return false;
            }
            let d = u128::from(divisor(b, first)).max(1);
            let future_bits = future.saturating_mul(avg_inter / d + key_reserve_w / d);
            u128::from(wb_key).saturating_add(future_bits) <= proj_budget
        });
        let (mut fall, mut rise) = SCREEN_QINDEX_STEPS;
        if all_flat {
            fall = 24;
            rise = 0;
        } else if first.frame_type == FrameType::Key {
            rise = max;
        } else if self.base < 64 {
            rise = 64;
        }
        let lowest = self.base.saturating_sub(fall);
        if !ending {
            self.ending_limit = base.max(lowest);
        }
        let highest = self.base.saturating_add(rise).min(self.ending_limit);
        self.base = base.clamp(lowest, highest.max(lowest));
    }
}

impl RateController for Vbr {
    /// Fit a common base to the predicted window cost after drift repayment.
    /// Short lookahead can starve the first high-depth reference before a rate
    /// observation. Borrow within the debt horizon and repay from actual bits.
    /// In CBR, defer part of the opening debt without deferring any initial
    /// buffer deficit. Windows with no new frames settle up within the excess.
    /// Screen content has its own projection and step limits.
    fn plan_window(&mut self, window: &[FramePlanInfo]) {
        let first = window.first();
        let is_screen = first.is_some_and(|info| info.is_screen);
        if self.is_screen != is_screen {
            self.is_screen = is_screen;
            self.planned_end = 0;
        }
        let is_first = self.planned_end == 0;
        let ends = window
            .iter()
            .map(|info| info.display_index.saturating_add(1));
        let end = ends.max().unwrap_or(0);
        let ending = end <= self.planned_end;
        self.planned_end = self.planned_end.max(end);
        let frames = i64::try_from(window.len()).unwrap_or(i64::MAX);
        let target = window.iter().fold(0i64, |sum, info| {
            sum.saturating_add(self.budget(info.display_index) as i64)
        });
        let start = first.map_or(0, |info| info.display_index);
        if is_screen {
            self.debt_end = start.saturating_add(VBR_DEBT_FRAMES as u64);
            self.plan_screen_window(window, (is_first, ending), start, frames, target);
            return;
        }
        let horizon = if ending {
            frames
        } else if start < self.debt_end {
            frames.max(VBR_DEBT_FRAMES)
        } else {
            frames.max(self.horizon)
        };
        let study = std::env::var("SPLOT_RC_TRIAL").unwrap_or_default();
        let trial = study.as_str();
        let trace = std::env::var_os("SPLOT_RC_TRACE").is_some();
        let cbr = self.horizon == 1;
        let terminal = first.is_some_and(|f| end >= f.group_end);
        let old = matches!(trial, "" | "head" | "reserve");
        let conservative = matches!(trial, "limit" | "mixed" | "quiet" | "gather" | "select");
        let keep_open = conservative || matches!(trial, "tail" | "release" | "early" | "cold");
        let default_drift = if ending {
            i128::from(self.drift).min(i128::from(self.excess).max(0))
        } else {
            i128::from(self.drift)
        };
        let mut drift = if old || keep_open {
            self.window_drift(window, ending)
        } else {
            default_drift
        };
        if cbr && !ending && self.drift > 0 && self.excess > 0 && self.opening_complexity > 0
            && let Some(f) = first
            && f.frame_index == 1 && f.display_index >= self.debt_end && frames > VBR_HORIZON_FRAMES
            && f.group_end.saturating_sub(end) >= VBR_HORIZON_FRAMES as u64
            && window.iter().all(|f| f.frame_type == FrameType::Inter)
        {
            let debt = i128::from(self.drift.min(self.excess));
            let flat = window.iter().filter(|f| is_flat(f)).count() as u64;
            let work = window.iter().filter(|f| f.layer == 0).count() as u128 * u128::from(f.complexity);
            let remaining = i128::from(f.group_end.saturating_sub(1)).clamp(1, i128::from(frames) * 2);
            let charge = debt * i128::from(frames) / remaining;
            let bound = default_drift - debt + charge;
            match trial {
                "early" => drift = default_drift - debt / 4,
                "cold" => drift = bound,
                "mixed" if flat > 0 && flat < frames as u64 => drift = default_drift - debt / 4,
                "quiet" if flat > 0 => drift = bound,
                "select" if work < u128::from(self.opening_complexity) => {
                    drift = default_drift;
                }
                "gather" if work < u128::from(self.opening_complexity) => {
                    drift = default_drift - debt / 4;
                }
                _ => {}
            }
        }
        let repaid = drift * i128::from(frames) / i128::from(horizon.max(1));
        let budget = target
            .saturating_sub(repaid as i64)
            .clamp(target / 4, target.saturating_mul(2));
        let max = first.map_or(1, |info| max_qindex(info.bit_depth));
        let inter = first.is_some_and(|f| f.frame_type == FrameType::Inter);
        let buffer_high = self.horizon == 1 && self.drift < -self.drift_limits.0 / 2;
        let min = if inter && !is_first && !buffer_high {
            let credit = -self.drift.min(0);
            let limit = if old && self.horizon == 1 && frames > 1 {
                self.drift_limits.0.min(target)
            } else {
                self.drift_limits.0
            };
            let extra = credit.min(limit) * i64::from(INTER_QINDEX_DROP) / limit.max(1);
            self.base
                .saturating_sub(INTER_QINDEX_DROP + extra as u16)
                .clamp(1, max)
        } else {
            1
        };
        let prev_end = self.debt_end;
        let (mut loan, mut key_limit) = self.opening_credit(window, frames, end);
        let layered = window.iter().any(|f| f.layer > 0);
        let old_fit = first_fitting_qindex(1, max, |base| {
            window.iter().try_fold(budget as u64, |left, f| {
                let q = with_offset(base, f.qindex_offset, f.bit_depth);
                left.checked_sub(self.predict(f, q))
            }).is_some()
        });
        if loan > 0 && let Some(key) = first {
            let q = with_offset(old_fit, key.qindex_offset, key.bit_depth);
            let key_cost = self.predict(key, q);
            let flat = window.iter().skip(1).filter(|f| is_flat(f)).count();
            let enough = match trial {
                "third" => key_cost.saturating_mul(3) > budget as u64,
                "two" => key_cost.saturating_mul(3) > 2 * budget as u64,
                "hold" => key_cost.saturating_mul(2) > budget as u64 || flat > 0,
                "ip" => !layered && key_cost.saturating_mul(2) > budget as u64,
                "limit" | "mixed" | "quiet" | "gather" | "select" => {
                    !layered && key_cost.saturating_mul(2) > budget as u64
                        || frames >= OPENING_FRAMES && (key_cost.saturating_mul(2) > budget as u64 || flat > 0)
                }
                "span" => key_cost.saturating_mul(2) > budget as u64,
                "twelve" => {
                    key_limit = self.frame_bits.saturating_mul(4);
                    false
                }
                "none" => true,
                _ => cbr && !old && !keep_open,
            };
            if trace {
                eprintln!("RCestimate {frames} {budget} {key_cost} {old_fit} {layered} {flat} {loan} {enough}");
            }
            if enough {
                loan = 0;
                self.debt_end = prev_end;
            }
        }
        let desired = if loan == 0 {
            old_fit
        } else {
            first_fitting_qindex(1, max, |base| {
                let debit = |left: u64, info: &FramePlanInfo| {
                    let qindex = with_offset(base, info.qindex_offset, info.bit_depth);
                    let bits = self.predict(info, qindex);
                    let left = if info.frame_index == 0 && bits <= key_limit {
                        left.saturating_add(loan)
                    } else {
                        left
                    };
                    left.checked_sub(bits)
                };
                window.iter().try_fold(budget as u64, debit).is_some()
            })
        };
        let mut release = 0;
        if cbr && inter && frames > 1 && min > desired
            && first.is_some_and(|f| f.frame_index > 1)
            && window.iter().all(|f| f.frame_type == FrameType::Inter)
        {
            let gap = min - desired;
            let cost = window.iter().fold(0u64, |s, f| {
                let q = with_offset(min, f.qindex_offset, f.bit_depth);
                s.saturating_add(self.predict(f, q))
            });
            let risk = cost.saturating_mul(100) / (budget as u64).max(1);
            release = match trial {
                "ease" | "release" | "select" => (gap / 4).min(10),
                "strong" => (gap / 2).min(12),
                "final" | "tail" if terminal => (gap / 4).min(10),
                "press" | "gather" if risk < 60 => (gap / 4).min(8),
                "fade" if self.drift > 0 => (gap / 3).min(8),
                _ => 0,
            };
            if trace {
                eprintln!("RCestimate gap {gap} {cost} {risk} {release}");
            }
        }
        if trace {
            eprintln!(
                "RCwindow {start} {frames} {ending} {target} {budget} {} {} {} {min} {desired} {release} {terminal}",
                self.base, self.drift, self.excess
            );
        }
        self.base = desired.max(min - release);
    }

    fn frame_qp(&mut self, info: &FramePlanInfo) -> u16 {
        if self.planned.len() >= 64 {
            self.planned.pop_front();
        }
        self.planned
            .push_back((*info, self.budget(info.display_index)));
        with_offset(self.base, info.qindex_offset, info.bit_depth)
    }

    /// The budget of the frame and the largest overspend that the drift holds:
    /// VBR never repays more. Screen content has no limit, because the size of
    /// its frames hardly depends on the qindex.
    fn frame_limit(&self, info: &FramePlanInfo) -> Option<u64> {
        let overspend = self.drift_limits.1 as u64;
        (!info.is_screen).then(|| overspend.saturating_add(self.budget(info.display_index)))
    }

    fn window_base_qindex(&self) -> Option<u16> {
        (self.planned_end > 0).then_some(self.base)
    }

    /// Learns from the frame. A frame at a higher qindex than planned was
    /// coded again, and raises the base of the rest of the window as far.
    fn update(&mut self, stats: &FrameStats) {
        let Some(frame) = self.learn(stats) else {
            return;
        };
        let planned = with_offset(self.base, frame.qindex_offset, frame.bit_depth);
        let raised = self.base + stats.qp.saturating_sub(planned);
        self.base = raised.min(max_qindex(frame.bit_depth));
    }

    fn update_show_existing(&mut self, bits: u64) {
        self.spend(bits, 0);
    }

    /// The repeat's own budget is credited, so later windows get the bits
    /// it saves.
    fn update_repeat(&mut self, bits: u64, display_index: u64) {
        self.spend(bits, self.budget(display_index));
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
    /// The predicted drift of the frames of this wave that have a qindex.
    pending: i64,
    reserve_key: bool,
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
            pending: 0,
            reserve_key: false,
        })
    }
}

impl RateController for Cbr {
    fn plan_window(&mut self, window: &[FramePlanInfo]) {
        self.reserve_key = !matches!(std::env::var("SPLOT_RC_TRIAL").as_deref(), Ok("head") | Ok("none")) && window.first().is_some_and(|f| {
            f.frame_index == 0 && f.frame_type == FrameType::Key && !f.is_screen
        }) && window.iter().any(|f| f.layer > 0);
        self.vbr.plan_window(window);
    }

    /// The VBR qindex, raised until the predicted frame fits the buffer and
    /// the room left after one frame budget drains.
    fn frame_qp(&mut self, info: &FramePlanInfo) -> u16 {
        let mut qindex = self.vbr.frame_qp(info);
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

    /// Keep a frame period plus its next refill available to the first
    /// bundled temporal unit. The key can still take at least half the room.
    fn frame_limit(&self, info: &FramePlanInfo) -> Option<u64> {
        if self.reserve_key && info.frame_index == 0 {
            let used = (self.buffer_bits as i64 / 2 + self.vbr.drift).max(0) as u64;
            let left = self.buffer_bits.saturating_sub(used);
            return Some(left - (left / 2).min(self.vbr.frame_bits));
        }
        None
    }

    fn window_base_qindex(&self) -> Option<u16> {
        self.vbr.window_base_qindex()
    }

    fn update(&mut self, stats: &FrameStats) {
        self.pending = 0;
        if let Some(frame) = self.vbr.learn(stats)
            && frame.is_screen
        {
            let planned = with_offset(self.vbr.base, frame.qindex_offset, frame.bit_depth);
            let raised = self.vbr.base + stats.qp.saturating_sub(planned);
            self.vbr.base = raised.min(max_qindex(frame.bit_depth));
        }
    }

    fn update_show_existing(&mut self, bits: u64) {
        self.vbr.update_show_existing(bits);
    }

    fn update_repeat(&mut self, bits: u64, display_index: u64) {
        self.vbr.update_repeat(bits, display_index);
    }
}

/// `log2(x)` in Q8, linear between powers of two; `0` for `x <= 1`.
fn log2_q8(x: u64) -> i64 {
    let k = x.max(1).ilog2();
    let mantissa = if k >= 8 { x >> (k - 8) } else { x << (8 - k) };
    i64::from(k) * 256 + (mantissa & 0xff) as i64
}

/// Retries of one frame that [`coarser`] aims freely; each later retry rises
/// at least `2^k` qindex (`k` counting them), so a frame reaches `MaxQ` (255 or
/// 303) within eight more.
pub(crate) const MAX_RECODES: usize = 3;

/// The qindex to code a frame again at after `tries`, its `(qindex, bits)` so
/// far in rising qindex, or `None` when the last fits `room` or is at `MaxQ`.
/// The first retry takes the step that fits when bits scale as `1 / step`;
/// later ones move `log2(bits)` linearly in qindex along the flattest falling
/// secant from an earlier try to the last, and past [`MAX_RECODES`] rise at
/// least `2^k`.
pub(crate) fn coarser(tries: &[(u16, u64)], room: u64, bit_depth: BitDepth) -> Option<u16> {
    let &(qindex, bits) = tries.last()?;
    let (room, max) = (room.max(1), max_qindex(bit_depth));
    if bits <= room || qindex >= max {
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

/// The first pass of a two-pass VBR encode: send it every input frame in
/// order, then [`Self::finish`] gives the bits of each, for
/// [`crate::Config::first_pass`].
pub struct FirstPass {
    encoder: crate::Encoder,
    bits: Vec<u64>,
}

impl FirstPass {
    /// A first pass of `config` ([`crate::Config::first_pass_config`]).
    ///
    /// # Errors
    /// Returns a configuration error, or a coding error when the frame coder
    /// cannot be set up.
    pub fn new(config: &crate::Config) -> Result<Self> {
        Ok(Self {
            encoder: crate::Encoder::new(config.first_pass_config()?)?,
            bits: Vec::new(),
        })
    }

    /// The handle that reads this pass's progress; see [`crate::Encoder::progress`].
    #[must_use]
    pub fn progress(&self) -> crate::Progress {
        self.encoder.progress()
    }

    /// Codes `frame`, the next input frame, built for the second pass's
    /// configuration. Request the same key frames in the second pass
    /// ([`crate::SourceFrame::with_key_frame`]): if not, a key frame gets the
    /// bits of a different frame type.
    ///
    /// # Errors
    /// Returns the encoder's error.
    pub fn send_frame(&mut self, frame: crate::SourceFrame) -> Result<()> {
        self.bits.push(0);
        self.encoder.send_frame(frame)?;
        self.drain()
    }

    /// The bits of each sent frame, in input order.
    ///
    /// # Errors
    /// Returns the encoder's error.
    pub fn finish(mut self) -> Result<Vec<u64>> {
        self.encoder.flush()?;
        self.drain()?;
        Ok(self.bits)
    }

    fn drain(&mut self) -> Result<()> {
        while let Some(packet) = self.encoder.receive_packet()? {
            for stats in packet.stats {
                if let Some(bits) = usize::try_from(stats.display_index)
                    .ok()
                    .and_then(|at| self.bits.get_mut(at))
                {
                    *bits = bits.saturating_add(stats.bits);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "rate_control_tests.rs"]
mod tests;
