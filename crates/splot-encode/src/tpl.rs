// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Temporal dependency model of the lookahead window.
//!
//! Each planned frame's block takes the smaller of its intra cost and its inter
//! cost from the closest coded frames before and after it in display order,
//! the references the § 7.7 map ranks first. Walking the plan backwards, a
//! block passes `(intra + received) * (intra - best) / intra` to the blocks its
//! vector covers in that reference, split by overlap area, and split evenly
//! between both references when they tie. A frame's
//! importance is `(intra + received) / intra` over all its blocks. Its qindex
//! decrease is `12 * log2(importance)`: the § 7.14.2 quantizer step doubles
//! every 24 qindex, so the step shrinks by `sqrt(importance)` and `lambda`,
//! which goes with the squared step, by `importance`. The importance of a frame
//! falls with its layer in the mini-GOP on its own, see `qindex_offset`.
//!
//! The superblocks of the key and base frames move around the frame qindex by
//! a second importance, in units of quantization noise. With `D = q^2 / 12` the
//! noise of the frame quantizer and `e` the squared error of a block's
//! prediction from the source, the block costs `log2((e + D) / D) / 2` bits a
//! sample. A block's importance `I` is one unit for itself plus what later blocks
//! pass on, and its own noise is `D / I`. At `lambda = 2 * ln(2) * D` one unit of
//! noise in its reference therefore costs the block `I * D / (I * e + D)` units: all
//! of `I` for a copy, and at most `D / e` for a block that codes a change, which
//! stops the noise. Each of two references with close costs, which compound
//! prediction averages, takes a quarter of that.
//! The moves average to zero over the blocks weighted by `e / (e + D)`, the
//! share of a block's coefficients that the quantizer leaves: a flat block
//! costs no bits, so its move must not push up the blocks that do.
//!
//! With `xpsnr_aq` the superblocks of every frame also move by how visible an error
//! is in them. A later block that copies an error shows it with its own visibility,
//! so a block takes the mean over the units of noise that it answers for. These
//! moves average to zero with each block counted once. With a constant quality, the
//! frames move by their mean visibility in the same way, see [`VisibilityLevel`].

mod importance;

pub(crate) use importance::superblock_quant_with_mask;
pub(crate) use importance::{FrameImportance, SuperblockImportance, superblock_quant};

use std::collections::BTreeMap;

use crate::encoder_syntax::dct_recon_params;
use splot_recon::{BitDepth, PlaneId};

use crate::gop::GopFrame;
use crate::lookahead::{BLOCK, BlockMotion, Lookahead};
use crate::rate_control::FrameType;
use crate::rd::log2_q8;

/// The largest qindex decrease the model gives a frame between the base frames, and a
/// superblock.
pub(crate) const MAX_TPL_QINDEX_DECREASE: i32 = 32;
/// The largest qindex decrease of a base frame.
const MAX_BASE_DECREASE: i32 = 38;
/// The largest qindex decrease of a key frame.
const MAX_KEY_DECREASE: i32 = 56;
/// The largest qindex decrease of a key frame in percent of the base qindex.
const MAX_KEY_DECREASE_PERCENT: i32 = 45;
/// The qindex offset of a frame that passes nothing on.
const UNUSED_FRAME_OFFSET: i32 = 3;
/// The qindex offset of a base frame that passes nothing on.
const UNUSED_BASE_OFFSET: i32 = 4;
/// The share of its importance decrease that a frame between the base frames and
/// the last layer keeps, in percent.
const MIDDLE_DECREASE_PERCENT: i32 = 75;
/// What mini-GOPs with layers add to every offset, so that the coarse and the fine
/// frames balance: a constant quality gives about the rate that it gives without.
const PYRAMID_RAISE: i32 = 6;
/// How many mini-GOPs like the last one the model assumes after the window.
const MINI_GOPS_AFTER_WINDOW: usize = 2;
/// The smallest complexity a block adds: even a perfect prediction costs
/// mode and vector bits.
pub(crate) const MIN_BLOCK_COMPLEXITY: u32 = 128;
/// qindex change per octave of importance: half of the 24 per step octave.
pub(crate) const QINDEX_PER_IMPORTANCE_OCTAVE: u64 = 12;
/// A second reference whose cost is at most this percentage of the best one's
/// counts as averaged with it.
const COMPOUND_COST_PERCENT: u64 = 125;
/// The largest qindex move of a superblock around its frame.
const MAX_SUPERBLOCK_MOVE: i32 = 16;
/// The largest qindex move of a frame with the visibility of its errors.
const MAX_FRAME_MOVE: i32 = 12;
/// One unit of importance.
const ONE: u64 = 1 << 16;

/// The model's view of one planned frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TplFrame {
    /// Zero-based input (display) index.
    pub(crate) display_index: u64,
    /// Sum of the blocks' best costs, intra costs in a key frame, in the
    /// SATD of the full analysis, each at least [`MIN_BLOCK_COMPLEXITY`].
    pub(crate) complexity: u64,
    /// See [`FrameImportance::moved_complexity`].
    pub(crate) moved_complexity: u64,
    /// Sum of the blocks' intra costs.
    pub(crate) intra_complexity: u64,
    /// The complexity of a frame whose blocks all cost the minimum.
    pub(crate) min_complexity: u64,
    /// The suggested change to the base qindex.
    pub(crate) qindex_offset: i16,
    /// The mean of [`BlockLog::visibility`] over the blocks that have one; 0 without, and
    /// in the first frames of a video, see [`Lookahead::has_past`].
    pub(crate) visibility: i32,
    /// The [`BlockLog`] of each block in raster order; empty for a frame
    /// below the top layer without `xpsnr_aq`.
    pub(crate) block_importance: Vec<BlockLog>,
}

/// The mean of [`TplFrame::visibility`] over the frames of the sequence planned so far.
#[derive(Debug, Default)]
pub(crate) struct VisibilityLevel {
    sum: i64,
    frames: i64,
    /// The display index after the last of those frames.
    next: u64,
}

impl VisibilityLevel {
    /// Adds the new frames of `model`. Then moves the qindex of each of its frames at
    /// `strength` percent: finer where an error is more visible than in the mean.
    pub(crate) fn move_frames(&mut self, model: &mut [TplFrame], strength: u8) {
        let next = self.next;
        for frame in model.iter().filter(|frame| frame.display_index >= next) {
            self.next = self.next.max(frame.display_index + 1);
            self.sum += i64::from(frame.visibility);
            self.frames += i64::from(frame.visibility > 0);
        }
        let mean = (self.sum / self.frames.max(1)) as i32;
        for frame in model.iter_mut().filter(|frame| frame.visibility > 0) {
            let above = (frame.visibility - mean) * i32::from(strength) / 100;
            let decrease = above * QINDEX_PER_IMPORTANCE_OCTAVE as i32 / 256;
            frame.qindex_offset -= decrease.clamp(-MAX_FRAME_MOVE, MAX_FRAME_MOVE) as i16;
        }
    }
}

/// The importance of a block to later frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockLog {
    /// `log2(importance)` in Q8.
    pub(crate) log2: u16,
    /// Its weight in a mean, at least one.
    pub(crate) weight: u16,
    /// `log2` in Q8 of the mean visibility of an error of this block in its frame and
    /// in the later ones that copy it (`xpsnr::Activity::visibility`); 0 without.
    pub(crate) visibility: u16,
}

/// The block importances the encoder hands its frame coder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BlockImportance {
    /// Blocks per row and per column, and the luma side of a block.
    pub(crate) grid: (usize, usize, usize),
    /// The `tpl_delta_q` strength in percent.
    pub(crate) strength: u8,
    /// The `xpsnr_aq` strength in percent.
    pub(crate) xpsnr_aq: u8,
    pub(crate) is_screen: bool,
    /// Whether hidden L1/L2 reference anchors take attenuated TPL strength.
    pub(crate) deep_block_tpl: bool,
    /// [`TplFrame::block_importance`] by display index.
    pub(crate) frames: BTreeMap<u64, Vec<BlockLog>>,
}

impl BlockImportance {
    /// The importance of the blocks of `plan`: full on L0, attenuated on
    /// hidden L1/L2 reference anchors when `deep_block_tpl` is set, else zero.
    pub(crate) fn frame(&self, plan: &GopFrame) -> Option<FrameImportance<'_>> {
        let mid_ref = self.deep_block_tpl && !plan.show_frame && plan.refresh_frame_flags != 0;
        let strength = match plan.layer {
            0 => self.strength,
            1 if mid_ref => (u16::from(self.strength) * 3 / 4) as u8,
            2 if mid_ref => self.strength / 2,
            _ => 0,
        };
        Some(FrameImportance {
            logs: self.frames.get(&plan.display_index)?,
            grid: self.grid,
            strength,
            xpsnr_aq: self.xpsnr_aq,
            is_screen: self.is_screen,
            q8: None,
        })
    }
}

/// The mean squared error, in 1/16 at 8 bits, of a uniform quantizer with the
/// § 7.14.2 luma AC step of `qindex`.
pub(crate) fn quantization_noise(qindex: u16, bit_depth: BitDepth) -> u32 {
    let Ok((params, _)) = dct_recon_params(u32::from(qindex), PlaneId::Y, 3, 3, bit_depth) else {
        return 0;
    };
    let step_q6 = u64::from(params.ac_quant) >> (bit_depth.bits() - 8);
    u32::try_from(step_q6 * step_q6 * 16 / (12 << 12)).unwrap_or(u32::MAX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TplOptions {
    pub(crate) dpb_multi_ref: bool,
    pub(crate) base_q8: Option<u8>,
    pub(crate) base_q: Option<u16>,
    pub(crate) bit_depth: BitDepth,
    /// Whether frames in the window take per-layer qindex offsets instead of one fixed qp.
    pub(crate) per_layer_noise: bool,
    /// Whether closed-loop 2-pass TPL, weighted bi-prediction, and RD coupling are active.
    pub(crate) closed_loop_tpl: bool,
    /// Whether hidden L1/L2 reference anchors carry block-level TPL importance.
    pub(crate) deep_block_tpl: bool,
    /// Remaining frames to the next scene/key boundary after the planned window.
    pub(crate) window_remaining: Option<usize>,
    /// Whether the mini-GOPs have layers. Without them all frames count alike.
    pub(crate) layered: bool,
    /// Whether low-delay (`mini_gop_size == 1`) uses a cyclic 4-frame hierarchy.
    pub(crate) low_delay: bool,
    /// Whether mini-GOPs with layers follow the plan in the same scene, as far as
    /// the window shows it.
    pub(crate) goes_on: bool,
    /// The [`quantization_noise`] of the frames.
    pub(crate) noise: u32,
    /// The `xpsnr_aq` strength in percent.
    pub(crate) xpsnr_aq: u8,
}

impl Default for TplOptions {
    fn default() -> Self {
        Self {
            dpb_multi_ref: false,
            base_q8: None,
            base_q: None,
            bit_depth: BitDepth::Eight,
            per_layer_noise: false,
            closed_loop_tpl: false,
            deep_block_tpl: false,
            window_remaining: None,
            layered: false,
            low_delay: false,
            goes_on: false,
            noise: 0,
            xpsnr_aq: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct DpbRefs {
    slots: [Option<(u64, u8)>; 16],
    external_anchor: Option<u64>,
    open_loop_key: Option<u64>,
}

impl DpbRefs {
    fn new(coded_before: Option<u64>) -> Self {
        Self {
            slots: [None; 16],
            external_anchor: coded_before,
            open_loop_key: None,
        }
    }

    fn next_refs(&mut self, frame: &GopFrame) -> [Option<u64>; 4] {
        let display = frame.display_index;
        if frame.starts_scene() {
            self.slots = [None; 16];
            self.external_anchor = None;
            self.open_loop_key = None;
        } else if let Some(k) = self.open_loop_key.filter(|&k| display > k) {
            for (i, slot) in self.slots.iter_mut().enumerate() {
                if frame.ref_slots & (1 << i) == 0 {
                    *slot = None;
                }
            }
            if self.external_anchor.is_some_and(|d| d < k) {
                self.external_anchor = None;
            }
            self.open_loop_key = None;
        }
        let only_key = self
            .open_loop_key
            .filter(|&k| display < k && !frame.leading);
        let candidates = self
            .slots
            .iter()
            .flatten()
            .copied()
            .chain(self.external_anchor.map(|d| (d, 0u8)))
            .filter(|&(d, _)| only_key.is_none_or(|key| key == d));
        let past = candidates
            .clone()
            .filter(|&(d, _)| d < display)
            .map(|(d, _)| d)
            .max();
        let past_lower = candidates
            .clone()
            .filter(|&(d, l)| d < display && Some(d) != past && l <= frame.layer)
            .map(|(d, _)| d)
            .max();
        let future = candidates
            .clone()
            .filter(|&(d, _)| d > display)
            .map(|(d, _)| d)
            .min();
        let future_lower = candidates
            .filter(|&(d, l)| d > display && Some(d) != future && l <= frame.layer)
            .map(|(d, _)| d)
            .min();

        if frame.frame_type == FrameType::Key && !frame.open_loop {
            self.slots[0] = Some((display, 0));
        } else {
            if frame.frame_type == FrameType::Key && frame.open_loop {
                self.open_loop_key = Some(display);
            }
            for slot in 0..16 {
                if (frame.refresh_frame_flags & (1 << slot)) != 0 {
                    self.slots[slot] = Some((display, frame.layer));
                }
            }
        }
        [past, past_lower, future, future_lower]
    }
}

/// Runs the model over `plan`, the coded frames of the window in coding
/// order; `coded_before` is the last frame coded before the window. Returns
/// one entry per frame of `plan`, in the same order.
pub(crate) fn analyze(
    lookahead: &mut Lookahead,
    plan: &[GopFrame],
    coded_before: Option<u64>,
    options: TplOptions,
) -> Vec<TplFrame> {
    let mut coded: Vec<u64> = coded_before.into_iter().collect();
    let mut dpb = DpbRefs::new(coded_before);
    let mut references = Vec::with_capacity(plan.len());
    let mut pairs = Vec::with_capacity(plan.len() * 2);
    for frame in plan {
        let display = frame.display_index;
        let refs: [Option<u64>; 4] = if options.dpb_multi_ref {
            let refs = dpb.next_refs(frame);
            if frame.is_intra() { [None; 4] } else { refs }
        } else {
            if frame.frame_type == FrameType::Key || frame.starts_scene() {
                coded.clear();
            }
            let past = coded.iter().filter(|&&d| d < display).max().copied();
            let future = coded.iter().filter(|&&d| d > display).min().copied();
            if frame.refresh_frame_flags != 0 {
                coded.push(display);
            }
            [past, future, None, None]
        };
        pairs.extend(refs.into_iter().flatten().map(|r| (display, r)));
        references.push(refs);
    }
    lookahead.prefetch_pairs(&pairs);
    propagate(lookahead, plan, &references, coded_before, options)
}

/// The base frame that ends a window with frames after it. Without them it would
/// count as unused, although every later mini-GOP predicts from it.
fn cut_off_base(plan: &[GopFrame], goes_on: bool) -> Option<usize> {
    let last = plan.iter().rposition(|frame| frame.layer == 0)?;
    (goes_on && !plan[last].is_intra()).then_some(last)
}

/// Walks the plan backwards with per-slot quantization noise, running a closed-loop
/// second pass from the first pass's per-frame offsets when layered DPB TPL is active.
fn propagate(
    lookahead: &Lookahead,
    plan: &[GopFrame],
    references: &[[Option<u64>; 4]],
    coded_before: Option<u64>,
    options: TplOptions,
) -> Vec<TplFrame> {
    let refine =
        options.per_layer_noise && options.base_q.is_some_and(|q| q > 0) && options.noise > 0;
    let slot_noise: Vec<u32> = if let Some(base_q) = options.base_q.filter(|_| refine) {
        plan.iter()
            .map(|frame| {
                let bias = if frame.is_intra() {
                    if options.closed_loop_tpl { -20 } else { -8 }
                } else if !options.layered && !options.low_delay {
                    0
                } else if options.closed_loop_tpl {
                    match frame.layer {
                        0 => -12,
                        1 => -4,
                        2 => 0,
                        _ => 4,
                    }
                } else {
                    match frame.layer {
                        0 => -4,
                        1 => 0,
                        _ => 4,
                    }
                };
                let est = crate::rate_control::with_offset(base_q, bias, options.bit_depth);
                quantization_noise(est, options.bit_depth)
            })
            .collect()
    } else {
        vec![options.noise; plan.len()]
    };
    let first = run_propagate(
        lookahead,
        plan,
        references,
        coded_before,
        &slot_noise,
        options,
    );
    let Some(base_q) = options
        .base_q
        .filter(|_| refine && options.closed_loop_tpl && options.dpb_multi_ref && plan.len() > 1)
    else {
        return first;
    };
    let refined_noise: Vec<u32> = first
        .iter()
        .map(|frame| {
            let est =
                crate::rate_control::with_offset(base_q, frame.qindex_offset, options.bit_depth);
            quantization_noise(est, options.bit_depth)
        })
        .collect();
    run_propagate(
        lookahead,
        plan,
        references,
        coded_before,
        &refined_noise,
        options,
    )
}

/// Walks the plan backwards, with one grid of [`Received`] for each frame and a
/// last one for the frame coded before the window.
fn run_propagate(
    lookahead: &Lookahead,
    plan: &[GopFrame],
    references: &[[Option<u64>; 4]],
    coded_before: Option<u64>,
    slot_noise: &[u32],
    options: TplOptions,
) -> Vec<TplFrame> {
    let window = Window {
        lookahead,
        plan,
        references,
        coded_before,
        slot_noise,
        intra_spatial: options.dpb_multi_ref,
        closed_loop_tpl: options.closed_loop_tpl,
    };
    let (cols, rows) = lookahead.grid();
    let blocks = cols * rows;
    let mut received = vec![vec![Received::default(); blocks]; plan.len() + 1];
    if let Some(last) = cut_off_base(plan, options.goes_on) {
        let span = (plan.len() - last).max(1);
        let replays = options
            .window_remaining
            .map_or(MINI_GOPS_AFTER_WINDOW, |rem| {
                ((rem + span / 2) / span).min(MINI_GOPS_AFTER_WINDOW)
            });
        let before = plan[..last].iter().rposition(|frame| frame.layer == 0);
        let before = before.unwrap_or(plan.len());
        for _ in 0..replays {
            for slot in (last..plan.len()).rev() {
                window.pass_on(slot, &mut received);
            }
            received.swap(last, before);
            for (slot, grid) in received.iter_mut().enumerate() {
                if slot != last {
                    grid.fill(Received::default());
                }
            }
        }
    }
    let mut passed: Vec<Passed> = (0..plan.len())
        .rev()
        .map(|slot| window.pass_on(slot, &mut received))
        .collect();
    passed.reverse();
    let raise = if options.layered { PYRAMID_RAISE } else { 0 };
    let last_slot = plan.len().saturating_sub(1);
    plan.iter()
        .enumerate()
        .zip(passed)
        .zip(&received)
        .map(|(((slot, frame), passed), received)| {
            let costs = lookahead.intra(frame.display_index).unwrap_or(&[]);
            let intra: u64 = costs.iter().map(|&c| u64::from(c)).sum();
            let gained: u64 = received.iter().map(|r| r.cost).sum();
            let importance_q8 = (((intra + gained) << 8) / intra.max(1)).max(1 << 8);
            let satd_octaves_q8 = u64::from(log2_ratio(importance_q8));
            let octaves_q8 = if options.closed_loop_tpl
                && options.per_layer_noise
                && slot_noise[slot] > 0
                && gained > 0
                && !passed.importance.is_empty()
            {
                let (n_sum, w_sum) = received.iter().zip(&passed.importance).fold(
                    (0u128, 0u128),
                    |(ns, ws), (r, b)| {
                        let w = u128::from(b.weight);
                        (ns + w * u128::from(ONE + r.noise), ws + w)
                    },
                );
                let rd_imp_q8 = u64::try_from((n_sum / w_sum.max(1)) >> 8)
                    .unwrap_or(u64::MAX)
                    .max(1 << 8);
                let rd_octaves_q8 = u64::from(log2_ratio(rd_imp_q8))
                    .clamp(satd_octaves_q8 * 3 / 4, satd_octaves_q8 * 5 / 4);
                (satd_octaves_q8 + rd_octaves_q8) / 2
            } else {
                satd_octaves_q8
            };
            let decrease = ((octaves_q8 * QINDEX_PER_IMPORTANCE_OCTAVE + 128) >> 8) as i32;
            let has_future = slot < last_slot || options.goes_on;
            let offset = if options.low_delay && !frame.is_intra() && !has_future {
                6
            } else {
                qindex_offset(decrease, frame, raise, options.low_delay, options.base_q8)
            };
            let est_q8 = options
                .base_q8
                .map(|q8| (i32::from(q8) + offset).clamp(1, 255) as u8);
            let complexity = passed.costs.iter().map(|&cost| u64::from(cost)).sum();
            let (cols, rows) = lookahead.grid();
            let importance = FrameImportance {
                logs: &passed.importance,
                grid: (cols, rows, lookahead.block_luma()),
                strength: 0,
                xpsnr_aq: options.xpsnr_aq,
                is_screen: lookahead.is_screen,
                q8: est_q8,
            };
            TplFrame {
                display_index: frame.display_index,
                complexity,
                moved_complexity: if options.xpsnr_aq > 0 && !passed.importance.is_empty() {
                    importance.moved_complexity(&passed.costs)
                } else {
                    complexity
                },
                intra_complexity: intra,
                min_complexity: blocks as u64 * u64::from(MIN_BLOCK_COMPLEXITY),
                qindex_offset: offset as i16,
                visibility: if options.xpsnr_aq > 0 && lookahead.has_past(frame.display_index) {
                    importance.visibility()
                } else {
                    0
                },
                block_importance: if frame.layer == 0
                    || (options.deep_block_tpl
                        && !frame.show_frame
                        && frame.refresh_frame_flags != 0
                        && frame.layer <= 2)
                    || !lookahead.visibility(frame.display_index).is_empty()
                {
                    passed.importance
                } else {
                    Vec::new()
                },
            }
        })
        .collect()
}

/// What [`Window::pass_on`] found about a frame.
struct Passed {
    /// The part of each block in [`TplFrame::complexity`].
    costs: Vec<u32>,
    importance: Vec<BlockLog>,
}

/// The frames that the model walks backwards.
struct Window<'a> {
    lookahead: &'a Lookahead,
    plan: &'a [GopFrame],
    references: &'a [[Option<u64>; 4]],
    coded_before: Option<u64>,
    slot_noise: &'a [u32],
    intra_spatial: bool,
    closed_loop_tpl: bool,
}

impl Window<'_> {
    /// The grid of the frame `display`: its place in the plan, or the last one for
    /// the frame coded before the window.
    fn target(&self, display: u64) -> Option<usize> {
        let place = self.plan.iter().position(|f| f.display_index == display);
        place.or((Some(display) == self.coded_before).then_some(self.plan.len()))
    }

    /// Runs causal spatial noise propagation across an unreferenced intra frame
    /// (`left`, `above`, `above-left`) so all-intra frames retain block AQ spread.
    fn propagate_intra_spatial(&self, slot: usize, intra: &[u32], received: &mut [Vec<Received>]) {
        let (cols, rows) = self.lookahead.grid();
        let noise = self.slot_noise[slot];
        if noise == 0 || cols == 0 || rows == 0 {
            return;
        }
        let visibility = self.lookahead.visibility(self.plan[slot].display_index);
        for row in (0..rows).rev() {
            for col in (0..cols).rev() {
                let index = row * cols + col;
                let own = received[slot][index];
                let error = satd_error(u64::from(intra[index]));
                let share = noise_share(own.noise, noise, error);
                let vis_here = u64::from(visibility.get(index).copied().unwrap_or(0));
                let visible = (ONE * vis_here + own.visible_noise) / (ONE + own.noise);
                let mut add = |target_idx: usize, amount: u64| {
                    let dst = &mut received[slot][target_idx];
                    dst.noise += amount;
                    dst.visible_noise += amount * visible;
                };
                let cardinal = share * 3 / 16;
                if col > 0 {
                    add(index - 1, cardinal);
                }
                if row > 0 {
                    add(index - cols, cardinal);
                }
                if col > 0 && row > 0 {
                    add(index - cols - 1, share * 5 / 32);
                }
            }
        }
    }

    /// Adds to `received` what the blocks of the frame at `slot` pass on to their
    /// references. A reference without a grid still takes its share of a tie.
    fn pass_on(&self, slot: usize, received: &mut [Vec<Received>]) -> Passed {
        let (cols, rows) = self.lookahead.grid();
        let display = self.plan[slot].display_index;
        let Some(intra) = self.lookahead.intra(display) else {
            return Passed {
                costs: vec![MIN_BLOCK_COMPLEXITY; cols * rows],
                importance: Vec::new(),
            };
        };
        let slot_noise = self.slot_noise[slot];
        if self.intra_spatial
            && self.plan[slot].is_intra()
            && received[slot].iter().all(|r| r.cost == 0 && r.noise == 0)
        {
            self.propagate_intra_spatial(slot, intra, received);
        }
        let motion = self.references[slot].map(|reference| {
            let reference = reference?;
            let motion = self.lookahead.motion_blocks_only(display, reference)?;
            Some((self.target(reference), motion))
        });
        let mut passed = Passed {
            costs: Vec::with_capacity(intra.len()),
            importance: Vec::with_capacity(intra.len()),
        };
        let visibility = self.lookahead.visibility(display);
        for (index, &cost) in intra.iter().enumerate() {
            let [first, second] = closest(
                cost,
                motion.iter().flatten().filter_map(|(target, motion)| {
                    motion.get(index).map(|&block| (*target, block))
                }),
            );
            let best_cost = first.map_or(cost, |(_, block)| block.cost);
            passed.costs.push(best_cost.max(MIN_BLOCK_COMPLEXITY));
            let own = received[slot][index];
            let coded_error =
                first.map_or_else(|| satd_error(u64::from(cost)), |(_, block)| block.error);
            let visible = u64::from(visibility.get(index).copied().unwrap_or(0));
            let visible = (ONE * visible + own.visible_noise) / (ONE + own.noise);
            passed.importance.push(BlockLog {
                log2: log2_ratio((ONE + own.noise) >> 8),
                weight: coded_weight(coded_error, slot_noise),
                visibility: log2_q8((visible as u32).max(1)) as u16,
            });
            let Some((_, block)) = first else {
                continue;
            };
            let error = second.map_or(block.error, |(_, other)| block.error.min(other.error));
            let total_cost = block_share(cost, best_cost, own.cost);
            let noise =
                noise_share(own.noise, slot_noise, error) >> if second.is_some() { 2 } else { 0 };
            let weights = if self.closed_loop_tpl {
                compound_weights(best_cost, second.map(|(_, other)| other.cost))
            } else if second.is_some_and(|(_, other)| other.cost == best_cost) {
                [128, 128]
            } else {
                [256, 0]
            };
            let origin = ((index % cols) as i32, (index / cols) as i32);
            for (pred, weight) in [first, second].into_iter().zip(weights) {
                let Some((Some(target), block)) = pred else {
                    continue;
                };
                let amount = Received {
                    cost: (total_cost * weight) >> 8,
                    noise,
                    visible_noise: noise * visible,
                };
                spread(
                    &mut received[target],
                    (cols, rows),
                    origin,
                    block.mv,
                    amount,
                );
            }
        }
        passed
    }
}

/// The qindex offset of a frame with an importance `decrease`; `raise` is
/// [`PYRAMID_RAISE`] in mini-GOPs with layers. The importance already falls with the
/// depth of the layer, so no layer scales it again.
pub(crate) fn qindex_offset(
    decrease: i32,
    frame: &GopFrame,
    raise: i32,
    low_delay: bool,
    base_q8: Option<u8>,
) -> i32 {
    if frame.is_intra() {
        let dec = if low_delay && decrease == 0 {
            16
        } else {
            decrease
        };
        return (raise - key_decrease(dec, base_q8)).min(0);
    }
    if low_delay {
        return match frame.layer {
            0 => -decrease.clamp(12, MAX_BASE_DECREASE),
            1 => -(decrease * MIDDLE_DECREASE_PERCENT / 200).min(6),
            _ => 6,
        };
    }
    raise
        + if frame.layer == 0 {
            if decrease == 0 {
                UNUSED_BASE_OFFSET
            } else {
                -decrease.min(MAX_BASE_DECREASE)
            }
        } else if frame.refresh_frame_flags == 0 {
            UNUSED_FRAME_OFFSET
        } else {
            let decrease = decrease * MIDDLE_DECREASE_PERCENT / 100;
            let layer = i32::from(frame.layer).min(UNUSED_FRAME_OFFSET);
            layer - decrease.min(MAX_TPL_QINDEX_DECREASE)
        }
}

/// Key frames anchor the frames up to the next key frame, not only their mini-GOP:
/// when the propagation persists past one mini-GOP (`decrease > 16`), their
/// decrease grows faster, up to [`MAX_KEY_DECREASE_PERCENT`].
fn key_decrease(decrease: i32, base_q8: Option<u8>) -> i32 {
    let extra = (decrease - 16).max(0) * 3 / 4;
    let cap = base_q8.map_or(MAX_KEY_DECREASE, |q8| {
        (i32::from(q8) * MAX_KEY_DECREASE_PERCENT / 100).clamp(26, MAX_KEY_DECREASE)
    });
    (decrease + extra).min(cap)
}

/// A reference's plan slot, `None` outside the window, and the motion to it.
type Prediction = (Option<usize>, BlockMotion);

/// The cheapest of the `predictions` that cost less than `intra`, and the
/// next one, the last of equals, if compound prediction would use it.
fn closest(intra: u32, predictions: impl Iterator<Item = Prediction>) -> [Option<Prediction>; 2] {
    let mut best: [Option<Prediction>; 2] = [None; 2];
    for new in predictions.filter(|(_, block)| block.cost < intra) {
        let [low, next] = best.map(|kept| kept.map_or(u32::MAX, |(_, block)| block.cost));
        if new.1.cost < low {
            best = [Some(new), best[0]];
        } else if new.1.cost <= next {
            best[1] = Some(new);
        }
    }
    let [first, second] = best;
    let limit = first.map_or(0, |(_, block)| {
        u64::from(block.cost) * COMPOUND_COST_PERCENT
    });
    let second = second.filter(|(_, block)| u64::from(block.cost) * 100 <= limit);
    [first, second]
}

/// What later blocks pass on to a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Received {
    /// In lookahead cost.
    cost: u64,
    /// In units of quantization noise, [`ONE`] each.
    noise: u64,
    /// `noise`, each unit times its visibility in the later block.
    visible_noise: u64,
}

/// Inverse-cost Q8 bi-prediction weights (`w1 + w2 = 256`), `(256, 0)` for single ref.
fn compound_weights(first_cost: u32, second_cost: Option<u32>) -> [u64; 2] {
    let Some(second_cost) = second_cost else {
        return [256, 0];
    };
    let sum = u64::from(first_cost) + u64::from(second_cost);
    if sum == 0 {
        return [128, 128];
    }
    let w1 = ((u64::from(second_cost) << 8) / sum).clamp(128, 256);
    [w1, 256 - w1]
}

/// The share of its intra cost and of `received` that a block takes from its
/// reference; it wraps before the division.
fn block_share(intra: u32, best: u32, received: u64) -> u64 {
    let kept = u64::from(intra.saturating_sub(best));
    let intra = u64::from(intra);
    intra.wrapping_add(received).wrapping_mul(kept) / intra.max(1)
}

/// The units that a block predicted at squared `error` pays for one unit of
/// `noise` in its reference, with its own unit and the `received` ones, which it
/// divides its own noise by: a changed block pays at most `noise / error`.
fn noise_share(received: u64, noise: u32, error: u32) -> u64 {
    let units = u128::from(ONE + received);
    let noise = u128::from(noise) * u128::from(ONE);
    (units * noise / (units * u128::from(error) + noise).max(1)) as u64
}

/// The mean squared error, in 1/16, of a residual whose 8x8 Hadamard SATD is
/// `satd` at the lookahead scale: about 410 deviations for white noise.
fn satd_error(satd: u64) -> u32 {
    u32::try_from(satd * satd * 16 / (410 * 410)).unwrap_or(u32::MAX)
}

/// One plus the share, in 1/256, of a residual of mean squared `error` that a
/// quantizer of `noise` codes.
fn coded_weight(error: u32, noise: u32) -> u16 {
    let (error, noise) = (u64::from(error), u64::from(noise));
    1 + (error * 256 / (error + noise).max(1)) as u16
}

/// `log2` in Q8 of a `ratio` in Q8 of at least one.
fn log2_ratio(ratio_q8: u64) -> u16 {
    (log2_q8(u32::try_from(ratio_q8).unwrap_or(u32::MAX)) - (8 << 8)) as u16
}

/// The `(qindex offset, lambda log2 Q8)` of a superblock whose lambda moves
/// by `lambda_log2` octaves in Q8: both bounded by
/// [`MAX_TPL_QINDEX_DECREASE`], the qindex by 12 per octave.
pub(crate) fn quant_of(lambda_log2: i32) -> (i16, i16) {
    let max_log2 = MAX_TPL_QINDEX_DECREASE * 256 / QINDEX_PER_IMPORTANCE_OCTAVE as i32;
    let lambda = lambda_log2.clamp(-max_log2, max_log2);
    let offset = (lambda * QINDEX_PER_IMPORTANCE_OCTAVE as i32 + 128).div_euclid(256);
    (offset as i16, lambda as i16)
}

/// Rounds each qindex offset to the `delta_q_res` steps from the one before it, as
/// `delta_q_abs` codes them; half a step stays. Superblocks with `skip_mask[i]` omit
/// `delta_q_abs` and preserve `coded`. The lambda, whose move costs no bits, follows
/// a rounded offset unless `keeps_lambda`.
pub(crate) fn snap_delta_q_grid(
    quant: &mut [(i16, i16)],
    delta_q_res: u8,
    keeps_lambda: bool,
    skip_mask: &[bool],
) {
    let step = 1i16 << delta_q_res;
    let mut coded = 0i16;
    for (idx, (offset, lambda_log2)) in quant.iter_mut().enumerate() {
        if !skip_mask.get(idx).copied().unwrap_or(false) {
            let diff = *offset - coded;
            coded += (diff + diff.signum() * ((step - 1) / 2)) / step * step;
        }
        if !keeps_lambda && (coded == 0 || coded != *offset) {
            *lambda_log2 = quant_of(i32::from(coded) * 256 / QINDEX_PER_IMPORTANCE_OCTAVE as i32).1;
        }
        *offset = coded;
    }
}

/// The lambda move in Q8 octaves of each source-activity segment
/// ([`crate::preset::PresetParams::segmentation`]).
pub(crate) const SEGMENT_LAMBDA_LOG2: [i32; 4] = [-192, -64, 64, 192];

/// The activity segment of a superblock that moves its lambda by `log2`: bins
/// split at -1, 0 and +1 octave.
pub(crate) const fn activity_segment(log2: i32) -> u8 {
    match log2 {
        ..-256 => 0,
        -256..0 => 1,
        0..256 => 2,
        _ => 3,
    }
}

/// Adds `amount` to the blocks of `target` under block `(col, row)` moved by
/// `mv`, in proportion to the overlap.
fn spread(
    target: &mut [Received],
    (cols, rows): (usize, usize),
    (col, row): (i32, i32),
    mv: (i32, i32),
    amount: Received,
) {
    let side = BLOCK as i32;
    let (x, y) = (col * side + mv.0, row * side + mv.1);
    let (c0, r0) = (x.div_euclid(side), y.div_euclid(side));
    let (fx, fy) = (x.rem_euclid(side) as u64, y.rem_euclid(side) as u64);
    let side = BLOCK as u64;
    for (dc, dr, area) in [
        (0, 0, (side - fx) * (side - fy)),
        (1, 0, fx * (side - fy)),
        (0, 1, (side - fx) * fy),
        (1, 1, fx * fy),
    ] {
        let (c, r) = (c0 + dc, r0 + dr);
        if area > 0 && (0..cols as i32).contains(&c) && (0..rows as i32).contains(&r) {
            let block = &mut target[r as usize * cols + c as usize];
            block.cost += amount.cost * area / (side * side);
            block.noise += amount.noise * area / (side * side);
            block.visible_noise += amount.visible_noise * area / (side * side);
        }
    }
}

#[cfg(test)]
mod tests {

    use core::num::NonZeroU32;

    use super::*;
    use crate::preset::PresetParams;
    use crate::xpsnr::Activity;

    use crate::config::Config;
    use crate::gop::{GopPlanner, GopStep};
    use crate::lookahead::tests::frame;

    #[test]
    fn quant_of_limits_the_move() {
        let cap = MAX_TPL_QINDEX_DECREASE * 256 / 12;
        assert_eq!(quant_of(i32::MAX), quant_of(cap));
    }

    fn model(shift: usize) -> Vec<TplFrame> {
        let config = Config::new(64, 64);
        let mut lookahead = Lookahead::new(&config, config.preset.params(), None);
        let frames: Vec<_> = (0..5)
            .map(|index| frame(&config, index, shift * index as usize, 0))
            .collect();
        for (index, frame) in (0..).zip(&frames) {
            lookahead.push(frame, index);
        }
        let mut planner = GopPlanner::new(NonZeroU32::new(100).unwrap(), 4);
        let plan: Vec<GopFrame> = [1, 4]
            .into_iter()
            .flat_map(|len| planner.plan(len).unwrap())
            .filter_map(|step| match step {
                GopStep::Code(frame) => Some(frame),
                GopStep::ShowExisting { .. } => None,
            })
            .collect();
        let options = TplOptions {
            layered: true,
            ..TplOptions::default()
        };
        analyze(&mut lookahead, &plan, None, options)
    }

    /// The fast analysis gives the rate control the unit of the full one, at
    /// half and at quarter scale, and a black frame stays flat.
    #[test]
    fn fast_and_full_analysis_share_one_complexity_unit() {
        for (width, height) in [(96, 64), (352, 288)] {
            let config = Config::new(width, height);
            let complexity = |fast_md: &str, black: bool| {
                let mut row = *config.preset.params();
                row.set("fast_md", fast_md).unwrap();
                let mut lookahead = Lookahead::new(&config, &row, None);
                let mut source = frame(&config, 0, 0, 0);
                if black {
                    let planes = source.samples().map(|plane| vec![16; plane.len()]);
                    source = crate::frame::SourceFrame::new(&config, 0, planes).unwrap();
                }
                lookahead.push(&source, 0);
                let plan = [crate::gop::plan(0, NonZeroU32::new(100).unwrap())];
                let model = analyze(&mut lookahead, &plan, None, TplOptions::default());
                (model[0].complexity, model[0].min_complexity)
            };
            let ((full, full_min), (fast, fast_min)) =
                (complexity("1", false), complexity("2", false));
            assert_eq!(full_min, fast_min, "{width}x{height}");
            assert!(
                fast > full / 2 && fast < full * 2,
                "{width}x{height}: {fast} vs {full}"
            );
            assert_eq!(complexity("2", true), (fast_min, fast_min));
        }
    }

    #[test]
    fn offsets_follow_the_importance_at_every_layer() {
        let mut planner = GopPlanner::new(NonZeroU32::new(100).unwrap(), 1);
        let Some(GopStep::Code(key)) = planner.plan(1).unwrap().into_iter().next() else {
            panic!("the first step codes the key frame");
        };
        let frame = |frame_type, layer, refresh_frame_flags| GopFrame {
            frame_type,
            layer,
            refresh_frame_flags,
            ..key
        };
        let offsets = |decrease: i32, raise: i32| {
            [
                frame(FrameType::Key, 0, 255),
                frame(FrameType::Inter, 0, 1),
                frame(FrameType::Inter, 1, 1),
                frame(FrameType::Inter, 3, 1),
                frame(FrameType::Inter, 4, 0),
            ]
            .map(|frame| qindex_offset(decrease, &frame, raise, false, None))
        };
        assert_eq!(offsets(0, 0), [0, 4, 1, 3, 3]);
        assert_eq!(offsets(0, 6), [0, 10, 7, 9, 9]);
        assert_eq!(offsets(12, 6), [-6, -6, -2, 0, 9]);
        assert_eq!(offsets(24, 6), [-24, -18, -11, -9, 9]);
        assert_eq!(offsets(99, 6), [-50, -32, -25, -23, 9]);
        assert_eq!(key_decrease(12, Some(80)), 12);
        assert_eq!(key_decrease(99, Some(80)), 36);
        assert_eq!(key_decrease(99, Some(255)), MAX_KEY_DECREASE);
        let ld = |decrease: i32| {
            [
                frame(FrameType::Key, 0, 255),
                frame(FrameType::Inter, 0, 1),
                frame(FrameType::Inter, 1, 1),
                frame(FrameType::Inter, 2, 1),
            ]
            .map(|f| qindex_offset(decrease, &f, 0, true, Some(128)))
        };
        assert_eq!(ld(0), [-16, -12, 0, 6]);
        assert_eq!(ld(20), [-23, -20, -6, 6]);
        assert_eq!(ld(99), [-56, -38, -6, 6]);
    }

    #[test]
    fn quantization_noise_follows_the_step_at_every_bit_depth() {
        let noise = quantization_noise;
        let (low, high) = (noise(152, BitDepth::Eight), noise(176, BitDepth::Eight));
        assert!(high.abs_diff(4 * low) * 20 < high, "{low} {high}");
        assert!(high.abs_diff(noise(224, BitDepth::Ten)) * 20 < high);
    }

    #[test]
    fn referenced_frames_get_lower_qindex_on_static_and_moving_content() {
        for shift in [0, 2] {
            let frames = model(shift);
            let offset = |display: u64| {
                frames
                    .iter()
                    .find(|frame| frame.display_index == display)
                    .unwrap()
                    .qindex_offset
            };
            let leaf = offset(1).max(offset(3));
            assert!(
                offset(2) < leaf && offset(4) < offset(2),
                "shift {shift}: {frames:?}"
            );
            assert!(offset(0) < leaf, "shift {shift}: {frames:?}");
            let leaves = [UNUSED_FRAME_OFFSET, 2].map(|own| (PYRAMID_RAISE + own) as i16);
            assert_eq!([offset(1), offset(3)], leaves, "shift {shift}");
            assert!(
                frames[1].complexity < frames[0].complexity / 2,
                "{frames:?}"
            );
        }
        assert!(model(0)[0].qindex_offset < model(2)[0].qindex_offset);
    }

    #[test]
    fn blocks_pass_shares_on_by_overlap() {
        assert_eq!(block_share(100, 40, 300), (100 + 300) * 60 / 100);
        assert_eq!(block_share(100, 100, 9), 0);
        assert_eq!(block_share(0, 0, 5), 0);
        let changed = [0, ONE, ONE << 20].map(|received| noise_share(received, 100, 300));
        assert_eq!(changed, [ONE / 4, ONE * 2 / 7, ONE / 3]);
        assert_eq!(noise_share(ONE, 0, 0), 0);
        assert_eq!(noise_share(ONE / 2, 1, 1), ONE * 3 / 5);
        for (noise, error) in [(1, 0), (1, 1), (7, 2), (100, 300), (u32::MAX, u32::MAX)] {
            let units = (0..64).map(|i| i * ONE / 5);
            let shares: Vec<_> = units
                .map(|i| (ONE + i, noise_share(i, noise, error)))
                .collect();
            assert!(shares.iter().all(|&(units, share)| share <= units));
            assert!(shares.is_sorted_by_key(|&(_, share)| share));
        }
        let mut received = [Received::default(); 4];
        let amount = Received {
            cost: 64,
            noise: 127,
            visible_noise: 254,
        };
        spread(&mut received, (2, 2), (0, 0), (-1, 3), amount);
        assert_eq!(received.map(|r| r.cost), [35, 0, 21, 0]);
        assert_eq!(received.map(|r| r.noise), [69, 0, 41, 0]);
        assert_eq!(received.map(|r| r.visible_noise), [138, 0, 83, 0]);
    }

    #[test]
    fn compound_takes_the_last_close_reference() {
        let slots = |intra, costs: &[u32]| {
            let motion = |cost| BlockMotion {
                cost,
                error: 0,
                mv: (0, 0),
            };
            let predictions = costs.iter().enumerate();
            closest(intra, predictions.map(|(i, &cost)| (Some(i), motion(cost))))
                .map(|found| found.and_then(|(slot, _)| slot))
        };
        assert_eq!(slots(1000, &[400, 500]), [Some(0), Some(1)]);
        assert_eq!(slots(1000, &[501, 400]), [Some(1), None]);
        assert_eq!(slots(1000, &[400, 400, 400]), [Some(0), Some(2)]);
        assert_eq!(slots(1000, &[450, 500, 400, 480]), [Some(2), Some(0)]);
        assert_eq!(slots(400, &[400, 390]), [Some(1), None]);
        assert_eq!(slots(400, &[400, 500]), [None; 2]);
    }

    /// The model of three still frames in the coding order 0, 2, 1, with the
    /// visibility of their errors when `xpsnr_aq` is set.
    fn still_model(xpsnr_aq: u8, noise: u32, goes_on: bool) -> (Vec<TplFrame>, [Vec<u32>; 3]) {
        let config = Config::new(64, 64);
        let params = PresetParams {
            xpsnr_aq,
            ..*config.preset.params()
        };
        let mut lookahead = Lookahead::new(&config, &params, None);
        let still = frame(&config, 0, 0, 0);
        for i in 0..3 {
            let mut frame = still.clone();
            let past = (i > 0).then_some(&still);
            let activity = Activity::new(crate::simd_backend(), &still, [past; 2], (30, 1));
            frame.activity = Some(activity.unwrap().into());
            lookahead.push(&frame, i);
        }
        let mut planner = GopPlanner::new(NonZeroU32::new(100).unwrap(), 2);
        let plan: Vec<GopFrame> = [1, 2]
            .into_iter()
            .flat_map(|len| planner.plan(len).unwrap())
            .filter_map(|step| match step {
                GopStep::Code(frame) => Some(frame),
                GopStep::ShowExisting { .. } => None,
            })
            .collect();
        let options = TplOptions {
            goes_on,
            noise,
            xpsnr_aq,
            ..TplOptions::default()
        };
        let model = analyze(&mut lookahead, &plan, None, options);
        (model, [0, 1, 2].map(|i| lookahead.visibility(i).to_vec()))
    }

    /// The picture of a new page is new in its first frame, which hides errors, and
    /// stands still in the later frames, which show them. Frame 0 without history has
    /// `visibility` compared against black (`!has_past` -> `means[0] == 0`), while a
    /// frame with a differing past takes the weighted mean of the frames that copy it,
    /// and only its own without copies.
    #[test]
    fn blocks_take_the_visibility_of_the_frames_that_copy_them() {
        let config = Config::new(64, 64);
        let still_src = frame(&config, 0, 0, 0);
        let other_src = frame(&config, 0, 0, 1);

        let (model_no_past, [new, still, last]) = still_model(100, 100, false);
        assert_eq!(still, last);
        assert!(new.iter().zip(&still).all(|(n, s)| n < s));
        let means = [0, 1, 2].map(|i| model_no_past[i].visibility);
        assert_eq!((means[0], means[1]), (0, means[2]));
        assert!(means[1] > 0);

        let params = PresetParams {
            xpsnr_aq: 100,
            ..*config.preset.params()
        };
        let mut lookahead = Lookahead::new(&config, &params, None);
        for i in 0..3 {
            let mut f = still_src.clone();
            let past = if i == 0 {
                Some(&other_src)
            } else {
                Some(&still_src)
            };
            let act = Activity::new(crate::simd_backend(), &still_src, [past; 2], (30, 1)).unwrap();
            f.activity = Some(act.into());
            lookahead.push(&f, i);
        }
        let mut planner = GopPlanner::new(NonZeroU32::new(100).unwrap(), 2);
        let plan: Vec<GopFrame> = [1, 2]
            .into_iter()
            .flat_map(|len| planner.plan(len).unwrap())
            .filter_map(|step| match step {
                GopStep::Code(frame) => Some(frame),
                GopStep::ShowExisting { .. } => None,
            })
            .collect();
        let run = |lookahead: &mut Lookahead, noise| {
            let options = TplOptions {
                noise,
                ..TplOptions::default()
            };
            analyze(lookahead, &plan, None, options)
        };
        let model = run(&mut lookahead, 100);
        let new = lookahead.visibility(0).to_vec();
        assert!(new.iter().zip(&still).all(|(new, still)| new < still));
        let log = |visible: u64| log2_q8(visible as u32) as u16;
        let logs = |model: &TplFrame| {
            let blocks = model.block_importance.iter();
            blocks.map(|block| block.visibility).collect::<Vec<_>>()
        };
        let pairs = || new.iter().zip(&still);
        let page =
            pairs().map(|(&new, &still)| log((2 * u64::from(new) + 3 * u64::from(still)) / 5));
        assert_eq!(logs(&model[0]), page.collect::<Vec<_>>());
        for later in &model[1..] {
            assert_eq!(
                logs(later),
                still.iter().map(|&v| log(v.into())).collect::<Vec<_>>()
            );
        }
        let alone = run(&mut lookahead, 0);
        assert_eq!(
            logs(&alone[0]),
            new.iter().map(|&v| log(v.into())).collect::<Vec<_>>()
        );
    }

    /// A frame gets a finer step than the mean of the frames so far if its errors are
    /// more visible, and keeps its step without a visibility. A frame that is planned
    /// again counts once.
    #[test]
    fn frames_move_by_their_visibility_around_the_mean() {
        let (model, _) = still_model(100, 100, false);
        let mut level = VisibilityLevel::default();
        let mut moves = |frames: &[(u64, i32)], strength| {
            let frames = frames.iter().map(|&(display_index, visibility)| TplFrame {
                display_index,
                visibility,
                qindex_offset: 3,
                ..model[0].clone()
            });
            let mut frames: Vec<_> = frames.collect();
            level.move_frames(&mut frames, strength);
            let offsets = frames.iter().map(|frame| frame.qindex_offset - 3);
            offsets.collect::<Vec<_>>()
        };
        assert_eq!(moves(&[(0, 0)], 100), [0]);
        assert_eq!(moves(&[(0, 0), (2, 2304), (1, 1792)], 50), [0, -6, 6]);
        assert_eq!(moves(&[(2, 2304), (1, 1792)], 100), [-12, 12]);
        assert_eq!(moves(&[(2, 2304), (3, 2048), (4, 8192)], 0), [0; 3]);
        assert_eq!(moves(&[(4, 8192), (3, 2048), (5, 0)], 100), [-12, 12, 0]);
    }

    /// On still content every block passes all its units on, a quarter to each
    /// of two references; without quantization noise nothing is passed on. When
    /// the scene goes on, the base frame counts two more mini-GOPs.
    #[test]
    fn still_blocks_pass_their_units_to_their_references() {
        let logs = |noise, goes_on| {
            let (model, _) = still_model(0, noise, goes_on);
            assert!(model[2].block_importance.is_empty());
            [0, 1].map(|i| {
                let blocks = &model[i].block_importance;
                blocks.iter().map(|block| block.log2).collect::<Vec<_>>()
            })
        };
        let log = |units| vec![log2_ratio(units >> 8); 16];
        assert_eq!(logs(100, false), [log(ONE * 5 / 2), log(ONE * 5 / 4)]);
        assert_eq!(logs(100, true), [log(ONE * 11 / 2), log(ONE * 17 / 4)]);
        assert_eq!(logs(0, true), [log(ONE), log(ONE)]);
    }

    #[test]
    fn dpb_refs_ignore_non_ref_frames_and_include_lower_layer_across_gops() {
        let mut planner =
            GopPlanner::new(NonZeroU32::new(100).unwrap(), 4).with_reference_layers(1);
        let plan: Vec<GopFrame> = [1, 4, 4]
            .into_iter()
            .flat_map(|len| planner.plan(len).unwrap())
            .filter_map(|step| match step {
                GopStep::Code(frame) => Some(frame),
                GopStep::ShowExisting { .. } => None,
            })
            .collect();
        let mut dpb = DpbRefs::new(None);
        let mut seen = Vec::new();
        for f in &plan {
            seen.push((f.display_index, dpb.next_refs(f)));
        }
        let refs_2 = seen.iter().find(|&&(d, _)| d == 2).unwrap().1;
        assert_eq!(refs_2, [Some(0), None, Some(4), None]);
        let refs_6 = seen.iter().find(|&&(d, _)| d == 6).unwrap().1;
        assert_eq!(refs_6, [Some(4), Some(2), Some(8), None]);

        let mut long_planner =
            GopPlanner::new(NonZeroU32::new(100).unwrap(), 16).with_reference_layers(u8::MAX);
        let long_plan: Vec<GopFrame> = [1, 16]
            .into_iter()
            .flat_map(|len| long_planner.plan(len).unwrap())
            .filter_map(|step| match step {
                GopStep::Code(frame) => Some(frame),
                GopStep::ShowExisting { .. } => None,
            })
            .collect();
        let mut long_dpb = DpbRefs::new(None);
        let mut refs_11 = [None; 4];
        for f in &long_plan {
            let r = long_dpb.next_refs(f);
            if f.display_index == 11 {
                refs_11 = r;
            }
        }
        assert_eq!(refs_11[0], Some(10));
        assert_eq!(refs_11[1], Some(8));
        assert_eq!(refs_11[2], Some(12));
    }

    #[test]
    fn analyze_with_dpb_and_pyramid_populates_all_frames_and_orders_layers() {
        let config = Config::new(64, 64);
        let mut lookahead = Lookahead::new(&config, config.preset.params(), None);
        for i in 0..17 {
            lookahead.push(&frame(&config, i, 2 * i as usize, 0), i);
        }
        let mut planner =
            GopPlanner::new(NonZeroU32::new(100).unwrap(), 16).with_reference_layers(u8::MAX);
        let plan: Vec<GopFrame> = [1, 16]
            .into_iter()
            .flat_map(|len| planner.plan(len).unwrap())
            .filter_map(|step| match step {
                GopStep::Code(frame) => Some(frame),
                GopStep::ShowExisting { .. } => None,
            })
            .collect();
        let options = TplOptions {
            dpb_multi_ref: true,
            layered: true,
            noise: quantization_noise(128, BitDepth::Eight),
            ..TplOptions::default()
        };
        let res = analyze(&mut lookahead, &plan, None, options);
        assert_eq!(res.len(), plan.len());
        for (model, frame) in res.iter().zip(&plan) {
            assert_eq!(model.block_importance.is_empty(), frame.layer > 0);
        }
        let base_16 = res.iter().find(|f| f.display_index == 16).unwrap();
        let mid_8 = res.iter().find(|f| f.display_index == 8).unwrap();
        let leaf_1 = res.iter().find(|f| f.display_index == 1).unwrap();
        assert!(base_16.qindex_offset < mid_8.qindex_offset);
        assert!(mid_8.qindex_offset < leaf_1.qindex_offset);
    }

    #[test]
    fn adapt_ref_layers_expands_refs_only_above_eight_frames() {
        let mut p16 = GopPlanner::new(NonZeroU32::new(100).unwrap(), 16)
            .with_reference_layers(1)
            .with_adapt_ref_layers(true);
        let _ = p16.plan(1).unwrap();
        let g16: Vec<GopFrame> = p16
            .plan(16)
            .unwrap()
            .into_iter()
            .filter_map(|s| match s {
                GopStep::Code(f) => Some(f),
                GopStep::ShowExisting { .. } => None,
            })
            .collect();
        let f4 = g16.iter().find(|f| f.display_index == 4).unwrap();
        assert_ne!(f4.refresh_frame_flags, 0);

        let mut p8 = GopPlanner::new(NonZeroU32::new(100).unwrap(), 8)
            .with_reference_layers(1)
            .with_adapt_ref_layers(true);
        let _ = p8.plan(1).unwrap();
        let g8: Vec<GopFrame> = p8
            .plan(8)
            .unwrap()
            .into_iter()
            .filter_map(|s| match s {
                GopStep::Code(f) => Some(f),
                GopStep::ShowExisting { .. } => None,
            })
            .collect();
        let f2 = g8.iter().find(|f| f.display_index == 2).unwrap();
        assert_eq!(f2.refresh_frame_flags, 0);
    }

    #[test]
    fn external_anchor_survives_slot_zero_refresh() {
        let mut planner = GopPlanner::new(NonZeroU32::new(100).unwrap(), 16);
        let _ = planner.plan(1).unwrap();
        let _ = planner.plan(16).unwrap();
        let plan: Vec<GopFrame> = planner
            .plan(16)
            .unwrap()
            .into_iter()
            .filter_map(|s| match s {
                GopStep::Code(f) => Some(f),
                GopStep::ShowExisting { .. } => None,
            })
            .collect();
        let mut dpb = DpbRefs::new(Some(16));
        let mut refs_24 = [None; 4];
        for f in &plan {
            let r = dpb.next_refs(f);
            if f.display_index == 24 {
                refs_24 = r;
            }
        }
        assert_eq!(refs_24[0], Some(16));
        assert_eq!(refs_24[2], Some(32));
    }

    #[test]
    fn open_loop_key_keeps_pre_key_refs_for_leading_frames_and_clears_after() {
        let mut dpb = DpbRefs::new(Some(8));
        let base = crate::gop::plan(0, NonZeroU32::new(100).unwrap());
        let frame = |display_index, frame_type, open_loop, layer, refresh_frame_flags| GopFrame {
            frame_index: display_index,
            display_index,
            frame_type,
            open_loop,
            layer,
            refresh_frame_flags,
            ..base
        };
        let _ = dpb.next_refs(&frame(16, FrameType::Key, true, 0, 1));
        let leading = GopFrame {
            leading: true,
            ..frame(12, FrameType::Inter, false, 1, 2)
        };
        let later = GopFrame {
            ref_slots: 1,
            ..frame(20, FrameType::Inter, false, 1, 4)
        };
        let mut implicit = dpb;
        assert_eq!(
            implicit.next_refs(&leading),
            [Some(8), None, Some(16), None]
        );
        assert_eq!(implicit.next_refs(&later), [Some(16), None, None, None]);
        let output = frame(9, FrameType::Inter, false, 1, 8);
        assert_eq!(dpb.next_refs(&output), [None, None, Some(16), None]);
        assert_eq!(dpb.next_refs(&leading), [Some(9), Some(8), Some(16), None]);
        let post_key = dpb.next_refs(&GopFrame {
            ref_slots: 9,
            ..later
        });
        assert_eq!(post_key, [Some(16), Some(9), None, None]);
    }

    /// Offsets move by whole steps from the one before. A lambda stays or follows them.
    #[test]
    fn offsets_snap_to_the_steps() {
        let snapped = |offsets: [i16; 5], res| {
            let quant = offsets.map(|offset| (offset, 7));
            let [mut kept, mut follows] = [quant; 2];
            snap_delta_q_grid(&mut kept, res, true, &[]);
            snap_delta_q_grid(&mut follows, res, false, &[]);
            assert_eq!(kept.map(|(_, lambda)| lambda), [7; 5]);
            for ((was, _), (offset, lambda)) in quant.into_iter().zip(follows) {
                let moved = quant_of(i32::from(offset) * 256 / 12).1;
                let stays = offset != 0 && offset == was;
                assert_eq!(lambda, if stays { 7 } else { moved });
            }
            assert_eq!(kept.map(|q| q.0), follows.map(|q| q.0));
            kept.map(|(offset, _)| offset)
        };
        assert_eq!(snapped([0, -1, 0, 5, 4], 0), [0, -1, 0, 5, 4]);
        assert_eq!(snapped([2, 3, 2, -1, -2], 2), [0, 4, 4, 0, 0]);
        assert_eq!(snapped([-3, -6, -7, 9, 6], 2), [-4, -4, -8, 8, 8]);

        let mut masked = [(-4, 0), (-8, 0), (0, 0), (4, 0)];
        snap_delta_q_grid(&mut masked, 2, false, &[false, true, false, false]);
        assert_eq!(masked.map(|q| q.0), [-4, -4, 0, 4]);
    }

    /// Unreferenced intra frames propagate noise causally (`left`, `above`,
    /// `above-left`), leaving referenced key frames untouched, and
    /// `window_remaining = Some(0)` zeroes `cut_off_base` tail replay.
    #[test]
    fn unreferenced_intra_propagates_spatially_and_window_remaining_caps_replay() {
        let config = Config::new(64, 64);
        let mut lookahead = Lookahead::new(&config, config.preset.params(), None);
        let flat = {
            let sizes = config.plane_sizes().unwrap();
            let planes =
                core::array::from_fn(|p| vec![128u16; sizes[p].width() * sizes[p].height()]);
            crate::SourceFrame::new(&config, 0, planes).unwrap()
        };
        lookahead.push(&flat, 0);
        let key_plan = [crate::gop::plan(0, NonZeroU32::new(1).unwrap())];
        let off = analyze(
            &mut lookahead,
            &key_plan,
            None,
            TplOptions {
                noise: 100,
                ..TplOptions::default()
            },
        );
        assert!(off[0].block_importance.iter().all(|b| b.log2 == 0));

        let options = TplOptions {
            dpb_multi_ref: true,
            noise: 100,
            ..TplOptions::default()
        };
        let model = analyze(&mut lookahead, &key_plan, None, options);
        let logs: Vec<u16> = model[0].block_importance.iter().map(|b| b.log2).collect();
        assert!(logs[0] > logs[15], "{logs:?}");

        let still = frame(&config, 0, 0, 0);
        let mut la2 = Lookahead::new(&config, config.preset.params(), None);
        for i in 0..3 {
            la2.push(&still, i);
        }
        let mut planner = GopPlanner::new(NonZeroU32::new(100).unwrap(), 2);
        let plan: Vec<GopFrame> = [1, 2]
            .into_iter()
            .flat_map(|len| planner.plan(len).unwrap())
            .filter_map(|step| match step {
                GopStep::Code(frame) => Some(frame),
                GopStep::ShowExisting { .. } => None,
            })
            .collect();
        let no_replay = analyze(
            &mut la2,
            &plan,
            None,
            TplOptions {
                goes_on: true,
                noise: 100,
                window_remaining: Some(0),
                ..TplOptions::default()
            },
        );
        let bounded = analyze(
            &mut la2,
            &plan,
            None,
            TplOptions {
                goes_on: false,
                noise: 100,
                ..TplOptions::default()
            },
        );
        assert_eq!(no_replay[0].block_importance, bounded[0].block_importance);
    }

    /// High-QP damping reduces effective `xpsnr_aq` and caps negative AQ
    /// `delta_q` drops above `q8 = 160`.
    #[test]
    fn high_qp_damping_limits_negative_aq_drop() {
        let config = Config::new(64, 64);
        let params = PresetParams {
            xpsnr_aq: 100,
            delta_q_res: 0,
            ..*config.preset.params()
        };
        let logs = [
            BlockLog {
                log2: 0,
                weight: 1,
                visibility: 4096,
            },
            BlockLog {
                log2: 0,
                weight: 1,
                visibility: 1024,
            },
        ];
        let imp = FrameImportance {
            logs: &logs,
            grid: (2, 1, 16),
            strength: 0,
            xpsnr_aq: 100,
            is_screen: false,
            q8: None,
        };
        let low = superblock_quant_with_mask(Some(imp), (2, 1, 16), &params, Some(120), &[]);
        let high = superblock_quant_with_mask(Some(imp), (2, 1, 16), &params, Some(240), &[]);
        assert!(low[0].0 < -16, "{low:?}");
        assert!(high[0].0 >= -8 && high[0].0 < 0, "{high:?}");
    }

    #[test]
    fn compound_weights_split_close_refs_and_preserve_ties() {
        assert_eq!(compound_weights(400, None), [256, 0]);
        assert_eq!(compound_weights(0, Some(0)), [128, 128]);
        assert_eq!(compound_weights(400, Some(400)), [128, 128]);
        let [w1, w2] = compound_weights(200, Some(240));
        assert_eq!(w1 + w2, 256);
        assert!(w1 > w2 && w2 >= 100, "{w1} {w2}");
    }

    #[test]
    fn closed_loop_tpl_and_mid_layer_importance_scale_across_deep_pyramid() {
        let config = Config::new(64, 64);
        let mut lookahead = Lookahead::new(&config, config.preset.params(), None);
        for i in 0..17 {
            lookahead.push(&frame(&config, i, 2 * i as usize, 0), i);
        }
        let mut planner = GopPlanner::new(NonZeroU32::new(100).unwrap(), 16)
            .with_ref_slots(16)
            .with_reference_layers(4);
        let plan: Vec<GopFrame> = [1, 16]
            .into_iter()
            .flat_map(|len| planner.plan(len).unwrap())
            .filter_map(|step| match step {
                GopStep::Code(frame) => Some(frame),
                GopStep::ShowExisting { .. } => None,
            })
            .collect();
        let closed = analyze(
            &mut lookahead,
            &plan,
            None,
            TplOptions {
                dpb_multi_ref: true,
                base_q8: Some(140),
                base_q: Some(140),
                bit_depth: BitDepth::Eight,
                per_layer_noise: true,
                closed_loop_tpl: true,
                deep_block_tpl: true,
                layered: true,
                noise: quantization_noise(140, BitDepth::Eight),
                ..TplOptions::default()
            },
        );
        let offset = |d: u64| {
            closed
                .iter()
                .find(|f| f.display_index == d)
                .unwrap()
                .qindex_offset
        };
        assert!(offset(16) < offset(8), "{closed:?}");
        assert!(offset(8) < offset(4), "{closed:?}");
        assert!(offset(4) < offset(1), "{closed:?}");
        let mut bi = BlockImportance {
            grid: (4, 4, 16),
            strength: 80,
            deep_block_tpl: true,
            ..BlockImportance::default()
        };
        for f in &closed {
            if !f.block_importance.is_empty() {
                bi.frames
                    .insert(f.display_index, f.block_importance.clone());
            }
        }
        let by_display = |d: u64| plan.iter().find(|f| f.display_index == d).unwrap();
        assert_eq!(bi.frame(by_display(16)).unwrap().strength, 80);
        assert_eq!(bi.frame(by_display(8)).unwrap().strength, 60);
        assert_eq!(bi.frame(by_display(4)).unwrap().strength, 40);
        assert!(bi.frame(by_display(1)).is_none());

        let disabled = BlockImportance {
            deep_block_tpl: false,
            xpsnr_aq: 50,
            ..bi
        };
        assert_eq!(disabled.frame(by_display(16)).unwrap().strength, 80);
        assert_eq!(disabled.frame(by_display(8)).unwrap().strength, 0);
        assert_eq!(disabled.frame(by_display(4)).unwrap().strength, 0);
    }
}
