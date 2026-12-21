// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Motion estimation of single-reference inter leaves.
//!
//! The luma reconstruction of each reference, and the source luma, become
//! pyramids of 2x2-average levels, built once per frame. A block search starts
//! at the coarsest level its size allows: it scores the seed vectors, searches
//! the preset's range scaled to that level around the best one, and refines
//! by two samples per finer level. Sub-pixel refinement then tries the half,
//! quarter and eighth positions the preset's depth allows around the best
//! vector with the decoder's own interpolation (§ 7.11.3.3 parameters from the
//! facade, `splot_recon` kernels), scored by SATD. Every score adds an
//! approximate vector rate. Compound candidates reuse the single-reference
//! results; they are ranked by the SATD of the averaged predictions of their
//! two lists. The search predicts with `EIGHTTAP`; a block's final vectors
//! then score every switchable filter.

use std::cell::RefCell;

use crate::encoder_syntax::{IntraTileSyntax, MotionVector};
use splot_recon::{InterpolationFilter, PlaneSlice, subpel_predict_block_strided_into_with};

use std::sync::Arc;

use fearless_simd::{Level, Simd, SimdBase, SimdCombine, SimdWiden, dispatch, u16x8, u32x4, u32x8};

use crate::hme::{FrameMotion, Plane};
use crate::intra_frame::PaddedSource;
use crate::kernels::motion::{Motion, rounded_half_row};
use crate::kernels::{BlockDims, kernels};
use crate::preset::{PresetContext, PresetParams};
use crate::rd::{Bits, Lambda, log2_q8};
use crate::screen::InterHashIndex;
use crate::tile_writer::{Result, TileWriterError};

/// Coarse pyramid levels below full resolution.
const MAX_LEVEL: usize = 2;
/// Reference samples kept past each frame edge at full resolution: a 64-sample
/// block plus margin. A vector whose block reaches further out is not
/// searched, so a 128-sample leaf near a frame edge searches fewer vectors.
const EDGE: usize = 80;
/// Full samples, in `1/8` units.
const FULL: i32 = 8;
/// `1 << SCALE_SUBPEL_BITS`: unscaled § 7.13.3.18 step per sample.
const SCALE_ONE: i32 = 1 << 10;
/// The four cardinal neighbour offsets, `(row, col)`.
const CARDINAL: [(i32, i32); 4] = [(-1, 0), (1, 0), (0, -1), (0, 1)];
/// The eight neighbours of a sub-pixel refinement step, `(row, col)`.
pub(crate) const NEIGHBOURS: [(i32, i32); 8] = [
    (-1, -1),
    (-1, 0),
    (-1, 1),
    (0, -1),
    (0, 1),
    (1, -1),
    (1, 0),
    (1, 1),
];

#[derive(Default)]
pub(crate) struct MotionRefSlotCache {
    pub(crate) luma: std::sync::OnceLock<(usize, Arc<Plane<u16>>)>,
    pub(crate) screen_hashes: std::sync::OnceLock<Arc<crate::screen::StaticRefHashTables>>,
}

/// Full-resolution luma plane with optional half- and quarter-resolution levels.
struct Pyramid {
    full: Arc<Plane<u16>>,
    coarse: Option<[Plane<u16>; MAX_LEVEL]>,
    scaled: bool,
}

impl Pyramid {
    fn build(full: Arc<Plane<u16>>, build_coarse: bool) -> Self {
        let coarse = build_coarse.then(|| {
            let half = half_level(&full, (EDGE >> 1) + 4);
            let quarter = half_level(&half, (EDGE >> 2) + 4);
            [half, quarter]
        });
        Self {
            full,
            coarse,
            scaled: false,
        }
    }

    fn build_scaled(full: Arc<Plane<u16>>, build_coarse: bool, scaled: bool) -> Self {
        Self {
            scaled,
            ..Self::build(full, build_coarse)
        }
    }

    fn level(&self, level: usize) -> Option<&Plane<u16>> {
        match level {
            0 => Some(&self.full),
            1..=MAX_LEVEL => self.coarse.as_ref().map(|levels| &levels[level - 1]),
            _ => None,
        }
    }

    fn max_level(&self) -> usize {
        if self.coarse.is_some() { MAX_LEVEL } else { 0 }
    }
}

/// Whether `fast_me` at full-pel `range` builds half- and quarter-resolution
/// pyramids.
const fn builds_pyramid(fast_me: u8, range: i32) -> bool {
    fast_me == 0 || (fast_me == 1 && range > 16)
}

fn half_level(source: &Plane<u16>, pad: usize) -> Plane<u16> {
    Plane::build(
        source.width.div_ceil(2),
        source.height.div_ceil(2),
        pad,
        |y, out| {
            let top = source.row(2 * y);
            let bottom = source.row((2 * y + 1).min(source.height - 1));
            rounded_half_row(top, bottom, out);
        },
    )
}

/// The motion search state of one frame.
pub(crate) struct MotionSearch {
    references: Vec<Pyramid>,
    source: Pyramid,
    range: i32,
    /// The preset's sub-pel depth, capped at the frame's vector precision:
    /// a finer position would not be codable.
    subpel_depth: u8,
    /// The frame's `NEWMV` difference step in `1/8` samples.
    mv_step: u32,
    /// `sqrt(lambda)` in Q8, the SAD-domain multiplier of a bit.
    sad_lambda_q8: u64,
    /// The lookahead's open-loop motion against each list reference, where
    /// it has some.
    open_loop: Vec<Option<Arc<FrameMotion>>>,
    /// [`PresetParams::me_seeds`], [`PresetParams::compound_skip_sad`], and
    /// [`PresetParams::fast_me`].
    me_seeds: u32,
    compound_skip_sad: u64,
    fast_me: u8,
    hash_index: Option<InterHashIndex>,
}

/// The open-loop view of one leaf against one reference: the vectors of its
/// square, the parent and the four children, and the SAD and sample count of
/// its square.
struct OpenLoopLeaf {
    seeds: [Option<MotionVector>; 6],
    sad: u32,
    samples: u32,
}

thread_local! {
    /// The two predictions and their average that SATD queries reuse; tiles
    /// share one [`MotionSearch`] across threads.
    static PREDICTIONS: RefCell<[Vec<u16>; 3]> = RefCell::default();
}

/// Runs `f` on this thread's prediction buffers, or on new ones if they are
/// in use.
fn with_predictions<T>(f: impl FnOnce(&mut [Vec<u16>; 3]) -> T) -> T {
    PREDICTIONS.with(|cell| match cell.try_borrow_mut() {
        Ok(mut buffers) => f(&mut buffers),
        Err(_) => f(&mut Default::default()),
    })
}

impl MotionSearch {
    /// The pyramids of every reference of the frame `syntax` codes and of
    /// `source`; `None` in an intra frame.
    pub(crate) fn new(
        syntax: &IntraTileSyntax,
        source: &PaddedSource,
        (preset, context): (&PresetParams, PresetContext),
        lambda: Lambda,
        open_loop: Vec<Option<Arc<FrameMotion>>>,
    ) -> Result<Option<Self>> {
        Self::new_cached(syntax, source, (preset, context), lambda, open_loop, None)
    }

    pub(crate) fn new_cached(
        syntax: &IntraTileSyntax,
        source: &PaddedSource,
        (preset, context): (&PresetParams, PresetContext),
        lambda: Lambda,
        open_loop: Vec<Option<Arc<FrameMotion>>>,
        ref_caches: Option<&crate::encoder_syntax::EncoderReferences>,
    ) -> Result<Option<Self>> {
        if syntax.reference_count() == 0 {
            return Ok(None);
        }
        let range = i32::from(preset.motion_range.at(context));
        let fast_me = preset.fast_me.at(context);
        let build_coarse = builds_pyramid(fast_me, range);
        let (luma, stride, width, height) = source.luma();
        let (vis_w, vis_h) = source.visible_luma()?;
        let ref_cap = if preset.fast_md.at(context) >= 2 {
            if syntax.ref_backward_mask() == 0 && !(preset.palette || preset.fsc) {
                1
            } else {
                syntax.reference_count().min(2)
            }
        } else {
            syntax.reference_count()
        };
        let pad = if fast_me >= 3 && !build_coarse && !(preset.palette && preset.fsc) {
            usize::try_from(range + 8).unwrap_or(EDGE).min(EDGE)
        } else {
            EDGE
        };
        let mut ref_shift = 9u8;
        let mut references = Vec::with_capacity(ref_cap);
        let mut slot_caches = Vec::with_capacity(ref_cap);
        for ref_frame in 0..ref_cap {
            let cache = ref_caches.and_then(|r| {
                let slot = syntax.ref_slot(ref_frame)?;
                r.ref_slot_cache(slot)
            });
            let (base, scaled) = syntax.with_luma_subpel(
                ref_frame,
                (0, 0, 8, 8),
                (MotionVector::default(), InterpolationFilter::EightTap),
                |view: &PlaneSlice<'_, u16>, params| {
                    ref_shift = params.bit_depth.bits() + 1;
                    if params.step_x == SCALE_ONE
                        && params.step_y == SCALE_ONE
                        && view.width() >= vis_w
                        && view.height() >= vis_h
                    {
                        if let Some((cached_pad, cached_plane)) =
                            cache.as_ref().and_then(|c| c.luma.get())
                            && *cached_pad == pad
                        {
                            return Ok::<_, TileWriterError>((Arc::clone(cached_plane), false));
                        }
                        let built = Arc::new(Plane::build_from_rows(
                            view.width(),
                            view.height(),
                            pad,
                            |y| view.row(y),
                        ));
                        if let Some(c) = &cache {
                            let _ = c.luma.set((pad, Arc::clone(&built)));
                        }
                        Ok((built, false))
                    } else {
                        Ok((
                            Arc::new(resample_scaled_reference(view, params, (vis_w, vis_h))?),
                            true,
                        ))
                    }
                },
            )??;
            references.push(Pyramid::build_scaled(base, build_coarse, scaled));
            slot_caches.push(cache);
        }
        let mv_step = syntax.mv_step().unsigned_abs();
        let source = if build_coarse {
            Pyramid::build(
                Arc::new(Plane::build_from_rows(width, height, 0, |y| {
                    &luma[y * stride..][..width]
                })),
                true,
            )
        } else {
            Pyramid::build(
                Arc::new(Plane::from_strided(luma, stride, width, height)),
                false,
            )
        };
        let hash_index = (preset.palette && preset.fsc)
            .then(|| {
                let refs: Vec<_> = references
                    .iter()
                    .enumerate()
                    .map(|(i, r)| {
                        (
                            &*r.full,
                            r.scaled,
                            slot_caches[i].as_deref().map(|c| &c.screen_hashes),
                        )
                    })
                    .collect();
                InterHashIndex::build_with_cache(
                    &source.full,
                    &refs,
                    fast_me <= 1 && preset.min_block_log2.at(context) <= 2,
                    ref_shift,
                    preset.fast_md.at(context) >= 2
                        && (context.frame == crate::preset::FrameKind::Leaf || fast_me >= 3),
                )
            })
            .flatten();
        Ok(Some(Self {
            references,
            source,
            range,
            subpel_depth: preset.subpel_depth.min(3 - mv_step.ilog2().min(3) as u8),
            mv_step,
            sad_lambda_q8: lambda.sse_per_bit_q16().isqrt(),
            open_loop,
            me_seeds: u32::from(preset.me_seeds),
            compound_skip_sad: u64::from(preset.compound_skip_sad),
            fast_me,
            hash_index,
        }))
    }

    /// The open-loop view of luma `block` against list reference
    /// `ref_frame`; `None` without lookahead motion for the pair.
    fn open_loop_leaf(
        &self,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
    ) -> Option<OpenLoopLeaf> {
        leaf_view(self.open_loop.get(ref_frame)?.as_ref()?, block)
    }

    /// The lookahead open-loop motion fields stored for each list reference.
    pub(crate) fn open_loop(&self) -> &[Option<Arc<FrameMotion>>] {
        &self.open_loop
    }

    /// Co-located SAD between `source` and `ref 0` over `(left, top, width, height)`.
    pub(crate) fn colocated_sad(
        &self,
        (left, top, width, height): (usize, usize, usize, usize),
    ) -> Option<u64> {
        let reference = &self.references.first()?.full;
        let dims = BlockDims::new(width, height).ok()?;
        let (sx, sy) = (left as i32, top as i32);
        let src = self.source.full.block(sx, sy, width, height)?;
        let pred = reference.block(sx, sy, width, height)?;
        Some(u64::from(kernels().sad(
            src,
            self.source.full.stride,
            pred,
            reference.stride,
            dims,
        )))
    }

    #[cfg(test)]
    pub(crate) fn max_pyramid_level(&self) -> usize {
        self.source.max_level()
    }

    #[cfg(test)]
    pub(crate) fn probe_fast_subpel(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        mv: MotionVector,
        pred: MotionVector,
        vertical_axis: bool,
    ) -> Result<MotionVector> {
        self.fast_subpel(syntax, ref_frame, block, mv, pred, vertical_axis)
    }

    /// Whether `block` skips the compound search: one reference with
    /// lookahead motion predicts its square with a mean open-loop SAD per
    /// sample of at most [`PresetParams::compound_skip_sad`] / 16.
    pub(crate) fn skips_compound(&self, block: (usize, usize, usize, usize)) -> bool {
        predicts_alone(&self.open_loop, self.compound_skip_sad, block)
    }

    /// Bitmask of active references that survive coarse open-loop and pyramid
    /// SAD pruning at luma `block`. Keeps every unmeasured reference, the best
    /// past and best future references when available, and any other reference
    /// whose coarse SAD is within `margin` sixteenths of the overall best SAD.
    #[cold]
    #[inline(never)]
    pub(crate) fn hme_ref_mask(
        &self,
        block: (usize, usize, usize, usize),
        all_mvs: &[crate::encoder_syntax::SingleMvs],
        bru_ref: Option<usize>,
        backward_mask: u16,
        margin: u8,
    ) -> u16 {
        let count = all_mvs.len().min(self.references.len()).min(16);
        if margin == 0 || count <= 1 {
            return u16::MAX;
        }
        if count == 2 && bru_ref.is_none() && (backward_mask & 1) != ((backward_mask >> 1) & 1) {
            return u16::MAX;
        }
        let (left, top, width, height) = block;
        let coarse =
            (width.min(height).ilog2().saturating_sub(2) as usize).min(self.source.max_level());
        let Ok(dims) = BlockDims::new(width >> coarse, height >> coarse) else {
            return u16::MAX;
        };
        let (sx, sy) = ((left >> coarse) as i32, (top >> coarse) as i32);
        let Some(source) = self.source.level(coarse) else {
            return u16::MAX;
        };
        let Some(src) = source.block(sx, sy, dims.width(), dims.height()) else {
            return u16::MAX;
        };
        let scale = FULL << coarse;
        let mut sads = [None; 16];
        for (ref_frame, mvs) in all_mvs.iter().take(count).enumerate() {
            if bru_ref == Some(ref_frame) {
                continue;
            }
            let Some(candidate) = self.references[ref_frame].level(coarse) else {
                continue;
            };
            let mut positions = [(0i32, 0i32); 6];
            let mut len = 0usize;
            let mut push = |mv: MotionVector| {
                let pos = (mv.col.div_euclid(scale), mv.row.div_euclid(scale));
                if !positions[..len].contains(&pos) && len < positions.len() {
                    positions[len] = pos;
                    len += 1;
                }
            };
            if let Some(mv) = self
                .open_loop_leaf(ref_frame, block)
                .and_then(|leaf| leaf.seeds[0])
            {
                push(mv);
            }
            push(mvs.global);
            for &mv in mvs.near.iter().take(2) {
                push(mv);
            }
            if let Some(index) = self.hash_index.as_ref() {
                for &(dx, dy) in index.dominant(ref_frame).iter().take(2) {
                    push(MotionVector {
                        row: dy * FULL,
                        col: dx * FULL,
                    });
                }
            }
            let mut best: Option<u32> = None;
            for &(dx, dy) in &positions[..len] {
                if let Some(pred) = candidate.block(sx + dx, sy + dy, dims.width(), dims.height()) {
                    let sad = kernels().sad(src, source.stride, pred, candidate.stride, dims);
                    best = Some(best.map_or(sad, |current| current.min(sad)));
                }
            }
            sads[ref_frame] = best;
        }
        select_hme_refs(&sads[..count], backward_mask, margin)
    }

    fn hash_search_cost(
        &self,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        pred: MotionVector,
    ) -> Option<((i32, i32), u64, u32)> {
        let index = self.hash_index.as_ref()?;
        let reference = self.references.get(ref_frame)?;
        let rate = |col: i32, row: i32| self.rate(MotionVector { row, col }, pred);
        index.search(&self.source.full, &reference.full, ref_frame, block, &rate)
    }

    /// The vector, in `1/8` samples, that predicts the luma `block` (`left,
    /// top, width, height`) best from list reference `ref_frame`, starting
    /// from `seeds`; its rate is approximated as a difference from `pred`.
    pub(crate) fn search(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        seeds: &[MotionVector],
        pred: MotionVector,
    ) -> Result<MotionVector> {
        let pred_mv = pred;
        let reference = self
            .references
            .get(ref_frame)
            .ok_or(TileWriterError::Unsupported("reference index"))?;
        let open_loop = (self.me_seeds > 0)
            .then(|| self.open_loop_leaf(ref_frame, block))
            .flatten();
        if self.fast_me >= 2 || (self.fast_me == 1 && self.source.max_level() == 0) {
            let ((dx, dy), vertical_axis, _, exact) = self.fast_fullpel_capped(
                (&reference.full, Some(ref_frame)),
                block,
                seeds,
                open_loop.as_ref(),
                pred,
                16,
            );
            let mv = MotionVector {
                row: dy * FULL,
                col: dx * FULL,
            };
            if exact {
                return Ok(mv);
            }
            return self.fast_subpel(syntax, ref_frame, block, mv, pred, vertical_axis);
        }
        let (left, top, width, height) = block;
        let coarse =
            (width.min(height).ilog2().saturating_sub(2) as usize).min(self.source.max_level());
        let cost = |level: usize, (dx, dy): (i32, i32)| -> Option<u64> {
            let dims = BlockDims::new(width >> level, height >> level).ok()?;
            let (sx, sy) = ((left >> level) as i32, (top >> level) as i32);
            let source = self.source.level(level)?;
            let candidate = reference.level(level)?;
            let sad = kernels().sad(
                source.block(sx, sy, dims.width(), dims.height())?,
                source.stride,
                candidate.block(sx + dx, sy + dy, dims.width(), dims.height())?,
                candidate.stride,
                dims,
            );
            let mv = MotionVector {
                row: (dy * FULL) << level,
                col: (dx * FULL) << level,
            };
            Some(u64::from(sad) + self.rate(mv, pred))
        };
        let at_level = |mv: MotionVector, level: usize| {
            let scale = FULL << level;
            (mv.col.div_euclid(scale), mv.row.div_euclid(scale))
        };
        let consider = |best: &mut (u64, (i32, i32)), level: usize, mv: (i32, i32)| {
            if let Some(cost) = cost(level, mv)
                && cost < best.0
            {
                *best = (cost, mv);
            }
        };
        let mut sads = [0u32; 65];
        let mut consider_row = |best: &mut (u64, (i32, i32)), level: usize, (cx, y), radius| {
            let Ok(dims) = BlockDims::new(width >> level, height >> level) else {
                return;
            };
            let (w, h) = (dims.width(), dims.height());
            let (sx, sy) = ((left >> level) as i32, (top >> level) as i32);
            let (Some(source), Some(candidate)) =
                (self.source.level(level), reference.level(level))
            else {
                return;
            };
            let Some(src) = source.block(sx, sy, w, h) else {
                return;
            };
            let valid = |x: i32| candidate.block(sx + x, sy + y, w, h).is_some();
            let Some(first) = (cx - radius..=cx + radius).find(|&x| valid(x)) else {
                return;
            };
            let last = (first..=cx + radius)
                .take_while(|&x| valid(x))
                .last()
                .unwrap_or(first);
            let Some(pred) = candidate.block(sx + first, sy + y, w, h) else {
                return;
            };
            let row_sads = &mut sads[..(last - first + 1) as usize];
            kernels().sad_row(src, source.stride, pred, candidate.stride, dims, row_sads);
            for (x, &sad) in (first..).zip(row_sads.iter()) {
                let mv = MotionVector {
                    row: (y * FULL) << level,
                    col: (x * FULL) << level,
                };
                let cost = u64::from(sad) + self.rate(mv, pred_mv);
                if cost < best.0 {
                    *best = (cost, (x, y));
                }
            }
        };
        let open_seeds = open_loop
            .iter()
            .flat_map(|leaf| leaf.seeds.iter().flatten());
        let zero = [MotionVector::default()];
        let mut best = (u64::MAX, (0, 0));
        for &seed in seeds.iter().chain(&zero).chain(open_seeds.clone()) {
            consider(&mut best, coarse, at_level(seed, coarse));
        }
        let confident = open_loop
            .as_ref()
            .is_some_and(|leaf| leaf.sad <= self.me_seeds.saturating_mul(leaf.samples));
        let radius = if confident {
            1
        } else {
            (self.range >> coarse).clamp(1, 32)
        };
        let (cx, cy) = best.1;
        for dy in -radius..=radius {
            consider_row(&mut best, coarse, (cx, cy + dy), radius);
        }
        for level in (0..coarse).rev() {
            let (cx, cy) = (best.1.0 * 2, best.1.1 * 2);
            best = (u64::MAX, (cx, cy));
            for dy in -2..=2 {
                consider_row(&mut best, level, (cx, cy + dy), 2);
            }
        }
        if coarse > 0 {
            for &seed in seeds.iter().chain(open_seeds) {
                consider(&mut best, 0, at_level(seed, 0));
            }
        }
        let best_rate = self.rate(
            MotionVector {
                row: best.1.1 * FULL,
                col: best.1.0 * FULL,
            },
            pred_mv,
        );
        let mut exact = best.0 <= best_rate;
        if !exact
            && let Some((hpos, hcost, hsad)) = self.hash_search_cost(ref_frame, block, pred_mv)
            && hcost <= best.0
        {
            best = (hcost, hpos);
            exact = hsad == 0;
        }
        let mut mv = MotionVector {
            row: best.1.1 * FULL,
            col: best.1.0 * FULL,
        };
        if exact {
            return Ok(mv);
        }
        if self.fast_me > 0 {
            return self.fast_subpel(syntax, ref_frame, block, mv, pred, false);
        }
        if self.subpel_depth == 0 {
            return Ok(mv);
        }
        let mut best_cost = self.subpel_cost(syntax, ref_frame, block, mv, pred)?;
        let steps = [FULL / 2, FULL / 4, FULL / 8];
        for &step in &steps[..usize::from(self.subpel_depth).min(steps.len())] {
            let center = mv;
            for (dr, dc) in NEIGHBOURS {
                let candidate = MotionVector {
                    row: center.row + dr * step,
                    col: center.col + dc * step,
                };
                let cost = self.subpel_cost(syntax, ref_frame, block, candidate, pred)?;
                if cost < best_cost {
                    (best_cost, mv) = (cost, candidate);
                }
            }
        }
        Ok(mv)
    }

    /// Full-pel seed evaluation and bounded cardinal diamond refinement at
    /// level 0 when coarse pyramids are omitted. Returns `((dx, dy), vertical)`
    /// where `vertical` marks the winning gradient axis for level-3 half-pel
    /// probing.
    #[cfg(test)]
    fn fast_fullpel(
        &self,
        reference: &Plane<u16>,
        block: (usize, usize, usize, usize),
        seeds: &[MotionVector],
        open_loop: Option<&OpenLoopLeaf>,
        pred: MotionVector,
    ) -> ((i32, i32), bool) {
        let (pos, vert, _, _) =
            self.fast_fullpel_capped((reference, None), block, seeds, open_loop, pred, 16);
        (pos, vert)
    }

    fn fast_fullpel_capped(
        &self,
        (reference, ref_frame): (&Plane<u16>, Option<usize>),
        block: (usize, usize, usize, usize),
        seeds: &[MotionVector],
        open_loop: Option<&OpenLoopLeaf>,
        pred: MotionVector,
        seed_cap: usize,
    ) -> ((i32, i32), bool, u64, bool) {
        let (left, top, width, height) = block;
        let decimate = usize::from(self.fast_me >= 3 && height >= 16);
        let Ok(dims) = BlockDims::new(width, height >> decimate) else {
            return ((0, 0), false, u64::MAX, false);
        };
        let (sx, sy) = (left as i32, top as i32);
        let Some(src) = self.source.full.block(sx, sy, width, height) else {
            return ((0, 0), false, u64::MAX, false);
        };
        let k = kernels();
        let (src_stride, ref_stride) = (
            self.source.full.stride << decimate,
            reference.stride << decimate,
        );
        let score_sad = |(dx, dy): (i32, i32)| -> Option<(u64, u32)> {
            let pred_block = reference.block(sx + dx, sy + dy, width, height)?;
            let sad = k.sad(src, src_stride, pred_block, ref_stride, dims);
            let mv = MotionVector {
                row: dy * FULL,
                col: dx * FULL,
            };
            Some(((u64::from(sad) << decimate) + self.rate(mv, pred), sad))
        };
        let score = |pos: (i32, i32)| -> Option<u64> { score_sad(pos).map(|(cost, _)| cost) };
        let mut best = (u64::MAX, (0, 0));
        let mut best_sad = u32::MAX;
        let mut seen = [(0i32, 0i32); 16];
        let mut seen_len = 0usize;
        let cap = seed_cap.min(seen.len());
        let open_seeds = open_loop
            .iter()
            .flat_map(|leaf| leaf.seeds.iter().flatten());
        let zero = [MotionVector::default()];
        for &seed in seeds.iter().chain(&zero).chain(open_seeds) {
            if seen_len >= cap {
                break;
            }
            let pos = (seed.col.div_euclid(FULL), seed.row.div_euclid(FULL));
            if seen[..seen_len].contains(&pos) {
                continue;
            }
            seen[seen_len] = pos;
            seen_len += 1;
            if let Some((cost, sad)) = score_sad(pos)
                && cost < best.0
            {
                best = (cost, pos);
                best_sad = sad;
            }
        }
        if best_sad == 0 {
            let exact = decimate == 0
                || BlockDims::new(width, height).is_ok_and(|full_dims| {
                    reference
                        .block(sx + best.1.0, sy + best.1.1, width, height)
                        .is_some_and(|p| {
                            k.sad(src, self.source.full.stride, p, reference.stride, full_dims) == 0
                        })
                });
            if exact {
                return (best.1, false, best.0, true);
            }
        }
        if let Some((hpos, hcost, hsad)) =
            ref_frame.and_then(|r| self.hash_search_cost(r, block, pred))
        {
            if hsad == 0 {
                let (full_best_cost, best_exact) = if decimate == 0 {
                    (best.0, best_sad == 0)
                } else if best.0 == u64::MAX {
                    (u64::MAX, false)
                } else {
                    let full_sad = BlockDims::new(width, height).ok().and_then(|full_dims| {
                        reference
                            .block(sx + best.1.0, sy + best.1.1, width, height)
                            .map(|p| {
                                k.sad(src, self.source.full.stride, p, reference.stride, full_dims)
                            })
                    });
                    match full_sad {
                        Some(sad) => {
                            let mv = MotionVector {
                                row: best.1.1 * FULL,
                                col: best.1.0 * FULL,
                            };
                            (u64::from(sad) + self.rate(mv, pred), sad == 0)
                        }
                        None => (u64::MAX, false),
                    }
                };
                if best_exact && full_best_cost < hcost {
                    return (best.1, false, best.0, true);
                }
                if hcost <= full_best_cost {
                    return (hpos, false, hcost, true);
                }
            }
            let cand_cost = if decimate == 0 {
                Some(hcost)
            } else {
                score(hpos)
            };
            if let Some(cost) = cand_cost
                && cost < best.0
            {
                best = (cost, hpos);
            }
        }
        let limit = self.range.max(0);
        if limit == 0 {
            return (best.1, false, best.0, false);
        }
        let origin = best.1;
        let in_range = |(x, y): (i32, i32)| (x - origin.0).abs().max((y - origin.1).abs()) <= limit;
        let mut diamond = |step: i32, max_steps: usize| -> (bool, [u64; 4]) {
            let mut prev: Option<(i32, i32)> = None;
            let mut last_costs = [u64::MAX; 4];
            let mut moved_vertical = false;
            for _ in 0..max_steps {
                let center = best.1;
                let mut next = best;
                last_costs = [u64::MAX; 4];
                for (i, &(dr, dc)) in CARDINAL.iter().enumerate() {
                    let pos = (center.0 + dc * step, center.1 + dr * step);
                    if prev == Some(pos) || !in_range(pos) {
                        continue;
                    }
                    if let Some(cost) = score(pos) {
                        last_costs[i] = cost;
                        if cost < next.0 {
                            next = (cost, pos);
                        }
                    }
                }
                if next.1 == center {
                    break;
                }
                moved_vertical = next.1.1 != center.1;
                prev = Some(center);
                best = next;
            }
            (moved_vertical, last_costs)
        };
        match self.fast_me {
            1 => {
                let confident = open_loop
                    .is_some_and(|leaf| leaf.sad <= self.me_seeds.saturating_mul(leaf.samples));
                if confident {
                    diamond(1, 1);
                } else {
                    if limit >= 2 {
                        diamond(2, (limit / 2).clamp(1, 8) as usize);
                    }
                    diamond(1, 2);
                }
                (best.1, false, best.0, false)
            }
            2 => {
                diamond(1, 3);
                (best.1, false, best.0, false)
            }
            _ => {
                if best.0 <= (width * height) as u64 {
                    return (best.1, false, best.0, false);
                }
                let center = best.1;
                let mut next = best;
                let mut last_costs = [u64::MAX; 4];
                for (i, &(dr, dc)) in CARDINAL[..2].iter().enumerate() {
                    let pos = (center.0 + dc, center.1 + dr);
                    if in_range(pos)
                        && let Some(cost) = score(pos)
                    {
                        last_costs[i] = cost;
                        if cost < next.0 {
                            next = (cost, pos);
                        }
                    }
                }
                let left = (center.0 - 1, center.1);
                let right = (center.0 + 1, center.1);
                if in_range(left)
                    && in_range(right)
                    && let Some(pred_row) =
                        reference.block(sx + left.0, sy + left.1, width + 2, height)
                {
                    let mut sads = [0u32; 3];
                    k.sad_row(src, src_stride, pred_row, ref_stride, dims, &mut sads);
                    for (i, (pos, &sad)) in [(left, &sads[0]), (right, &sads[2])]
                        .into_iter()
                        .enumerate()
                    {
                        let mv = MotionVector {
                            row: pos.1 * FULL,
                            col: pos.0 * FULL,
                        };
                        let cost = (u64::from(sad) << decimate) + self.rate(mv, pred);
                        last_costs[2 + i] = cost;
                        if cost < next.0 {
                            next = (cost, pos);
                        }
                    }
                } else {
                    for (i, &(dr, dc)) in CARDINAL[2..].iter().enumerate() {
                        let pos = (center.0 + dc, center.1 + dr);
                        if in_range(pos)
                            && let Some(cost) = score(pos)
                        {
                            last_costs[2 + i] = cost;
                            if cost < next.0 {
                                next = (cost, pos);
                            }
                        }
                    }
                }
                let moved_vertical = next.1 != center && next.1.1 != center.1;
                best = next;
                let vertical = if best.1 != origin {
                    moved_vertical
                } else {
                    last_costs[0].min(last_costs[1]) < last_costs[2].min(last_costs[3])
                };
                (best.1, vertical, best.0, false)
            }
        }
    }

    /// Fast sub-pixel refinement for `fast_me` levels `1..=3`: level 1 probes
    /// 4 cardinal neighbours plus the winning diagonal corner at every
    /// `subpel_depth` step; level 2 probes 4 cardinal half-pel neighbours;
    /// level 3 probes 2 half-pel neighbours along the winning gradient axis.
    #[cold]
    #[inline(never)]
    fn fast_subpel(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        mut mv: MotionVector,
        pred: MotionVector,
        vertical_axis: bool,
    ) -> Result<MotionVector> {
        if self.subpel_depth == 0 {
            return Ok(mv);
        }
        let mut best_cost = self.subpel_cost(syntax, ref_frame, block, mv, pred)?;
        let steps = [FULL / 2, FULL / 4, FULL / 8];
        let depth = if self.fast_me == 1 {
            usize::from(self.subpel_depth).min(steps.len())
        } else {
            1
        };
        let offsets: &[(i32, i32)] = if self.fast_me >= 3 {
            if vertical_axis {
                &CARDINAL[..2]
            } else {
                &CARDINAL[2..]
            }
        } else {
            &CARDINAL
        };
        for &step in &steps[..depth] {
            let center = mv;
            let mut card = [u64::MAX; 4];
            for (i, &(dr, dc)) in offsets.iter().enumerate() {
                let candidate = MotionVector {
                    row: center.row + dr * step,
                    col: center.col + dc * step,
                };
                let cost = self.subpel_cost(syntax, ref_frame, block, candidate, pred)?;
                card[i] = cost;
                if cost < best_cost {
                    (best_cost, mv) = (cost, candidate);
                }
            }
            if self.fast_me == 1 {
                let diag = MotionVector {
                    row: center.row + if card[0] <= card[1] { -step } else { step },
                    col: center.col + if card[2] <= card[3] { -step } else { step },
                };
                let cost = self.subpel_cost(syntax, ref_frame, block, diag, pred)?;
                if cost < best_cost {
                    (best_cost, mv) = (cost, diag);
                }
            }
        }
        Ok(mv)
    }

    /// Fast motion search for `fast_md >= 2`: integer diamond followed by
    /// Bilinear+SAD half-pel probing along the winning gradient axis, returning
    /// `(mv, best_sad_with_rate)`. Skips subpel refinement if `fullpel_cost`
    /// already exceeds `cutoff_cost` by more than 25%.
    pub(crate) fn search_fast_sad_cost(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        seeds: &[MotionVector],
        pred: MotionVector,
        cutoff_cost: u64,
    ) -> Result<(MotionVector, u64)> {
        let open_loop = self.open_loop_leaf(ref_frame, block);
        let reference = self
            .references
            .get(ref_frame)
            .ok_or(TileWriterError::Shape("reference frame"))?;
        let leaf_ref = syntax.ref_backward_mask() != 0;
        let seed_cap = if self.fast_me >= 3 && leaf_ref {
            3
        } else if self.fast_me >= 3 {
            4
        } else {
            6
        };
        let (fullpel, vertical_axis, mut fullpel_cost, exact) = self.fast_fullpel_capped(
            (&reference.full, Some(ref_frame)),
            block,
            seeds,
            open_loop.as_ref(),
            pred,
            seed_cap,
        );
        let mv = MotionVector {
            row: fullpel.1 * FULL,
            col: fullpel.0 * FULL,
        };
        if exact {
            return Ok((mv, fullpel_cost));
        }
        if self.fast_me >= 3 && block.3 >= 16 && block.3.is_multiple_of(2) {
            let mv_rate = self.rate(mv, pred);
            if fullpel_cost == mv_rate {
                fullpel_cost = self.mv_sad_strided(syntax, ref_frame, block, mv, 1)? + mv_rate;
            }
        }
        let max_cost = cutoff_cost.saturating_add(cutoff_cost >> 2);
        if fullpel_cost != u64::MAX && fullpel_cost > max_cost {
            return Ok((mv, fullpel_cost));
        }
        self.fast_subpel_sad(
            syntax,
            ref_frame,
            block,
            (mv, pred),
            vertical_axis,
            fullpel_cost,
        )
    }

    fn fast_subpel_sad(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        (mut mv, pred): (MotionVector, MotionVector),
        vertical_axis: bool,
        fullpel_cost: u64,
    ) -> Result<(MotionVector, u64)> {
        let mut best_cost = if fullpel_cost != u64::MAX {
            fullpel_cost
        } else {
            self.subpel_sad_cost(syntax, ref_frame, block, mv, pred)?
        };
        if self.subpel_depth == 0 {
            return Ok((mv, best_cost));
        }
        if self.fast_me >= 3 && syntax.ref_backward_mask() != 0 {
            let step = FULL / 2;
            let offsets: &[(i32, i32)] = if vertical_axis {
                &CARDINAL[..2]
            } else {
                &CARDINAL[2..]
            };
            let center = mv;
            for &(dr, dc) in offsets {
                let candidate = MotionVector {
                    row: center.row + dr * step,
                    col: center.col + dc * step,
                };
                let cost = self.subpel_sad_cost(syntax, ref_frame, block, candidate, pred)?;
                if cost < best_cost {
                    (best_cost, mv) = (cost, candidate);
                }
            }
            return Ok((mv, best_cost));
        }
        let mut step = FULL / 2;
        let max_depth = if self.fast_me >= 3 {
            1
        } else {
            self.subpel_depth.min(2)
        };
        for depth in 0..max_depth {
            let center = mv;
            for &(dr, dc) in &CARDINAL {
                let candidate = MotionVector {
                    row: center.row + dr * step,
                    col: center.col + dc * step,
                };
                let cost = self.subpel_sad_cost(syntax, ref_frame, block, candidate, pred)?;
                if cost < best_cost {
                    (best_cost, mv) = (cost, candidate);
                }
            }
            if depth == 0 && step >= 2 {
                step /= 2;
            }
        }
        Ok((mv, best_cost))
    }

    /// Direct luma SAD of `mv` against `ref_frame` using fast bilinear
    /// interpolation on padded reference planes when available.
    pub(crate) fn mv_sad(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        mv: MotionVector,
    ) -> Result<u64> {
        let step = if self.fast_me >= 3 && block.3 >= 16 && block.3.is_multiple_of(2) {
            2
        } else {
            1
        };
        self.mv_sad_strided(syntax, ref_frame, block, mv, step)
    }

    pub(crate) fn zero_sad(&self, block: (usize, usize, usize, usize), exact: bool) -> Option<u64> {
        let (left, top, width, height) = block;
        let reference = self.references.first().filter(|r| !r.scaled)?;
        let src = self
            .source
            .full
            .block(left as i32, top as i32, width, height)?;
        let pred = reference
            .full
            .block(left as i32, top as i32, width, height)?;
        let decimate =
            usize::from(!exact && self.fast_me >= 2 && height >= 16 && height.is_multiple_of(2));
        let dims = BlockDims::new(width, height >> decimate).ok()?;
        Some(
            u64::from(kernels().sad(
                src,
                self.source.full.stride << decimate,
                pred,
                reference.full.stride << decimate,
                dims,
            )) << decimate,
        )
    }

    pub(crate) fn mv_sad_strided(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        mv: MotionVector,
        row_step: usize,
    ) -> Result<u64> {
        let (left, top, width, height) = block;
        let decimate = row_step == 2 && height >= 16 && height.is_multiple_of(2);
        let step = if decimate { 2 } else { 1 };
        let src = self
            .source
            .full
            .block(left as i32, top as i32, width, height)
            .ok_or(TileWriterError::Unsupported(
                "source block outside the plane",
            ))?;
        let xf = mv.col.rem_euclid(8) as u32;
        let yf = mv.row.rem_euclid(8) as u32;
        let dx = mv.col.div_euclid(8);
        let dy = mv.row.div_euclid(8);
        if let Some(reference) = self.references.get(ref_frame).filter(|r| !r.scaled) {
            if (xf | yf) == 0 {
                if let Some(pred_blk) =
                    reference
                        .full
                        .block(left as i32 + dx, top as i32 + dy, width, height)
                {
                    let dims =
                        BlockDims::new(width, height / step).map_err(TileWriterError::Kernel)?;
                    let sad = u64::from(kernels().sad(
                        src,
                        self.source.full.stride * step,
                        pred_blk,
                        reference.full.stride * step,
                        dims,
                    )) * step as u64;
                    if decimate && sad == 0 {
                        return self.mv_sad_strided(syntax, ref_frame, block, mv, 1);
                    }
                    return Ok(sad);
                }
            } else if width <= 64
                && let Some(pred_blk) = reference.full.block(
                    left as i32 + dx,
                    top as i32 + dy,
                    width + usize::from(xf != 0),
                    height + usize::from(yf != 0),
                )
            {
                let sad = fast_bilinear_sad(
                    src,
                    self.source.full.stride,
                    pred_blk,
                    reference.full.stride,
                    (width, height),
                    (xf, yf),
                    step,
                );
                if decimate && sad == 0 {
                    return self.mv_sad_strided(syntax, ref_frame, block, mv, 1);
                }
                return Ok(sad);
            }
        }
        let dims = BlockDims::new(width, height).map_err(TileWriterError::Kernel)?;
        let motion = (mv, InterpolationFilter::Bilinear);
        with_predictions(|[predicted, ..]| {
            let n = predict_into_buf(syntax, ref_frame, block, motion, predicted)?;
            Ok::<_, TileWriterError>(u64::from(kernels().sad(
                src,
                self.source.full.stride,
                &predicted[..n],
                width,
                dims,
            )))
        })
    }

    fn subpel_sad_cost(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        mv: MotionVector,
        pred: MotionVector,
    ) -> Result<u64> {
        let row_step = if self.fast_me >= 3 { 2 } else { 1 };
        let sad = self.mv_sad_strided(syntax, ref_frame, block, mv, row_step)?;
        Ok(sad + self.rate(mv, pred))
    }

    /// SATD of the decoder's prediction of the block with `mv`, plus rate.
    fn subpel_cost(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        mv: MotionVector,
        pred: MotionVector,
    ) -> Result<u64> {
        let satd = if let Some(satd) = self.integer_satd(ref_frame, block, mv) {
            satd
        } else {
            let motion = (mv, InterpolationFilter::EightTap);
            with_predictions(|[predicted, ..]| {
                let n = predict_into_buf(syntax, ref_frame, block, motion, predicted)?;
                self.satd(block, &predicted[..n])
            })?
        };
        Ok(satd + self.rate(mv, pred))
    }

    /// SATD of the luma prediction of the block with `filter` from the one or
    /// two `(reference, vector)` of `lists`; two lists take the rounded
    /// average, which approximates the decoder's `COMPOUND_AVERAGE`, which
    /// rounds once from higher precision.
    pub(crate) fn prediction_satd(
        &self,
        syntax: &IntraTileSyntax,
        lists: &[(usize, MotionVector)],
        filter: InterpolationFilter,
        block: (usize, usize, usize, usize),
    ) -> Result<u64> {
        let use_bilinear = filter == InterpolationFilter::Bilinear || self.fast_me >= 3;
        with_predictions(|[p0, p1, average]| match *lists {
            [(ref0, mv0), (ref1, mv1)] => {
                let (left, top, width, height) = block;
                let n = width * height;
                if use_bilinear
                    && let (Some(r0), Some(r1)) = (
                        self.references.get(ref0).filter(|r| !r.scaled),
                        self.references.get(ref1).filter(|r| !r.scaled),
                    )
                    && let (Ok(dims), Some(src)) = (
                        BlockDims::new(width, height),
                        self.source
                            .full
                            .block(left as i32, top as i32, width, height),
                    )
                    && Self::fill_bilinear(r0, (left, top, width, height), mv0, p0)
                    && Self::fill_bilinear(r1, (left, top, width, height), mv1, p1)
                {
                    if average.len() < n {
                        average.resize(n, 0);
                    }
                    for ((&a, &b), dst) in p0[..n].iter().zip(&p1[..n]).zip(&mut average[..n]) {
                        *dst = ((u32::from(a) + u32::from(b) + 1) >> 1) as u16;
                    }
                    return Ok(kernels().satd(
                        src,
                        self.source.full.stride,
                        &average[..n],
                        width,
                        dims,
                    ));
                }
                predict_into_buf(syntax, ref0, block, (mv0, filter), p0)?;
                predict_into_buf(syntax, ref1, block, (mv1, filter), p1)?;
                if average.len() < n {
                    average.resize(n, 0);
                }
                for ((&a, &b), dst) in p0[..n].iter().zip(&p1[..n]).zip(&mut average[..n]) {
                    *dst = ((u32::from(a) + u32::from(b) + 1) >> 1) as u16;
                }
                self.satd(block, &average[..n])
            }
            [(ref0, mv0)] if use_bilinear => self.bilinear_satd(syntax, ref0, mv0, filter, block),
            [(ref0, mv0)] => {
                let n = predict_into_buf(syntax, ref0, block, (mv0, filter), p0)?;
                self.satd(block, &p0[..n])
            }
            _ => Err(TileWriterError::Unsupported("one or two prediction lists")),
        })
    }

    fn fill_bilinear(
        reference: &Pyramid,
        (left, top, width, height): (usize, usize, usize, usize),
        mv: MotionVector,
        dst: &mut Vec<u16>,
    ) -> bool {
        let (dx, dy) = (mv.col.div_euclid(FULL), mv.row.div_euclid(FULL));
        let (xf, yf) = (
            mv.col.rem_euclid(FULL) as u32,
            mv.row.rem_euclid(FULL) as u32,
        );
        let Some(pred) = reference.full.block(
            left as i32 + dx,
            top as i32 + dy,
            width + usize::from(xf != 0),
            height + usize::from(yf != 0),
        ) else {
            return false;
        };
        let n = width * height;
        if dst.len() < n {
            dst.resize(n, 0);
        }
        if (xf | yf) == 0 {
            for (y, out) in dst[..n].chunks_exact_mut(width).enumerate() {
                out.copy_from_slice(&pred[y * reference.full.stride..][..width]);
            }
        } else {
            fast_bilinear_predict(
                pred,
                reference.full.stride,
                &mut dst[..n],
                (width, height),
                (xf, yf),
            );
        }
        true
    }

    /// Returns `(satd, sad)` for a single `(ref_frame, mv)` candidate using
    /// at most one subpel `predict_into` call.
    pub(crate) fn single_satd_and_sad(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        mv: MotionVector,
        filter: InterpolationFilter,
        block: (usize, usize, usize, usize),
    ) -> Result<(u64, u64)> {
        if let Some(satd) = self.integer_satd(ref_frame, block, mv) {
            let sad = self.mv_sad(syntax, ref_frame, block, mv)?;
            return Ok((satd, sad));
        }
        let (left, top, width, height) = block;
        let dims = BlockDims::new(width, height).map_err(TileWriterError::Kernel)?;
        let src = self
            .source
            .full
            .block(left as i32, top as i32, width, height)
            .ok_or(TileWriterError::Unsupported(
                "source block outside the plane",
            ))?;
        let src_stride = self.source.full.stride;
        with_predictions(|[p0, ..]| {
            if filter == InterpolationFilter::Bilinear
                && let Some(reference) = self.references.get(ref_frame).filter(|r| !r.scaled)
                && Self::fill_bilinear(reference, block, mv, p0)
            {
                let n = width * height;
                let satd = kernels().satd(src, src_stride, &p0[..n], width, dims);
                let sad = u64::from(kernels().sad(src, src_stride, &p0[..n], width, dims));
                return Ok((satd, sad));
            }
            let n = predict_into_buf(syntax, ref_frame, block, (mv, filter), p0)?;
            let satd = kernels().satd(src, src_stride, &p0[..n], width, dims);
            let sad = u64::from(kernels().sad(src, src_stride, &p0[..n], width, dims));
            Ok((satd, sad))
        })
    }

    /// Fills `[source, p0, p1]` with the row-major source luma of `block`
    /// and the decoder's luma predictions of `block` from the two
    /// `(reference, vector)` `lists` with `filter`.
    pub(crate) fn compound_inputs(
        &self,
        syntax: &IntraTileSyntax,
        (lists, filter): ([(usize, MotionVector); 2], InterpolationFilter),
        block: (usize, usize, usize, usize),
        [rows, p0, p1]: [&mut Vec<u16>; 3],
    ) -> Result<()> {
        let (left, top, width, height) = block;
        let source = &self.source.full;
        let samples = source.block(left as i32, top as i32, width, height).ok_or(
            TileWriterError::Unsupported("source block outside the plane"),
        )?;
        rows.clear();
        for row in samples.chunks(source.stride).take(height) {
            rows.extend_from_slice(&row[..width]);
        }
        let [(ref0, mv0), (ref1, mv1)] = lists;
        predict_into(syntax, ref0, block, (mv0, filter), p0)?;
        predict_into(syntax, ref1, block, (mv1, filter), p1)
    }

    /// The cost of `bits` in SAD units.
    pub(crate) fn bits_cost(&self, bits: Bits) -> u64 {
        (bits.0 * self.sad_lambda_q8) >> 16
    }

    /// SATD between the source luma of `block` and the row-major `predicted`.
    pub(crate) fn satd(
        &self,
        (left, top, width, height): (usize, usize, usize, usize),
        predicted: &[u16],
    ) -> Result<u64> {
        let source = &self.source.full;
        let samples = source.block(left as i32, top as i32, width, height).ok_or(
            TileWriterError::Unsupported("source block outside the plane"),
        )?;
        let dims = BlockDims::new(width, height).map_err(TileWriterError::Kernel)?;
        Ok(kernels().satd(samples, source.stride, predicted, width, dims))
    }

    /// Direct whole-pel luma SATD from `ref_frame`'s full plane without
    /// subpel interpolation; `None` when fractional or out of range.
    pub(crate) fn integer_satd(
        &self,
        ref_frame: usize,
        (left, top, width, height): (usize, usize, usize, usize),
        mv: MotionVector,
    ) -> Option<u64> {
        if ((mv.row | mv.col) & 7) != 0 {
            return None;
        }
        let reference = self.references.get(ref_frame).filter(|r| !r.scaled)?;
        let (dx, dy) = (mv.col >> 3, mv.row >> 3);
        let src = self
            .source
            .full
            .block(left as i32, top as i32, width, height)?;
        let pred = reference
            .full
            .block(left as i32 + dx, top as i32 + dy, width, height)?;
        let dims = BlockDims::new(width, height).ok()?;
        Some(kernels().satd(
            src,
            self.source.full.stride,
            pred,
            reference.full.stride,
            dims,
        ))
    }

    /// Sub-pixel luma SATD using fast 2-tap bilinear interpolation on padded
    /// reference planes, falling back to `prediction_satd` when scaled or out
    /// of bounds.
    pub(crate) fn bilinear_satd(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        mv: MotionVector,
        filter: InterpolationFilter,
        block: (usize, usize, usize, usize),
    ) -> Result<u64> {
        if let Some(satd) = self.integer_satd(ref_frame, block, mv) {
            return Ok(satd);
        }
        let (left, top, width, height) = block;
        let (dx, dy) = (mv.col.div_euclid(FULL), mv.row.div_euclid(FULL));
        let (xf, yf) = (
            mv.col.rem_euclid(FULL) as u32,
            mv.row.rem_euclid(FULL) as u32,
        );
        if let Some(reference) = self.references.get(ref_frame).filter(|r| !r.scaled)
            && let Some(src) = self
                .source
                .full
                .block(left as i32, top as i32, width, height)
            && let Some(pred) = reference.full.block(
                left as i32 + dx,
                top as i32 + dy,
                width + usize::from(xf != 0),
                height + usize::from(yf != 0),
            )
            && let Ok(dims) = BlockDims::new(width, height)
        {
            return with_predictions(|[p0, ..]| {
                let n = width * height;
                if p0.len() < n {
                    p0.resize(n, 0);
                }
                fast_bilinear_predict(
                    pred,
                    reference.full.stride,
                    &mut p0[..n],
                    (width, height),
                    (xf, yf),
                );
                Ok(kernels().satd(src, self.source.full.stride, &p0[..n], width, dims))
            });
        }
        with_predictions(|[p0, ..]| {
            let n = predict_into_buf(syntax, ref_frame, block, (mv, filter), p0)?;
            self.satd(block, &p0[..n])
        })
    }

    /// The approximate rate of coding `mv` against `pred`, in SAD units: two
    /// bits per binary order of the joint difference in `NEWMV` steps.
    pub(crate) fn rate(&self, mv: MotionVector, pred: MotionVector) -> u64 {
        let shell = ((mv.row - pred.row).unsigned_abs() + (mv.col - pred.col).unsigned_abs())
            / self.mv_step;
        self.bits_cost(Bits(2 * u64::from(log2_q8(shell + 1)) + 256))
    }
}

/// Fast row-wise integer bilinear prediction into `dst` (stride = `width`).
#[inline]
fn fast_bilinear_predict(
    pred: &[u16],
    pred_stride: usize,
    dst: &mut [u16],
    dims: (usize, usize),
    frac: (u32, u32),
) {
    dispatch!(Level::baseline(), simd => {
        fast_bilinear_predict_simd(simd, pred, pred_stride, dst, dims, frac);
    });
}

#[inline]
fn fast_bilinear_predict_simd<S: Simd>(
    simd: S,
    pred: &[u16],
    pred_stride: usize,
    dst: &mut [u16],
    (width, height): (usize, usize),
    (xf, yf): (u32, u32),
) {
    let blend_row = |a: &[u16], b: &[u16], out: &mut [u16], w0: u32, w1: u32| {
        let sw = width & !7;
        if w0 == 4 {
            for ((c0, c1), d) in a[..sw]
                .chunks_exact(8)
                .zip(b[..sw].chunks_exact(8))
                .zip(out[..sw].chunks_exact_mut(8))
            {
                ((u16x8::from_slice(simd, c0) + u16x8::from_slice(simd, c1) + 1) >> 1)
                    .store_slice(d);
            }
            for x in sw..width {
                out[x] = ((u32::from(a[x]) + u32::from(b[x]) + 1) >> 1) as u16;
            }
        } else {
            let (w0v, w1v) = (u16x8::splat(simd, w0 as u16), u16x8::splat(simd, w1 as u16));
            for ((c0, c1), d) in a[..sw]
                .chunks_exact(8)
                .zip(b[..sw].chunks_exact(8))
                .zip(out[..sw].chunks_exact_mut(8))
            {
                ((u16x8::from_slice(simd, c0) * w0v + u16x8::from_slice(simd, c1) * w1v + 4) >> 3)
                    .store_slice(d);
            }
            for x in sw..width {
                out[x] = ((u32::from(a[x]) * w0 + u32::from(b[x]) * w1 + 4) >> 3) as u16;
            }
        }
    };
    if yf == 0 {
        for y in 0..height {
            let p = &pred[y * pred_stride..=y * pred_stride + width];
            let out = &mut dst[y * width..(y + 1) * width];
            blend_row(&p[..width], &p[1..], out, 8 - xf, xf);
        }
    } else if xf == 0 {
        for y in 0..height {
            let p0 = &pred[y * pred_stride..y * pred_stride + width];
            let p1 = &pred[(y + 1) * pred_stride..(y + 1) * pred_stride + width];
            let out = &mut dst[y * width..(y + 1) * width];
            blend_row(p0, p1, out, 8 - yf, yf);
        }
    } else if xf == 4 && yf == 4 {
        for y in 0..height {
            let p0 = &pred[y * pred_stride..=y * pred_stride + width];
            let p1 = &pred[(y + 1) * pred_stride..=(y + 1) * pred_stride + width];
            let out = &mut dst[y * width..(y + 1) * width];
            let sw = width & !7;
            for ((((c00, c01), c10), c11), d) in p0[..sw]
                .chunks_exact(8)
                .zip(p0[1..=sw].chunks_exact(8))
                .zip(p1[..sw].chunks_exact(8))
                .zip(p1[1..=sw].chunks_exact(8))
                .zip(out[..sw].chunks_exact_mut(8))
            {
                let v00 = u16x8::from_slice(simd, c00);
                let v01 = u16x8::from_slice(simd, c01);
                let v10 = u16x8::from_slice(simd, c10);
                let v11 = u16x8::from_slice(simd, c11);
                ((v00 + v01 + v10 + v11 + 2) >> 2).store_slice(d);
            }
            for x in sw..width {
                out[x] = ((u32::from(p0[x])
                    + u32::from(p0[x + 1])
                    + u32::from(p1[x])
                    + u32::from(p1[x + 1])
                    + 2)
                    >> 2) as u16;
            }
        }
    } else {
        let (ix, iy) = (8 - xf, 8 - yf);
        let (w00, w01, w10, w11) = (ix * iy, xf * iy, ix * yf, xf * yf);
        let (k00, k01, k10, k11) = (
            u16x8::splat(simd, w00 as u16),
            u16x8::splat(simd, w01 as u16),
            u16x8::splat(simd, w10 as u16),
            u16x8::splat(simd, w11 as u16),
        );
        for y in 0..height {
            let p0 = &pred[y * pred_stride..=y * pred_stride + width];
            let p1 = &pred[(y + 1) * pred_stride..=(y + 1) * pred_stride + width];
            let out = &mut dst[y * width..(y + 1) * width];
            let mut x = 0;
            while x + 8 <= width {
                let s00 = u16x8::from_slice(simd, &p0[x..x + 8]);
                let s01 = u16x8::from_slice(simd, &p0[x + 1..x + 9]);
                let s10 = u16x8::from_slice(simd, &p1[x..x + 8]);
                let s11 = u16x8::from_slice(simd, &p1[x + 1..x + 9]);
                ((s00 * k00 + s01 * k01 + s10 * k10 + s11 * k11 + 32) >> 6)
                    .store_slice(&mut out[x..x + 8]);
                x += 8;
            }
            while x < width {
                out[x] = ((u32::from(p0[x]) * w00
                    + u32::from(p0[x + 1]) * w01
                    + u32::from(p1[x]) * w10
                    + u32::from(p1[x + 1]) * w11
                    + 32)
                    >> 6) as u16;
                x += 1;
            }
        }
    }
}

/// Fast row-wise integer bilinear SAD directly on padded `u16` planes.
#[inline]
fn fast_bilinear_sad(
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    dims: (usize, usize),
    frac: (u32, u32),
    row_step: usize,
) -> u64 {
    dispatch!(Level::baseline(), simd => {
        fast_bilinear_sad_simd(simd, src, src_stride, pred, pred_stride, dims, frac, row_step)
    })
}

#[inline]
#[expect(clippy::too_many_arguments)]
fn fast_bilinear_sad_simd<S: Simd>(
    simd: S,
    src: &[u16],
    src_stride: usize,
    pred: &[u16],
    pred_stride: usize,
    (width, height): (usize, usize),
    (xf, yf): (u32, u32),
    row_step: usize,
) -> u64 {
    let acc_diff = |acc: &mut u32x8<S>, a: u16x8<S>, b: u16x8<S>| {
        let (lo, hi) = (a.max(b) - a.min(b)).widen();
        *acc += lo.combine(hi);
    };
    let mut acc = u32x8::splat(simd, 0);
    let mut scalar_sum = 0u64;
    let n8 = width / 8;
    let w8 = n8 * 8;
    if yf == 0 {
        if xf == 4 {
            for y in (0..height).step_by(row_step) {
                let s = &src[y * src_stride..y * src_stride + width];
                let p = &pred[y * pred_stride..=y * pred_stride + width];
                for ((sc, p0c), p1c) in s[..w8]
                    .chunks_exact(8)
                    .zip(p[..w8].chunks_exact(8))
                    .zip(p[1..=w8].chunks_exact(8))
                {
                    let sv = u16x8::from_slice(simd, sc);
                    let p0 = u16x8::from_slice(simd, p0c);
                    let p1 = u16x8::from_slice(simd, p1c);
                    acc_diff(&mut acc, sv, (p0 + p1 + 1) >> 1);
                }
                for x in w8..width {
                    let interp = (u32::from(p[x]) + u32::from(p[x + 1]) + 1) >> 1;
                    scalar_sum += u64::from(u32::from(s[x]).abs_diff(interp));
                }
            }
        } else {
            let ix = 8 - xf;
            let (xf16, ix16) = (u16x8::splat(simd, xf as u16), u16x8::splat(simd, ix as u16));
            for y in (0..height).step_by(row_step) {
                let s = &src[y * src_stride..y * src_stride + width];
                let p = &pred[y * pred_stride..=y * pred_stride + width];
                for ((sc, p0c), p1c) in s[..w8]
                    .chunks_exact(8)
                    .zip(p[..w8].chunks_exact(8))
                    .zip(p[1..=w8].chunks_exact(8))
                {
                    let sv = u16x8::from_slice(simd, sc);
                    let p0 = u16x8::from_slice(simd, p0c);
                    let p1 = u16x8::from_slice(simd, p1c);
                    acc_diff(&mut acc, sv, (p0 * ix16 + p1 * xf16 + 4) >> 3);
                }
                for x in w8..width {
                    let interp = (u32::from(p[x]) * ix + u32::from(p[x + 1]) * xf + 4) >> 3;
                    scalar_sum += u64::from(u32::from(s[x]).abs_diff(interp));
                }
            }
        }
    } else if xf == 0 {
        if yf == 4 {
            for y in (0..height).step_by(row_step) {
                let s = &src[y * src_stride..y * src_stride + width];
                let p0 = &pred[y * pred_stride..y * pred_stride + width];
                let p1 = &pred[(y + 1) * pred_stride..(y + 1) * pred_stride + width];
                for ((sc, p0c), p1c) in s[..w8]
                    .chunks_exact(8)
                    .zip(p0[..w8].chunks_exact(8))
                    .zip(p1[..w8].chunks_exact(8))
                {
                    let sv = u16x8::from_slice(simd, sc);
                    let v0 = u16x8::from_slice(simd, p0c);
                    let v1 = u16x8::from_slice(simd, p1c);
                    acc_diff(&mut acc, sv, (v0 + v1 + 1) >> 1);
                }
                for x in w8..width {
                    let interp = (u32::from(p0[x]) + u32::from(p1[x]) + 1) >> 1;
                    scalar_sum += u64::from(u32::from(s[x]).abs_diff(interp));
                }
            }
        } else {
            let iy = 8 - yf;
            let (yf16, iy16) = (u16x8::splat(simd, yf as u16), u16x8::splat(simd, iy as u16));
            for y in (0..height).step_by(row_step) {
                let s = &src[y * src_stride..y * src_stride + width];
                let p0 = &pred[y * pred_stride..y * pred_stride + width];
                let p1 = &pred[(y + 1) * pred_stride..(y + 1) * pred_stride + width];
                for ((sc, p0c), p1c) in s[..w8]
                    .chunks_exact(8)
                    .zip(p0[..w8].chunks_exact(8))
                    .zip(p1[..w8].chunks_exact(8))
                {
                    let sv = u16x8::from_slice(simd, sc);
                    let v0 = u16x8::from_slice(simd, p0c);
                    let v1 = u16x8::from_slice(simd, p1c);
                    acc_diff(&mut acc, sv, (v0 * iy16 + v1 * yf16 + 4) >> 3);
                }
                for x in w8..width {
                    let interp = (u32::from(p0[x]) * iy + u32::from(p1[x]) * yf + 4) >> 3;
                    scalar_sum += u64::from(u32::from(s[x]).abs_diff(interp));
                }
            }
        }
    } else if xf == 4 && yf == 4 {
        for y in (0..height).step_by(row_step) {
            let s = &src[y * src_stride..y * src_stride + width];
            let p0 = &pred[y * pred_stride..=y * pred_stride + width];
            let p1 = &pred[(y + 1) * pred_stride..=(y + 1) * pred_stride + width];
            for ((((sc, a), b), c), d) in s[..w8]
                .chunks_exact(8)
                .zip(p0[..w8].chunks_exact(8))
                .zip(p0[1..=w8].chunks_exact(8))
                .zip(p1[..w8].chunks_exact(8))
                .zip(p1[1..=w8].chunks_exact(8))
            {
                let sv = u16x8::from_slice(simd, sc);
                let v00 = u16x8::from_slice(simd, a);
                let v01 = u16x8::from_slice(simd, b);
                let v10 = u16x8::from_slice(simd, c);
                let v11 = u16x8::from_slice(simd, d);
                acc_diff(&mut acc, sv, (v00 + v01 + v10 + v11 + 2) >> 2);
            }
            for x in w8..width {
                let interp = (u32::from(p0[x])
                    + u32::from(p0[x + 1])
                    + u32::from(p1[x])
                    + u32::from(p1[x + 1])
                    + 2)
                    >> 2;
                scalar_sum += u64::from(u32::from(s[x]).abs_diff(interp));
            }
        }
    } else {
        let (ix, iy) = (8 - xf, 8 - yf);
        let (w00, w01, w10, w11) = (ix * iy, xf * iy, ix * yf, xf * yf);
        let (k00, k01, k10, k11) = (
            u32x4::splat(simd, w00),
            u32x4::splat(simd, w01),
            u32x4::splat(simd, w10),
            u32x4::splat(simd, w11),
        );
        for y in (0..height).step_by(row_step) {
            let s = &src[y * src_stride..y * src_stride + width];
            let p0 = &pred[y * pred_stride..=y * pred_stride + width];
            let p1 = &pred[(y + 1) * pred_stride..=(y + 1) * pred_stride + width];
            for ((((sc, a), b), c), d) in s[..w8]
                .chunks_exact(8)
                .zip(p0[..w8].chunks_exact(8))
                .zip(p0[1..=w8].chunks_exact(8))
                .zip(p1[..w8].chunks_exact(8))
                .zip(p1[1..=w8].chunks_exact(8))
            {
                let (slo, shi): (u32x4<S>, u32x4<S>) = u16x8::from_slice(simd, sc).widen();
                let (a0, a1): (u32x4<S>, u32x4<S>) = u16x8::from_slice(simd, a).widen();
                let (b0, b1): (u32x4<S>, u32x4<S>) = u16x8::from_slice(simd, b).widen();
                let (c0, c1): (u32x4<S>, u32x4<S>) = u16x8::from_slice(simd, c).widen();
                let (d0, d1): (u32x4<S>, u32x4<S>) = u16x8::from_slice(simd, d).widen();
                let i0 = (a0 * k00 + b0 * k01 + c0 * k10 + d0 * k11 + 32) >> 6;
                let i1 = (a1 * k00 + b1 * k01 + c1 * k10 + d1 * k11 + 32) >> 6;
                acc += (slo.max(i0) - slo.min(i0)).combine(shi.max(i1) - shi.min(i1));
            }
            for x in w8..width {
                let interp = (u32::from(p0[x]) * w00
                    + u32::from(p0[x + 1]) * w01
                    + u32::from(p1[x]) * w10
                    + u32::from(p1[x + 1]) * w11
                    + 32)
                    >> 6;
                scalar_sum += u64::from(u32::from(s[x]).abs_diff(interp));
            }
        }
    }
    (scalar_sum + u64::from(acc.reduce_sum())) * row_step as u64
}

/// The open-loop view of luma `block` in `field`: the square is the
/// largest one of 8 to 64 samples at the block's corner; `None` when its
/// cell is outside the field or has no vector.
fn leaf_view(
    field: &FrameMotion,
    (left, top, width, height): (usize, usize, usize, usize),
) -> Option<OpenLoopLeaf> {
    let side = width.min(height).clamp(8, 64);
    let size = side.ilog2() as usize - 3;
    let at = |size: usize, (col, row): (usize, usize)| {
        let (stride, blocks) = field.blocks(size);
        (col < stride)
            .then(|| blocks.get(row * stride + col))
            .flatten()
            .filter(|found| found.sad != u32::MAX)
    };
    let (col, row) = (left / side, top / side);
    let own = at(size, (col, row))?;
    let vector = |found: &Motion| MotionVector {
        row: i32::from(found.mv[1]) * FULL,
        col: i32::from(found.mv[0]) * FULL,
    };
    let parent = (size < 3)
        .then(|| at(size + 1, (col / 2, row / 2)))
        .flatten();
    let child = |i: usize| {
        (size > 0)
            .then(|| at(size - 1, (2 * col + i % 2, 2 * row + i / 2)))
            .flatten()
    };
    let seeds = [Some(own), parent, child(0), child(1), child(2), child(3)];
    Some(OpenLoopLeaf {
        seeds: seeds.map(|found| found.map(vector)),
        sad: own.sad,
        samples: (side * side) as u32,
    })
}

/// Whether one of `fields` predicts the square of `block` with a mean
/// open-loop SAD per sample of at most `threshold` / 16; `threshold` 0 never.
fn predicts_alone(
    fields: &[Option<Arc<FrameMotion>>],
    threshold: u64,
    block: (usize, usize, usize, usize),
) -> bool {
    threshold > 0
        && fields
            .iter()
            .filter_map(|field| leaf_view(field.as_ref()?, block))
            .any(|leaf| u64::from(leaf.sad) * 16 <= threshold * u64::from(leaf.samples))
}

/// Bitmask of references that survive coarse SAD pruning: keeps every
/// unmeasured reference, the best past and best future references when
/// available, and any other reference whose coarse SAD is within `margin`
/// sixteenths of the overall best SAD.
fn select_hme_refs(sads: &[Option<u32>], backward_mask: u16, margin: u8) -> u16 {
    if margin == 0 || sads.len() <= 1 {
        return u16::MAX;
    }
    let mut best_sad: Option<u32> = None;
    let mut best_past: Option<(u32, usize)> = None;
    let mut best_future: Option<(u32, usize)> = None;
    for (ref_frame, &sad) in sads.iter().take(16).enumerate() {
        let Some(sad) = sad else {
            continue;
        };
        best_sad = Some(best_sad.map_or(sad, |best| best.min(sad)));
        let slot = if (backward_mask >> ref_frame) & 1 != 0 {
            &mut best_future
        } else {
            &mut best_past
        };
        if slot.is_none_or(|(best, _)| sad < best) {
            *slot = Some((sad, ref_frame));
        }
    }
    let Some(best_sad) = best_sad else {
        return u16::MAX;
    };
    let limit = u64::from(best_sad) * (16 + u64::from(margin));
    let mut mask = u16::MAX;
    for (ref_frame, &sad) in sads.iter().take(16).enumerate() {
        let Some(sad) = sad else {
            continue;
        };
        let protected = best_past.is_some_and(|(_, r)| r == ref_frame)
            || best_future.is_some_and(|(_, r)| r == ref_frame);
        if !protected && u64::from(sad) * 16 > limit {
            mask &= !(1u16 << ref_frame);
        }
    }
    mask
}

/// Resamples a differently sized reference luma plane to the current frame's
/// coded size using the § 7.13.3.18 stepped convolution at zero MV so coarse
/// pyramid search operates in current-frame coordinates.
#[cold]
#[inline(never)]
fn resample_scaled_reference(
    view: &PlaneSlice<'_, u16>,
    base: &splot_recon::SubpelPredictParams,
    (width, height): (usize, usize),
) -> Result<Plane<u16>> {
    const TILE: usize = 64;
    let backend = crate::simd_backend().ok_or(splot_recon::ReconError::ArithmeticOverflow {
        context: "SIMD backend",
    })?;
    let mut out = vec![0u16; width * height];
    for y in (0..height).step_by(TILE) {
        for x in (0..width).step_by(TILE) {
            let start_x = i64::from(base.start_x) + x as i64 * i64::from(base.step_x);
            let start_y = i64::from(base.start_y) + y as i64 * i64::from(base.step_y);
            let params = splot_recon::SubpelPredictParams {
                interp: InterpolationFilter::EightTap,
                w: TILE.min(width - x),
                h: TILE.min(height - y),
                start_x: i32::try_from(start_x).map_err(|_| {
                    splot_recon::ReconError::ArithmeticOverflow {
                        context: "scaled reference x",
                    }
                })?,
                start_y: i32::try_from(start_y).map_err(|_| {
                    splot_recon::ReconError::ArithmeticOverflow {
                        context: "scaled reference y",
                    }
                })?,
                ..*base
            };
            subpel_predict_block_strided_into_with(
                backend,
                view,
                &params,
                &mut out[y * width + x..],
                width,
            )?;
        }
    }
    Ok(Plane::build(width, height, EDGE, |y, row| {
        row.copy_from_slice(&out[y * width..][..width]);
    }))
}

/// The decoder's row-major luma prediction of `block` from list reference
/// `ref_frame` with `(mv, filter)` into `predicted`, reusing its allocation.
fn predict_into(
    syntax: &IntraTileSyntax,
    ref_frame: usize,
    block: (usize, usize, usize, usize),
    motion: (MotionVector, InterpolationFilter),
    predicted: &mut Vec<u16>,
) -> Result<()> {
    let n = predict_into_buf(syntax, ref_frame, block, motion, predicted)?;
    predicted.truncate(n);
    Ok(())
}

fn predict_into_buf(
    syntax: &IntraTileSyntax,
    ref_frame: usize,
    block: (usize, usize, usize, usize),
    motion: (MotionVector, InterpolationFilter),
    predicted: &mut Vec<u16>,
) -> Result<usize> {
    let width = block.2;
    let n = width * block.3;
    if predicted.len() < n {
        predicted.resize(n, 0);
    }
    let backend = crate::simd_backend().ok_or(splot_recon::ReconError::ArithmeticOverflow {
        context: "SIMD backend",
    })?;
    syntax.with_luma_subpel(ref_frame, block, motion, |view, params| {
        subpel_predict_block_strided_into_with(backend, view, params, &mut predicted[..n], width)
    })??;
    Ok(n)
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn odd_levels_repeat_the_last_sample_and_row() {
        let input = [[1, 8, 2], [5, 7, 9], [3, 10, 6]];
        let full = Plane::build(3, 3, 0, |y, out| out.copy_from_slice(&input[y]));
        let built = Pyramid::build(Arc::new(full), true);
        let half = built.level(1).unwrap();
        let quarter = built.level(2).unwrap();

        assert_eq!(half.row(0), &[5, 6]);
        assert_eq!(half.row(1), &[7, 6]);
        assert_eq!(quarter.row(0), &[6]);
        assert_eq!(half.block(-1, -1, 3, 1).unwrap()[..3], [5, 5, 6]);
        assert_eq!(half.block(-1, 2, 4, 1).unwrap()[..4], [7, 7, 6, 6]);
    }

    /// A field of 2x2 superblocks whose cells tell their size and position:
    /// vector `[col + 10 * size, row]`, SAD `1000 * size + 100 * row + col`;
    /// the 8x8 cell `(15, 15)` has no vector.
    fn field() -> FrameMotion {
        FrameMotion::from_fn((2, 2), |size, col, row| {
            if (size, col, row) == (0, 15, 15) {
                return Motion::NONE;
            }
            Motion {
                sad: (1000 * size + 100 * row + col) as u32,
                mv: [(col + 10 * size) as i16, row as i16],
            }
        })
    }

    fn cell(size: usize, col: usize, row: usize) -> MotionVector {
        MotionVector {
            row: row as i32 * FULL,
            col: (col + 10 * size) as i32 * FULL,
        }
    }

    #[test]
    fn leaves_read_their_square_parent_and_children() {
        let field = field();
        let leaf = leaf_view(&field, (32, 48, 16, 32)).unwrap();
        assert_eq!((leaf.sad, leaf.samples), (1302, 256));
        let children = [
            Some(cell(0, 4, 6)),
            Some(cell(0, 5, 6)),
            Some(cell(0, 4, 7)),
            Some(cell(0, 5, 7)),
        ];
        let expected = [
            Some(cell(1, 2, 3)),
            Some(cell(2, 1, 1)),
            children[0],
            children[1],
            children[2],
            children[3],
        ];
        assert_eq!(leaf.seeds, expected);
        let thin = leaf_view(&field, (8, 0, 32, 8)).unwrap();
        assert_eq!(
            thin.seeds,
            [
                Some(cell(0, 1, 0)),
                Some(cell(1, 0, 0)),
                None,
                None,
                None,
                None
            ]
        );
        for block in [(64, 64, 64, 64), (64, 64, 128, 128)] {
            let large = leaf_view(&field, block).unwrap();
            assert_eq!((large.sad, large.samples), (3101, 4096));
            let quarter = [
                Some(cell(2, 2, 2)),
                Some(cell(2, 3, 2)),
                Some(cell(2, 2, 3)),
                Some(cell(2, 3, 3)),
            ];
            assert_eq!(large.seeds[..2], [Some(cell(3, 1, 1)), None]);
            assert_eq!(large.seeds[2..], quarter);
        }
        let edge = (120, 120, 8, 8);
        assert!(leaf_view(&field, edge).is_none(), "a cell without a vector");
        assert!(
            leaf_view(&field, (128, 0, 64, 64)).is_none(),
            "right of the field"
        );
        assert!(
            leaf_view(&field, (0, 128, 8, 8)).is_none(),
            "below the field"
        );
    }

    /// The skip takes the best reference and compares its SAD per sample
    /// with the threshold in 1/16, inclusive.
    #[test]
    fn compound_skip_needs_one_good_reference() {
        let flat = |sad: u32| {
            Some(Arc::new(FrameMotion::from_fn((1, 1), move |size, _, _| {
                Motion {
                    sad: sad << (2 * size),
                    mv: [1, -1],
                }
            })))
        };
        let block = (16, 16, 16, 8);
        let fields = [None, flat(640), flat(160)];
        assert!(
            predicts_alone(&fields, 40, block),
            "160 per 64 samples is 40/16"
        );
        assert!(!predicts_alone(&fields, 39, block));
        assert!(
            !predicts_alone(&fields[..2], 40, block),
            "only the worse reference"
        );
        assert!(!predicts_alone(&fields, 0, block), "off");
        assert!(
            !predicts_alone(&[None, None], 255, block),
            "no lookahead motion"
        );
    }

    #[test]
    fn select_hme_refs_keeps_past_future_and_margin() {
        let sads = [Some(100), Some(125), Some(126), Some(400), Some(500), None];
        let backward_mask = (1u16 << 3) | (1u16 << 4);
        assert_eq!(select_hme_refs(&sads, backward_mask, 0), u16::MAX);
        assert_eq!(
            select_hme_refs(&[None, None, None], backward_mask, 4),
            u16::MAX
        );
        let mask = select_hme_refs(&sads, backward_mask, 4);
        assert_ne!(mask & (1 << 0), 0, "best past kept");
        assert_ne!(mask & (1 << 1), 0, "within 4/16 margin kept");
        assert_eq!(mask & (1 << 2), 0, "above 4/16 margin pruned");
        assert_ne!(
            mask & (1 << 3),
            0,
            "best future protected even above margin"
        );
        assert_eq!(mask & (1 << 4), 0, "weaker future pruned");
        assert_ne!(mask & (1 << 5), 0, "unmeasured reference kept");

        let future_best = [Some(400), Some(500), Some(100), Some(125), Some(126)];
        let future_mask = (1u16 << 2) | (1u16 << 3) | (1u16 << 4);
        let kept = select_hme_refs(&future_best, future_mask, 4);
        assert_ne!(kept & (1 << 0), 0, "best past protected even above margin");
        assert_eq!(kept & (1 << 1), 0, "weaker past pruned");
        assert_ne!(kept & (1 << 2), 0, "best future kept");
        assert_ne!(kept & (1 << 3), 0, "future within 4/16 margin kept");
        assert_eq!(kept & (1 << 4), 0, "future above 4/16 margin pruned");
    }

    #[test]
    fn builds_pyramid_skips_coarse_levels_by_fast_me_and_range() {
        for (fast_me, range, expected) in [
            (0, 8, true),
            (0, 24, true),
            (1, 0, false),
            (1, 8, false),
            (1, 16, false),
            (1, 17, true),
            (1, 24, true),
            (2, 8, false),
            (2, 64, false),
            (3, 8, false),
            (3, 256, false),
        ] {
            assert_eq!(
                builds_pyramid(fast_me, range),
                expected,
                "fast_me={fast_me} range={range}"
            );
        }
        let plane = || Plane::build(8, 8, 0, |y, out| out.fill(y as u16));
        let lazy = Pyramid::build(Arc::new(plane()), false);
        assert_eq!(lazy.max_level(), 0);
        assert!(lazy.level(0).is_some());
        assert!(lazy.level(1).is_none());
        assert!(lazy.level(2).is_none());
        let full = Pyramid::build(Arc::new(plane()), true);
        assert_eq!(full.max_level(), MAX_LEVEL);
        assert!(full.level(1).is_some() && full.level(2).is_some());
    }

    #[test]
    fn fast_fullpel_bounds_steps_and_gradient_axis() {
        let sample = |x: i32, y: i32| -> u16 {
            let d = (x - 24).abs() * 5 + (y - 24).abs() * 7;
            240u16.saturating_sub(d as u16)
        };
        let make_search = |fast_me: u8, range: i32, shift: (i32, i32)| {
            let (w, h) = (48, 48);
            let reference = Plane::build(w, h, EDGE, |y, row| {
                for (x, dst) in row.iter_mut().enumerate() {
                    *dst = sample(x as i32, y as i32);
                }
            });
            let source = Plane::build(w, h, 0, |y, row| {
                for (x, dst) in row.iter_mut().enumerate() {
                    *dst = sample(x as i32 + shift.0, y as i32 + shift.1);
                }
            });
            MotionSearch {
                references: vec![Pyramid::build(Arc::new(reference), false)],
                source: Pyramid::build(Arc::new(source), false),
                range,
                subpel_depth: 1,
                mv_step: 2,
                sad_lambda_q8: 0,
                open_loop: Vec::new(),
                me_seeds: 4,
                compound_skip_sad: 0,
                fast_me,
                hash_index: None,
            }
        };
        let block = (16, 16, 16, 16);
        let zero = MotionVector::default();

        let l1 = make_search(1, 8, (5, 0));
        let (mv1, _) = l1.fast_fullpel(&l1.references[0].full, block, &[], None, zero);
        assert_eq!(mv1, (5, 0), "level 1 step-2 diamond reaches beyond 3 steps");

        let confident_open = OpenLoopLeaf {
            seeds: [Some(zero), None, None, None, None, None],
            sad: 100,
            samples: 256,
        };
        let (mv1_conf, _) = l1.fast_fullpel(
            &l1.references[0].full,
            block,
            &[],
            Some(&confident_open),
            zero,
        );
        assert_eq!(
            mv1_conf,
            (1, 0),
            "level 1 confident open-loop stops after 1 small-diamond step"
        );
        let unconfident_open = OpenLoopLeaf {
            sad: l1.me_seeds * 256 + 1,
            ..confident_open
        };
        let (mv1_unconf, _) = l1.fast_fullpel(
            &l1.references[0].full,
            block,
            &[],
            Some(&unconfident_open),
            zero,
        );
        assert_eq!(
            mv1_unconf,
            (5, 0),
            "level 1 unconfident open-loop runs step-2 and step-1 diamonds"
        );

        let l2 = make_search(2, 8, (5, 0));
        let (mv2_unseeded, _) = l2.fast_fullpel(&l2.references[0].full, block, &[], None, zero);
        assert!(
            mv2_unseeded.0.abs() + mv2_unseeded.1.abs() <= 3,
            "level 2 bounded to at most 3 small-diamond steps, got {mv2_unseeded:?}"
        );
        let open = OpenLoopLeaf {
            seeds: [
                Some(MotionVector {
                    row: 0,
                    col: 4 * FULL,
                }),
                None,
                None,
                None,
                None,
                None,
            ],
            sad: 100,
            samples: 256,
        };
        let (mv2_seeded, _) =
            l2.fast_fullpel(&l2.references[0].full, block, &[], Some(&open), zero);
        assert_eq!(mv2_seeded, (5, 0), "level 2 refines from open-loop seed");

        let l3_h = make_search(3, 8, (3, 0));
        let (mv3_h, vert_h) = l3_h.fast_fullpel(&l3_h.references[0].full, block, &[], None, zero);
        assert!(mv3_h.0.abs() + mv3_h.1.abs() <= 1);
        assert!(!vert_h, "horizontal shift selects horizontal gradient axis");

        let l3_v = make_search(3, 8, (0, -3));
        let (mv3_v, vert_v) = l3_v.fast_fullpel(&l3_v.references[0].full, block, &[], None, zero);
        assert!(mv3_v.0.abs() + mv3_v.1.abs() <= 1);
        assert!(vert_v, "vertical shift selects vertical gradient axis");

        let l3_tie = make_search(3, 8, (0, 0));
        let (mv3_tie, vert_tie) =
            l3_tie.fast_fullpel(&l3_tie.references[0].full, block, &[], None, zero);
        assert_eq!(mv3_tie, (0, 0));
        assert!(
            !vert_tie,
            "unmoved level 3 selects gentler horizontal gradient axis"
        );

        let l3_zero_range = make_search(3, 0, (1, 0));
        let (mv3_0, _) =
            l3_zero_range.fast_fullpel(&l3_zero_range.references[0].full, block, &[], None, zero);
        assert_eq!(mv3_0, (0, 0), "range 0 skips full-pel refinement");
    }

    #[test]
    fn fast_me_levels_encode_decode_deterministic() {
        use crate::test_support::{
            assert_same_samples, decode, encode_base_layer, encode_units, moving_frames,
        };
        use crate::{Config, PixelFormat, Preset, RateControlMode};
        use splot_recon::BitDepth;

        struct Case<'a> {
            label: &'a str,
            bit_depth: BitDepth,
            chroma: PixelFormat,
            resize_schedule: &'a [u8],
            overrides: &'a [(&'a str, &'a str)],
        }
        let cases = [
            Case {
                label: "l1_pyramid",
                bit_depth: BitDepth::Eight,
                chroma: PixelFormat::Yuv420,
                resize_schedule: &[],
                overrides: &[("fast_me", "1"), ("motion_range", "24")],
            },
            Case {
                label: "l1_lazy_prune",
                bit_depth: BitDepth::Eight,
                chroma: PixelFormat::Yuv420,
                resize_schedule: &[],
                overrides: &[
                    ("fast_me", "1"),
                    ("motion_range", "8"),
                    ("hme_ref_prune", "4"),
                ],
            },
            Case {
                label: "l2_10bit_444",
                bit_depth: BitDepth::Ten,
                chroma: PixelFormat::Yuv444,
                resize_schedule: &[],
                overrides: &[("fast_me", "2")],
            },
            Case {
                label: "l2_scaled_ref",
                bit_depth: BitDepth::Eight,
                chroma: PixelFormat::Yuv420,
                resize_schedule: &[8, 12, 8],
                overrides: &[("fast_me", "2")],
            },
            Case {
                label: "l3_halfpel",
                bit_depth: BitDepth::Eight,
                chroma: PixelFormat::Yuv420,
                resize_schedule: &[],
                overrides: &[("fast_me", "3")],
            },
            Case {
                label: "l3_integer_mv",
                bit_depth: BitDepth::Eight,
                chroma: PixelFormat::Yuv420,
                resize_schedule: &[],
                overrides: &[("fast_me", "3"), ("integer_mv", "true")],
            },
            Case {
                label: "per_frame_kind",
                bit_depth: BitDepth::Eight,
                chroma: PixelFormat::Yuv420,
                resize_schedule: &[],
                overrides: &[("fast_me", "0,1,2,3")],
            },
        ];
        for case in cases {
            let mut cfg = Config::new(64, 64);
            cfg.preset = Preset::new(9).unwrap();
            cfg.bit_depth = case.bit_depth;
            cfg.chroma = case.chroma;
            cfg.rate_control = RateControlMode::ConstantQp { qp: 140 };
            cfg.resize_schedule = case.resize_schedule.to_vec();
            cfg.threads = splot_parallel::ThreadCount::from(1);
            for &(k, v) in case.overrides {
                cfg.preset_overrides.push((k.to_owned(), v.to_owned()));
            }
            let frames = moving_frames(&cfg, 4);
            let (units_1t, recons) = encode_base_layer(&cfg, frames.clone());
            let stream_1t: Vec<u8> = units_1t.into_iter().flatten().collect();
            let expected: Vec<u8> = recons.into_iter().flatten().collect();
            assert_same_samples(&decode(&stream_1t), &expected, case.label);

            for threads in [2, 8] {
                let mut cfg_nt = cfg.clone();
                cfg_nt.threads = splot_parallel::ThreadCount::from(threads);
                let stream_nt: Vec<u8> = encode_units(&cfg_nt, frames.clone())
                    .into_iter()
                    .flatten()
                    .collect();
                assert_eq!(
                    stream_1t, stream_nt,
                    "{}: 1T vs {threads}T mismatch",
                    case.label
                );
            }
        }
    }

    #[test]
    fn inter_hash_index_recovers_large_shift_and_quantized_recon() {
        let make_plane = |pad: usize, ox: usize, oy: usize, delta: i16| {
            Plane::build(256, 192, pad, |y, row| {
                row.fill(234);
                if (oy + 8..oy + 16).contains(&y) {
                    let dy = y - (oy + 8);
                    for dx in 0..8 {
                        let v = if (dx + dy * 2).is_multiple_of(3) {
                            44i16
                        } else {
                            234i16
                        };
                        row[ox + 8 + dx] = (v + if (dx ^ dy) & 1 == 0 { delta } else { -delta })
                            .clamp(0, 255) as u16;
                    }
                }
            })
        };
        let reference = make_plane(EDGE, 16, 16, 0);
        let source = make_plane(0, 160, 112, 0);
        let idx = InterHashIndex::build(&source, &[(&reference, false)], true, 9).unwrap();
        let hit = idx.search(&source, &reference, 0, (160, 112, 16, 16), &|_, _| 0);
        assert_eq!(hit, Some(((-144, -96), 0, 0)));

        let noisy_ref = make_plane(EDGE, 16, 16, 1);
        let idx_q = InterHashIndex::build(&source, &[(&noisy_ref, false)], false, 9).unwrap();
        let hit_q = idx_q.search(&source, &noisy_ref, 0, (160, 112, 16, 16), &|_, _| 0);
        assert_eq!(hit_q.map(|(mv, ..)| mv), Some((-144, -96)));
    }
}
