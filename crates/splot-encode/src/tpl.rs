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
//! sample. At `lambda = 2 * ln(2) * D` one unit of noise in its reference
//! therefore costs the block `D / (e + D)` units, and a quarter of that for each
//! of two references with close costs, which compound prediction averages. A
//! block's importance is one unit for itself plus what later blocks pass on.
//! The moves average to zero over the blocks weighted by `e / (e + D)`, the
//! share of a block's coefficients that the quantizer leaves: a flat block
//! costs no bits, so its move must not push up the blocks that do.
//!
//! With `xpsnr_aq` the superblocks of every frame also move by how visible an error
//! is in them. A later block that copies an error shows it with its own visibility,
//! so a block takes the mean over the units of noise that it answers for. These
//! moves average to zero with each block counted once, as in the XPSNR paper, where
//! the weights of a frame are 1 on average.

mod importance;

pub(crate) use importance::{FrameImportance, SuperblockImportance, superblock_quant};

use std::collections::BTreeMap;

use crate::encoder_syntax::dct_recon_params;
use splot_recon::{BitDepth, PlaneId, PlaneSize, ReconSample};

use crate::frame::{SourceFrame, SourcePlanes};
use crate::gop::GopFrame;
use crate::kernels::{moments8x8, moments8x8_pair};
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
    /// The complexity of a frame whose blocks all cost the minimum.
    pub(crate) min_complexity: u64,
    /// The suggested change to the base qindex.
    pub(crate) qindex_offset: i16,
    /// The [`BlockLog`] of each block in raster order; empty for a frame
    /// below the top layer without `xpsnr_aq`.
    pub(crate) block_importance: Vec<BlockLog>,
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
    /// [`TplFrame::block_importance`] by display index.
    pub(crate) frames: BTreeMap<u64, Vec<BlockLog>>,
}

impl BlockImportance {
    /// The importance of the blocks of `plan`. Only a key or base frame moves them by
    /// what later frames predict from them.
    pub(crate) fn frame(&self, plan: &GopFrame) -> Option<FrameImportance<'_>> {
        Some(FrameImportance {
            logs: self.frames.get(&plan.display_index)?,
            grid: self.grid,
            strength: if plan.layer == 0 { self.strength } else { 0 },
            xpsnr_aq: self.xpsnr_aq,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct TplOptions {
    pub(crate) dpb_multi_ref: bool,
    pub(crate) base_q8: Option<u8>,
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
    let window = Window {
        lookahead,
        plan,
        references: &references,
        coded_before,
        noise: options.noise,
    };
    propagate(&window, options)
}

/// The base frame that ends a window with frames after it. Without them it would
/// count as unused, although every later mini-GOP predicts from it.
fn cut_off_base(plan: &[GopFrame], goes_on: bool) -> Option<usize> {
    let last = plan.iter().rposition(|frame| frame.layer == 0)?;
    (goes_on && !plan[last].is_intra()).then_some(last)
}

/// Walks the plan backwards, with one grid of [`Received`] for each frame and a
/// last one for the frame coded before the window.
fn propagate(window: &Window<'_>, options: TplOptions) -> Vec<TplFrame> {
    let (lookahead, plan) = (window.lookahead, window.plan);
    let (cols, rows) = lookahead.grid();
    let blocks = cols * rows;
    let mut received = vec![vec![Received::default(); blocks]; plan.len() + 1];
    if let Some(last) = cut_off_base(plan, options.goes_on) {
        let before = plan[..last].iter().rposition(|frame| frame.layer == 0);
        let before = before.unwrap_or(plan.len());
        for _ in 0..MINI_GOPS_AFTER_WINDOW {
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
            let octaves_q8 = u64::from(log2_ratio(importance_q8));
            let decrease = ((octaves_q8 * QINDEX_PER_IMPORTANCE_OCTAVE + 128) >> 8) as i32;
            let has_future = slot < last_slot || options.goes_on;
            let offset = if options.low_delay && !frame.is_intra() && !has_future {
                6
            } else {
                qindex_offset(decrease, frame, raise, options.low_delay, options.base_q8)
            };
            let complexity = passed.costs.iter().map(|&cost| u64::from(cost)).sum();
            let (cols, rows) = lookahead.grid();
            let importance = FrameImportance {
                logs: &passed.importance,
                grid: (cols, rows, lookahead.block_luma()),
                strength: 0,
                xpsnr_aq: options.xpsnr_aq,
            };
            TplFrame {
                display_index: frame.display_index,
                complexity,
                moved_complexity: if options.xpsnr_aq > 0 && !passed.importance.is_empty() {
                    importance.moved_complexity(&passed.costs, lookahead.is_screen)
                } else {
                    complexity
                },
                min_complexity: blocks as u64 * u64::from(MIN_BLOCK_COMPLEXITY),
                qindex_offset: offset as i16,
                block_importance: if frame.layer == 0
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
    noise: u32,
}

impl Window<'_> {
    /// The grid of the frame `display`: its place in the plan, or the last one for
    /// the frame coded before the window.
    fn target(&self, display: u64) -> Option<usize> {
        let place = self.plan.iter().position(|f| f.display_index == display);
        place.or((Some(display) == self.coded_before).then_some(self.plan.len()))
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
                weight: coded_weight(coded_error, self.noise),
                visibility: log2_q8((visible as u32).max(1)) as u16,
            });
            let Some((_, block)) = first else {
                continue;
            };
            let error = second.map_or(block.error, |(_, other)| block.error.min(other.error));
            let tied = second.is_some_and(|(_, other)| other.cost == best_cost);
            let cost_share = block_share(cost, best_cost, own.cost) >> u32::from(tied);
            let noise = noise_share(own.noise, self.noise, error);
            let noise = noise >> if second.is_some() { 2 } else { 0 };
            let origin = ((index % cols) as i32, (index / cols) as i32);
            for (target, block) in [first, second].into_iter().flatten() {
                let cost = if block.cost == best_cost {
                    cost_share
                } else {
                    0
                };
                if let Some(target) = target {
                    let amount = Received {
                        cost,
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
        }
        passed
    }
}

/// The qindex offset of a frame with an importance `decrease`; `raise` is
/// [`PYRAMID_RAISE`] in mini-GOPs with layers. The importance already falls with the
/// depth of the layer, so no layer scales it again.
fn qindex_offset(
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

/// The share of its intra cost and of `received` that a block takes from its
/// reference; it wraps before the division.
fn block_share(intra: u32, best: u32, received: u64) -> u64 {
    let kept = u64::from(intra.saturating_sub(best));
    let intra = u64::from(intra);
    intra.wrapping_add(received).wrapping_mul(kept) / intra.max(1)
}

/// The units that a block predicted at squared `error` pays for one unit of
/// `noise` in its reference, with its own unit and the `received` ones.
fn noise_share(received: u64, noise: u32, error: u32) -> u64 {
    let noise = u64::from(noise);
    (ONE + received) * noise / (u64::from(error) + noise).max(1)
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

/// Aligns per-superblock `(offset, lambda_log2)` tuples onto the `delta_q_res`
/// step grid (`step = 1 << delta_q_res`) matching sequential differential
/// coding, clearing `lambda_log2` whenever the final offset is `0`. Returns
/// `false` if every superblock snaps to `0`.
pub(crate) fn snap_delta_q_grid(quant: &mut [(i16, i16)], delta_q_res: u8) -> bool {
    let step = 1i16 << delta_q_res;
    let half_step = step >> 1;
    if quant.iter().all(|&(offset, _)| offset.abs() <= half_step) {
        return false;
    }
    if step > 1 {
        let mut coded = 0i16;
        for sb_quant in quant.iter_mut() {
            let diff = sb_quant.0 - coded;
            let steps = if diff.abs() <= half_step {
                0
            } else if diff > 0 {
                (diff + half_step - 1) / step
            } else {
                -(((-diff) + half_step - 1) / step)
            };
            coded += steps * step;
            if coded == 0 {
                *sb_quant = (0, 0);
            } else if coded != sb_quant.0 {
                *sb_quant = quant_of(i32::from(coded) * 256 / QINDEX_PER_IMPORTANCE_OCTAVE as i32);
            }
        }
        if quant.iter().all(|&(offset, _)| offset == 0) {
            return false;
        }
    } else {
        for sb_quant in quant.iter_mut() {
            if sb_quant.0 == 0 {
                *sb_quant = (0, 0);
            }
        }
    }
    true
}

/// The lambda move in Q8 octaves of each source-activity segment
/// ([`crate::preset::PresetParams::segmentation`]).
pub(crate) const SEGMENT_LAMBDA_LOG2: [i32; 4] = [-192, -64, 64, 192];

/// The source-activity segment of a superblock whose
/// [`ssim_lambda_log2`] at 100 is `log2`: bins split at -1, 0 and +1 octave.
pub(crate) const fn activity_segment(log2: i32) -> u8 {
    match log2 {
        ..-256 => 0,
        -256..0 => 1,
        0..256 => 2,
        _ => 3,
    }
}

/// The luma side of an SSIM variance block.
const SSIM_BLOCK: usize = 8;
/// Cap `2 * variance` in Q4 at `2 * 192 * 16` so sharp edges/text do not pull
/// the frame mean upward and over-penalize high-contrast blocks.
const MAX_SSIM_TWICE_VAR_Q4: u64 = 2 * 192 * 16;

/// The lambda move in Q8 octaves of each superblock of a `(sb_cols,
/// sb_rows)` grid of `sb_luma` samples for SSIM: SSIM weighs the error of a
/// block by `1 / (2 * variance + C2)`, so each 8x8 subblock takes
/// `log2(2 * min(variance, 192) + C2)` (8-bit variance, `C2 = 58.5`, in Q4).
/// Each superblock aggregates its subblocks using a 1:2:1 blend of 0-based
/// octiles 2, 3, and 4, centered around the frame mean and scaled by `strength`.
/// A supplied `qindex` scales the variance boost and caps positive shifts at +36.
/// Twice the Q4 variance is `(64 * squares - sum²) * 32 / 64²`. A monotone
/// logarithm lets us select the three ranks before looking up their logs.
#[inline(never)]
pub(crate) fn ssim_lambda_log2(
    backend: splot_core::simd::SimdBackend,
    source: &SourceFrame,
    grid: (usize, usize, usize),
    strength: u8,
    qindex: Option<u16>,
) -> Vec<i32> {
    let (sb_cols, sb_rows, _) = grid;
    let size = source.plane_sizes()[0];
    if strength == 0
        || (qindex.is_some() && sb_cols * sb_rows < 2)
        || size.width() < SSIM_BLOCK
        || size.height() < SSIM_BLOCK
    {
        return vec![0; sb_cols * sb_rows];
    }
    let depth_shift = source.bit_depth().bits() - 8;
    let sb_scores = match source.planes() {
        SourcePlanes::Eight([(luma, _), ..]) => ssim_scores(backend, luma, size, depth_shift, grid),
        SourcePlanes::Ten([(luma, _), ..]) => ssim_scores(backend, luma, size, depth_shift, grid),
    };
    let (q_scale, pos_cap, min_count) = match qindex {
        Some(qp) => {
            let q8 = qp.saturating_sub(u16::from(depth_shift) * 24);
            let scale = (75 + (i64::from(q8) - 64).clamp(0, 120) * 45 / 80).min(125);
            (scale, 36, 2)
        }
        None => (100, i64::MAX, 1),
    };
    let count = sb_scores.iter().flatten().count();
    if count < min_count {
        return vec![0; sb_cols * sb_rows];
    }
    let mean = sb_scores.iter().flatten().sum::<i64>() / count as i64;
    sb_scores
        .into_iter()
        .map(|score| {
            score.map_or(0, |v| {
                let raw = (v - mean) * i64::from(strength) * q_scale / 10_000;
                raw.min(pos_cap) as i32
            })
        })
        .collect()
}

/// The octile blend of [`ssim_lambda_log2`] of each superblock; `None` without
/// a whole subblock. `luma` has `8 + depth_shift` bits.
fn ssim_scores<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    luma: &[T],
    size: PlaneSize,
    depth_shift: u8,
    grid: (usize, usize, usize),
) -> Vec<Option<i64>> {
    #[cfg(target_arch = "x86_64")]
    if size.width() >= 64
        && grid.2 >= 64
        && let Some(wide) = backend.avx512_token()
    {
        use fearless_simd::Simd as _;
        return wide.vectorize(
            #[inline(always)]
            || ssim_scores_simd(wide, luma, size, depth_shift, grid),
        );
    }
    crate::kernels::encode_simd!(Some(backend), simd =>
        ssim_scores_simd(simd, luma, size, depth_shift, grid)
    )
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn ssim_scores_simd<S: fearless_simd::Simd, T: ReconSample>(
    simd: S,
    luma: &[T],
    size: PlaneSize,
    depth_shift: u8,
    (sb_cols, sb_rows, sb_luma): (usize, usize, usize),
) -> Vec<Option<i64>> {
    let width = size.width();
    let (cols, rows) = (width / SSIM_BLOCK, size.height() / SSIM_BLOCK);
    let shift = 7 + 2 * depth_shift;
    let per_sb = (sb_luma / SSIM_BLOCK).max(1);
    let mut sb_vals = Vec::with_capacity(per_sb * per_sb);
    let mut scores = Vec::with_capacity(sb_rows * sb_cols);
    for index in 0..sb_rows * sb_cols {
        let (row, col) = (index / sb_cols * per_sb, index % sb_cols * per_sb);
        sb_vals.clear();
        for r in row..(row + per_sb).min(rows) {
            let end_c = (col + per_sb).min(cols);
            let mut c = col;
            #[cfg(target_arch = "x86_64")]
            if simd.level().as_avx2().is_some() {
                while c + 8 <= end_c {
                    let at = (r * width + c) * SSIM_BLOCK;
                    let values = variances8x8(simd, &luma[at..], width, u32::from(shift));
                    sb_vals.extend_from_slice(&values);
                    c += 8;
                }
            }
            while c + 1 < end_c {
                let at = (r * width + c) * SSIM_BLOCK;
                let block = luma.get(at..).unwrap_or_default();
                for (sum, squares) in moments8x8_pair(simd, block, width) {
                    let variance = (64 * squares - sum * sum) >> shift;
                    sb_vals.push(variance.min(MAX_SSIM_TWICE_VAR_Q4) as u16);
                }
                c += 2;
            }
            if c < end_c {
                let at = (r * width + c) * SSIM_BLOCK;
                let block = luma.get(at..).unwrap_or_default();
                let (sum, squares) = moments8x8(simd, block, width);
                let variance = (64 * squares - sum * sum) >> shift;
                sb_vals.push(variance.min(MAX_SSIM_TWICE_VAR_Q4) as u16);
            }
        }
        #[cfg(target_arch = "x86_64")]
        if sb_vals.len() >= 32 {
            use fearless_simd::{prelude::*, u16x32};
            let count = sb_vals.len();
            let first = sb_vals[0];
            let same = {
                #[inline(always)]
                |a: &[u16]| u16x32::from_slice(simd, a).simd_eq(first).all_true()
            };
            if fearless_simd::u16x8::from_slice(simd, &sb_vals[..8])
                .simd_eq(first)
                .all_true()
                && sb_vals.chunks_exact(32).all(same)
                && (count.is_multiple_of(32) || same(&sb_vals[count - 32..]))
            {
                scores.push(Some(ssim_blend([first; 3])));
                continue;
            }
            let padded = count.next_power_of_two();
            if simd.level().as_avx2().is_some() {
                sb_vals.resize(padded, u16::MAX);
                scores.push(Some(ssim_blend(full_ranks(simd, &mut sb_vals, count))));
                continue;
            }
        }
        scores.push(ssim_score(&mut sb_vals));
    }

    scores
}

/// Eight neighboring blocks. Column sums fit i16 at 8 × 1023 and
/// both variance terms fit u32 at (64 × 1023)².
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn variances8x8<S: fearless_simd::Simd, T: ReconSample>(
    simd: S,
    block: &[T],
    stride: usize,
    shift: u32,
) -> [u16; 8] {
    use fearless_simd::{i16x32, i32x16, prelude::*, u32x8};
    let mut low = i16x32::splat(simd, 0);
    let mut high = low;
    let mut low_sq = i32x16::splat(simd, 0);
    let mut high_sq = low_sq;
    for y in 0..8 {
        let samples = block[y * stride..][..64].as_chunks::<16>().0;
        let lanes = {
            #[inline(always)]
            |i: usize| T::lanes(simd, &samples[i]).cast_signed()
        };
        let left = simd.combine_i16x16(lanes(0), lanes(1));
        let right = simd.combine_i16x16(lanes(2), lanes(3));
        low += left;
        high += right;
        low_sq += left.pairwise_dot_product(left);
        high_sq += right.pairwise_dot_product(right);
    }
    let reduce = {
        #[inline(always)]
        |a: i32x16<S>, b: i32x16<S>| {
            let (even, odd) = a.deinterleave(b);
            let (lo, hi) = (even + odd).split();
            let (even, odd) = lo.deinterleave(hi);
            (even + odd).cast_unsigned()
        }
    };
    let sum = reduce(low.pairwise_widening_add(), high.pairwise_widening_add());
    let squares = reduce(low_sq, high_sq);
    let variance = ((squares << 6) - sum * sum) >> shift;
    let (a, b) = variance
        .min(u32x8::splat(simd, MAX_SSIM_TWICE_VAR_Q4 as u32))
        .split();
    simd.saturating_narrow_u32x4(a, b).to_array()
}

#[inline(never)]
fn ssim_score(sb_vals: &mut [u16]) -> Option<i64> {
    let len = sb_vals.len();
    (len != 0).then(|| {
        let (i2, i3, i4) = (len / 4, len * 3 / 8, len / 2);
        let (lo, &mut v4, _) = sb_vals.select_nth_unstable(i4);
        let (lo, v3) = if i3 < lo.len() {
            let (prefix, &mut v, _) = lo.select_nth_unstable(i3);
            (prefix, v)
        } else {
            (lo, v4)
        };
        let v2 = if i2 < lo.len() {
            *lo.select_nth_unstable(i2).1
        } else {
            v3
        };
        ssim_blend([v2, v3, v4])
    })
}

fn ssim_blend([v2, v3, v4]: [u16; 3]) -> i64 {
    let log = |v: u16| i64::from(log2_q8(u32::from(v) + 936));
    (log(v2) + 2 * log(v3) + log(v4)) / 4
}

/// Sort padded variances in place and read the ranks for the original count.
/// Padding exceeds the cap. A run with a fully padded upper half needs no merge.
/// In each 32-lane bitonic merge, `flip` is the XOR distance to a lane's
/// partner and `step` selects which lane takes the smaller value.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn full_ranks<S: fearless_simd::Simd>(simd: S, values: &mut [u16], count: usize) -> [u16; 3] {
    use fearless_simd::{prelude::*, u8x64, u16x32};
    debug_assert!(values.len().is_power_of_two() && values.len() >= 32);
    let bytes = u8x64::load_array(simd, core::array::from_fn(|i| i as u8));
    let lanes = u16x32::load_array(simd, core::array::from_fn(|i| i as u16));
    let compare = {
        #[inline(always)]
        |a: u16x32<S>, step: u16, flip: u8| {
            let order = bytes ^ (2 * flip);
            let b = if simd.level().as_avx512().is_some() {
                simd.swizzle_dyn_u16x32(a, order)
            } else {
                let swapped = simd.swizzle_dyn_within_blocks_u16x32(a, order & 15);
                let (low, high) = swapped.split();
                let (low, high) = if flip & 16 != 0 {
                    (high, low)
                } else {
                    (low, high)
                };
                if flip & 8 == 0 {
                    low.combine(high)
                } else {
                    let (lo0, lo1) = low.split();
                    let (hi0, hi1) = high.split();
                    lo1.combine(lo0).combine(hi1.combine(hi0))
                }
            };
            (lanes & step)
                .simd_eq(u16x32::splat(simd, 0))
                .select(a.min(b), a.max(b))
        }
    };
    let rows = values.as_chunks_mut::<32>().0;
    let active = count.div_ceil(32);
    for row in rows.iter_mut().take(active) {
        let mut a = u16x32::load_array(simd, *row);
        for (step, flip) in [
            (1, 1),
            (2, 3),
            (1, 1),
            (4, 7),
            (2, 2),
            (1, 1),
            (8, 15),
            (4, 4),
            (2, 2),
            (1, 1),
            (16, 31),
            (8, 8),
            (4, 4),
            (2, 2),
            (1, 1),
        ] {
            a = compare(a, step, flip);
        }
        *row = a.to_array();
    }
    let mut width = 2;
    while width <= rows.len() {
        for (i, run) in rows.chunks_exact_mut(width).enumerate() {
            if i * width + width / 2 >= active {
                break;
            }
            let (left, right) = run.split_at_mut(width / 2);
            for (x, y) in left.iter_mut().zip(right.iter_mut().rev()) {
                let a = u16x32::load_array(simd, *x);
                let b = simd.reverse_u16x32(u16x32::load_array(simd, *y));
                *x = a.min(b).to_array();
                *y = simd.reverse_u16x32(a.max(b)).to_array();
            }
            let mut step = width / 4;
            while step > 0 {
                for group in run.chunks_exact_mut(2 * step) {
                    let (lo, hi) = group.split_at_mut(step);
                    for (x, y) in lo.iter_mut().zip(hi) {
                        let a = u16x32::load_array(simd, *x);
                        let b = u16x32::load_array(simd, *y);
                        *x = a.min(b).to_array();
                        *y = a.max(b).to_array();
                    }
                }
                step /= 2;
            }
            for row in run.iter_mut() {
                let mut a = u16x32::load_array(simd, *row);
                for step in [16, 8, 4, 2, 1] {
                    a = compare(a, step, step as u8);
                }
                *row = a.to_array();
            }
        }
        width *= 2;
    }
    [values[count / 4], values[count * 3 / 8], values[count / 2]]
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
    use crate::test_simd_backend as backend;
    use crate::xpsnr::Activity;

    use crate::config::Config;
    use crate::gop::{GopPlanner, GopStep};
    use crate::lookahead::tests::frame;

    /// A monochrome frame of `luma`.
    fn luma_frame(bit_depth: BitDepth, (w, h): (usize, usize), luma: &[u16]) -> SourceFrame {
        let mut config = Config::new(w as u32, h as u32);
        config.bit_depth = bit_depth;
        config.chroma = splot_recon::PixelFormat::Monochrome;
        SourceFrame::from_u16(&config, 0, [(luma, w), (&[], 0), (&[], 0)]).unwrap()
    }

    /// A textured superblock takes a larger lambda than a flat one, the moves
    /// sum to about zero, and 10-bit samples four times the 8-bit ones move
    /// it alike.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn ssim_rank_network_keeps_the_unpadded_octiles() {
        use fearless_simd::Simd as _;
        fn check<S: fearless_simd::Simd>(s: S) {
            for n in [32usize, 33, 63, 64, 65, 123, 256, 511, 544, 1024] {
                for step in [0, 1, 7, 193, 6139] {
                    let mut values: Vec<u16> =
                        (0..n).map(|i| ((i * step + 3) % 6145) as u16).collect();
                    let mut sorted = values.clone();
                    sorted.sort_unstable();
                    values.resize(n.next_power_of_two(), u16::MAX);
                    let want = [sorted[n / 4], sorted[3 * n / 8], sorted[n / 2]];
                    assert_eq!(full_ranks(s, &mut values, n), want);
                }
            }
        }
        let b = backend();
        if let Some(t) = b.avx512_token() {
            t.vectorize(
                #[inline(always)]
                || check(t),
            );
        } else {
            crate::kernels::encode_simd!(Some(b), t => check(t));
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn ssim_variances_keep_the_eight_blocks_separate() {
        use fearless_simd::Simd as _;
        fn check<S: fearless_simd::Simd>(s: S, bytes: &[u8], words: &[u16], expected: [u16; 8]) {
            assert_eq!(variances8x8(s, bytes, 67, 7), expected);
            assert_eq!(variances8x8(s, words, 67, 11), expected);
        }

        let deltas = [0u16, 1, 2, 7, 9, 20, 27, 128];
        let words: Vec<u16> = (0..67 * 8)
            .map(|i| {
                let x = i % 67;
                if x < 64 && x % 2 == 0 {
                    1023 - 4 * deltas[x / 8]
                } else {
                    1023
                }
            })
            .collect();
        let bytes: Vec<u8> = words.iter().map(|&v| (v >> 2) as u8).collect();
        let expected = deltas.map(|d| (8 * u32::from(d).pow(2)).min(6144) as u16);
        let b = backend();
        if let Some(t) = b.avx512_token() {
            t.vectorize(
                #[inline(always)]
                || check(t, &bytes, &words, expected),
            );
        } else {
            crate::kernels::encode_simd!(Some(b), t => check(t, &bytes, &words, expected));
        }
    }

    #[test]
    fn ssim_lambda_follows_the_block_variance() {
        let (width, height) = (64, 32);
        let luma: Vec<u16> = (0..width * height)
            .map(|i| {
                let (x, y) = (i % width, i / width);
                if x < 32 {
                    100 + (x % 3) as u16
                } else {
                    60 + ((x * 7 + y * 13) % 90) as u16
                }
            })
            .collect();
        let score = |plane: &[u16], depth, strength| {
            let source = luma_frame(depth, (width, height), plane);
            ssim_lambda_log2(backend(), &source, (2, 1, 32), strength, None)
        };
        let moves = score(&luma, BitDepth::Eight, 100);
        assert!(moves[0] < 0 && moves[1] > 0, "{moves:?}");
        assert!((moves[0] + moves[1]).abs() <= 2, "{moves:?}");
        let ten: Vec<u16> = luma.iter().map(|&v| v * 4).collect();
        assert_eq!(score(&ten, BitDepth::Ten, 100), moves);
        assert_eq!(score(&luma, BitDepth::Eight, 0), [0, 0]);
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
        assert_eq!(noise_share(ONE, 100, 300), ONE / 2);
        assert_eq!(noise_share(ONE, 0, 0), 0);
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
            ..TplOptions::default()
        };
        let model = analyze(&mut lookahead, &plan, None, options);
        (model, [0, 1, 2].map(|i| lookahead.visibility(i).to_vec()))
    }

    /// The picture of a new page is new in its first frame, which hides errors, and
    /// stands still in the later frames, which show them. The page takes the mean of
    /// the frames that copy it, and only its own without copies.
    #[test]
    fn blocks_take_the_visibility_of_the_frames_that_copy_them() {
        let (model, [new, still, last]) = still_model(100, 100, false);
        assert_eq!(still, last);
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
        let (alone, _) = still_model(100, 0, false);
        assert_eq!(
            logs(&alone[0]),
            new.iter().map(|&v| log(v.into())).collect::<Vec<_>>()
        );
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
            base_q8: None,
            layered: true,
            low_delay: false,
            goes_on: false,
            noise: quantization_noise(128, BitDepth::Eight),
            xpsnr_aq: 0,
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

    #[test]
    fn ssim_log_preserves_variance_order() {
        let end = 936 + MAX_SSIM_TWICE_VAR_Q4 as u32;
        assert!((936..=end).map(log2_q8).is_sorted());
    }

    #[test]
    fn ssim_lambda_handles_partial_edge_superblocks() {
        let (w, h) = (160, 90);
        let luma: Vec<u16> = (0..w * h)
            .map(|i| [160, 96][(i % w / 4 + i / w / 4) % 2])
            .collect();
        let source = luma_frame(BitDepth::Eight, (w, h), &luma);
        let moves = ssim_lambda_log2(backend(), &source, (2, 1, 128), 45, None);
        assert_eq!(moves, vec![0, 0]);
    }

    #[test]
    fn variance_boost_scales_with_qindex_and_caps_positive_shift() {
        let (w, h) = (64usize, 32usize);
        let luma: Vec<u16> = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                if x < 32 { 128 } else { [240, 16][(x + y) % 2] }
            })
            .collect();
        let boost = |plane: &[u16], depth, q| {
            let source = luma_frame(depth, (w, h), plane);
            ssim_lambda_log2(backend(), &source, (2, 1, 32), 40, Some(q))
        };
        let low_q = boost(&luma, BitDepth::Eight, 80);
        let high_q = boost(&luma, BitDepth::Eight, 160);
        assert!(high_q[0] < low_q[0]);
        assert!(high_q[1] <= 36 && low_q[1] <= 36);
        let ten_bit: Vec<u16> = luma.iter().map(|&v| v << 2).collect();
        assert_eq!(boost(&ten_bit, BitDepth::Ten, 160 + 48), high_q);
    }

    #[test]
    fn snap_delta_q_grid_clears_zero_offset_lambda_at_step_one() {
        let mut quant = vec![(0, 12), (-1, -18), (0, -9)];
        assert!(snap_delta_q_grid(&mut quant, 0));
        assert_eq!(quant, vec![(0, 0), (-1, -18), (0, 0)]);
    }
}
