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
use splot_recon::PlaneSize;

use crate::config::Config;
use crate::frame::{SourceFrame, SourcePlanes};
use crate::gop::{ChangeKind, GopFrame, SceneChange};
use crate::hme::{self, FrameMotion, Plane, Pyramid};
use crate::kernels::motion::{Motion, block_sads, nine_sads};
use crate::kernels::{encode_simd, intra_costs8x8, satd8x8_with};
use crate::preset::PresetParams;
use crate::rate_control::FrameType;
use crate::screen::{FrameScreenClass, ScreenMap, classify_frame};

/// The open-loop motion of `(frame, reference)` pairs of display indices.
pub(crate) type OpenLoopMotion = BTreeMap<(u64, u64), Arc<FrameMotion>>;

/// The source frames the encoder still holds, by display index.
pub(crate) type Sources<'a> = &'a (dyn Fn(u64) -> Option<&'a SourceFrame> + Sync);

/// Side of an analysis block, in downscaled samples.
pub(crate) const BLOCK: usize = 8;
/// A frame is a scene cut when its blocks' best costs against the previous
/// frame sum to at least this many thousandths of their intra costs (its
/// ratio) ...
const SCENE_CUT_RATIO: u64 = 900;
/// ... and the rest, which the prediction saves, is below the one of a noisy
/// scene over this: see [`Lookahead::noise_ratio`].
const SCENE_CUT_SAVING_DIVISOR: u64 = 3;
/// Frames that show the noise of a scene.
const CUT_HISTORY: usize = 16;
/// A frame with a lower ratio repeats the frame before it.
const REPEAT_RATIO: u64 = 100;
/// The ratio of a cut in the first [`FIRST_FRAMES`], which do not show the noise
/// of the scene yet.
const FIRST_CUT_RATIO: u64 = 970;
const FIRST_FRAMES: usize = 5;
/// Frames after which a cut is no flash.
const LONGEST_FLASH: u64 = 16;
/// The least ratio of the first frame of a scene after a frame that blends it with
/// the scene before.
const BLEND_RATIO: u64 = 800;
/// A scene is still when this many frames in a row have at most the ratio
/// [`STILL_RATIO`].
const STILL_FRAMES: usize = 8;
const STILL_RATIO: u64 = 200;
/// Mean intra SATD per block below which a frame is too flat to be a cut.
const MIN_CUT_INTRA_PER_BLOCK: u64 = 256;
/// Downscaling by 4 starts above this many luma samples.
const QUARTER_SCALE_ABOVE: u64 = 1920 * 1088;
/// Regions per side of a frame in [`Lookahead::steady_frames`].
const REGIONS: usize = 8;

/// The best inter prediction of one block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockMotion {
    /// SATD of the prediction.
    pub(crate) cost: u32,
    /// Mean squared error of the prediction of the luma area, in 1/16.
    pub(crate) error: u32,
    /// Full-sample vector `(x, y)` in downscaled samples.
    pub(crate) mv: (i32, i32),
}

/// Region luma, contrast (MAD) and chroma summary for one frame.
#[derive(Clone)]
struct RegionStats {
    display_index: u64,
    luma: Vec<u32>,
    mad: Vec<u32>,
    uv: Vec<(u16, u16)>,
}

/// One analysed frame.
struct Analysis {
    display_index: u64,
    full: Plane,
    pyramid: Pyramid,
    intra: Vec<u32>,
    /// The [`RegionStats`] of a row with BAWP; empty vectors without.
    regions: RegionStats,
    /// The [`Activity::visibility`] of the blocks of a row with `xpsnr_aq`; empty
    /// without.
    visibility: Vec<u32>,
    /// [`Activity::has_past`].
    has_past: bool,
    screen_decision: Option<bool>,
    screen_map: Option<ScreenMap>,
}

/// The last scene cut that is no flash so far.
struct LastCut {
    display_index: u64,
    /// The [`Lookahead::noise_ratio`] before it.
    noise: u64,
    /// The frame before it, once [`Lookahead::frames`] does not hold it.
    previous: Option<Analysis>,
}

/// Analysed frames and the open-loop motion of frame pairs, by display index.
pub(crate) struct Lookahead {
    pub(crate) backend: Option<splot_core::simd::SimdBackend>,
    shift: u32,
    cols: usize,
    rows: usize,
    ranges: hme::Ranges,
    pool: Option<WorkerPool>,
    /// The rows of the single pass: scene cuts from a small window, and one
    /// centre per block.
    fast_analysis: bool,
    /// Whether the frames are screen content.
    pub(crate) is_screen: bool,
    /// Check fractional scroll only at unscaled coded resolution (`FirstPass` scales by 1/2).
    check_frac_motion: bool,
    /// The preset's `bawp`.
    bawp: bool,
    /// Collect detailed MAD/UV region fade cues (skipped on unmatched fast_md >= 3).
    detailed_bawp: bool,
    /// Whether the preset has an `xpsnr_aq`.
    xpsnr_aq: bool,
    /// Whether the preset has `psnr_aq` (when `xpsnr_aq` is 0).
    psnr_aq: bool,
    frames: VecDeque<Analysis>,
    /// The level of the analysis blocks of the frames before [`Self::frames`]
    /// that [`Self::still_scene`] can read.
    past: VecDeque<Arc<Plane>>,
    motion: BTreeMap<(u64, u64), Vec<BlockMotion>>,
    /// The open-loop motion of each searched pair whose current frame is not
    /// coded yet, kept for the frame coder when it reads it.
    fields: Option<OpenLoopMotion>,
    /// The scene-cut ratios of the last [`CUT_HISTORY`] frames pushed, the newest
    /// last. 0 in a flash and for the frame after it.
    ratios: VecDeque<u64>,
    /// The last scene cut in the frames that the lookahead still compares with.
    last_cut: Option<LastCut>,
    /// Region summary of the most recently dropped coded frame when BAWP is enabled.
    last_coded_ref_regions: Option<RegionStats>,
    /// Stops the motion searches of a cancelled encoder.
    pub(crate) cancel: crate::cancel::CancelToken,
}

/// Whether three frames in a row with these intra sums are part of a fade: the
/// sum follows the brightness, so it changes by nearly the same amount twice.
fn is_fade([first, second, third]: [u64; 3]) -> bool {
    let steps = (first.abs_diff(second), second.abs_diff(third));
    (first < second) == (second < third)
        && 3 * steps.0.abs_diff(steps.1) <= steps.0 + steps.1
        && 25 * steps.1 >= second.max(third)
}

impl Lookahead {
    #[cfg(test)]
    pub(crate) fn new(config: &Config, preset: &PresetParams, pool: Option<WorkerPool>) -> Self {
        Self::with_backend(config, preset, pool, crate::simd_backend())
    }

    /// An empty lookahead for frames of `config`, searching with the ranges
    /// of `preset` on `pool` when there is one.
    pub(crate) fn with_backend(
        config: &Config,
        preset: &PresetParams,
        pool: Option<WorkerPool>,
        backend: Option<splot_core::simd::SimdBackend>,
    ) -> Self {
        let fast_analysis = preset.fast_md.values().iter().any(|&v| v >= 2);
        let area = u64::from(config.width) * u64::from(config.height);
        let shift = if area > QUARTER_SCALE_ABOVE { 2 } else { 1 };
        let side = |luma: u32| (luma as usize).div_ceil(BLOCK << shift);
        Self {
            backend,
            shift,
            cols: side(config.width),
            rows: side(config.height),
            ranges: hme::Ranges::new(preset),
            pool,
            fast_analysis,
            is_screen: false,
            check_frac_motion: config.resize_denominator.is_none(),
            bawp: preset.bawp,
            detailed_bawp: preset.bawp
                && (preset.bawp_search > 0 || preset.fast_md.values().iter().any(|&v| v < 3)),
            xpsnr_aq: preset.xpsnr_aq > 0,
            psnr_aq: preset.psnr_aq > 0,
            frames: VecDeque::new(),
            past: VecDeque::new(),
            motion: BTreeMap::new(),
            fields: (preset.me_seeds > 0
                || preset.compound_skip_sad > 0
                || preset.hme_ref_prune > 0
                || preset
                    .pd_window
                    .values()
                    .iter()
                    .any(|&window| window != u8::MAX))
            .then(OpenLoopMotion::new),
            ratios: VecDeque::new(),
            last_cut: None,
            last_coded_ref_regions: None,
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

    pub(crate) fn screen_map(&self, display_index: u64) -> Option<&ScreenMap> {
        self.frame(display_index)
            .and_then(|f| f.screen_map.as_ref())
    }

    pub(crate) fn screen_decision(&self, display_index: u64) -> Option<bool> {
        self.frame(display_index).and_then(|f| f.screen_decision)
    }

    /// Analyses `frame`, the frame after the last one pushed, and returns the
    /// change of the scene that it shows.
    #[cfg(test)]
    pub(crate) fn push(&mut self, frame: &SourceFrame, display_index: u64) -> Option<SceneChange> {
        self.push_with_screen(frame, display_index, None)
    }

    pub(crate) fn push_with_screen(
        &mut self,
        frame: &SourceFrame,
        display_index: u64,
        cached_screen: Option<(Option<bool>, ScreenMap)>,
    ) -> Option<SceneChange> {
        let (screen_decision, screen_map) = if self.is_screen {
            let (decision, map) =
                cached_screen.unwrap_or_else(|| classify_frame(self.backend, frame));
            (decision, Some(map))
        } else if let Some((decision, map)) = cached_screen {
            (decision, Some(map))
        } else {
            (None, None)
        };
        let check_frac = self.check_frac_motion
            && self.is_screen
            && screen_map
                .as_ref()
                .is_some_and(|map| map.class == FrameScreenClass::ScreenPure);
        let (full, pyramid) = Pyramid::from_frame(self.backend, frame);
        let intra = self.intra_costs(pyramid.level(self.shift as usize));
        let regions = if self.bawp {
            let luma_size = frame.plane_sizes()[0];
            let quarter = pyramid.level(2);
            let (luma, mad) = encode_simd!(self.backend, simd => {
                let luma = region_sums(simd, quarter, luma_size);
                let mad = if self.detailed_bawp {
                    region_mads(simd, quarter, luma_size, &luma)
                } else {
                    Vec::new()
                };
                (luma, mad)
            });
            let uv = if self.detailed_bawp {
                region_uv_means(self.backend, frame)
            } else {
                Vec::new()
            };
            RegionStats {
                display_index,
                luma,
                mad,
                uv,
            }
        } else {
            RegionStats {
                display_index,
                luma: Vec::new(),
                mad: Vec::new(),
                uv: Vec::new(),
            }
        };
        self.frames.push_back(Analysis {
            display_index,
            full,
            pyramid,
            intra,
            regions,
            visibility: frame
                .activity
                .as_ref()
                .filter(|_| self.xpsnr_aq || self.psnr_aq)
                .map_or_else(Vec::new, |activity| {
                    let grid = (self.cols, self.rows, self.block_luma());
                    if self.xpsnr_aq {
                        activity.visibility(grid)
                    } else {
                        activity.spatial_energy(grid)
                    }
                }),
            has_past: (frame.activity.as_ref()).is_some_and(|activity| activity.has_past),
            screen_decision,
            screen_map,
        });
        let change = self.detect_scene_change(display_index);
        if check_frac
            && let Some(previous) = display_index.checked_sub(1)
            && change.as_ref().is_none_or(|c| c.kind == ChangeKind::Return)
        {
            let frac = self.has_dominant_frac_motion(display_index, previous);
            if let Some(map) = self
                .frames
                .back_mut()
                .and_then(|last| last.screen_map.as_mut())
            {
                map.frac_motion_dominant = frac;
            }
        }
        change
    }

    fn detect_scene_change(&mut self, display_index: u64) -> Option<SceneChange> {
        let previous = display_index.checked_sub(1)?;
        let blocks = (self.cols * self.rows) as u64;
        let stands_out =
            |ratio: u64, noise: u64| noise + (1000 - ratio) * SCENE_CUT_SAVING_DIVISOR < 1000;
        let change = |flash: core::ops::Range<u64>, kind| SceneChange {
            flash: flash.into(),
            kind,
            shown_by: display_index,
        };
        let last_cut = self.last_cut.as_ref();
        let last_cut = last_cut.map(|cut| (cut.display_index, cut.noise));
        let last_cut = last_cut.filter(|(cut, _)| display_index - cut <= LONGEST_FLASH);
        let after_cut = last_cut.is_some_and(|(cut, _)| cut == previous);
        let can_return = |ratio| after_cut || last_cut.is_some() && ratio >= SCENE_CUT_RATIO;
        let noise = self.noise_ratio();
        let mut measured = self.cut_ratio((display_index, previous), self.fast_analysis)?;
        let can_be_cut = measured >= SCENE_CUT_RATIO && stands_out(measured, noise);
        if after_cut || can_be_cut {
            measured = self.cut_ratio((display_index, previous), false)?;
        }
        let ratio = if can_return(measured) {
            self.cut_ratio((display_index, previous), false)?
        } else {
            measured
        };
        let intra_sum = self.intra_sum(display_index)?;
        if let Some((cut, noise)) = last_cut
            && can_return(ratio)
        {
            let across = self.cut_ratio((display_index, cut - 1), false)?;
            let is_noise = after_cut && !stands_out(across, noise);
            if across < ratio && (across < SCENE_CUT_RATIO || is_noise) {
                self.last_cut = None;
                self.add_ratio(measured);
                let changed = (display_index - cut) as usize + 1;
                for ratio in self.ratios.iter_mut().rev().take(changed) {
                    *ratio = 0;
                }
                return Some(change(cut..display_index, ChangeKind::Return));
            }
            if after_cut && is_fade([self.intra_sum(cut - 1)?, self.intra_sum(cut)?, intra_sum]) {
                self.last_cut = None;
                self.add_ratio(measured);
                return Some(change(cut..display_index, ChangeKind::Fade));
            }
        }
        let least = if self.ratios.len() < FIRST_FRAMES {
            FIRST_CUT_RATIO
        } else {
            SCENE_CUT_RATIO
        };
        let last_ratio = self.ratios.back().copied();
        self.add_ratio(measured);
        if can_be_cut
            && !after_cut
            && measured >= least
            && intra_sum >= MIN_CUT_INTRA_PER_BLOCK * blocks
        {
            self.last_cut = Some(LastCut {
                display_index,
                noise,
                previous: None,
            });
            return Some(change(display_index..display_index, ChangeKind::Cut));
        }
        if let Some((cut, _)) = last_cut
            && cut + 2 == display_index
            && let Some(last) = last_ratio.filter(|&last| last >= BLEND_RATIO)
            && stands_out(last, self.cut_ratio((display_index, previous), false)?)
        {
            return Some(change(cut..previous, ChangeKind::Cut));
        }
        let still = self.still_scene(display_index)?;
        Some(change(still..still, ChangeKind::Cut))
    }

    /// Checks up to 64 sampled textured blocks between `display_index` and
    /// `previous` to see whether half-sample interpolation cuts moving SAD by
    /// more than 12% over whole-sample alignment.
    fn has_dominant_frac_motion(&self, display_index: u64, previous: u64) -> bool {
        let (Some(cur_a), Some(prev_a)) = (self.frame(display_index), self.frame(previous)) else {
            return false;
        };
        let (cur_full, prev_full) = (&cur_a.full, &prev_a.full);
        let total = self.rows * self.cols;
        let step = (total / 64).max(1);
        let motion = self.motion.get(&(display_index, previous));
        let (cur_lvl, prev_lvl) = (self.level(display_index), self.level(previous));
        let mut moving = 0usize;
        let mut int_sad_sum = 0u64;
        let mut half_sad_sum = 0u64;
        encode_simd!(self.backend, simd => {
            for idx in (0..total).step_by(step) {
                if cur_a.intra.get(idx).copied().unwrap_or(0) == 0 {
                    continue;
                }
                let (col, row) = (idx % self.cols, idx / self.cols);
                let (fx, fy) = (
                    (col * (BLOCK << self.shift)) as i32,
                    (row * (BLOCK << self.shift)) as i32,
                );
                let Some(src) = cur_full.block(fx, fy, BLOCK, BLOCK) else {
                    continue;
                };
                let zero_sad = prev_full.block(fx, fy, BLOCK, BLOCK).map_or(u32::MAX, |p| {
                    block_sads(simd, (src, cur_full.stride), (p, prev_full.stride), [0])[0]
                });
                if zero_sad == 0 {
                    continue;
                }
                let mut seed = motion.and_then(|m| m.get(idx)).map_or((0i32, 0i32), |b| {
                    (b.mv.0 << self.shift, b.mv.1 << self.shift)
                });
                if motion.is_none()
                    && let (Some(cl), Some(pl)) = (cur_lvl, prev_lvl)
                    && let (Some(cs), Some(win)) = (
                        cl.block((col * BLOCK) as i32, (row * BLOCK) as i32, BLOCK, BLOCK),
                        pl.block(
                            (col * BLOCK) as i32 - 4,
                            (row * BLOCK) as i32 - 4,
                            BLOCK + 8,
                            BLOCK + 8,
                        ),
                    )
                {
                    let mut best = (u32::MAX, 0i32, 0i32);
                    for dy in -4..=4 {
                        let off = ((dy + 4) as usize) * pl.stride;
                        let sads = nine_sads(simd, (cs, cl.stride), (&win[off..], pl.stride));
                        update_best_mv(&mut best, -4, dy, &sads);
                    }
                    seed = (best.1 << self.shift, best.2 << self.shift);
                }
                let mut best_int = (zero_sad, 0i32, 0i32);
                let r = 1i32 << self.shift.saturating_sub(1);
                for dy in seed.1 - r..=seed.1 + r {
                    if r == 1
                        && let Some(p) = prev_full.block(fx + seed.0 - 1, fy + dy, BLOCK + 2, BLOCK)
                    {
                        let sads = block_sads(
                            simd,
                            (src, cur_full.stride),
                            (p, prev_full.stride),
                            [0, 1, 2],
                        );
                        update_best_mv(&mut best_int, seed.0 - 1, dy, &sads);
                    } else if r == 2
                        && let Some(p) = prev_full.block(fx + seed.0 - 2, fy + dy, BLOCK + 4, BLOCK)
                    {
                        let sads = block_sads(
                            simd,
                            (src, cur_full.stride),
                            (p, prev_full.stride),
                            [0, 1, 2, 3, 4],
                        );
                        update_best_mv(&mut best_int, seed.0 - 2, dy, &sads);
                    } else {
                        for dx in seed.0 - r..=seed.0 + r {
                            if let Some(p) = prev_full.block(fx + dx, fy + dy, BLOCK, BLOCK) {
                                let sads = block_sads(
                                    simd,
                                    (src, cur_full.stride),
                                    (p, prev_full.stride),
                                    [0],
                                );
                                update_best_mv(&mut best_int, dx, dy, &sads);
                            }
                        }
                    }
                }
                let mut best_half = best_int.0;
                for hy in -1..=1 {
                    for hx in -1..=1 {
                        if hx == 0 && hy == 0 {
                            continue;
                        }
                        let (ax, ay) = (
                            best_int.1 - i32::from(hx < 0),
                            best_int.2 - i32::from(hy < 0),
                        );
                        let Some(p) = prev_full.block(fx + ax, fy + ay, BLOCK + 1, BLOCK + 1)
                        else {
                            continue;
                        };
                        let s = halfpel_sad_u8(
                            simd,
                            (src, cur_full.stride),
                            (p, prev_full.stride),
                            hx != 0,
                            hy != 0,
                        );
                        best_half = best_half.min(s);
                    }
                }
                moving += 1;
                int_sad_sum += u64::from(best_int.0);
                half_sad_sum += u64::from(best_half);
            }
        });
        moving >= 8 && int_sad_sum > 0 && half_sad_sum * 100 < int_sad_sum * 75
    }

    /// The first frame of a still scene after a dissolve or a fade, which are bad
    /// predictions in a row, when the frame `display_index` is the last one that
    /// must be still. A key frame there saves bits, because all later frames
    /// predict well from it, and the frames before the change do not.
    fn still_scene(&mut self, display_index: u64) -> Option<u64> {
        let mut ratios = self.ratios.iter().rev();
        let still = ratios.by_ref().take(STILL_FRAMES).max()?;
        let change = ratios.next()?.min(ratios.next()?);
        if *still > STILL_RATIO || *change <= STILL_RATIO.max(2 * still) {
            return None;
        }
        let first = display_index - STILL_FRAMES as u64;
        let cut = self.last_cut.as_ref().map_or(0, |cut| cut.display_index);
        let before = first.checked_sub(CUT_HISTORY as u64)?.max(cut);
        (self.cut_ratio((first, before), true)? >= SCENE_CUT_RATIO).then_some(first)
    }

    fn add_ratio(&mut self, ratio: u64) {
        self.ratios.push_back(ratio);
        if self.ratios.len() > CUT_HISTORY {
            self.ratios.pop_front();
        }
    }

    /// The highest ratio that two new frames in a row reach in the history. One
    /// frame that predicts badly is a cut, two are noise; repeats, which say
    /// nothing about noise, do not count.
    fn noise_ratio(&self) -> u64 {
        let new = self.ratios.iter().filter(|&&ratio| ratio >= REPEAT_RATIO);
        let pairs = new.clone().zip(new.skip(1));
        pairs.map(|(a, b)| *a.min(b)).max().unwrap_or(0)
    }

    fn intra_sum(&self, display_index: u64) -> Option<u64> {
        let costs = self.intra(display_index)?;
        Some(costs.iter().map(|&cost| u64::from(cost)).sum())
    }

    /// The share, in thousandths, of the intra cost of frame `pair.0` that the
    /// best prediction of each block from frame `pair.1` leaves. The `coarse`
    /// search misses fast motion, so it can only rule out a cut.
    fn cut_ratio(&mut self, pair: (u64, u64), coarse: bool) -> Option<u64> {
        let best_sum = if coarse {
            self.coarse_inter_cost(pair)?
        } else {
            self.motion(pair.0, pair.1)?;
            let blocks = self.intra(pair.0)?.iter().zip(self.motion.get(&pair)?);
            blocks
                .map(|(&cost, inter)| u64::from(cost.min(inter.cost)))
                .sum()
        };
        Some(best_sum * 1000 / self.intra_sum(pair.0)?.max(1))
    }

    /// The sum of the best costs of the blocks of frame `pair.0` from frame
    /// `pair.1` without the motion search. Pyramid padding covers the entire ±4
    /// window even for the last partial analysis block.
    fn coarse_inter_cost(&self, pair: (u64, u64)) -> Option<u64> {
        let (cur_p, ref_p) = (self.level(pair.0)?, self.level(pair.1)?);
        let intra = self.intra(pair.0)?;
        if intra.is_empty() {
            return None;
        }
        encode_simd!(self.backend, simd => {
            let mut best_sum = 0u64;
            let (ss, rs) = (cur_p.stride, ref_p.stride);
            for row in 0..self.rows {
                for col in 0..self.cols {
                    let intra_cost = intra[row * self.cols + col];
                    if intra_cost == 0 {
                        continue;
                    }
                    let (x, y) = ((col * BLOCK) as i32, (row * BLOCK) as i32);
                    let src = (cur_p.block(x, y, BLOCK, BLOCK)?, ss);
                    let window = ref_p.block(x - 4, y - 4, BLOCK + 8, BLOCK + 8)?;
                    let centre = &window[4 * rs + 4..];
                    if block_sads(simd, src, (centre, rs), [0]) == [0] {
                        continue;
                    }
                    let mut best = (u32::MAX, 0);
                    for dy in [0, 2, 4, 6, 8] {
                        let top = dy * rs;
                        let sads = nine_sads(simd, src, (&window[top..], rs));
                        for (dx, sad) in sads.into_iter().enumerate() {
                            if sad < best.0 {
                                best = (sad, top + dx);
                            }
                        }
                    }
                    if best.0 != 0 {
                        let inter = satd8x8_with(simd, src, (&window[best.1..], rs));
                        best_sum += u64::from(intra_cost).min(inter);
                    }
                }
            }
            Some(best_sum)
        })
    }

    /// Drops the frames before the last planned frame, which `next` follows,
    /// and the open-loop motion of the frames before `first`, the first frame
    /// that is not coded.
    pub(crate) fn retain_from(&mut self, next: u64, first: u64) {
        let display_index = next.saturating_sub(1);
        let is_old = |frame: &mut Analysis| frame.display_index < display_index;
        while let Some(frame) = self.frames.pop_front_if(is_old) {
            let level = frame.pyramid.shared_level(self.shift as usize);
            self.past.push_back(Arc::clone(level));
            if self.bawp {
                self.last_coded_ref_regions = Some(frame.regions.clone());
            }
            if let Some(cut) = &mut self.last_cut
                && cut.display_index == frame.display_index + 1
            {
                cut.previous = Some(frame);
            }
        }
        if let Some(cut) = &mut self.last_cut
            && next > cut.display_index + LONGEST_FLASH
        {
            cut.previous = None;
        }
        let kept = (STILL_FRAMES + CUT_HISTORY).saturating_sub(self.frames.len());
        self.past.drain(..self.past.len().saturating_sub(kept));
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

    /// How visible an error is in each block of a held frame; empty without
    /// `xpsnr_aq`.
    pub(crate) fn visibility(&self, display_index: u64) -> &[u32] {
        let frame = self.frame(display_index);
        frame.map_or(&[], |frame| frame.visibility.as_slice())
    }

    /// Whether [`Self::visibility`] compares the frame with real past frames only.
    pub(crate) fn has_past(&self, display_index: u64) -> bool {
        self.frame(display_index)
            .is_some_and(|frame| frame.has_past)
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

    /// The blocks of frame `current`, in percent, that cost no more with intra
    /// prediction than from frame `reference`; `None` when a frame is not held.
    pub(crate) fn intra_percent(&mut self, current: u64, reference: u64) -> Option<usize> {
        self.motion(current, reference)?;
        let motion = self.motion.get(&(current, reference))?;
        let intra = self.intra(current)?;
        let blocks = intra.iter().zip(motion);
        let wins = blocks.filter(|(cost, block)| **cost <= block.cost).count();
        Some(wins * 100 / intra.len().max(1))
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

    /// Maps `items` in input order, on the worker pool when there is one.
    pub(crate) fn map<T: Send, R: Send>(
        &self,
        items: Vec<T>,
        f: impl Fn(T) -> R + Send + Sync,
    ) -> Vec<R> {
        map_pairs(self.pool.as_ref(), items, f)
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
        self.searched(pair, self.fulls(pair)?)
    }

    /// The cached full-resolution levels of `pair`.
    fn fulls(&self, pair: (u64, u64)) -> Option<(&Plane, &Plane)> {
        Some((&self.frame(pair.0)?.full, &self.frame(pair.1)?.full))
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
        let distance = if self.is_screen && self.fast_analysis {
            1
        } else {
            current.abs_diff(reference)
        };
        Some(hme::search_with(
            self.backend,
            levels.0,
            levels.1,
            (distance, !self.is_screen),
            self.ranges,
            self.pool.as_ref(),
        ))
    }

    /// The kept open-loop motion of `pair`, when the preset keeps it and the
    /// pair was searched.
    pub(crate) fn kept_motion(&self, pair: (u64, u64)) -> Option<Arc<FrameMotion>> {
        self.fields.as_ref()?.get(&pair).cloned()
    }

    /// The open-loop motion of `pair`: the kept search, else a new one that
    /// is not kept; `None` when either frame is not held or the encoder is
    /// cancelled.
    pub(crate) fn pair_motion(&self, pair: (u64, u64)) -> Option<Arc<FrameMotion>> {
        self.kept_motion(pair)
            .or_else(|| self.full_motion(pair, self.fulls(pair)?).map(Arc::new))
    }

    /// Stores the search of `pair`.
    fn keep(&mut self, pair: (u64, u64), (motion, blocks): (FrameMotion, Vec<BlockMotion>)) {
        if let Some(fields) = &mut self.fields {
            fields.insert(pair, Arc::new(motion));
        }
        self.motion.insert(pair, blocks);
    }

    /// The open-loop motion of the searched pairs whose current frame is not
    /// coded yet; `None` when the preset reads none.
    pub(crate) fn fields(&self) -> Option<OpenLoopMotion> {
        self.fields.clone()
    }

    /// The frames of `plan` that need no BAWP: against the nearest reference
    /// before and after them, of `plan` or `coded_before`, fewer than 70% of
    /// the regions change their mean luma by more than 0.5% in one direction.
    /// A fade changes all regions alike, a pan or an object does not.
    pub(crate) fn steady_frames(&self, plan: &[GopFrame], coded_before: Option<u64>) -> Vec<u64> {
        let mut references: Vec<u64> = coded_before.into_iter().collect();
        let mut steady = Vec::new();
        for frame in plan.iter().filter(|_| self.bawp) {
            let display = frame.display_index;
            if frame.frame_type == FrameType::Key || frame.starts_scene() {
                references.clear();
            }
            if !nearest(&references, display).any(|then| self.brightness_changes(display, then)) {
                steady.push(display);
            }
            if frame.refresh_frame_flags != 0 {
                references.push(display);
            }
        }
        steady
    }

    fn regions(&self, display_index: u64) -> Option<&RegionStats> {
        if let Some(frame) = self.frame(display_index) {
            return Some(&frame.regions);
        }
        self.last_coded_ref_regions
            .as_ref()
            .filter(|regions| regions.display_index == display_index)
    }

    fn brightness_changes(&self, current: u64, reference: u64) -> bool {
        let (Some(now), Some(then)) = (self.regions(current), self.regions(reference)) else {
            return true;
        };
        if now.luma.is_empty() || now.luma.len() != then.luma.len() {
            return true;
        }
        let luma_changed = monotonic_regions(
            now.luma.len(),
            7,
            10,
            now.luma.iter().zip(&then.luma).map(|(&a, &b)| {
                let big = u64::from(a.abs_diff(b)) * 200 > u64::from(a.max(b));
                (big, a > b)
            }),
        );
        if luma_changed {
            return true;
        }
        let contrast_changed = now.mad.len() == then.mad.len()
            && !now.mad.is_empty()
            && monotonic_regions(
                now.mad.len(),
                7,
                10,
                now.mad.iter().zip(&then.mad).map(|(&a, &b)| {
                    let peak = a.max(b);
                    let big = peak >= 64 && u64::from(a.abs_diff(b)) * 25 > u64::from(peak) * 3;
                    (big, a > b)
                }),
            );
        if contrast_changed {
            return true;
        }
        let chroma_changed = now.uv.len() == then.uv.len()
            && !now.uv.is_empty()
            && [0, 1].into_iter().any(|ch| {
                monotonic_regions(
                    now.uv.len(),
                    7,
                    10,
                    now.uv.iter().zip(&then.uv).map(|(&a, &b)| {
                        let (ca, cb) = if ch == 0 { (a.0, b.0) } else { (a.1, b.1) };
                        (ca.abs_diff(cb) >= 64, ca > cb)
                    }),
                )
            });
        chroma_changed || self.mv_brightness_changes(current, reference)
    }

    fn mv_brightness_changes(&self, current: u64, reference: u64) -> bool {
        let Some(blocks) = self.motion.get(&(current, reference)) else {
            return false;
        };
        let (Some(cur_p), Some(ref_p)) = (self.level(current), self.level(reference)) else {
            return false;
        };
        if blocks.len() != self.cols * self.rows || blocks.is_empty() {
            return false;
        }
        let (mut up, mut down) = (0usize, 0usize);
        encode_simd!(self.backend, simd => {
            for (idx, bm) in blocks.iter().enumerate() {
                let x = ((idx % self.cols) * BLOCK) as i32;
                let y = ((idx / self.cols) * BLOCK) as i32;
                let (Some(cur_blk), Some(ref_blk)) = (
                    cur_p.block(x, y, BLOCK, BLOCK),
                    ref_p.block(x + bm.mv.0, y + bm.mv.1, BLOCK, BLOCK),
                ) else {
                    continue;
                };
                let cur_sum = block8_sum(simd, cur_blk, cur_p.stride);
                let ref_sum = block8_sum(simd, ref_blk, ref_p.stride);
                let diff = cur_sum.abs_diff(ref_sum);
                if diff >= 128 && u64::from(diff) * 200 > u64::from(cur_sum.max(ref_sum)) {
                    if cur_sum > ref_sum {
                        up += 1;
                    } else {
                        down += 1;
                    }
                }
            }
        });
        up.max(down) * 100 >= 55 * blocks.len()
    }

    /// The level of the analysis blocks of frame `display_index`, also when it is
    /// one of [`Self::past`].
    fn level(&self, display_index: u64) -> Option<&Plane> {
        if let Some(frame) = self.frame(display_index) {
            return Some(frame.pyramid.level(self.shift as usize));
        }
        let first = self.frames.front()?.display_index;
        let before = usize::try_from(first.checked_sub(display_index)?).ok()?;
        let level = self.past.get(self.past.len().checked_sub(before)?)?;
        Some(level)
    }

    /// Frame `display_index`; the held frames have consecutive indices.
    fn frame(&self, display_index: u64) -> Option<&Analysis> {
        let first = self.frames.front()?.display_index;
        let Some(index) = display_index.checked_sub(first) else {
            let previous = self.last_cut.as_ref()?.previous.as_ref();
            return previous.filter(|frame| frame.display_index == display_index);
        };
        self.frames
            .get(usize::try_from(index).ok()?)
            .filter(|frame| frame.display_index == display_index)
    }

    fn intra_costs(&self, plane: &Plane) -> Vec<u32> {
        encode_simd!(self.backend, simd => self.map_rows(|row| {
            splot_core::in_scope!(simd, {
                let mut costs = Vec::with_capacity(self.cols);
                for col in 0..self.cols {
                    let (x, y) = ((col * BLOCK) as i32, (row * BLOCK) as i32);
                    let Some(source) = plane.block(x, y, BLOCK, BLOCK) else {
                        costs.push(0);
                        continue;
                    };
                    let above: [u8; BLOCK] = plane
                        .block(x, y - 1, BLOCK, 1)
                        .and_then(|r| r.first_chunk())
                        .copied()
                        .unwrap_or_else(|| splot_core::simd::lanes_from_fn(|i| plane.sample(x + i as i32, y - 1)));
                    let left = if let Some(column) = plane.block(x - 1, y, 1, BLOCK) {
                        splot_core::simd::lanes_from_fn(|i| column[i * plane.stride])
                    } else {
                        splot_core::simd::lanes_from_fn(|i| plane.sample(x - 1, y + i as i32))
                    };
                    let [dc, vertical, horizontal] =
                        intra_costs8x8(simd, (source, plane.stride), above, left);
                    costs.push(dc.min(vertical).min(horizontal));
                }
                costs
            })
        }))
    }

    /// The analysis blocks of every `row`, in raster order.
    fn map_rows<T: Clone + Send>(&self, row: impl Fn(usize) -> Vec<T> + Send + Sync) -> Vec<T> {
        map_pairs(self.pool.as_ref(), (0..self.rows).collect(), row).concat()
    }

    /// Each analysis block's prediction from the open-loop `motion`: the
    /// SATD at the lowest SAD within one sample of the vectors of its luma
    /// area, of its quadrants and of the left block, the first on a tie. The
    /// fast analysis takes only the vector of the luma area.
    fn block_motion(&self, planes: (&Plane, &Plane), motion: &FrameMotion) -> Vec<BlockMotion> {
        let size = self.shift as usize;
        let ((stride, blocks), (sub_stride, sub_blocks)) =
            (motion.blocks(size), motion.blocks(size - 1));
        let scaled = |found: &Motion| found.mv.map(|v| i32::from(v) >> self.shift);
        let most = if self.fast_analysis { 1 } else { 6 };
        encode_simd!(self.backend, simd => self.map_rows(|row| {
            splot_core::in_scope!(simd, {
                let mut out: Vec<BlockMotion> = Vec::with_capacity(self.cols);
                for col in 0..self.cols {
                    let at = ((col * BLOCK) as i32, (row * BLOCK) as i32);
                    let parent = blocks.get(row * stride + col);
                    let samples = |[x, y]: [i32; 2]| {
                        let src = planes.0.block(at.0, at.1, BLOCK, BLOCK)?;
                        let pred = planes.1.block(at.0 + x, at.1 + y, BLOCK, BLOCK)?;
                        Some(((src, planes.0.stride), (pred, planes.1.stride)))
                    };
                    let sub =
                        |i: usize| sub_blocks.get((2 * row + i / 2) * sub_stride + 2 * col + i % 2);
                    let found = [parent].into_iter().chain((0..4).map(sub));
                    let left = out.last().map(|b| [b.mv.0, b.mv.1]);
                    let (mut centres, mut count) = ([[0; 2]; 6], 0);
                    for centre in found.flatten().map(scaled).chain(left).take(most) {
                        if !centres[..count].contains(&centre) {
                            centres[count] = centre;
                            count += 1;
                        }
                    }
                    let near = hme::best_near(simd, planes, at, &centres[..count]);
                    let chosen = near.and_then(|(sad, mv)| {
                        if sad == 0 {
                            return Some((0, mv));
                        }
                        let (a, b) = samples(mv)?;
                        Some((u32::try_from(satd8x8_with(simd, a, b)).unwrap_or(u32::MAX), mv))
                    });
                    let (cost, [x, y]) = chosen.unwrap_or((u32::MAX, [0, 0]));
                    let sad = parent.map_or(u32::MAX, |motion| motion.sad);
                    out.push(BlockMotion {
                        cost,
                        error: block_error(sad, (self.block_luma() * self.block_luma()) as u64),
                        mv: (x, y),
                    });
                }
                out
            })
        }))
    }
}

/// The mean squared error, in 1/16, of a block of `samples` samples whose
/// SAD is `sad`: about `pi / 2` times the squared mean absolute error.
fn block_error(sad: u32, samples: u64) -> u32 {
    const MAX: u32 = 1 << 20;
    let mad = u64::from(sad) * 16 / samples;
    u32::try_from(mad.saturating_mul(mad).saturating_mul(25) / 256)
        .unwrap_or(MAX)
        .min(MAX)
}

/// The last frame of `coded` before `display` and the first one after it.
pub(crate) fn nearest(coded: &[u64], display: u64) -> impl Iterator<Item = u64> + use<> {
    let past = coded.iter().filter(|&&d| d < display).max().copied();
    let future = coded.iter().filter(|&&d| d > display).min().copied();
    past.into_iter().chain(future)
}

fn region_x_edge(i: usize, width: usize) -> usize {
    i * width.max(REGIONS) / REGIONS
}

fn region_y_edge(i: usize, height: usize) -> usize {
    (i * height.max(REGIONS)).div_ceil(REGIONS)
}

fn monotonic_regions(
    len: usize,
    min_num: usize,
    min_den: usize,
    items: impl Iterator<Item = (bool, bool)>,
) -> bool {
    let (mut up, mut down) = (0usize, 0usize);
    for (changed, is_up) in items {
        if changed {
            if is_up {
                up += 1;
            } else {
                down += 1;
            }
        }
    }
    len > 0 && up.max(down) * min_den >= min_num * len
}

#[inline]
fn update_best_mv(best: &mut (u32, i32, i32), base_x: i32, dy: i32, sads: &[u32]) {
    for (i, &s) in sads.iter().enumerate() {
        if s < best.0 {
            *best = (s, base_x + i as i32, dy);
        }
    }
}

/// Four rows of eight bytes packed into one 32-byte vector.
#[inline(always)]
fn bytes8x4<S: fearless_simd::Simd>(
    simd: S,
    samples: &[u8],
    stride: usize,
) -> fearless_simd::u8x32<S> {
    use fearless_simd::{Bytes as _, SimdBase as _, u64x4};

    let row = |y: usize| u64::from_le_bytes(samples[y * stride..].as_chunks().0[0]);
    u64x4::load_array(simd, [row(0), row(1), row(2), row(3)]).bitcast()
}

/// Sum of an 8x8 byte block.
#[inline(always)]
fn block8_sum<S: fearless_simd::Simd>(simd: S, plane: &[u8], stride: usize) -> u32 {
    use fearless_simd::{SimdBase as _, SimdIntWiden as _};

    let lo = bytes8x4(simd, plane, stride).pairwise_widening_add();
    let hi = bytes8x4(simd, &plane[4 * stride..], stride).pairwise_widening_add();
    (lo + hi).pairwise_widening_add().reduce_sum()
}

/// Sum of `|s - mean|` across one byte row segment.
#[inline(always)]
fn row_abs_diff_sum<S: fearless_simd::Simd>(simd: S, row: &[u8], mean: u8) -> u64 {
    use fearless_simd::{SimdBase as _, SimdIntWiden as _, u8x16, u16x8};

    let mean_v = u8x16::splat(simd, mean);
    let (chunks, tail) = row.as_chunks::<16>();
    let mut total = 0u64;
    let mut acc = u16x8::splat(simd, 0);
    let mut count = 0usize;
    for chunk in chunks {
        let v = u8x16::load_array_ref(simd, chunk);
        acc += (v.max(mean_v) - v.min(mean_v)).pairwise_widening_add();
        count += 1;
        if count == 127 {
            total += u64::from(acc.pairwise_widening_add().reduce_sum());
            acc = u16x8::splat(simd, 0);
            count = 0;
        }
    }
    if !tail.is_empty() {
        let mut buf = [mean; 16];
        buf[..tail.len()].copy_from_slice(tail);
        let v = u8x16::load_array_ref(simd, &buf);
        acc += (v.max(mean_v) - v.min(mean_v)).pairwise_widening_add();
    }
    total + u64::from(acc.pairwise_widening_add().reduce_sum())
}

/// Per-region 1/16 8-bit mean absolute deviations of `plane` around `sums`.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn region_mads<S: fearless_simd::Simd>(
    simd: S,
    plane: &Plane,
    size: PlaneSize,
    sums: &[u32],
) -> Vec<u32> {
    let (width, height) = (size.width().div_ceil(4), size.height().div_ceil(4));
    let (cols, rows) = (width.min(REGIONS), height.min(REGIONS));
    debug_assert_eq!(sums.len(), cols * rows);
    let x_edges: [usize; REGIONS + 1] = core::array::from_fn(|i| region_x_edge(i, width));
    let mut mads = Vec::with_capacity(cols * rows);
    for r in 0..rows {
        let (y0, y1) = (region_y_edge(r, height), region_y_edge(r + 1, height));
        let row_h = y1 - y0;
        let mut areas = [1u64; REGIONS];
        let mut means = [0u8; REGIONS];
        for c in 0..cols {
            let area = ((x_edges[c + 1] - x_edges[c]) * row_h).max(1) as u64;
            areas[c] = area;
            means[c] = ((u64::from(sums[r * cols + c]) + area / 2) / area) as u8;
        }
        let mut sads = [0u64; REGIONS];
        for y in y0..y1 {
            let row = plane.row(y);
            for c in 0..cols {
                sads[c] += row_abs_diff_sum(simd, &row[x_edges[c]..x_edges[c + 1]], means[c]);
            }
        }
        for c in 0..cols {
            let area = areas[c];
            mads.push((((sads[c] << 4) + area / 2) / area) as u32);
        }
    }
    mads
}

/// Per-region 1/16 8-bit `(U, V)` mean values; empty on monochrome frames.
fn region_uv_means(
    backend: Option<splot_core::simd::SimdBackend>,
    frame: &SourceFrame,
) -> Vec<(u16, u16)> {
    let sizes = frame.plane_sizes();
    if sizes.len() < 3 {
        return Vec::new();
    }
    let shift = frame.bit_depth().bits().saturating_sub(8);
    let (w, h) = (
        sizes[1].width().min(sizes[2].width()),
        sizes[1].height().min(sizes[2].height()),
    );
    if w == 0 || h == 0 {
        return Vec::new();
    }
    match frame.planes() {
        SourcePlanes::Eight([_, u, v]) => uv_plane_means(backend, u, v, (w, h), shift),
        SourcePlanes::Ten([_, u, v]) => uv_plane_means(backend, u, v, (w, h), shift),
    }
}

/// Sum of one row segment of `ReconSample` values without intermediate overflow.
#[inline(always)]
fn sum_row_samples<S: fearless_simd::Simd, T: splot_recon::ReconSample>(simd: S, row: &[T]) -> u64 {
    use fearless_simd::{SimdBase as _, SimdIntWiden as _, SimdWiden as _, u8x32, u16x16, u32x8};

    if let Some(bytes) = T::u8_slice(row) {
        let (chunks, tail) = bytes.as_chunks::<32>();
        let mut total = 0u64;
        let mut acc = u16x16::splat(simd, 0);
        let mut count = 0usize;
        for chunk in chunks {
            acc += u8x32::load_array_ref(simd, chunk).pairwise_widening_add();
            count += 1;
            if count == 64 {
                total += u64::from(acc.pairwise_widening_add().reduce_sum());
                acc = u16x16::splat(simd, 0);
                count = 0;
            }
        }
        if !tail.is_empty() {
            let mut buf = [0u8; 32];
            buf[..tail.len()].copy_from_slice(tail);
            acc += u8x32::load_array_ref(simd, &buf).pairwise_widening_add();
        }
        return total + u64::from(acc.pairwise_widening_add().reduce_sum());
    }
    let (chunks, tail) = row.as_chunks::<16>();
    let mut total = 0u64;
    let mut acc = u32x8::splat(simd, 0);
    let mut count = 0usize;
    for chunk in chunks {
        acc += T::lanes(simd, chunk).pairwise_widening_add();
        count += 1;
        if count == 16_384 {
            let (lo, hi) = acc.widen();
            total += (lo + hi).reduce_sum();
            acc = u32x8::splat(simd, 0);
            count = 0;
        }
    }
    if !tail.is_empty() {
        let mut buf = [T::default(); 16];
        buf[..tail.len()].copy_from_slice(tail);
        acc += T::lanes(simd, &buf).pairwise_widening_add();
    }
    let (lo, hi) = acc.widen();
    total + (lo + hi).reduce_sum()
}

fn uv_plane_means<T: splot_recon::ReconSample>(
    backend: Option<splot_core::simd::SimdBackend>,
    (u, us): (&[T], usize),
    (v, vs): (&[T], usize),
    (width, height): (usize, usize),
    shift: u8,
) -> Vec<(u16, u16)> {
    if u.is_empty() || v.is_empty() {
        return Vec::new();
    }
    let (cols, rows) = (width.min(REGIONS), height.min(REGIONS));
    let x_edges: [usize; REGIONS + 1] = core::array::from_fn(|i| region_x_edge(i, width));
    encode_simd!(backend, simd => {
        let mut out = Vec::with_capacity(cols * rows);
        for r in 0..rows {
            let (y0, y1) = (region_y_edge(r, height), region_y_edge(r + 1, height));
            let row_h = y1 - y0;
            let mut su = [0u64; REGIONS];
            let mut sv = [0u64; REGIONS];
            for y in y0..y1 {
                let u_row = &u[y * us..];
                let v_row = &v[y * vs..];
                for c in 0..cols {
                    let range = x_edges[c]..x_edges[c + 1];
                    su[c] += sum_row_samples(simd, &u_row[range.clone()]);
                    sv[c] += sum_row_samples(simd, &v_row[range]);
                }
            }
            for c in 0..cols {
                let area = ((x_edges[c + 1] - x_edges[c]) * row_h).max(1) as u64;
                let norm = |s: u64| {
                    ((((s << 4) >> shift) + area / 2) / area).min(u64::from(u16::MAX)) as u16
                };
                out.push((norm(su[c]), norm(sv[c])));
            }
        }
        out
    })
}

/// The luma sums of a grid of at most [`REGIONS`] regions per side of the
/// quarter level `plane` of a `size` frame. The plane covers whole
/// superblocks, but the sums leave out the copies of the frame edge.
#[inline(always)]
fn region_sums<S: fearless_simd::Simd>(simd: S, plane: &Plane, size: PlaneSize) -> Vec<u32> {
    use fearless_simd::{
        SimdBase as _, SimdCombine as _, SimdInt as _, SimdIntWiden as _, SimdMask as _,
        SimdWiden as _, u8x16, u16x8, u16x16, u32x4, u32x8,
    };

    const BATCH: usize = 128;
    const { assert!(BATCH * u8::MAX as usize <= i16::MAX as usize) };
    let (width, height) = (size.width().div_ceil(4), size.height().div_ceil(4));
    let (cols, rows) = (width.min(REGIONS), height.min(REGIONS));
    let x_edge = |i: usize| region_x_edge(i, width);
    let y_edge = |i: usize| region_y_edge(i, height);
    debug_assert!(plane.width >= width.next_multiple_of(16));
    if width <= REGIONS || width == 16 {
        let mut sums = Vec::with_capacity(rows * cols);
        for r in 0..rows {
            let mut acc = u32x8::splat(simd, 0);
            for y in y_edge(r)..y_edge(r + 1) {
                let v = u8x16::from_slice(simd, &plane.row(y)[..16]);
                let narrow = if width == 16 {
                    v.pairwise_widening_add()
                } else {
                    v.widen().0
                };
                let (a, b) = narrow.widen();
                acc += a.combine(b);
            }
            sums.extend_from_slice(&acc.to_array()[..cols]);
        }
        return sums;
    }
    let mut sums = vec![0; cols * rows];
    let mut columns = vec![0u16; width + 15];
    let index = u16x8::from_fn(simd, |i| i as u16);
    for (r, values) in sums.chunks_exact_mut(cols).enumerate() {
        let bottom = y_edge(r + 1);
        for top in (y_edge(r)..bottom).step_by(BATCH) {
            columns.fill(0);
            for y in top..(top + BATCH).min(bottom) {
                let src = plane.row(y).as_chunks::<16>().0;
                for (sum, samples) in columns.as_chunks_mut::<16>().0.iter_mut().zip(src) {
                    let (lo, hi) = u8x16::load_array_ref(simd, samples).widen();
                    (u16x16::load_array_ref(simd, sum) + lo.combine(hi)).store_array(sum);
                }
            }
            for (c, dst) in values.iter_mut().enumerate() {
                let left = x_edge(c);
                let right = x_edge(c + 1);
                let last = left + (right - left - 1) / 8 * 8;
                let mut acc = u32x4::splat(simd, 0);
                for x in (left..last).step_by(8) {
                    acc += u16x8::from_slice(simd, &columns[x..x + 8])
                        .cast_signed()
                        .pairwise_widening_add()
                        .cast_unsigned();
                }
                let v = u16x8::from_slice(simd, &columns[last..last + 8]);
                let take = index.simd_lt((right - last) as u16);
                acc += (v & take.to_vector().cast_unsigned())
                    .cast_signed()
                    .pairwise_widening_add()
                    .cast_unsigned();
                *dst += acc.reduce_sum();
            }
        }
    }
    sums
}

/// 8x8 half-sample bilinear SAD for horizontal, vertical, or diagonal half-pel phases.
#[inline(always)]
fn halfpel_sad_u8<S: fearless_simd::Simd>(
    simd: S,
    (src, ss): (&[u8], usize),
    (pred, ps): (&[u8], usize),
    hx: bool,
    hy: bool,
) -> u32 {
    use fearless_simd::{SimdBase as _, SimdIntWiden as _, SimdNarrow as _, u8x32, u16x16};

    let avg2 = |a: u8x32<S>, b: u8x32<S>| (a | b) - ((a ^ b) >> 1);
    let mut acc = u16x16::splat(simd, 0);
    for r0 in [0, 4] {
        let s = bytes8x4(simd, &src[r0 * ss..], ss);
        let p00 = bytes8x4(simd, &pred[r0 * ps..], ps);
        let est = match (hx, hy) {
            (true, false) => avg2(p00, bytes8x4(simd, &pred[r0 * ps + 1..], ps)),
            (false, true) => avg2(p00, bytes8x4(simd, &pred[(r0 + 1) * ps..], ps)),
            _ => {
                let p01 = bytes8x4(simd, &pred[r0 * ps + 1..], ps);
                let p10 = bytes8x4(simd, &pred[(r0 + 1) * ps..], ps);
                let p11 = bytes8x4(simd, &pred[(r0 + 1) * ps + 1..], ps);
                let ((al, ah), (cl, ch)) = (p00.widening_add(p01), p10.widening_add(p11));
                ((al + cl + 2) >> 2).relaxed_narrow((ah + ch + 2) >> 2)
            }
        };
        acc += (s.max(est) - s.min(est)).pairwise_widening_add();
    }
    acc.pairwise_widening_add().reduce_sum()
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
    use crate::gop::tests::{change, cut};
    use crate::gop::{GopPlanner, GopStep};
    use splot_recon::BitDepth;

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
        assert_eq!(lookahead.push(&frame(&config, 0, 0, 0), 0), None);
        assert_eq!(lookahead.push(&frame(&config, 1, 4, 0), 1), None);
        let motion = lookahead.motion(1, 0).unwrap();
        assert!(
            motion.iter().filter(|block| block.mv == (-2, 0)).count() >= 18,
            "{motion:?}"
        );
        let change = lookahead.push(&frame(&config, 2, 4, 1), 2);
        assert_eq!(change, Some(cut(2)));
        assert!(lookahead.cut_ratio((2, 1), true) > lookahead.cut_ratio((1, 0), true));
        lookahead.retain_from(2, 2);
        assert!(lookahead.intra(0).is_none() && lookahead.motion(1, 0).is_none());
        assert!(lookahead.motion(2, 1).is_some());
    }

    /// The new frames of a noisy scene predict badly, also after repeats that
    /// predict perfectly: only a change of the scene is a cut. A cut hides no
    /// later one, because the planner can refuse it a key frame. Sources of one
    /// scene differ in their noise.
    #[test]
    fn repeated_frames_of_a_noisy_scene_make_no_cuts() {
        let config = Config::new(128, 128);
        let noisy = [0, 1, 1, 2, 3, 3, 3, 4, 5, 5, 6, 107, 107, 108, 109];
        let still = [0, 0, 0, 0, 100, 100, 100, 100, 100, 100, 100, 200, 200];
        for (sources, noise, expected) in [(&noisy[..], 63, &[11][..]), (&still, 0, &[4, 11])] {
            for preset in [4, 10] {
                let preset = crate::Preset::new(preset).unwrap();
                let mut lookahead = Lookahead::new(&config, preset.params(), None);
                let mut cuts = Vec::new();
                for (pts, &source) in (0..).zip(sources) {
                    let mut state = source + 1;
                    let samples = frame(&config, pts, 0, source / 100).samples();
                    let samples = samples.map(|plane| {
                        let add = |sample| {
                            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                            sample + ((state >> 26) & noise) as u16
                        };
                        plane.into_iter().map(add).collect()
                    });
                    let source = SourceFrame::new(&config, pts, samples).unwrap();
                    cuts.extend(lookahead.push(&source, pts));
                }
                let expected = expected.iter().map(|&at| cut(at));
                assert!(cuts.iter().cloned().eq(expected), "{preset:?}: {cuts:?}");
            }
        }
    }

    /// A pan by more samples than the coarse search covers is no cut.
    #[test]
    fn a_fast_pan_is_no_cut() {
        let config = Config::new(320, 128);
        for preset in [4, 10] {
            let preset = crate::Preset::new(preset).unwrap();
            let mut lookahead = Lookahead::new(&config, preset.params(), None);
            for pts in 0..12 {
                let shift = 24 * pts.max(7) as usize;
                let jump = lookahead.push(&frame(&config, pts, shift, 0), pts);
                assert_eq!(jump, None, "{preset:?}: frame {pts}");
            }
            let coarse = lookahead.cut_ratio((8, 7), true);
            assert!(coarse >= Some(SCENE_CUT_RATIO), "{coarse:?}");
        }
    }

    /// `frame` with its samples at `level / 16` of their value.
    pub(crate) fn dimmed(config: &Config, frame: &SourceFrame, level: usize) -> SourceFrame {
        let planes = frame.samples().map(|plane| {
            let dim = |sample| (usize::from(sample) * level / 16) as u16;
            plane.into_iter().map(dim).collect()
        });
        SourceFrame::new(config, frame.pts(), planes).unwrap()
    }

    #[test]
    fn region_sums_exclude_padding_and_preserve_uneven_edges() {
        for (w, h) in [
            (1usize, 1usize),
            (3, 5),
            (8, 24),
            (11, 19),
            (16, 39),
            (17, 8),
            (129, 27),
            (131, 1031),
            (16, 2056),
            (255, 2056),
        ] {
            let size = PlaneSize::new(4 * w - 3, 4 * h - 1).unwrap();
            let plane = Plane::build(w.next_multiple_of(16), h, 3, |y, row| {
                row.fill(197u8);
                for (x, v) in row[..w].iter_mut().enumerate() {
                    *v = if w == 255 {
                        255
                    } else {
                        (x * 53 + y * 31) as u8
                    };
                }
            });
            let (cols, rows) = (w.min(REGIONS), h.min(REGIONS));
            let mut expected = vec![0u32; rows * cols];
            for y in 0..h {
                for (x, &sample) in plane.row(y)[..w].iter().enumerate() {
                    let col = ((x + 1) * cols - 1) / w;
                    expected[y * rows / h * cols + col] += u32::from(sample);
                }
            }
            assert_eq!(
                encode_simd!(simd => region_sums(simd, &plane, size)),
                expected
            );
        }
    }

    /// Each frame of a fade needs BAWP. The key frame and the frames of a
    /// still picture, a pan and a bright object that comes in do not, and a
    /// row without BAWP asks for none.
    #[test]
    fn only_a_brightness_change_of_the_frame_needs_bawp() {
        let all = [0, 8, 4, 2, 1, 3, 6, 5, 7];
        for ([pan, dim, object], bawp, expected) in [
            ([0, 0, 0], true, &all[..]),
            ([2, 0, 0], true, &all),
            ([0, 0, 10], true, &all),
            ([2, 1, 0], true, &[0]),
            ([2, 1, 0], false, &[]),
        ] {
            let mut config = Config::new(136, 72);
            for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
                config.bit_depth = bit_depth;
                let mut preset = *config.preset.params();
                preset.bawp = bawp;
                let mut lookahead = Lookahead::new(&config, &preset, None);
                for at in 0..9 {
                    let pts = at as u64;
                    let mut source = frame(&config, pts, pan * at, 0).samples();
                    for row in source[0].chunks_mut(136) {
                        row[136 - object * at..].fill(250);
                    }
                    let source = SourceFrame::new(&config, pts, source).unwrap();
                    lookahead.push(&dimmed(&config, &source, 16 - dim * at), pts);
                }
                let mut planner = GopPlanner::new(config.keyint, 8);
                let steps = [1, 8].map(|len| planner.plan(len).unwrap()).concat();
                let plan: Vec<GopFrame> = steps
                    .into_iter()
                    .filter_map(|step| match step {
                        GopStep::Code(frame) => Some(frame),
                        GopStep::ShowExisting { .. } => None,
                    })
                    .collect();
                assert_eq!(lookahead.steady_frames(&plan, None), expected);
            }
        }
    }

    /// [`frame`] of `scene` at `level / 16` of its brightness. [`BLEND`] is the
    /// mean of the scenes 0 and 1000.
    pub(crate) fn shot(
        config: &Config,
        pts: u64,
        shift: usize,
        (scene, level): (u32, usize),
    ) -> SourceFrame {
        if scene != BLEND {
            return dimmed(config, &frame(config, pts, shift, scene), level);
        }
        let [mut first, second] = [0, 1000].map(|scene| frame(config, pts, shift, scene).samples());
        for (first, second) in first.iter_mut().flatten().zip(second.iter().flatten()) {
            *first = first.midpoint(*second);
        }
        SourceFrame::new(config, pts, first).unwrap()
    }

    pub(crate) const BLEND: u32 = u32::MAX;

    /// A cut is a flash when a later frame continues the scene before the cut
    /// better than the flash: scene 368 predicts badly from scene 0, but not so
    /// badly that its second frame is a cut too. A scene starts after a frame
    /// that blends it with the scene before. Dropping the planned frames changes
    /// nothing, nor does a pan that only the full search follows.
    #[test]
    fn later_frames_show_flashes_and_blended_cuts() {
        let config = Config::new(128, 128);
        let flash = |end| change(6..end, ChangeKind::Return, 0);
        let late = change(6..7, ChangeKind::Cut, 1);
        for (scenes, expected) in [
            (&[368, 368, 368][..], &[cut(6)][..]),
            (&[1, 0, 0], &[cut(6), flash(7)]),
            (&[1, 1, 1, 0, 0], &[cut(6), flash(9)]),
            (&[1; 16], &[cut(6)]),
            (&[1, 1, 1, 368, 368], &[cut(6), cut(9)]),
            (&[BLEND, 1000, 1000, 1000], &[cut(6), late]),
        ] {
            for (drops, preset, pan) in [(false, 6, 2), (true, 6, 2), (true, 8, 12)] {
                let preset = crate::Preset::new(preset).unwrap();
                let mut lookahead = Lookahead::new(&config, preset.params(), None);
                let mut changes = Vec::new();
                for (pts, &scene) in (0..).zip([0; 6].iter().chain(scenes)) {
                    let frame = shot(
                        &config,
                        pts,
                        66 + pan * (pts as usize).saturating_sub(5),
                        (scene, 16),
                    );
                    changes.extend(lookahead.push(&frame, pts));
                    if drops {
                        lookahead.retain_from(pts, pts);
                    }
                }
                assert_eq!(changes, expected, "{scenes:?} pan {pan}");
            }
        }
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
        assert_eq!(lookahead.cut_ratio((1, 1), true), Some(0));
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
            pd_window: crate::preset::Levels::all(u8::MAX),
            ..*config.preset.params()
        };
        let prune_only = PresetParams {
            hme_ref_prune: 4,
            ..off
        };
        let window_only = PresetParams {
            pd_window: crate::preset::Levels::all(2),
            ..off
        };
        for (preset, kept) in [
            (off, false),
            (*config.preset.params(), true),
            (prune_only, true),
            (window_only, true),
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
        let setup = |threads: usize| {
            let pool = (threads > 1).then(|| {
                WorkerPool::new(splot_parallel::ThreadCount::from_count_or_auto(threads)).unwrap()
            });
            let mut lookahead = Lookahead::new(&config, config.preset.params(), pool);
            for (index, src) in frames.iter().enumerate() {
                lookahead.push(src, index as u64);
            }
            assert!(!lookahead.motion.contains_key(&(8, 0)));
            assert!(lookahead.kept_motion((8, 0)).is_none());
            lookahead
        };
        let run = |threads: usize| {
            let mut lookahead = setup(threads);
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
            assert_eq!(
                hits > 0,
                threads > 1,
                "worker-pool execution for threads={threads}"
            );
            assert!(
                lookahead.motion.contains_key(&(8, 0)) && lookahead.kept_motion((8, 0)).is_some(),
                "prefetch_pairs must populate both motion and fields caches"
            );
            pairs
                .iter()
                .copied()
                .filter(|&(_, r)| r < 9)
                .map(|(c, r)| {
                    let blocks = lookahead.motion(c, r).unwrap().to_vec();
                    let field = lookahead.kept_motion((c, r)).unwrap();
                    let levels: Vec<_> = (0..4).map(|size| field.blocks(size).1.to_vec()).collect();
                    ((c, r), blocks, levels)
                })
                .collect::<Vec<_>>()
        };
        let baseline = run(1);
        assert_eq!(run(2), baseline);
        assert_eq!(run(8), baseline);

        let mut direct = setup(2);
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

    #[test]
    fn contrast_chroma_mv_partial_fades_and_last_coded_ref_regions() {
        let make_frame = |cfg: &Config, pts: u64, y_fn: &dyn Fn(usize, usize) -> u16, uv: u16| {
            let sizes = cfg.plane_sizes().unwrap();
            let y = (0..sizes[0].height())
                .flat_map(|r| (0..sizes[0].width()).map(move |c| y_fn(c, r)))
                .collect();
            let planes = if sizes.len() == 3 {
                [
                    y,
                    vec![uv; sizes[1].width() * sizes[1].height()],
                    vec![uv; sizes[2].width() * sizes[2].height()],
                ]
            } else {
                [y, Vec::new(), Vec::new()]
            };
            SourceFrame::new(cfg, pts, planes).unwrap()
        };

        let mut cfg = Config::new(136, 72);
        let mut preset = *cfg.preset.params();
        preset.bawp = true;

        let mut contrast_la = Lookahead::new(&cfg, &preset, None);
        contrast_la.push(
            &make_frame(
                &cfg,
                0,
                &|x, y| if (x + y).is_multiple_of(8) { 168 } else { 88 },
                128,
            ),
            0,
        );
        contrast_la.push(
            &make_frame(
                &cfg,
                1,
                &|x, y| if (x + y).is_multiple_of(8) { 148 } else { 108 },
                128,
            ),
            1,
        );
        assert!(contrast_la.brightness_changes(1, 0));

        let mut chroma_la = Lookahead::new(&cfg, &preset, None);
        chroma_la.push(&make_frame(&cfg, 0, &|_, _| 128, 128), 0);
        chroma_la.push(&make_frame(&cfg, 1, &|_, _| 128, 134), 1);
        assert!(chroma_la.brightness_changes(1, 0));

        cfg.chroma = splot_recon::PixelFormat::Monochrome;
        let mut mono_la = Lookahead::new(&cfg, &preset, None);
        mono_la.push(&make_frame(&cfg, 0, &|_, _| 128, 128), 0);
        mono_la.push(&make_frame(&cfg, 1, &|_, _| 128, 134), 1);
        assert!(!mono_la.brightness_changes(1, 0));
        cfg.chroma = splot_recon::PixelFormat::Yuv420;

        let mut partial_la = Lookahead::new(&cfg, &preset, None);
        let f0 = make_frame(&cfg, 0, &|x, y| ((x * 7 + y * 5) % 80 + 80) as u16, 128);
        let f2 = make_frame(
            &cfg,
            2,
            &|x, y| {
                let s = (x * 7 + y * 5) % 80 + 80;
                if y < 44 {
                    (s * 9 / 10) as u16
                } else {
                    s as u16
                }
            },
            128,
        );
        partial_la.push(&f0, 0);
        partial_la.push(
            &make_frame(&cfg, 1, &|x, y| ((x * 7 + y * 5) % 80 + 80) as u16, 128),
            1,
        );
        partial_la.push(&f2, 2);
        assert!(!partial_la.brightness_changes(2, 0));
        assert!(partial_la.motion(2, 0).is_some());
        assert!(partial_la.brightness_changes(2, 0));

        let mut retained = Lookahead::new(&cfg, &preset, None);
        retained.push(&make_frame(&cfg, 0, &|_, _| 160, 128), 0);
        retained.push(&make_frame(&cfg, 1, &|_, _| 160, 128), 1);
        retained.push(&make_frame(&cfg, 2, &|_, _| 120, 128), 2);
        retained.retain_from(2, 2);
        assert!(retained.frame(0).is_none());
        assert!(retained.brightness_changes(2, 0));
        assert!(!retained.brightness_changes(1, 0));
    }

    fn pattern_sample(idx: usize, mode: usize, max: u16, seed: u32) -> u16 {
        match mode {
            0 => 0,
            1 => max,
            2 => {
                if idx.is_multiple_of(2) {
                    0
                } else {
                    max
                }
            }
            _ => {
                let x = (idx as u32)
                    .wrapping_mul(1_664_525)
                    .wrapping_add(seed.wrapping_mul(1_013_904_223) | 1);
                ((x ^ (x >> 13)) % (u32::from(max) + 1)) as u16
            }
        }
    }

    fn block8_sum_scalar(plane: &[u8], stride: usize) -> u32 {
        (0..BLOCK)
            .flat_map(|y| plane[y * stride..y * stride + BLOCK].iter())
            .map(|&s| u32::from(s))
            .sum()
    }

    fn halfpel_sad_u8_scalar(
        (src, ss): (&[u8], usize),
        (pred, ps): (&[u8], usize),
        hx: bool,
        hy: bool,
    ) -> u32 {
        let mut sad = 0u32;
        for r in 0..BLOCK {
            let s_row = &src[r * ss..r * ss + BLOCK];
            let p0 = &pred[r * ps..=r * ps + BLOCK];
            let p1 = &pred[(r + 1) * ps..=(r + 1) * ps + BLOCK];
            for c in 0..BLOCK {
                let est = match (hx, hy) {
                    (true, false) => (u16::from(p0[c]) + u16::from(p0[c + 1]) + 1) >> 1,
                    (false, true) => (u16::from(p0[c]) + u16::from(p1[c]) + 1) >> 1,
                    _ => {
                        (u16::from(p0[c])
                            + u16::from(p0[c + 1])
                            + u16::from(p1[c])
                            + u16::from(p1[c + 1])
                            + 2)
                            >> 2
                    }
                } as u8;
                sad += u32::from(s_row[c].abs_diff(est));
            }
        }
        sad
    }

    fn region_mads_scalar(plane: &Plane, size: PlaneSize, sums: &[u32]) -> Vec<u32> {
        let (width, height) = (size.width().div_ceil(4), size.height().div_ceil(4));
        let (cols, rows) = (width.min(REGIONS), height.min(REGIONS));
        let mut mads = Vec::with_capacity(cols * rows);
        for r in 0..rows {
            let (y0, y1) = (region_y_edge(r, height), region_y_edge(r + 1, height));
            for c in 0..cols {
                let (x0, x1) = (region_x_edge(c, width), region_x_edge(c + 1, width));
                let area = ((x1 - x0) * (y1 - y0)).max(1) as u64;
                let mean = ((u64::from(sums[r * cols + c]) + area / 2) / area) as u8;
                let sad: u64 = (y0..y1)
                    .flat_map(|y| plane.row(y)[x0..x1].iter())
                    .map(|&s| u64::from(s.abs_diff(mean)))
                    .sum();
                mads.push((((sad << 4) + area / 2) / area) as u32);
            }
        }
        mads
    }

    fn uv_plane_means_scalar<T: Copy + Into<u64>>(
        (u, us): (&[T], usize),
        (v, vs): (&[T], usize),
        (width, height): (usize, usize),
        shift: u8,
    ) -> Vec<(u16, u16)> {
        if u.is_empty() || v.is_empty() {
            return Vec::new();
        }
        let (cols, rows) = (width.min(REGIONS), height.min(REGIONS));
        let mut out = Vec::with_capacity(cols * rows);
        for r in 0..rows {
            let (y0, y1) = (region_y_edge(r, height), region_y_edge(r + 1, height));
            for c in 0..cols {
                let (x0, x1) = (region_x_edge(c, width), region_x_edge(c + 1, width));
                let area = ((x1 - x0) * (y1 - y0)).max(1) as u64;
                let (mut su, mut sv) = (0u64, 0u64);
                for y in y0..y1 {
                    for (&ua, &va) in u[y * us + x0..y * us + x1]
                        .iter()
                        .zip(&v[y * vs + x0..y * vs + x1])
                    {
                        su += ua.into();
                        sv += va.into();
                    }
                }
                let norm = |s: u64| {
                    ((((s << 4) >> shift) + area / 2) / area).min(u64::from(u16::MAX)) as u16
                };
                out.push((norm(su), norm(sv)));
            }
        }
        out
    }

    #[test]
    fn block8_sum_and_halfpel_sad_match_scalar_oracles() {
        let backend = Some(crate::test_simd_backend());
        for stride in [8usize, 9, 17, 32] {
            for mode in 0..4 {
                let buf: Vec<u8> = (0..BLOCK * stride)
                    .map(|i| pattern_sample(i, mode, 255, stride as u32) as u8)
                    .collect();
                let got = encode_simd!(backend, simd => block8_sum(simd, &buf, stride));
                assert_eq!(got, block8_sum_scalar(&buf, stride));
            }
        }
        for &(ss, ps) in &[(8usize, 9usize), (11, 13), (17, 25)] {
            for sm in 0..4 {
                for pm in 0..4 {
                    let src: Vec<u8> = (0..BLOCK * ss)
                        .map(|i| pattern_sample(i, sm, 255, ss as u32) as u8)
                        .collect();
                    let pred: Vec<u8> = (0..(BLOCK + 1) * ps)
                        .map(|i| pattern_sample(i, pm, 255, ps as u32 + 7) as u8)
                        .collect();
                    for &(hx, hy) in &[(true, false), (false, true), (true, true)] {
                        let got = encode_simd!(
                            backend,
                            simd => halfpel_sad_u8(simd, (&src, ss), (&pred, ps), hx, hy)
                        );
                        let exp = halfpel_sad_u8_scalar((&src, ss), (&pred, ps), hx, hy);
                        assert_eq!(got, exp, "ss={ss} ps={ps} sm={sm} pm={pm} h=({hx},{hy})");
                    }
                }
            }
        }
        let cfg = Config::new(128, 128);
        let mut la = Lookahead::with_backend(&cfg, cfg.preset.params(), None, backend);
        let base = frame(&cfg, 0, 0, 0);
        let base_planes = base.samples();
        let half_y: Vec<u16> = (0..128)
            .flat_map(|y| {
                let y1 = (y + 1).min(127);
                let base_y = &base_planes[0];
                (0..128).map(move |x| {
                    let x1 = (x + 1).min(127);
                    (base_y[y * 128 + x]
                        + base_y[y * 128 + x1]
                        + base_y[y1 * 128 + x]
                        + base_y[y1 * 128 + x1]
                        + 2)
                        >> 2
                })
            })
            .collect();
        let half = SourceFrame::new(
            &cfg,
            1,
            [half_y, base_planes[1].clone(), base_planes[2].clone()],
        )
        .unwrap();
        la.push(&base, 0);
        la.push(&half, 1);
        assert!(la.has_dominant_frac_motion(1, 0));
        assert!(la.motion(1, 0).is_some());
        assert!(la.has_dominant_frac_motion(1, 0));
        let int_shift = frame(&cfg, 2, 2, 0);
        la.push(&int_shift, 2);
        assert!(!la.has_dominant_frac_motion(2, 0));
    }

    #[test]
    fn region_mads_match_scalar_oracle() {
        let backend = Some(crate::test_simd_backend());
        let dims = [
            (1usize, 1usize),
            (7, 3),
            (8, 8),
            (9, 9),
            (15, 17),
            (16, 33),
            (17, 1),
            (31, 9),
            (33, 17),
            (65, 33),
            (16_400, 1),
        ];
        for (w, h) in dims {
            let size = PlaneSize::new(4 * w - 3, 4 * h - 1).unwrap();
            let modes: &[usize] = if w > 1000 { &[3] } else { &[0, 1, 2, 3] };
            for &mode in modes {
                let plane = Plane::build(w.next_multiple_of(16), h, 3, |y, row| {
                    row.fill(197u8);
                    for (x, v) in row[..w].iter_mut().enumerate() {
                        *v = pattern_sample(y * w + x, mode, 255, (w + h) as u32) as u8;
                    }
                });
                let (sums, mads) = encode_simd!(backend, simd => {
                    let s = region_sums(simd, &plane, size);
                    let m = region_mads(simd, &plane, size, &s);
                    (s, m)
                });
                assert_eq!(
                    mads,
                    region_mads_scalar(&plane, size, &sums),
                    "w={w} h={h} mode={mode}"
                );
            }
        }
    }

    fn check_uv_plane_means_oracle<T: splot_recon::ReconSample + Into<u64>>(
        backend: Option<splot_core::simd::SimdBackend>,
        shift: u8,
        max: u16,
        cast: fn(u16) -> T,
    ) {
        let dims = [
            (1usize, 1usize),
            (7, 3),
            (8, 8),
            (9, 9),
            (15, 17),
            (16, 3),
            (17, 8),
            (31, 9),
            (32, 17),
            (33, 1),
            (65, 17),
            (16_800, 1),
        ];
        for (w, h) in dims {
            let (us, vs) = (w + 3, w + 7);
            let modes: &[usize] = if w > 1000 { &[3] } else { &[0, 1, 2, 3] };
            for &mode in modes {
                let mut u = vec![cast(max); h * us];
                let mut v = vec![cast(max); h * vs];
                for y in 0..h {
                    for x in 0..w {
                        u[y * us + x] = cast(pattern_sample(y * w + x, mode, max, w as u32 + 1));
                        v[y * vs + x] = cast(pattern_sample(y * w + x, mode, max, h as u32 + 19));
                    }
                }
                let got = uv_plane_means(backend, (&u, us), (&v, vs), (w, h), shift);
                let exp = uv_plane_means_scalar((&u, us), (&v, vs), (w, h), shift);
                assert_eq!(got, exp, "w={w} h={h} mode={mode} shift={shift}");
            }
        }
    }

    #[test]
    fn uv_plane_means_match_scalar_oracle_8bit_and_10bit() {
        let backend = Some(crate::test_simd_backend());
        check_uv_plane_means_oracle::<u8>(backend, 0, 255, |x| x as u8);
        check_uv_plane_means_oracle::<u16>(backend, 2, 1023, |x| x);
    }
}
