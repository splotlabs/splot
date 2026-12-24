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

use std::collections::BTreeMap;

use crate::encoder_syntax::dct_recon_params;
use splot_recon::{BitDepth, PlaneId, PlaneSize, ReconSample};

use crate::frame::{SourceFrame, SourcePlanes};
use crate::gop::GopFrame;
use crate::kernels::moments8x8;
use crate::lookahead::{BLOCK, Lookahead};
use crate::rate_control::FrameType;
use crate::rd::log2_q8;

/// The largest qindex decrease the model gives a frame.
pub(crate) const MAX_TPL_QINDEX_DECREASE: i32 = 32;
const MAX_PYRAMID_TPL_DECREASE: i32 = 24;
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
/// The share of the uniform quantization noise [`recon_noise`] adds to an
/// inter cost, in percent.
const RECON_NOISE_PERCENT: u64 = 50;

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
    /// The intra cost, at least [`MIN_BLOCK_COMPLEXITY`], and the received
    /// amount of each block in raster order; empty for a frame outside the
    /// [`BlockModel`].
    pub(crate) block_costs: Vec<(u32, u64)>,
}

/// The block-level pass of the model: propagates across the full window with
/// inter costs raised by `noise` for a coded reference, storing block costs for
/// the first `frames` frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockModel {
    pub(crate) frames: usize,
    pub(crate) noise: u32,
}

/// The block importances the encoder hands its frame coder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BlockImportance {
    /// Blocks per row and per column, and the luma side of a block.
    pub(crate) grid: (usize, usize, usize),
    /// The `tpl_delta_q` strength in percent.
    pub(crate) strength: u8,
    /// Whether the superblock moves average to zero: the rate controller
    /// adds no [`TplFrame::qindex_offset`] to the frame qindex.
    pub(crate) centred: bool,
    /// [`TplFrame::block_costs`] by display index.
    pub(crate) frames: BTreeMap<u64, Vec<(u32, u64)>>,
}

/// The lookahead SATD a block of `block_luma` luma samples gains from the
/// quantization noise of a reference coded at `qindex`: uniform noise of the
/// § 7.14.2 luma AC step `q` has deviation `q / sqrt(12)`, averaging down to
/// the lookahead scale divides it by `block_luma / 8`, and an 8x8 Hadamard
/// SATD of white noise is about 410 deviations. Scaled by
/// [`RECON_NOISE_PERCENT`].
pub(crate) fn recon_noise(qindex: u16, bit_depth: BitDepth, block_luma: usize) -> u32 {
    let Ok((params, _)) = dct_recon_params(u32::from(qindex), PlaneId::Y, 3, 3, bit_depth) else {
        return 0;
    };
    let step_q6 = u64::from(params.ac_quant) >> (bit_depth.bits() - 8);
    let noise = step_q6 * 410 * 8 * RECON_NOISE_PERCENT / (64 * 346 * block_luma as u64);
    u32::try_from(noise).unwrap_or(u32::MAX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct TplOptions {
    pub(crate) dpb_multi_ref: bool,
    pub(crate) pyramid_qp: bool,
    pub(crate) base_q8: Option<u8>,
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

#[cfg(test)]
pub(crate) fn analyze(
    lookahead: &mut Lookahead,
    plan: &[GopFrame],
    coded_before: Option<u64>,
    blocks_model: Option<BlockModel>,
) -> Vec<TplFrame> {
    analyze_with(
        lookahead,
        plan,
        coded_before,
        blocks_model,
        TplOptions::default(),
    )
}

/// Runs the model over `plan`, the coded frames of the window in coding
/// order; `coded_before` is the last frame coded before the window. Returns
/// one entry per frame of `plan`, in the same order, with block importances
/// for the frames of `blocks_model`.
pub(crate) fn analyze_with(
    lookahead: &mut Lookahead,
    plan: &[GopFrame],
    coded_before: Option<u64>,
    blocks_model: Option<BlockModel>,
    options: TplOptions,
) -> Vec<TplFrame> {
    let mut coded: Vec<u64> = coded_before.into_iter().collect();
    let mut dpb = DpbRefs::new(coded_before);
    let mut references = Vec::with_capacity(plan.len());
    let mut pairs = Vec::with_capacity(plan.len() * 2);
    for frame in plan {
        let display = frame.display_index;
        let refs: [Option<u64>; 4] = if options.dpb_multi_ref {
            dpb.next_refs(frame)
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
    let (frames, noise) = blocks_model.map_or((0, 0), |m| (m.frames, m.noise));
    if frames > 0 && noise != 0 {
        propagate(lookahead, plan, &references, options, frames, [0, noise])
    } else {
        propagate(lookahead, plan, &references, options, frames, [0])
    }
}

/// Channel zero models the frame. Only a distinct block noise floor
/// needs a second channel, which shares the choices and overlap geometry.
/// An external reference still shares tied costs even though it has no
/// receiving grid in this window.
fn propagate<const N: usize>(
    lookahead: &Lookahead,
    plan: &[GopFrame],
    references: &[[Option<u64>; 4]],
    options: TplOptions,
    frames: usize,
    noise: [u32; N],
) -> Vec<TplFrame> {
    let (cols, rows) = lookahead.grid();
    let blocks = cols * rows;
    let (covered, satd) = lookahead.full_units;
    let floor = covered * u64::from(MIN_BLOCK_COMPLEXITY);
    let mut received = vec![vec![[0u64; N]; blocks]; plan.len()];
    let mut complexity = vec![0u64; plan.len()];
    let mut empty = Vec::new();
    for (slot, frame) in plan.iter().enumerate().rev() {
        let display = frame.display_index;
        let Some(intra) = lookahead.intra(display) else {
            empty.resize(blocks, 0);
            complexity[slot] = blocks as u64 * floor;
            continue;
        };
        let motion = references[slot].map(|r| {
            let d = r?;
            let mv = lookahead.motion_blocks_only(display, d)?;
            let target = plan.iter().position(|f| f.display_index == d);
            Some((target, mv))
        });
        for (index, &cost) in intra.iter().enumerate() {
            let mut best = cost;
            let mut sources = [None; 2];
            for (target, motion) in motion.iter().flatten() {
                let Some(block) = motion.get(index) else {
                    continue;
                };
                let source = Some((*target, block.mv));
                if block.cost < best {
                    best = block.cost;
                    sources = [source, None];
                } else if block.cost == best && sources[0].is_some() {
                    sources[1] = source;
                }
            }
            let complexity_cost = if frame.frame_type == FrameType::Key {
                cost
            } else {
                best
            };
            complexity[slot] += (u64::from(complexity_cost) * satd).max(floor);
            if sources[0].is_none() {
                continue;
            }
            let split = u32::from(sources[1].is_some());
            let amount = std::array::from_fn(|i| {
                block_share(cost, best, received[slot][index][i], noise[i]) >> split
            });
            if amount == [0; N] {
                continue;
            }
            let origin = ((index % cols) as i32, (index / cols) as i32);
            for (target, mv) in sources.into_iter().flatten() {
                if let Some(index) = target {
                    spread(&mut received[index], (cols, rows), origin, mv, amount);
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
            let costs = lookahead.intra(frame.display_index).unwrap_or(&empty);
            let intra: u64 = costs.iter().map(|&c| u64::from(c)).sum();
            let gained: u64 = received[node_idx].iter().map(|r| r[0]).sum();
            let importance_q8 = (((intra + gained) << 8) / intra.max(1)).max(1 << 8);
            let octaves_q8 =
                u64::from(log2_q8(u32::try_from(importance_q8).unwrap_or(u32::MAX))) - (8 << 8);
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
                block_costs: if node_idx < frames {
                    costs
                        .iter()
                        .zip(&received[node_idx])
                        .map(|(&c, r)| {
                            (
                                c.max(MIN_BLOCK_COMPLEXITY),
                                if frame.layer == 0 { r[N - 1] } else { 0 },
                            )
                        })
                        .collect()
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
        _ => MAX_PYRAMID_TPL_DECREASE,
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

/// The propagated share wraps before the division.
fn block_share(intra: u32, best: u32, received: u64, noise: u32) -> u64 {
    let intra = u64::from(intra);
    let kept = intra.saturating_sub(u64::from(best) + u64::from(noise));
    intra.wrapping_add(received).wrapping_mul(kept) / intra.max(1)
}

/// `log2((intra + received) / intra)` in Q8.
fn log2_importance(intra: u64, received: u64) -> i64 {
    let ratio = (intra + received).saturating_mul(256) / intra.max(1);
    i64::from(log2_q8(u32::try_from(ratio).unwrap_or(u32::MAX)))
}

/// The `(qindex offset, lambda log2 Q8)` of each superblock of a
/// `(sb_cols, sb_rows)` grid of `sb_luma` samples. `costs` holds the
/// `(intra, received)` of each block of the `(cols, rows)` grid of
/// `block_luma` blocks. A superblock's `log2_beta` is the mean over its
/// blocks of the `log2` of their importance `(intra + received) / intra`,
/// centred around the superblock mean so moves keep the frame lambda on
/// average, scaled by `strength` percent and clamped to `[-2, 2]` qindex.
pub(crate) fn superblock_quant(
    costs: &[(u32, u64)],
    (cols, rows, block_luma): (usize, usize, usize),
    (sb_cols, sb_rows, sb_luma): (usize, usize, usize),
    (strength, centred): (u8, bool),
) -> Vec<(i16, i16)> {
    const MAX_MOVE_Q8: i64 = 43;
    let per_sb = (sb_luma / block_luma).max(1);
    let logs: Vec<Option<i64>> = (0..sb_rows * sb_cols)
        .map(|index| {
            let (row, col) = (index / sb_cols * per_sb, index % sb_cols * per_sb);
            let (sum, count) = (row..(row + per_sb).min(rows))
                .flat_map(|r| (col..(col + per_sb).min(cols)).map(move |c| r * cols + c))
                .filter_map(|i| costs.get(i))
                .fold((0, 0), |(sum, count), &(intra, received)| {
                    (sum + log2_importance(u64::from(intra), received), count + 1)
                });
            (count > 0).then(|| sum / count)
        })
        .collect();
    let (sum, count) = logs
        .iter()
        .flatten()
        .fold((0, 0), |(sum, count), &log| (sum + log, count + 1));
    let frame = if count == 0 { 0 } else { sum / count };
    let _ = centred;
    let raw: Vec<i64> = logs
        .iter()
        .map(|log| log.map_or(0, |log| -(log - frame) * i64::from(strength) / 100))
        .collect();
    let max_abs = raw.iter().map(|&v| v.abs()).max().unwrap_or(0);
    raw.into_iter()
        .map(|move_q8| {
            let scaled = if max_abs > MAX_MOVE_Q8 {
                move_q8 * MAX_MOVE_Q8 / max_abs
            } else {
                move_q8
            };
            let (q, l) = quant_of(scaled as i32);
            (q.clamp(-2, 2), l.clamp(-43, 43))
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
fn spread<const N: usize>(
    target: &mut [[u64; N]],
    (cols, rows): (usize, usize),
    (col, row): (i32, i32),
    mv: (i32, i32),
    amount: [u64; N],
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
            for (dst, v) in target[r as usize * cols + c as usize]
                .iter_mut()
                .zip(amount)
            {
                *dst += v * area / (side * side);
            }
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
        analyze(&mut lookahead, &plan, None, None)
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
                let model = analyze(&mut lookahead, &plan, None, None);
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

    /// Centred superblock moves keep the frame lambda on average regardless of
    /// `centred`: important blocks among unreferenced ones redistribute around
    /// the superblock mean without raising the mean qindex.
    #[test]
    fn superblock_moves_average_to_zero() {
        let costs: Vec<(u32, u64)> = (0..16)
            .map(|i| (1000, if i % 5 == 0 { 9000 } else { 0 }))
            .collect();
        for centred in [true, false] {
            let quant = superblock_quant(&costs, (4, 4, 16), (2, 2, 32), (100, centred));
            let lambda: i32 = quant.iter().map(|&(_, l)| i32::from(l)).sum();
            let qindex: i32 = quant.iter().map(|&(q, _)| i32::from(q)).sum();
            assert!(lambda.abs() <= 8 && qindex.abs() <= 4, "{quant:?}");
        }
    }

    /// A superblock whose blocks later frames predict from gets a lower
    /// qindex and lambda, one that nothing predicts from higher, scaled and
    /// bounded symmetrically.
    #[test]
    fn superblocks_follow_the_importance_of_their_blocks() {
        let costs = [
            (1000, 7000),
            (1000, 0),
            (1000, 0),
            (1000, 1000),
            (128, 0),
            (1000, 0),
        ];
        let grid = (3, 2, 16);
        let quant = superblock_quant(&costs, grid, (2, 1, 32), (100, false));
        let (left, right) = (quant[0], quant[1]);
        assert!(
            left.0 < right.0 && left.1 < right.1 && right.0 > 0,
            "{quant:?}"
        );
        let half = superblock_quant(&costs, grid, (2, 1, 32), (50, false));
        assert!(half[0].1.abs() <= quant[0].1.abs(), "{half:?} vs {quant:?}");
        let strong = superblock_quant(
            &[(128, 1 << 20), (128, 0)],
            (2, 1, 16),
            (2, 1, 16),
            (200, false),
        );
        assert_eq!(strong, [(-2, -43), (2, 43)]);
        assert_eq!(
            superblock_quant(&costs, grid, (2, 1, 32), (0, false)),
            [(0, 0); 2]
        );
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
    fn recon_noise_grows_with_qindex_and_shrinks_with_the_block() {
        let noise = |qindex, bit_depth, block| recon_noise(qindex, bit_depth, block);
        assert!(noise(60, BitDepth::Eight, 16) < noise(200, BitDepth::Eight, 16));
        assert!(noise(200, BitDepth::Eight, 32) < noise(200, BitDepth::Eight, 16));
        let ten = noise(248, BitDepth::Ten, 16);
        assert!(
            ten.abs_diff(noise(200, BitDepth::Eight, 16)) * 20 < ten,
            "{ten}"
        );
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
    fn block_share_scales_cost_and_wraps() {
        assert_eq!(block_share(100, 40, 300, 10), (100 + 300) * 50 / 100);
        assert_eq!(block_share(100, 100, 9, 10), 0);
        assert_eq!(block_share(0, 0, 5, 10), 0);
        let max = u64::from(u32::MAX);
        let wrapped = max.wrapping_add(u64::MAX).wrapping_mul(max - 10);
        assert_eq!(block_share(u32::MAX, 0, u64::MAX, 10), wrapped / max);
        let mut received = [[0; 2]; 4];
        spread(&mut received, (2, 2), (0, 0), (-1, 3), [64, 127]);
        assert_eq!(received, [[35, 69], [0, 0], [21, 41], [0, 0]]);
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
        assert_eq!(pyramid_qindex_offset(40, 4, FrameType::Inter, 0, true), -24);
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
        let mut run = |noise| {
            let model = BlockModel {
                frames: plan.len(),
                noise,
            };
            let options = TplOptions {
                dpb_multi_ref: true,
                pyramid_qp: true,
                base_q8: None,
            };
            analyze_with(&mut lookahead, &plan, None, Some(model), options)
        };
        let res = run(0);
        let mut no_transfer = res.clone();
        for frame in &mut no_transfer {
            for (_, received) in &mut frame.block_costs {
                *received = 0;
            }
        }
        assert_ne!(res, no_transfer);
        assert_eq!(run(u32::MAX), no_transfer);
        assert_eq!(res.len(), plan.len());
        assert!(res.iter().all(|f| !f.block_costs.is_empty()));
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
    fn superblock_quant_clamps_extreme_importance_swings() {
        let costs = [(10, 6400_u64), (10, 6400), (10, 0), (10, 0)];
        let moves = superblock_quant(&costs, (2, 2, 16), (2, 2, 16), (50, false));
        assert_eq!(moves[0], (-2, -43));
        assert_eq!(moves[2], (2, 42));

        let asym = [(1000, 3000_u64), (1000, 0), (1000, 0), (1000, 0)];
        let asym_moves = superblock_quant(&asym, (2, 2, 16), (2, 2, 16), (100, false));
        let q_sum: i32 = asym_moves.iter().map(|&(q, _)| i32::from(q)).sum();
        let l_sum: i32 = asym_moves.iter().map(|&(_, l)| i32::from(l)).sum();
        assert!(
            asym_moves.iter().all(|&(q, _)| q.abs() <= 2),
            "{asym_moves:?}"
        );
        assert!(q_sum.abs() <= 2 && l_sum.abs() <= 4, "{asym_moves:?}");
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
    fn block_model_propagates_full_window_and_stores_first_frames() {
        let config = Config::new(64, 64);
        let mut lookahead_full = Lookahead::new(&config, config.preset.params(), None);
        let mut lookahead_head = Lookahead::new(&config, config.preset.params(), None);
        let frames: Vec<_> = (0..5).map(|i| frame(&config, i, 0, 0)).collect();
        for (i, f) in (0..).zip(&frames) {
            lookahead_full.push(f, i);
            lookahead_head.push(f, i);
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
        let full = analyze_with(
            &mut lookahead_full,
            &plan,
            None,
            Some(BlockModel {
                frames: plan.len(),
                noise: 0,
            }),
            TplOptions::default(),
        );
        let head = analyze_with(
            &mut lookahead_head,
            &plan,
            None,
            Some(BlockModel {
                frames: 2,
                noise: 0,
            }),
            TplOptions::default(),
        );
        assert_eq!(head[0].block_costs, full[0].block_costs);
        assert_eq!(head[1].block_costs, full[1].block_costs);
        assert!(
            head[0]
                .block_costs
                .iter()
                .any(|&(_, received)| received > 0)
        );
        assert!(head[2..].iter().all(|f| f.block_costs.is_empty()));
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
