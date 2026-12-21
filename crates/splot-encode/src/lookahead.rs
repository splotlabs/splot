// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Lookahead analysis of source frames before they are coded.
//!
//! Each frame's luma becomes an [`hme::Pyramid`]; the analysis works on its
//! half level (quarter level above 1080p area) in 8x8 blocks. A block's intra
//! cost is the SATD of the best of a DC, a vertical and a horizontal
//! prediction from the samples above and left of it. Its inter cost against
//! another frame comes from the open-loop motion estimation of the pair: the
//! full-resolution vectors of the block's luma area, of its four quadrants
//! and the left block's choice, scaled down to the analysis level, seed a
//! SAD search one sample around each, and the SATD of the best position is
//! the cost. Costs are integers, so the analysis is deterministic.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use splot_parallel::WorkerPool;

use crate::config::Config;
use crate::frame::SourceFrame;
use crate::hme::{self, FrameMotion, Plane, Pyramid};
use crate::kernels::motion::Motion;
use crate::kernels::{BlockDims, kernels};
use crate::preset::PresetParams;

/// The open-loop motion of `(frame, reference)` pairs of display indices.
pub(crate) type OpenLoopMotion = BTreeMap<(u64, u64), Arc<FrameMotion>>;

/// The source frames the encoder still holds, by display index.
pub(crate) type Sources<'a> = &'a dyn Fn(u64) -> Option<&'a SourceFrame>;

/// Side of an analysis block, in downscaled samples.
pub(crate) const BLOCK: usize = 8;
/// A frame is a scene cut when its blocks' best costs against the previous
/// frame sum to at least this percentage of their intra costs (its ratio) ...
const SCENE_CUT_PERCENT: u64 = 70;
/// ... and its ratio is at least this many points above the previous frame's,
/// so that noise, which predicts badly in every frame, makes no cuts.
const SCENE_CUT_JUMP_PERCENT: u64 = 20;
/// Mean intra SATD per block below which a frame is too flat to be a cut.
const MIN_CUT_INTRA_PER_BLOCK: u64 = 256;
/// Downscaling by 4 starts above this many luma samples.
const QUARTER_SCALE_ABOVE: u64 = 1920 * 1088;
/// Minimum luma sample count for quarter-scale lookahead under `fast_md >= 2`.
const FAST_QUARTER_SCALE_FROM: u64 = 352 * 288;

/// The best inter prediction of one block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockMotion {
    /// SATD of the prediction.
    pub(crate) cost: u32,
    /// Full-sample vector `(x, y)` in downscaled samples.
    pub(crate) mv: (i32, i32),
}

/// One analysed frame.
struct Analysis {
    display_index: u64,
    full: Option<Plane>,
    pyramid: Pyramid,
    intra: Vec<u32>,
}

/// Analysed frames and the open-loop motion of frame pairs, by display index.
pub(crate) struct Lookahead {
    shift: u32,
    cols: usize,
    rows: usize,
    ranges: hme::Ranges,
    pool: Option<WorkerPool>,
    fast_analysis: bool,
    fast_hme: bool,
    screen_detect: bool,
    is_screen: bool,
    has_prev_ratio: bool,
    frames: VecDeque<Analysis>,
    motion: BTreeMap<(u64, u64), Vec<BlockMotion>>,
    /// The open-loop motion of each searched pair whose current frame is not
    /// coded yet, kept for the frame coder when it reads it.
    fields: Option<OpenLoopMotion>,
    /// The scene-cut ratio of the last frame pushed, in percent.
    last_ratio: u64,
    /// Stops the motion searches of a cancelled encoder.
    pub(crate) cancel: crate::cancel::CancelToken,
}

impl Lookahead {
    /// An empty lookahead for frames of `config`, searching with the ranges
    /// of `preset` on `pool` when there is one.
    pub(crate) fn new(config: &Config, preset: &PresetParams, pool: Option<WorkerPool>) -> Self {
        let fast_analysis = preset.fast_md.values().iter().any(|&v| v >= 2);
        let area = u64::from(config.width) * u64::from(config.height);
        let fast_hme = fast_analysis
            && ((preset.mini_gop_size <= 1 && preset.lookahead_frames <= 1)
                || (config.width >= 640 && config.height >= 480));
        let shift =
            if area > QUARTER_SCALE_ABOVE || (fast_analysis && area >= FAST_QUARTER_SCALE_FROM) {
                2
            } else {
                1
            };
        let side = |luma: u32| (luma as usize).div_ceil(BLOCK << shift);
        let ranges = if fast_analysis {
            let mut fast_preset = *preset;
            fast_preset.hme_range = fast_preset.hme_range.min(1);
            fast_preset.me_range = fast_preset.me_range.min(1);
            hme::Ranges::new(&fast_preset)
        } else {
            hme::Ranges::new(preset)
        };
        Self {
            shift,
            cols: side(config.width),
            rows: side(config.height),
            ranges,
            pool,
            fast_analysis,
            fast_hme,
            screen_detect: preset.screen_detect,
            is_screen: false,
            has_prev_ratio: false,
            frames: VecDeque::new(),
            motion: BTreeMap::new(),
            fields: (preset.me_seeds > 0
                || preset.compound_skip_sad > 0
                || preset.hme_ref_prune > 0
                || preset
                    .hme_depth_floor
                    .values()
                    .iter()
                    .zip(preset.pd_window.values())
                    .any(|(&floor, &window)| floor > 0 && window != u8::MAX))
            .then(OpenLoopMotion::new),
            last_ratio: 0,
            cancel: crate::cancel::CancelToken::default(),
        }
    }

    /// Blocks per row and per column.
    pub(crate) fn grid(&self) -> (usize, usize) {
        (self.cols, self.rows)
    }

    /// The side of a block in full-resolution luma samples.
    pub(crate) const fn block_luma(&self) -> usize {
        BLOCK << self.shift
    }

    /// Analyses `frame`, the frame after the last one pushed. Returns whether
    /// it is a scene cut against that frame.
    pub(crate) fn push(&mut self, frame: &SourceFrame, display_index: u64) -> bool {
        if self.screen_detect && display_index == 0 {
            self.is_screen = crate::screen::is_screen_content(frame);
        }
        let (full, pyramid) = if self.fast_hme || (self.is_screen && self.fast_analysis) {
            (None, Pyramid::from_source(frame))
        } else {
            let full = hme::full_level(frame);
            let pyramid = Pyramid::new(&full);
            (Some(full), pyramid)
        };
        let intra = self.intra_costs(pyramid.level(self.shift as usize));
        self.frames.push_back(Analysis {
            display_index,
            full,
            pyramid,
            intra,
        });
        let Some(previous) = display_index.checked_sub(1) else {
            return false;
        };
        let ratio = if self.fast_analysis && display_index > 1 {
            let Some(ratio) = self.fast_scene_cut_ratio(display_index, previous) else {
                return false;
            };
            ratio
        } else {
            let Some(searched) = self.search_pair((display_index, previous)) else {
                return false;
            };
            self.keep((display_index, previous), searched);
            let (Some(intra), Some(motion)) = (
                self.intra(display_index),
                self.motion.get(&(display_index, previous)),
            ) else {
                return false;
            };
            let intra_sum: u64 = intra.iter().map(|&cost| u64::from(cost)).sum();
            let best_sum: u64 = intra
                .iter()
                .zip(motion)
                .map(|(&intra, inter)| u64::from(intra.min(inter.cost)))
                .sum();
            best_sum * 100 / intra_sum.max(1)
        };
        let intra_sum: u64 = self
            .intra(display_index)
            .map_or(0, |intra| intra.iter().map(|&c| u64::from(c)).sum());
        let cut = intra_sum >= MIN_CUT_INTRA_PER_BLOCK * (self.cols * self.rows) as u64
            && ratio >= SCENE_CUT_PERCENT
            && if self.fast_analysis && !self.has_prev_ratio {
                !self.is_screen && ratio >= 92
            } else {
                ratio >= self.last_ratio + SCENE_CUT_JUMP_PERCENT
            };
        self.last_ratio = ratio;
        self.has_prev_ratio = true;
        cut
    }

    /// Coarse scene-cut ratio at the analysis pyramid level without running full HME.
    fn fast_scene_cut_ratio(&self, current: u64, previous: u64) -> Option<u64> {
        let (now, then) = (self.frame(current)?, self.frame(previous)?);
        let level = self.shift as usize;
        let (cur_p, ref_p) = (now.pyramid.level(level), then.pyramid.level(level));
        let intra = &now.intra;
        if intra.is_empty() {
            return None;
        }
        let radius = 4i32;
        let mut intra_sum = 0u64;
        let mut best_sum = 0u64;
        let kernels = kernels();
        for row in 0..self.rows {
            for col in 0..self.cols {
                let intra_cost = u64::from(intra[row * self.cols + col]);
                intra_sum += intra_cost;
                let (x, y) = ((col * BLOCK) as i32, (row * BLOCK) as i32);
                let mut best_sad = u32::MAX;
                if let Some(src) = cur_p.block(x, y, BLOCK, BLOCK) {
                    let mut sads = [[0u32; 4]];
                    for dy in [-radius, -2, 0, 2, radius] {
                        for gx in [-radius, 0, radius] {
                            let gx = if gx == radius { 1 } else { gx };
                            if let Some(cand) = ref_p.block(x + gx, y + dy, BLOCK + 3, BLOCK) {
                                kernels.sad8x8_x4(
                                    (src, cur_p.stride),
                                    (cand, ref_p.stride),
                                    1,
                                    &mut sads,
                                );
                                best_sad = best_sad.min(
                                    sads[0][0].min(sads[0][1]).min(sads[0][2]).min(sads[0][3]),
                                );
                            }
                        }
                    }
                }
                let scaled_sad = u64::from(best_sad).saturating_add(u64::from(best_sad) >> 2);
                best_sum += intra_cost.min(scaled_sad);
            }
        }
        Some(best_sum * 100 / intra_sum.max(1))
    }

    /// Drops the frames before the last planned frame, which `next` follows,
    /// and the open-loop motion of the frames before `first`, the first frame
    /// that is not coded.
    pub(crate) fn retain_from(&mut self, next: u64, first: u64) {
        let display_index = next.saturating_sub(1);
        while self
            .frames
            .front()
            .is_some_and(|frame| frame.display_index < display_index)
        {
            self.frames.pop_front();
        }
        self.motion
            .retain(|&(current, reference), _| current.min(reference) >= display_index);
        if let Some(fields) = &mut self.fields {
            fields.retain(|&(current, _), _| current >= first);
        }
    }

    /// The intra cost of each block of frame `display_index`, row by row.
    pub(crate) fn intra(&self, display_index: u64) -> Option<&[u32]> {
        self.frame(display_index)
            .map(|frame| frame.intra.as_slice())
    }

    /// The best inter prediction of each block of frame `current` from frame
    /// `reference`; `None` when either frame is not held. The open-loop
    /// motion of the pair is searched once using the cached full-resolution
    /// levels held by the lookahead window and its blocks kept.
    pub(crate) fn motion(&mut self, current: u64, reference: u64) -> Option<&[BlockMotion]> {
        if !self.motion.contains_key(&(current, reference)) {
            let searched = self.search_pair((current, reference))?;
            self.keep((current, reference), searched);
        }
        self.motion.get(&(current, reference)).map(Vec::as_slice)
    }

    /// Searches all uncached `(current, reference)` pairs in `pairs` and keeps
    /// their motion and analysis blocks. Independent pairs run on the worker
    /// pool when available and are committed in input order, so output does not
    /// depend on the thread count.
    pub(crate) fn prefetch_pairs(&mut self, pairs: &[(u64, u64)]) {
        self.prefetch_pairs_with(pairs, Self::search_pair);
    }

    /// Implementation of [`Self::prefetch_pairs`] parameterized by the pair
    /// search function.
    fn prefetch_pairs_with<F>(&mut self, pairs: &[(u64, u64)], search: F)
    where
        F: Fn(&Self, (u64, u64)) -> Option<(FrameMotion, Vec<BlockMotion>)> + Send + Sync,
    {
        if self.cancel.is_cancelled() {
            return;
        }
        let mut seen = BTreeSet::new();
        let pending: Vec<(u64, u64)> = pairs
            .iter()
            .copied()
            .filter(|&pair| {
                !self.motion.contains_key(&pair)
                    && self.frame(pair.0).is_some()
                    && self.frame(pair.1).is_some()
                    && seen.insert(pair)
            })
            .collect();
        if pending.is_empty() {
            return;
        }
        let searched = map_pairs(self.pool.as_ref(), pending, |pair| {
            (pair, search(self, pair))
        });
        for (pair, result) in searched {
            if let Some(found) = result {
                self.keep(pair, found);
            }
        }
    }

    /// Like [`Self::motion`], reading cached blocks when present and searching
    /// without mutating `self.motion` or `self.fields` otherwise.
    #[cold]
    #[inline(never)]
    pub(crate) fn motion_blocks_only(
        &self,
        current: u64,
        reference: u64,
    ) -> Option<Cow<'_, [BlockMotion]>> {
        if let Some(cached) = self.motion.get(&(current, reference)) {
            return Some(Cow::Borrowed(cached.as_slice()));
        }
        let (_, blocks) = self.search_pair((current, reference))?;
        Some(Cow::Owned(blocks))
    }

    /// Searches `pair` using the cached full-resolution levels held by the
    /// lookahead window.
    fn search_pair(&self, pair: (u64, u64)) -> Option<(FrameMotion, Vec<BlockMotion>)> {
        let (now, then) = (self.frame(pair.0)?, self.frame(pair.1)?);
        let full_now = now.full.as_ref().unwrap_or_else(|| now.pyramid.level(1));
        let full_then = then.full.as_ref().unwrap_or_else(|| then.pyramid.level(1));
        self.searched(pair, (full_now, full_then))
    }

    /// The open-loop motion of `current` against `reference`, whose full
    /// levels are `fulls`, and its analysis blocks.
    fn searched(
        &self,
        (current, reference): (u64, u64),
        fulls: (&Plane, &Plane),
    ) -> Option<(FrameMotion, Vec<BlockMotion>)> {
        let motion = self.full_motion((current, reference), fulls)?;
        let (now, then) = (self.frame(current)?, self.frame(reference)?);
        let level = self.shift as usize;
        let planes = (now.pyramid.level(level), then.pyramid.level(level));
        let blocks = self.block_motion(planes, &motion);
        Some((motion, blocks))
    }

    /// The open-loop motion of `current` against `reference`, whose full
    /// levels are `fulls`, searched without keeping it; `None` when either
    /// frame is not held or the encoder is cancelled.
    pub(crate) fn full_motion(
        &self,
        (current, reference): (u64, u64),
        fulls: (&Plane, &Plane),
    ) -> Option<FrameMotion> {
        if self.cancel.is_cancelled() {
            return None;
        }
        let (now, then) = (self.frame(current)?, self.frame(reference)?);
        let levels = ((fulls.0, &now.pyramid), (fulls.1, &then.pyramid));
        let distance = current.abs_diff(reference);
        let search = if self.fast_hme || (self.is_screen && self.fast_analysis) {
            hme::search_fast
        } else {
            hme::search
        };
        Some(search(
            levels.0,
            levels.1,
            distance,
            self.ranges,
            self.pool.as_ref(),
        ))
    }

    /// The kept open-loop motion of `pair`, when the preset keeps it and the
    /// pair was searched.
    pub(crate) fn kept_motion(&self, pair: (u64, u64)) -> Option<Arc<FrameMotion>> {
        self.fields.as_ref()?.get(&pair).cloned()
    }

    /// Stores the search of `pair`.
    fn keep(&mut self, pair: (u64, u64), (motion, blocks): (FrameMotion, Vec<BlockMotion>)) {
        if !(self.is_screen && self.fast_analysis)
            && let Some(fields) = &mut self.fields
        {
            fields.insert(pair, Arc::new(motion));
        }
        self.motion.insert(pair, blocks);
    }

    /// The open-loop motion of the searched pairs whose current frame is not
    /// coded yet; `None` when the preset reads none.
    pub(crate) fn fields(&self) -> Option<OpenLoopMotion> {
        self.fields.clone()
    }

    /// Frame `display_index`; the held frames have consecutive indices.
    fn frame(&self, display_index: u64) -> Option<&Analysis> {
        let first = self.frames.front()?.display_index;
        let index = usize::try_from(display_index.checked_sub(first)?).ok()?;
        self.frames
            .get(index)
            .filter(|frame| frame.display_index == display_index)
    }

    fn intra_costs(&self, plane: &Plane) -> Vec<u32> {
        self.map_rows(|row| {
            let mut costs = Vec::with_capacity(self.cols);
            let mut prediction = [0u16; BLOCK * BLOCK];
            for col in 0..self.cols {
                let (x, y) = ((col * BLOCK) as i32, (row * BLOCK) as i32);
                let Some(source) = plane.block8(x, y) else {
                    costs.push(0);
                    continue;
                };
                let above: [u16; BLOCK] = if let Some(row) = plane.block(x, y - 1, BLOCK, 1) {
                    core::array::from_fn(|i| u16::from(row[i]))
                } else {
                    core::array::from_fn(|i| u16::from(plane.sample(x + i as i32, y - 1)))
                };
                let left: [u16; BLOCK] =
                    core::array::from_fn(|i| u16::from(plane.sample(x - 1, y + i as i32)));
                let dc = (above
                    .iter()
                    .chain(&left)
                    .map(|&s| u32::from(s))
                    .sum::<u32>()
                    + BLOCK as u32)
                    / (2 * BLOCK as u32);
                let best = if self.fast_analysis {
                    let dc = dc as u16;
                    let (mut sad_dc, mut sad_v, mut sad_h) = (0u64, 0u64, 0u64);
                    for y in 0..BLOCK {
                        let l = left[y];
                        let row_off = y * BLOCK;
                        for x in 0..BLOCK {
                            let s = source[row_off + x];
                            sad_dc += u64::from(s.abs_diff(dc));
                            sad_v += u64::from(s.abs_diff(above[x]));
                            sad_h += u64::from(s.abs_diff(l));
                        }
                    }
                    sad_dc.min(sad_v).min(sad_h)
                } else {
                    let mut best = u64::MAX;
                    for mode in 0..3 {
                        match mode {
                            0 => prediction.fill(dc as u16),
                            1 => {
                                for dst in prediction.chunks_exact_mut(BLOCK) {
                                    dst.copy_from_slice(&above);
                                }
                            }
                            _ => {
                                for (dst, &s) in prediction.chunks_exact_mut(BLOCK).zip(&left) {
                                    dst.fill(s);
                                }
                            }
                        }
                        let cost =
                            kernels().satd(&source, BLOCK, &prediction, BLOCK, BlockDims::SQUARE_8);
                        if cost < best {
                            best = cost;
                        }
                    }
                    best
                };
                let final_cost = if self.fast_analysis {
                    best.saturating_add(best >> 2)
                } else {
                    best
                };
                costs.push(u32::try_from(final_cost).unwrap_or(u32::MAX));
            }
            costs
        })
    }

    /// The analysis blocks of every `row`, in raster order.
    fn map_rows<T: Clone + Send>(&self, row: impl Fn(usize) -> Vec<T> + Send + Sync) -> Vec<T> {
        map_pairs(self.pool.as_ref(), (0..self.rows).collect(), row).concat()
    }

    /// Each analysis block's prediction from the open-loop `motion`: the
    /// SATD at the lowest SAD within one sample of the vectors of its luma
    /// area, of its quadrants and of the left block, the first on a tie.
    fn block_motion(&self, planes: (&Plane, &Plane), motion: &FrameMotion) -> Vec<BlockMotion> {
        let size = self.shift as usize;
        let ((stride, blocks), (sub_stride, sub_blocks)) =
            (motion.blocks(size), motion.blocks(size - 1));
        let scaled = |found: &Motion| found.mv.map(|v| i32::from(v) >> self.shift);
        self.map_rows(|row| {
            let mut out: Vec<BlockMotion> = Vec::with_capacity(self.cols);
            for col in 0..self.cols {
                let at = ((col * BLOCK) as i32, (row * BLOCK) as i32);
                if self.fast_analysis {
                    let chosen = blocks
                        .get(row * stride + col)
                        .filter(|f| f.sad != u32::MAX)
                        .and_then(|f| {
                            let mv = scaled(f);
                            let source = planes.0.block8(at.0, at.1)?;
                            let prediction = planes.1.block8(at.0 + mv[0], at.1 + mv[1])?;
                            let sad = kernels().sad(
                                &source,
                                BLOCK,
                                &prediction,
                                BLOCK,
                                BlockDims::SQUARE_8,
                            );
                            let cost = sad.saturating_add(sad >> 2);
                            Some((cost, mv))
                        });
                    out.push(chosen.map_or(
                        BlockMotion {
                            cost: u32::MAX,
                            mv: (0, 0),
                        },
                        |(cost, mv)| BlockMotion {
                            cost,
                            mv: (mv[0], mv[1]),
                        },
                    ));
                    continue;
                }
                let sub =
                    |i: usize| sub_blocks.get((2 * row + i / 2) * sub_stride + 2 * col + i % 2);
                let found = [blocks.get(row * stride + col)]
                    .into_iter()
                    .chain((0..4).map(sub));
                let left = (col > 0)
                    .then(|| out[out.len() - 1].mv)
                    .map(|(x, y)| [x, y]);
                let (mut centres, mut count) = ([[0; 2]; 6], 0);
                for centre in found.flatten().map(scaled).chain(left) {
                    if !centres[..count].contains(&centre) {
                        centres[count] = centre;
                        count += 1;
                    }
                }
                let mut chosen: Option<(u32, [i32; 2])> = None;
                for &centre in &centres[..count] {
                    if let Some(near) = hme::best_near(planes, at, centre)
                        && chosen.is_none_or(|(sad, _)| near.0 < sad)
                    {
                        chosen = Some(near);
                    }
                }
                let cost = chosen.and_then(|(sad, mv)| {
                    if self.fast_analysis {
                        return Some((sad, mv));
                    }
                    let source = planes.0.block8(at.0, at.1)?;
                    let prediction = planes.1.block8(at.0 + mv[0], at.1 + mv[1])?;
                    let satd =
                        kernels().satd(&source, BLOCK, &prediction, BLOCK, BlockDims::SQUARE_8);
                    Some((u32::try_from(satd).unwrap_or(u32::MAX), mv))
                });
                out.push(cost.map_or(
                    BlockMotion {
                        cost: u32::MAX,
                        mv: (0, 0),
                    },
                    |(cost, mv)| BlockMotion {
                        cost,
                        mv: (mv[0], mv[1]),
                    },
                ));
            }
            out
        })
    }
}

/// Maps `items` in input order, using `pool` when there is one and more than
/// one item.
fn map_pairs<T: Send, R: Send>(
    pool: Option<&WorkerPool>,
    items: Vec<T>,
    f: impl Fn(T) -> R + Send + Sync,
) -> Vec<R> {
    match pool {
        Some(pool) => pool.map(items, f),
        None => items.into_iter().map(f).collect(),
    }
}

#[cfg(test)]
pub(crate) mod tests {

    use super::*;

    /// A textured frame shifted right by `shift` luma samples; `scene` changes
    /// the texture.
    pub(crate) fn frame(config: &Config, pts: u64, shift: usize, scene: u32) -> SourceFrame {
        let sizes = config.plane_sizes().unwrap();
        let planes = core::array::from_fn(|plane| {
            let size = sizes[plane];
            (0..size.height())
                .flat_map(|y| (0..size.width()).map(move |x| (x, y)))
                .map(|(x, y)| {
                    let (x, y) = ((x + 1000 - shift) as u32, y as u32);
                    let hash =
                        (x / 3 * 7 + y / 3 * 13).wrapping_mul(2_654_435_761 + 6 * scene) >> 28;
                    let wave = (x * x / (9 + 4 * scene) + y * 5) % 97;
                    ((wave + hash) / (plane as u32 + 1) + 20) as u16
                })
                .collect()
        });
        SourceFrame::new(config, pts, planes).unwrap()
    }

    #[test]
    fn finds_motion_and_scene_cuts() {
        let config = Config::new(96, 64);
        let mut lookahead = Lookahead::new(&config, config.preset.params(), None);
        assert_eq!(lookahead.grid(), (6, 4));
        assert!(!lookahead.push(&frame(&config, 0, 0, 0), 0));
        assert!(
            !lookahead.push(&frame(&config, 1, 4, 0), 1),
            "a pan is no cut"
        );
        let motion = lookahead.motion(1, 0).unwrap();
        assert!(
            motion.iter().filter(|block| block.mv == (-2, 0)).count() >= 18,
            "{motion:?}"
        );
        assert!(
            lookahead.push(&frame(&config, 2, 4, 1), 2),
            "a new texture is a cut"
        );
        lookahead.retain_from(2, 2);
        assert!(lookahead.intra(0).is_none() && lookahead.motion(1, 0).is_none());
        assert!(lookahead.motion(2, 1).is_some());
    }

    /// Above 1080p the analysis runs on the quarter level in blocks of 32
    /// luma samples; each quadrant of the frame moves differently, so a block
    /// takes its own vector, not a neighbour's.
    #[test]
    fn quarter_level_blocks_take_their_own_vectors() {
        let config = Config::new(2048, 1088);
        let mut lookahead = Lookahead::new(&config, config.preset.params(), None);
        assert_eq!((lookahead.grid(), lookahead.block_luma()), ((64, 34), 32));
        let quadrant = |x: usize, y: usize| {
            let dx = if x < 1024 { 8.0 } else { -16.0 };
            (dx, if y < 544 { 0.0 } else { 8.0 })
        };
        lookahead.push(&crate::hme::tests::smooth(&config, 0), 0);
        lookahead.push(&crate::hme::tests::moved(&config, 1, quadrant), 1);
        let intra = lookahead.intra(1).unwrap().to_vec();
        let motion = lookahead.motion(1, 0).unwrap();
        let clear = |v: usize, edge: usize, split: usize| {
            v >= 128 && v + 32 + 128 <= edge && (v + 32 + 128 <= split || v >= split + 128)
        };
        let mut checked = 0;
        for (index, block) in motion.iter().enumerate() {
            let (x, y) = (index % 64 * 32, index / 64 * 32);
            if clear(x, 2048, 1024) && clear(y, 1088, 544) {
                let (dx, dy) = quadrant(x, y);
                assert_eq!(block.mv, (-dx as i32 / 4, -dy as i32 / 4), "block {index}");
                assert!(block.cost < intra[index], "block {index}");
                checked += 1;
            }
        }
        assert!(checked >= 200, "{checked}");
    }

    /// A frame smaller than one block is one analysis block.
    #[test]
    fn frames_smaller_than_a_block_are_one_block() {
        let config = Config::new(5, 3);
        let mut lookahead = Lookahead::new(&config, config.preset.params(), None);
        lookahead.push(&frame(&config, 0, 0, 0), 0);
        lookahead.push(&frame(&config, 1, 1, 0), 1);
        assert_eq!(lookahead.grid(), (1, 1));
        let motion = lookahead.motion(1, 0).unwrap();
        assert!(motion.len() == 1 && motion[0].cost < u32::MAX, "{motion:?}");
    }

    /// The lookahead keeps the open-loop motion of a pair for the frame coder
    /// only when the preset reads it, and drops it once the frame is coded.
    #[test]
    fn keeps_open_loop_motion_only_for_readers() {
        let config = Config::new(96, 64);
        let off = PresetParams {
            me_seeds: 0,
            compound_skip_sad: 0,
            hme_ref_prune: 0,
            hme_depth_floor: crate::preset::Levels::all(0),
            ..*config.preset.params()
        };
        let prune_only = PresetParams {
            hme_ref_prune: 4,
            ..off
        };
        let floor_only = PresetParams {
            hme_depth_floor: crate::preset::Levels::all(2),
            pd_window: crate::preset::Levels::all(2),
            ..off
        };
        let floor_without_pd = PresetParams {
            hme_depth_floor: crate::preset::Levels::all(2),
            pd_window: crate::preset::Levels::all(u8::MAX),
            ..off
        };
        for (preset, kept) in [
            (off, false),
            (*config.preset.params(), true),
            (prune_only, true),
            (floor_only, true),
            (floor_without_pd, false),
        ] {
            let mut lookahead = Lookahead::new(&config, &preset, None);
            lookahead.push(&frame(&config, 0, 0, 0), 0);
            lookahead.push(&frame(&config, 1, 4, 0), 1);
            let fields = lookahead.fields();
            assert_eq!(
                fields.as_ref().map(|f| f.contains_key(&(1, 0))),
                kept.then_some(true)
            );
            lookahead.retain_from(2, 2);
            assert!(lookahead.fields().is_none_or(|fields| fields.is_empty()));
        }
    }

    /// Parallel pair prefetching executes on the worker pool when `threads > 1`
    /// and produces identical analysis blocks and open-loop motion fields across
    /// 1, 2 and 8 threads, as well as byte-identical encoded streams.
    #[test]
    fn prefetch_pairs_matches_across_thread_counts_and_uses_pool() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let config = Config::new(192, 128);
        let frames: Vec<SourceFrame> = (0..9u64)
            .map(|pts| frame(&config, pts, pts as usize * 3, 0))
            .collect();
        let pairs = [
            (8, 0),
            (4, 0),
            (4, 8),
            (2, 0),
            (2, 4),
            (1, 0),
            (1, 2),
            (3, 2),
            (3, 4),
            (6, 4),
            (6, 8),
            (5, 4),
            (5, 6),
            (7, 6),
            (7, 8),
            (8, 0),
            (8, 99),
        ];
        let run = |threads: usize| {
            let pool = (threads > 1).then(|| {
                WorkerPool::new(splot_parallel::ThreadCount::from_count_or_auto(threads)).unwrap()
            });
            let mut lookahead = Lookahead::new(&config, config.preset.params(), pool);
            for (index, src) in frames.iter().enumerate() {
                lookahead.push(src, index as u64);
            }
            assert!(!lookahead.motion.contains_key(&(8, 0)));
            assert!(lookahead.kept_motion((8, 0)).is_none());
            let worker_hits = AtomicUsize::new(0);
            lookahead.prefetch_pairs_with(&pairs, |la, pair| {
                if std::thread::current()
                    .name()
                    .is_some_and(|name| name.starts_with("splot-worker-"))
                {
                    worker_hits.fetch_add(1, Ordering::Relaxed);
                }
                la.search_pair(pair)
            });
            let hits = worker_hits.load(Ordering::Relaxed);
            if threads > 1 {
                assert!(
                    hits > 0,
                    "expected worker-pool execution for threads={threads}"
                );
            } else {
                assert_eq!(hits, 0);
            }
            assert!(
                lookahead.motion.contains_key(&(8, 0)) && lookahead.kept_motion((8, 0)).is_some(),
                "prefetch_pairs must populate both motion and fields caches"
            );
            let blocks: Vec<((u64, u64), Vec<BlockMotion>)> = pairs
                .iter()
                .copied()
                .filter(|&(_, r)| r < 9)
                .map(|(c, r)| ((c, r), lookahead.motion(c, r).unwrap().to_vec()))
                .collect();
            let fields: Vec<_> = pairs
                .iter()
                .copied()
                .filter(|&(_, r)| r < 9)
                .map(|pair| {
                    let field = lookahead.kept_motion(pair).unwrap();
                    let levels: Vec<_> = (0..4).map(|size| field.blocks(size).1.to_vec()).collect();
                    (pair, levels)
                })
                .collect();
            (blocks, fields)
        };
        let baseline = run(1);
        assert_eq!(run(2), baseline);
        assert_eq!(run(8), baseline);

        let mut direct = Lookahead::new(
            &config,
            config.preset.params(),
            Some(WorkerPool::new(splot_parallel::ThreadCount::from_count_or_auto(2)).unwrap()),
        );
        for (index, src) in frames.iter().enumerate() {
            direct.push(src, index as u64);
        }
        assert!(!direct.motion.contains_key(&(8, 0)));
        assert!(direct.kept_motion((8, 0)).is_none());
        direct.prefetch_pairs(&pairs);
        assert!(direct.motion.contains_key(&(8, 0)) && direct.kept_motion((8, 0)).is_some());

        let encode = |threads: usize| {
            let mut cfg = Config::new(96, 64);
            cfg.preset = crate::Preset::new(10).unwrap();
            cfg.threads = splot_parallel::ThreadCount::from_count_or_auto(threads);
            let mut encoder = crate::Encoder::new(cfg.clone()).unwrap();
            for pts in 0..10u64 {
                encoder
                    .send_frame(frame(&cfg, pts, pts as usize * 2, 0))
                    .unwrap();
            }
            encoder.flush().unwrap();
            let mut bytes = Vec::new();
            while let Some(packet) = encoder.receive_packet().unwrap() {
                bytes.extend(packet.data);
            }
            bytes
        };
        let stream_1t = encode(1);
        assert!(!stream_1t.is_empty());
        assert_eq!(encode(2), stream_1t);
        assert_eq!(encode(8), stream_1t);
    }
}
