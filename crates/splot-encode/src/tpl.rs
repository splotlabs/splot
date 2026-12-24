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
//! which goes with the squared step, by `importance`. The frame keeps the
//! [`LAYER_DECREASE_PERCENT`] share of its layer of that decrease, bounded at
//! [`MAX_TPL_QINDEX_DECREASE`], and deeper layers of the mini-GOP add
//! [`LAYER_QINDEX_OFFSET`] per layer.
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

use std::collections::BTreeMap;

use crate::encoder_syntax::dct_recon_params;
use splot_recon::{BitDepth, PlaneId, PlaneSize, ReconSample};

use crate::frame::{SourceFrame, SourcePlanes};
use crate::gop::GopFrame;
use crate::kernels::moments8x8;
use crate::lookahead::{BLOCK, BlockMotion, Lookahead};
use crate::rate_control::FrameType;
use crate::rd::log2_q8;

/// The largest qindex decrease the model gives a frame.
pub(crate) const MAX_TPL_QINDEX_DECREASE: i32 = 32;
/// The qindex increase per mini-GOP layer below the top one.
pub(crate) const LAYER_QINDEX_OFFSET: i32 = 2;
/// The share of its importance decrease a frame keeps, in percent, by mini-
/// GOP layer (key and base frames first); deeper layers keep the last.
const LAYER_DECREASE_PERCENT: [i32; 4] = [100, 50, 25, 0];
const PYRAMID_DECREASE_PERCENT: [i32; 6] = [100, 50, 25, 12, 6, 0];
const PYRAMID_LAYER_STEP: i32 = 2;
/// The smallest complexity a block adds: even a perfect prediction costs
/// mode and vector bits.
const MIN_BLOCK_COMPLEXITY: u32 = 128;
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
    /// The complexity of a frame whose blocks all cost the minimum.
    pub(crate) min_complexity: u64,
    /// The suggested change to the base qindex.
    pub(crate) qindex_offset: i16,
    /// The [`BlockLog`] of each block in raster order; empty for a frame
    /// below the top layer.
    pub(crate) block_importance: Vec<BlockLog>,
}

/// The importance of a block to later frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockLog {
    /// `log2(importance)` in Q8.
    pub(crate) log2: u16,
    /// Its weight in a mean, at least one.
    pub(crate) weight: u16,
}

/// The block importances the encoder hands its frame coder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BlockImportance {
    /// Blocks per row and per column, and the luma side of a block.
    pub(crate) grid: (usize, usize, usize),
    /// The `tpl_delta_q` strength in percent.
    pub(crate) strength: u8,
    /// [`TplFrame::block_importance`] by display index.
    pub(crate) frames: BTreeMap<u64, Vec<BlockLog>>,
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
    pub(crate) pyramid_qp: bool,
    pub(crate) base_q8: Option<u8>,
    /// The [`quantization_noise`] of the frames.
    pub(crate) noise: u32,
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
        if frame.frame_type == FrameType::Key && !frame.open_loop {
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
            if frame.frame_type == FrameType::Key {
                [None; 4]
            } else {
                refs
            }
        } else {
            if frame.frame_type == FrameType::Key {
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
    propagate(lookahead, plan, &references, options)
}

/// An external reference still shares tied costs even though it has no
/// receiving grid in this window.
fn propagate(
    lookahead: &Lookahead,
    plan: &[GopFrame],
    references: &[[Option<u64>; 4]],
    options: TplOptions,
) -> Vec<TplFrame> {
    let (cols, rows) = lookahead.grid();
    let blocks = cols * rows;
    let (covered, satd) = lookahead.full_units;
    let floor = covered * u64::from(MIN_BLOCK_COMPLEXITY);
    let mut received = vec![vec![Received::default(); blocks]; plan.len()];
    let mut complexity = vec![0u64; plan.len()];
    let mut block_importance = vec![Vec::new(); plan.len()];
    for (slot, frame) in plan.iter().enumerate().rev() {
        let display = frame.display_index;
        let Some(intra) = lookahead.intra(display) else {
            complexity[slot] = blocks as u64 * floor;
            continue;
        };
        let motion = references[slot].map(|r| {
            let d = r?;
            let motion = lookahead.motion_blocks_only(display, d)?;
            let target = plan.iter().position(|f| f.display_index == d);
            Some((target, motion))
        });
        for (index, &cost) in intra.iter().enumerate() {
            let [first, second] = closest(
                cost,
                motion.iter().flatten().filter_map(|(target, motion)| {
                    motion.get(index).map(|&block| (*target, block))
                }),
            );
            let best_cost = first.map_or(cost, |(_, block)| block.cost);
            complexity[slot] += (u64::from(best_cost) * satd).max(floor);
            let own = received[slot][index];
            let coded_error = first.map_or_else(
                || satd_error(u64::from(cost) * satd / covered),
                |(_, block)| block.error,
            );
            block_importance[slot].push(BlockLog {
                log2: log2_ratio((ONE + own.noise) >> 8),
                weight: coded_weight(coded_error, options.noise),
            });
            let Some((_, block)) = first else {
                continue;
            };
            let error = second.map_or(block.error, |(_, other)| block.error.min(other.error));
            let tied = second.is_some_and(|(_, other)| other.cost == best_cost);
            let cost_share = block_share(cost, best_cost, own.cost) >> u32::from(tied);
            let noise = noise_share(own.noise, options.noise, error);
            let noise = noise >> if second.is_some() { 2 } else { 0 };
            let origin = ((index % cols) as i32, (index / cols) as i32);
            for (target, block) in [first, second].into_iter().flatten() {
                let cost = if block.cost == best_cost {
                    cost_share
                } else {
                    0
                };
                if let Some(target) = target {
                    let amount = Received { cost, noise };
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
    }
    let mut mini_gop_max_layer = 0u8;
    plan.iter()
        .enumerate()
        .map(|(node_idx, frame)| {
            if frame.layer == 0 {
                mini_gop_max_layer = plan[node_idx + 1..]
                    .iter()
                    .take_while(|n| n.layer != 0)
                    .map(|n| n.layer)
                    .max()
                    .unwrap_or(0);
            }
            let costs = lookahead.intra(frame.display_index).unwrap_or(&[]);
            let intra: u64 = costs.iter().map(|&c| u64::from(c)).sum();
            let gained: u64 = received[node_idx].iter().map(|r| r.cost).sum();
            let importance_q8 = (((intra + gained) << 8) / intra.max(1)).max(1 << 8);
            let octaves_q8 = u64::from(log2_ratio(importance_q8));
            let decrease = ((octaves_q8 * QINDEX_PER_IMPORTANCE_OCTAVE + 128) >> 8) as i32;
            let offset = if frame.frame_type == FrameType::Key {
                key_qindex_offset_for_base(decrease, options.base_q8)
            } else if options.pyramid_qp {
                pyramid_qindex_offset(
                    decrease,
                    mini_gop_max_layer,
                    frame.frame_type,
                    frame.layer,
                    frame.refresh_frame_flags != 0,
                )
            } else {
                layer_qindex_offset(decrease, frame.layer)
            };
            TplFrame {
                display_index: frame.display_index,
                complexity: complexity[node_idx],
                min_complexity: blocks as u64 * floor,
                qindex_offset: offset as i16,
                block_importance: if frame.layer == 0 {
                    core::mem::take(&mut block_importance[node_idx])
                } else {
                    Vec::new()
                },
            }
        })
        .collect()
}

/// Key frames anchor the entire keyint GOP rather than a single mini-GOP;
/// when propagation persists past a single mini-GOP (`decrease > 16`), give
/// them a deeper reduction while sparing low-propagation high-motion clips.
fn key_qindex_offset(decrease: i32) -> i32 {
    let extra = (decrease - 16).max(0) * 3 / 4;
    -(decrease + extra).min(44)
}

fn key_qindex_offset_for_base(decrease: i32, base_q8: Option<u8>) -> i32 {
    let raw = key_qindex_offset(decrease);
    let Some(q8) = base_q8 else {
        return raw;
    };
    let cap = (i32::from(q8) * 35 / 100).clamp(26, 44);
    raw.max(-cap)
}

/// The frame qindex offset of an importance `decrease` at mini-GOP `layer`.
fn layer_qindex_offset(decrease: i32, layer: u8) -> i32 {
    if decrease == 0 && layer == 0 {
        return 2 * LAYER_QINDEX_OFFSET;
    }
    let last = LAYER_DECREASE_PERCENT.len() - 1;
    let percent = LAYER_DECREASE_PERCENT[usize::from(layer).min(last)];
    let max_dec = if layer == 0 {
        24
    } else {
        MAX_TPL_QINDEX_DECREASE
    };
    -(decrease * percent / 100).min(max_dec) + i32::from(layer) * LAYER_QINDEX_OFFSET
}

fn pyramid_qindex_offset(
    decrease: i32,
    mini_gop_max_layer: u8,
    frame_type: FrameType,
    layer: u8,
    is_ref: bool,
) -> i32 {
    if frame_type == FrameType::Key {
        return key_qindex_offset(decrease);
    }
    let max_dec = match mini_gop_max_layer {
        0..=2 => 14,
        3 => 22,
        _ => MAX_TPL_QINDEX_DECREASE,
    };
    if layer == 0 {
        return if decrease == 0 {
            2 * LAYER_QINDEX_OFFSET
        } else {
            -decrease.min(max_dec)
        };
    }
    let layer_offset =
        i32::from(layer).min(2) * PYRAMID_LAYER_STEP + i32::from(layer.saturating_sub(2));
    if !is_ref {
        return layer_offset;
    }
    let last = PYRAMID_DECREASE_PERCENT.len() - 1;
    let percent = PYRAMID_DECREASE_PERCENT[usize::from(layer).min(last)];
    -(decrease * percent / 100).min(max_dec) + layer_offset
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

/// The `(qindex offset, lambda log2 Q8)` of each superblock of a
/// `(sb_cols, sb_rows)` grid of `sb_luma` samples from the
/// [`TplFrame::block_importance`] `logs` of the `(cols, rows)` grid of
/// `block_luma` blocks. A superblock moves by the weighted mean of its blocks
/// less that of the frame, so that the frame keeps its `lambda` on average,
/// scaled by `strength` percent and bounded at [`MAX_SUPERBLOCK_MOVE`].
pub(crate) fn superblock_quant(
    logs: &[BlockLog],
    (cols, rows, block_luma): (usize, usize, usize),
    (sb_cols, sb_rows, sb_luma): (usize, usize, usize),
    strength: u8,
) -> Vec<(i16, i16)> {
    const MAX_LOG2: i32 = MAX_SUPERBLOCK_MOVE * 256 / QINDEX_PER_IMPORTANCE_OCTAVE as i32;
    let per_sb = (sb_luma / block_luma).max(1);
    let mean = |(sum, weight): (i64, i64)| (sum / weight.max(1)) as i32;
    let add = |a: (i64, i64), b: (i64, i64)| (a.0 + b.0, a.1 + b.1);
    let sums: Vec<(i64, i64)> = (0..sb_rows * sb_cols)
        .map(|index| {
            let (row, col) = (index / sb_cols * per_sb, index % sb_cols * per_sb);
            (row..(row + per_sb).min(rows))
                .flat_map(|r| (col..(col + per_sb).min(cols)).map(move |c| r * cols + c))
                .filter_map(|i| logs.get(i))
                .map(|b| (i64::from(b.log2) * i64::from(b.weight), i64::from(b.weight)))
                .fold((0, 0), add)
        })
        .collect();
    let frame = mean(sums.iter().copied().fold((0, 0), add));
    sums.into_iter()
        .map(|sum| {
            let above = if sum.1 == 0 { 0 } else { mean(sum) - frame };
            quant_of((-above * i32::from(strength) / 100).clamp(-MAX_LOG2, MAX_LOG2))
        })
        .collect()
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
    source: &SourceFrame,
    grid: (usize, usize, usize),
    strength: u8,
    qindex: Option<u16>,
) -> Vec<i32> {
    let (sb_cols, sb_rows, _) = grid;
    let size = source.plane_sizes()[0];
    if strength == 0 || size.width() < SSIM_BLOCK || size.height() < SSIM_BLOCK {
        return vec![0; sb_cols * sb_rows];
    }
    let depth_shift = source.bit_depth().bits() - 8;
    let sb_scores = match source.planes() {
        SourcePlanes::Eight([(luma, _), ..]) => ssim_scores(luma, size, depth_shift, grid),
        SourcePlanes::Ten([(luma, _), ..]) => ssim_scores(luma, size, depth_shift, grid),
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
    (0..sb_rows * sb_cols)
        .map(|index| {
            let (row, col) = (index / sb_cols * per_sb, index % sb_cols * per_sb);
            sb_vals.clear();
            for r in row..(row + per_sb).min(rows) {
                for c in col..(col + per_sb).min(cols) {
                    let at = (r * width + c) * SSIM_BLOCK;
                    let block = luma.get(at..).unwrap_or_default();
                    let (sum, squares) = moments8x8(block, width);
                    let variance = (64 * squares - sum * sum) >> shift;
                    sb_vals.push(variance.min(MAX_SSIM_TWICE_VAR_Q4) as u16);
                }
            }
            let len = sb_vals.len();
            if len == 0 {
                return None;
            }
            sb_vals.select_nth_unstable(len / 2);
            sb_vals[..=len / 2].sort_unstable();
            let log = |i: usize| i64::from(log2_q8(u32::from(sb_vals[i]) + 936));
            Some((log(len / 4) + 2 * log(len * 3 / 8) + log(len / 2)) / 4)
        })
        .collect()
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
        }
    }
}

#[cfg(test)]
mod tests {

    use core::num::NonZeroU32;

    use super::*;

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
            ssim_lambda_log2(&source, (2, 1, 32), strength, None)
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
        analyze(&mut lookahead, &plan, None, TplOptions::default())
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

    /// A superblock whose blocks later frames predict from gets a lower qindex
    /// and lambda than one that nothing predicts from. The moves average to
    /// zero, follow the strength and stay in bounds.
    #[test]
    fn superblocks_follow_the_importance_of_their_blocks() {
        let quant = |logs: [u16; 6], weights: [u16; 6], strength| {
            let logs: Vec<BlockLog> = logs
                .into_iter()
                .zip(weights)
                .map(|(log2, weight)| BlockLog { log2, weight })
                .collect();
            superblock_quant(&logs, (3, 2, 16), (2, 1, 32), strength)
        };
        let (logs, even) = ([768, 0, 256, 256, 0, 256], [1, 1, 2, 1, 1, 2]);
        assert_eq!(quant(logs, even, 100), [(0, 0); 2]);
        let logs = [768, 0, 0, 256, 0, 0];
        assert_eq!(quant(logs, even, 100), [(-6, -128), (6, 128)]);
        assert_eq!(quant(logs, even, 50), [(-3, -64), (3, 64)]);
        assert_eq!(quant(logs, even, 0), [(0, 0); 2]);
        let far = quant([4096, 4096, 0, 4096, 4096, 0], even, 100);
        assert_eq!(far, [(-16, -341), (16, 341)]);
        let flat = quant(logs, [1, 1, 62, 1, 1, 62], 100);
        assert_eq!(flat, [(-12, -248), (0, 8)]);
        assert_eq!(superblock_quant(&[], (0, 0, 16), (1, 1, 64), 100), [(0, 0)]);
    }

    #[test]
    fn upper_layers_keep_a_shrinking_share_of_the_decrease() {
        let offsets = [0, 1, 2, 3, 5].map(|layer| layer_qindex_offset(40, layer));
        assert_eq!(offsets, [-24, -18, -6, 6, 10]);
        assert_eq!(layer_qindex_offset(0, 0), 4);
        assert_eq!(layer_qindex_offset(0, 2), 4);
        assert_eq!(key_qindex_offset(10), -10);
        assert_eq!(key_qindex_offset(32), -44);
        assert_eq!(key_qindex_offset(40), -44);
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
            assert_eq!(offset(1), offset(3), "shift {shift}");
            assert!(
                offset(2) < leaf && offset(4) < offset(2),
                "shift {shift}: {frames:?}"
            );
            assert!(offset(0) < leaf, "shift {shift}: {frames:?}");
            assert_eq!(leaf, 2 * LAYER_QINDEX_OFFSET as i16);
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
        };
        spread(&mut received, (2, 2), (0, 0), (-1, 3), amount);
        assert_eq!(received.map(|r| r.cost), [35, 0, 21, 0]);
        assert_eq!(received.map(|r| r.noise), [69, 0, 41, 0]);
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

    /// On still content every block passes all its units on, a quarter to each
    /// of two references; without quantization noise nothing is passed on.
    #[test]
    fn still_blocks_pass_their_units_to_their_references() {
        let logs = |noise| {
            let config = Config::new(64, 64);
            let mut lookahead = Lookahead::new(&config, config.preset.params(), None);
            for i in 0..3 {
                lookahead.push(&frame(&config, i, 0, 0), i);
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
                noise,
                ..TplOptions::default()
            };
            let model = analyze(&mut lookahead, &plan, None, options);
            assert!(model[2].block_importance.is_empty());
            [0, 1].map(|i| {
                let blocks = &model[i].block_importance;
                blocks.iter().map(|block| block.log2).collect::<Vec<_>>()
            })
        };
        let log = |units| vec![log2_ratio(units >> 8); 16];
        assert_eq!(logs(100), [log(ONE * 5 / 2), log(ONE * 5 / 4)]);
        assert_eq!(logs(0), [log(ONE), log(ONE)]);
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
    fn pyramid_qindex_offset_scales_with_mini_gop_depth() {
        assert_eq!(pyramid_qindex_offset(25, 2, FrameType::Inter, 0, true), -14);
        assert_eq!(pyramid_qindex_offset(25, 2, FrameType::Inter, 2, false), 4);
        assert_eq!(pyramid_qindex_offset(25, 3, FrameType::Inter, 0, true), -22);
        assert_eq!(pyramid_qindex_offset(25, 3, FrameType::Inter, 3, false), 5);
        assert_eq!(pyramid_qindex_offset(40, 4, FrameType::Inter, 0, true), -32);
        assert_eq!(pyramid_qindex_offset(40, 4, FrameType::Inter, 3, true), 1);
        assert_eq!(pyramid_qindex_offset(40, 4, FrameType::Inter, 4, false), 6);
        assert_eq!(pyramid_qindex_offset(40, 4, FrameType::Key, 0, true), -44);
        assert_eq!(pyramid_qindex_offset(0, 3, FrameType::Inter, 0, true), 4);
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
            pyramid_qp: true,
            base_q8: None,
            noise: quantization_noise(128, BitDepth::Eight),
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
        assert_eq!(leaf_1.qindex_offset, 6);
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
        let moves = ssim_lambda_log2(&source, (2, 1, 128), 45, None);
        assert_eq!(moves, vec![0, 0]);
    }

    #[test]
    fn key_qindex_offset_for_base_caps_low_qindex() {
        assert_eq!(key_qindex_offset_for_base(40, None), -44);
        assert_eq!(key_qindex_offset_for_base(40, Some(80)), -28);
        assert_eq!(key_qindex_offset_for_base(40, Some(112)), -39);
        assert_eq!(key_qindex_offset_for_base(40, Some(160)), -44);
        assert_eq!(key_qindex_offset_for_base(12, Some(80)), -12);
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
            ssim_lambda_log2(&luma_frame(depth, (w, h), plane), (2, 1, 32), 40, Some(q))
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
