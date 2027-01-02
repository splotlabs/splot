// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Motion estimation of single-reference inter leaves.
//!
//! The luma reconstruction of each reference, in a fade with the brightness of
//! the source, and the source luma become pyramids of 2x2-average levels, built
//! once per frame. A block search starts
//! at the coarsest level its size allows: it scores the seed vectors, searches
//! the preset's range scaled to that level around the best one, and refines
//! by two samples per finer level. From `fast_me` or `fast_md` 1 it walks at
//! full resolution from the best seed. Sub-pixel refinement then tries the half,
//! quarter and eighth positions the preset's depth allows around the best
//! vector with the decoder's own interpolation (§ 7.11.3.3 parameters from the
//! facade, `splot_recon` kernels), scored by SATD. Every score adds an
//! approximate vector rate. Compound candidates reuse the single-reference
//! results; they are ranked by the SATD of the averaged predictions of their
//! two lists. The search predicts with `EIGHTTAP`; a block's final vectors
//! then score every switchable filter.

mod planes;
mod subpel;

use std::sync::Arc;

use splot_recon::{BitDepth, InterpolationFilter};

use crate::encoder_syntax::{IntraTileSyntax, MotionVector, ReferenceLuma};
use crate::frame::{ByDepth, by_depth};
use crate::hme::FrameMotion;
use crate::kernels::motion::Motion;
use crate::padded_source::Source;
use crate::preset::{PresetContext, PresetParams};
use crate::rd::{Bits, Lambda, log2_q8};
use crate::screen::InterHashIndex;
use crate::tile_writer::{Result, TileWriterError};

pub(crate) use planes::MotionRefSlotCache;
use planes::{BlockMatch, EDGE, MAX_LEVEL, Padded, Rect, SearchPlanes, View};
pub(crate) use subpel::one_sided_steps;

/// Full samples, in `1/8` units.
const FULL: i32 = 8;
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

fn push_unique(seen: &mut [(i32, i32)], len: &mut usize, pos: (i32, i32)) -> bool {
    if seen[..*len].contains(&pos) {
        return false;
    }
    if *len < seen.len() {
        seen[*len] = pos;
        *len += 1;
    }
    true
}
/// Samples from the top left of a block of a search plane on, and their stride.
pub(crate) type SearchSamples<'a> = ByDepth<(&'a [u8], usize), (&'a [u16], usize)>;

/// The planes of a [`MotionSearch`] and the references of the decoder.
type DecodedPlanes<'a> = ByDepth<
    (&'a SearchPlanes<u8>, ReferenceLuma<'a, u8>),
    (&'a SearchPlanes<u16>, ReferenceLuma<'a, u16>),
>;

/// [`DecodedPlanes`] and what a search in one reference reads of it.
type ProbedPlanes<'a> = ByDepth<
    (&'a SearchPlanes<u8>, ReferenceLuma<'a, u8>, Padded<'a, u8>),
    (
        &'a SearchPlanes<u16>,
        ReferenceLuma<'a, u16>,
        Padded<'a, u16>,
    ),
>;

/// `center` moved by `(row, col)` steps.
fn offset_by(center: MotionVector, (row, col): (i32, i32), step: i32) -> MotionVector {
    MotionVector {
        row: center.row + row * step,
        col: center.col + col * step,
    }
}

/// The cheaper side of each axis, from the costs at [`CARDINAL`].
fn cheaper_sides(costs: &[u64]) -> (i32, i32) {
    let side = |at: usize| if costs[at] <= costs[at + 1] { -1 } else { 1 };
    (side(0), side(2))
}

/// A list reference and a vector `(dx, dy)` of whole samples.
pub(crate) type WholeVector = (usize, (i32, i32));

/// The vector that predicts a block, and one whose prediction averages with it.
pub(crate) type OpenLoopVectors = (WholeVector, Option<WholeVector>);

/// The motion search state of one frame.
pub(crate) struct MotionSearch {
    planes: ByDepth<SearchPlanes<u8>, SearchPlanes<u16>>,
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
    fast_md: u8,
    hash_index: Option<InterHashIndex>,
    screen_map: Option<crate::screen::ScreenMap>,
    /// Warp search threshold in SAD bit costs per sample, independent of the
    /// tile scale used to rank the models.
    pub(crate) warp_bits: u64,
}

/// The open-loop view of one leaf against one reference: the vectors of its
/// square, the parent and the four children, and the SAD and sample count of
/// its square.
struct OpenLoopLeaf {
    seeds: [Option<MotionVector>; 6],
    sad: u32,
    samples: u32,
}

impl MotionSearch {
    /// [`Self::new_cached`] without the caches of the reference slots.
    #[cfg(test)]
    pub(crate) fn new(
        syntax: &IntraTileSyntax,
        source: &Source,
        (preset, context): (&PresetParams, PresetContext),
        lambda: Lambda,
        open_loop: Vec<Option<Arc<FrameMotion>>>,
    ) -> Result<Option<Self>> {
        Self::new_cached(syntax, source, (preset, context), lambda, open_loop, None)
    }

    /// The pyramids of every reference of the frame `syntax` codes and of
    /// `source`; `None` in an intra frame. `ref_caches` holds the padded luma
    /// and the source hashes of the references.
    #[cfg_attr(not(test), expect(dead_code, reason = "test helper wrapper"))]
    pub(crate) fn new_cached(
        syntax: &IntraTileSyntax,
        source: &Source,
        (preset, context): (&PresetParams, PresetContext),
        lambda: Lambda,
        open_loop: Vec<Option<Arc<FrameMotion>>>,
        ref_caches: Option<&crate::encoder_syntax::EncoderReferences>,
    ) -> Result<Option<Self>> {
        Self::new_for_frame(
            syntax,
            source,
            (preset, context),
            lambda,
            open_loop,
            ref_caches,
            None,
            0,
        )
    }

    #[expect(clippy::too_many_arguments, reason = "frame motion search context")]
    pub(crate) fn new_for_frame(
        syntax: &IntraTileSyntax,
        source: &Source,
        (preset, context): (&PresetParams, PresetContext),
        lambda: Lambda,
        open_loop: Vec<Option<Arc<FrameMotion>>>,
        ref_caches: Option<&crate::encoder_syntax::EncoderReferences>,
        screen_map: Option<crate::screen::ScreenMap>,
        qindex_8bit: u32,
    ) -> Result<Option<Self>> {
        if syntax.reference_count() == 0 {
            return Ok(None);
        }
        let range = i32::from(preset.motion_range.at(context));
        let fast_me = preset.fast_me.at(context);
        let fast_md = preset.fast_md.at(context);
        let build_coarse = fast_me == 0;
        let visible = source.visible_luma()?;
        let screen_hash = preset.palette || preset.integer_mv;
        let base_pad = if fast_me >= 3 && !screen_hash {
            usize::try_from(range + 8).unwrap_or(EDGE).min(EDGE)
        } else {
            EDGE
        };
        let sb_side = 1usize << preset.max_block_log2.min(8);
        let pad = if preset.max_block_log2 > 6 {
            base_pad.max(sb_side / 2 + usize::try_from(range.clamp(0, 256)).unwrap_or(0) + 16)
        } else {
            base_pad
        };
        let caches: Vec<_> = (0..syntax.reference_count())
            .map(|ref_frame| ref_caches?.ref_slot_cache(syntax.ref_slot(ref_frame)?))
            .collect();
        let layout = (pad, build_coarse, syntax.allow_bawp());
        let backend = syntax.samples.backend();
        let planes = match syntax.reference_luma()?.zip(source.as_ref())? {
            ByDepth::Eight((decoded, source)) => {
                let luma = (source.shared_luma(), visible);
                let planes =
                    SearchPlanes::new(backend, &decoded, luma, &caches, layout, |c| &c.eight);
                ByDepth::Eight(planes?)
            }
            ByDepth::Ten((decoded, source)) => {
                let luma = (source.shared_luma(), visible);
                let planes =
                    SearchPlanes::new(backend, &decoded, luma, &caches, layout, |c| &c.ten);
                ByDepth::Ten(planes?)
            }
        };
        let bit_depth = match planes {
            ByDepth::Eight(_) => BitDepth::Eight,
            ByDepth::Ten(_) => BitDepth::Ten,
        };
        let mv_step = syntax.mv_step().unsigned_abs();
        let wants_hash = screen_hash
            && screen_map
                .as_ref()
                .is_none_or(|m| m.class != crate::screen::FrameScreenClass::Natural);
        let hash_index = wants_hash
            .then(|| {
                let search_4x4 = fast_me <= 1 && preset.min_block_log2.at(context) <= 2;
                let fast = fast_md >= 2
                    && (context.frame == crate::preset::FrameKind::Leaf || fast_me >= 3);
                let grad_fallback = qindex_8bit >= 20;
                by_depth!(
                    &planes,
                    planes => planes.hash_index(&caches, search_4x4, fast, grad_fallback.then_some(bit_depth))
                )
            })
            .flatten();
        Ok(Some(Self {
            planes,
            range,
            subpel_depth: preset.subpel_depth.min(3 - mv_step.ilog2().min(3) as u8),
            mv_step,
            sad_lambda_q8: lambda.sse_per_bit_q16().isqrt(),
            open_loop,
            me_seeds: u32::from(preset.me_seeds),
            compound_skip_sad: u64::from(preset.compound_skip_sad),
            fast_me,
            fast_md,
            hash_index,
            screen_map,
            warp_bits: 0,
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

    /// The lookahead vector with the lowest SAD for `block`, or the zero vector
    /// of reference 0 when the lookahead has none, and the best vector of the
    /// references on the other side of the frame in display order, where
    /// `backward_mask` marks the later ones; `None` when the first is scaled.
    pub(crate) fn open_loop_vectors(
        &self,
        block: (usize, usize, usize, usize),
        backward_mask: u16,
    ) -> Option<OpenLoopVectors> {
        let later = |reference: usize| backward_mask >> reference & 1 != 0;
        let best = |side: Option<bool>| {
            (0..self.reference_count())
                .filter(|&r| side.is_none_or(|side| later(r) == side))
                .filter_map(|r| Some((r, self.open_loop_leaf(r, block)?)))
                .min_by_key(|(_, leaf)| leaf.sad)
                .and_then(|(r, leaf)| Some((r, leaf.seeds[0]?)))
        };
        let whole = |(r, mv): (usize, MotionVector)| {
            self.readable((r, (mv.col / FULL, mv.row / FULL)), block)
        };
        let first = best(None);
        let other = first
            .filter(|_| backward_mask != 0 && !self.skips_compound(block))
            .and_then(|(r, _)| whole(best(Some(!later(r)))?));
        Some((whole(first.unwrap_or_default())?, other))
    }

    /// `vector` when the search has the samples that it gives `block`.
    pub(crate) fn readable(
        &self,
        vector: WholeVector,
        block: (usize, usize, usize, usize),
    ) -> Option<WholeVector> {
        self.samples_at(vector, block).map(|_| vector)
    }

    /// The samples that the search compares with `block` at `vector`, and their
    /// stride; `None` when the reference is scaled.
    pub(crate) fn samples_at(
        &self,
        (reference, vector): WholeVector,
        block: (usize, usize, usize, usize),
    ) -> Option<SearchSamples<'_>> {
        Some(by_depth!(map &self.planes, planes => {
            planes.samples_at(reference, vector, block, View::Search)?
        }))
    }

    /// The planes with the luma that the decoder predicts the frame of `syntax`
    /// from.
    #[inline]
    fn with_decoded<'a>(&'a self, syntax: &'a IntraTileSyntax) -> Result<DecodedPlanes<'a>> {
        Ok(self.planes.as_ref().zip(syntax.reference_luma()?)?)
    }

    fn reference_count(&self) -> usize {
        by_depth!(&self.planes, planes => planes.references.len())
    }

    fn max_level(&self) -> usize {
        by_depth!(&self.planes, planes => planes.source.max_level())
    }

    /// [`SearchPlanes::block_match`] in the sample type of the video.
    #[inline]
    fn block_match(
        &self,
        ref_frame: usize,
        level: usize,
        block: Rect,
        step: usize,
    ) -> Option<ByDepth<BlockMatch<'_, u8>, BlockMatch<'_, u16>>> {
        Some(by_depth!(map &self.planes, planes => {
            planes.block_match(ref_frame, level, block, step)?
        }))
    }

    /// The lookahead open-loop motion fields stored for each list reference.
    pub(crate) fn open_loop(&self) -> &[Option<Arc<FrameMotion>>] {
        &self.open_loop
    }

    #[cfg(test)]
    pub(crate) fn max_pyramid_level(&self) -> usize {
        self.max_level()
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
        self.subpel_refine_with(
            syntax,
            ref_frame,
            block,
            (mv, pred),
            InterpolationFilter::EightTap,
            (true, vertical_axis),
        )
    }

    /// Whether `block` skips the predictions from two references: one with
    /// lookahead motion predicts its square with a mean open-loop SAD per
    /// sample of at most [`PresetParams::compound_skip_sad`] / 16.
    pub(crate) fn skips_compound(&self, block: (usize, usize, usize, usize)) -> bool {
        predicts_alone(&self.open_loop, self.compound_skip_sad, block)
    }

    /// Bitmask of active references that survive SAD pruning at luma `block`.
    /// Keeps every unmeasured reference, the best past and best future
    /// references when available, and any other reference whose SAD is within
    /// `margin` sixteenths of the overall best SAD. It compares at full
    /// resolution: a coarse level rounds the vectors and drops good references.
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
        let count = all_mvs.len().min(self.reference_count()).min(16);
        if margin == 0 || count <= 1 {
            return u16::MAX;
        }
        if count == 2 && bru_ref.is_none() && (backward_mask & 1) != ((backward_mask >> 1) & 1) {
            return u16::MAX;
        }
        let mut sads = [None; 16];
        for (ref_frame, mvs) in all_mvs.iter().take(count).enumerate() {
            if bru_ref == Some(ref_frame) {
                continue;
            }
            let Some(matched) = self.block_match(ref_frame, 0, block, 1) else {
                continue;
            };
            let mut positions = [(0i32, 0i32); 6];
            let mut len = 0usize;
            let mut push = |mv: MotionVector| {
                let pos = (mv.col.div_euclid(FULL), mv.row.div_euclid(FULL));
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
            let sads_of = positions[..len].iter();
            sads[ref_frame] = sads_of
                .filter_map(|&at| by_depth!(&matched, matched => matched.sad(at)))
                .min();
        }
        select_hme_refs(&sads[..count], backward_mask, margin)
    }

    pub(crate) fn hash_search_cost(
        &self,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        pred: MotionVector,
    ) -> Option<((i32, i32), u64, u32)> {
        self.hash_search_cost_with(None, ref_frame, block, pred)
    }

    pub(crate) fn hash_search_cost_with(
        &self,
        mv_rate: Option<(
            &crate::encoder_syntax::MvRateLut,
            crate::encoder_syntax::MvRateContext,
        )>,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        pred: MotionVector,
    ) -> Option<((i32, i32), u64, u32)> {
        let index = self.hash_index.as_ref()?;
        let rate = |col: i32, row: i32| self.rate_with(mv_rate, MotionVector { row, col }, pred);
        by_depth!(&self.planes, planes => planes.hash_search(index, ref_frame, block, &rate))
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
        self.search_with_filter(
            syntax,
            ref_frame,
            block,
            seeds,
            pred,
            InterpolationFilter::EightTap,
        )
    }

    /// Filter-aware motion search matching [`Self::search`] while evaluating
    /// subpel predictions under `filter` (e.g., `EightTapSharp` for
    /// `OPFL`/`RefineMV`/`TIP`).
    pub(crate) fn search_with_filter(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        seeds: &[MotionVector],
        pred: MotionVector,
        filter: InterpolationFilter,
    ) -> Result<MotionVector> {
        let pred_mv = pred;
        let mv_rate = syntax.mv_rate();
        if ref_frame >= self.reference_count() {
            return Err(TileWriterError::Unsupported("reference index"));
        }
        let open_loop = (self.me_seeds > 0)
            .then(|| self.open_loop_leaf(ref_frame, block))
            .flatten();
        let region = self
            .open_loop
            .get(ref_frame)
            .and_then(|f| f.as_ref())
            .filter(|_| self.me_seeds > 0 && (block.2 > 64 || block.3 > 64))
            .map(|f| f.region_seeds(block));
        let mut combined_seeds = [MotionVector::default(); 20];
        let mut combined_len = 0usize;
        for &s in seeds {
            if combined_len < combined_seeds.len() && !combined_seeds[..combined_len].contains(&s) {
                combined_seeds[combined_len] = s;
                combined_len += 1;
            }
        }
        if let Some(region_seeds) = region {
            for m in region_seeds.into_iter().flatten() {
                let mv = MotionVector {
                    row: i32::from(m.mv[1]) * FULL,
                    col: i32::from(m.mv[0]) * FULL,
                };
                if combined_len < combined_seeds.len()
                    && !combined_seeds[..combined_len].contains(&mv)
                {
                    combined_seeds[combined_len] = mv;
                    combined_len += 1;
                }
            }
        }
        let seeds = &combined_seeds[..combined_len];
        if self.fast_me >= 1 || self.fast_md >= 1 {
            let mut fast_seeds = [MotionVector::default(); 16];
            let mut fast_seed_len = 0usize;
            for &s in seeds {
                if fast_seed_len < fast_seeds.len() {
                    fast_seeds[fast_seed_len] = s;
                    fast_seed_len += 1;
                }
            }
            if self.fast_me == 0 && self.max_level() >= 2 {
                let (_, _, width, height) = block;
                let coarse =
                    (width.min(height).ilog2().saturating_sub(2) as usize).min(self.max_level());
                let confident = open_loop
                    .as_ref()
                    .is_some_and(|leaf| leaf.sad <= self.me_seeds.saturating_mul(leaf.samples));
                if coarse >= 2
                    && !confident
                    && let Some(matched) = self.block_match(ref_frame, coarse, block, 1)
                {
                    let scale = FULL << coarse;
                    let at_coarse =
                        |mv: MotionVector| (mv.col.div_euclid(scale), mv.row.div_euclid(scale));
                    let mut best_c = (u64::MAX, (0i32, 0i32));
                    let mut seen_c = [(0i32, 0i32); 16];
                    let mut seen_c_len = 0usize;
                    let eval_c = |(dx, dy): (i32, i32)| -> Option<u64> {
                        let sad = by_depth!(&matched, matched => matched.sad((dx, dy)))?;
                        let mv = MotionVector {
                            row: (dy * FULL) << coarse,
                            col: (dx * FULL) << coarse,
                        };
                        Some(u64::from(sad) + self.rate_with(mv_rate, mv, pred_mv))
                    };
                    let open_seeds = open_loop
                        .iter()
                        .flat_map(|leaf| leaf.seeds.iter().flatten());
                    for &seed in seeds
                        .iter()
                        .chain(&[MotionVector::default()])
                        .chain(open_seeds)
                    {
                        let pos = at_coarse(seed);
                        if push_unique(&mut seen_c, &mut seen_c_len, pos)
                            && let Some(c) = eval_c(pos)
                            && c < best_c.0
                        {
                            best_c = (c, pos);
                        }
                    }
                    let (cx, cy) = best_c.1;
                    for dy in -1..=1 {
                        for dx in -1..=1 {
                            let pos = (cx + dx, cy + dy);
                            if !seen_c[..seen_c_len].contains(&pos)
                                && let Some(c) = eval_c(pos)
                                && c < best_c.0
                            {
                                best_c = (c, pos);
                            }
                        }
                    }
                    let cmv = MotionVector {
                        row: (best_c.1.1 * FULL) << coarse,
                        col: (best_c.1.0 * FULL) << coarse,
                    };
                    if fast_seed_len < fast_seeds.len()
                        && !fast_seeds[..fast_seed_len].contains(&cmv)
                    {
                        fast_seeds[fast_seed_len] = cmv;
                        fast_seed_len += 1;
                    }
                }
            }
            let ((dx, dy), (vertical_axis, _), _, exact) = self.fast_fullpel_capped(
                mv_rate,
                ref_frame,
                block,
                (&fast_seeds[..fast_seed_len], 16),
                open_loop.as_ref(),
                pred,
            );
            let mv = MotionVector {
                row: dy * FULL,
                col: dx * FULL,
            };
            if exact {
                return Ok(mv);
            }
            return self.subpel_refine_with(
                syntax,
                ref_frame,
                block,
                (mv, pred),
                filter,
                (true, vertical_axis),
            );
        }
        let (_, _, width, height) = block;
        let coarse = (width.min(height).ilog2().saturating_sub(2) as usize).min(self.max_level());
        let matches: [_; MAX_LEVEL + 1] = core::array::from_fn(|level| {
            (level <= coarse)
                .then(|| self.block_match(ref_frame, level, block, 1))
                .flatten()
        });
        let cost = |level: usize, (dx, dy): (i32, i32)| -> Option<u64> {
            let sad = by_depth!(matches[level].as_ref()?, matched => matched.sad((dx, dy)))?;
            let mv = MotionVector {
                row: (dy * FULL) << level,
                col: (dx * FULL) << level,
            };
            Some(u64::from(sad) + self.rate_with(mv_rate, mv, pred))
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
        let mut consider_row =
            |best: &mut (u64, (i32, i32)), level: usize, (cx, y), radius: i32| {
                let (left, row) = (cx - radius, &mut sads[..=2 * radius as usize]);
                let matched = matches[level].as_ref();
                let found = matched.and_then(|m| by_depth!(m, m => m.row_sads((left, y), row)));
                let Some((first, row)) = found else {
                    return;
                };
                let room = best.0;
                let least = row.iter().copied().min();
                if least.is_none_or(|sad| u64::from(sad) >= room) {
                    return;
                }
                for (x, &sad) in (first..).zip(row) {
                    if u64::from(sad) >= room {
                        continue;
                    }
                    let mv = MotionVector {
                        row: (y * FULL) << level,
                        col: (x * FULL) << level,
                    };
                    let cost = u64::from(sad) + self.rate_with(mv_rate, mv, pred_mv);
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
        let mut seen = [(0i32, 0i32); 16];
        let mut seen_len = 0usize;
        for &seed in seeds.iter().chain(&zero).chain(open_seeds.clone()) {
            let pos = at_level(seed, coarse);
            if push_unique(&mut seen, &mut seen_len, pos) {
                consider(&mut best, coarse, pos);
            }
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
        let fine_radius = 2;
        let mut fine_center = (0i32, 0i32);
        for level in (0..coarse).rev() {
            let (cx, cy) = (best.1.0 * 2, best.1.1 * 2);
            fine_center = (cx, cy);
            best = (u64::MAX, (cx, cy));
            for dy in -fine_radius..=fine_radius {
                consider_row(&mut best, level, (cx, cy + dy), fine_radius);
            }
        }
        if coarse > 0 {
            seen_len = 0;
            for &seed in seeds.iter().chain(open_seeds) {
                let pos = at_level(seed, 0);
                if ((pos.0 - fine_center.0).abs() > fine_radius
                    || (pos.1 - fine_center.1).abs() > fine_radius)
                    && push_unique(&mut seen, &mut seen_len, pos)
                {
                    consider(&mut best, 0, pos);
                }
            }
        }
        let best_rate = self.rate_with(
            mv_rate,
            MotionVector {
                row: best.1.1 * FULL,
                col: best.1.0 * FULL,
            },
            pred_mv,
        );
        let full_coverage = matches[0]
            .as_ref()
            .is_some_and(|matched| by_depth!(matched, m => m.size == (width, height)));
        let mut exact = full_coverage && best.0 <= best_rate;
        let sb_is_screen = self
            .screen_map
            .as_ref()
            .is_none_or(|m| m.block_is_screen(block.0, block.1, block.2, block.3));
        if !exact
            && sb_is_screen
            && let Some((hpos, hcost, hsad)) =
                self.hash_search_cost_with(mv_rate, ref_frame, block, pred_mv)
            && hcost <= best.0
        {
            best = (hcost, hpos);
            exact = hsad == 0;
        }
        let mv = MotionVector {
            row: best.1.1 * FULL,
            col: best.1.0 * FULL,
        };
        if exact || self.subpel_depth == 0 {
            return Ok(mv);
        }
        self.subpel_refine_with(syntax, ref_frame, block, (mv, pred), filter, (false, false))
    }

    /// Full-pel seed evaluation and bounded cardinal diamond refinement at
    /// level 0 when coarse pyramids are omitted. Returns `((dx, dy),
    /// (vertical, full_coverage), cost, exact)` where `vertical` marks the
    /// winning gradient axis for level-3 half-pel probing and `full_coverage`
    /// indicates whether the level-0 match covered the entire `block`.
    #[inline(never)]
    fn fast_fullpel_capped(
        &self,
        mv_rate: Option<(
            &crate::encoder_syntax::MvRateLut,
            crate::encoder_syntax::MvRateContext,
        )>,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        (seeds, seed_cap): (&[MotionVector], usize),
        open_loop: Option<&OpenLoopLeaf>,
        pred: MotionVector,
    ) -> ((i32, i32), (bool, bool), u64, bool) {
        let (_, _, width, height) = block;
        let decimate = usize::from(self.fast_me >= 3 && height >= 16);
        let Some(matched) = self.block_match(ref_frame, 0, block, 1 << decimate) else {
            return ((0, 0), (false, true), u64::MAX, false);
        };
        let full_coverage = by_depth!(&matched, m => m.size == (width, height));
        let full_sad = |vector| {
            let matched = self.block_match(ref_frame, 0, block, 1)?;
            by_depth!(matched, matched => matched.sad(vector))
        };
        let cost = |(dx, dy): (i32, i32), sad: u32| {
            let mv = MotionVector {
                row: dy * FULL,
                col: dx * FULL,
            };
            (u64::from(sad) << decimate) + self.rate_with(mv_rate, mv, pred)
        };
        let score_sad = |pos: (i32, i32)| -> Option<(u64, u32)> {
            let sad = by_depth!(&matched, matched => matched.sad(pos))?;
            Some((cost(pos, sad), sad))
        };
        let score = |pos: (i32, i32)| -> Option<u64> { score_sad(pos).map(|(cost, _)| cost) };
        let mut best = (u64::MAX, (0, 0));
        let mut second_best: Option<(u64, (i32, i32))> = None;
        let mut best_sad = u32::MAX;
        let mut seen = [(0i32, 0i32); 16];
        let mut seen_len = 0usize;
        let cap = seed_cap.min(seen.len());
        let mut try_seed = |seed: MotionVector| -> bool {
            if seen_len >= cap {
                return false;
            }
            let pos = (seed.col.div_euclid(FULL), seed.row.div_euclid(FULL));
            if seen[..seen_len].contains(&pos) {
                return true;
            }
            seen[seen_len] = pos;
            seen_len += 1;
            if let Some((cost, sad)) = score_sad(pos) {
                if cost < best.0 {
                    if (best.1.0 - pos.0).abs() + (best.1.1 - pos.1).abs() > 4 {
                        second_best = (best.0 != u64::MAX).then_some(best);
                    }
                    best = (cost, pos);
                    best_sad = sad;
                } else if (best.1.0 - pos.0).abs() + (best.1.1 - pos.1).abs() > 4
                    && second_best.is_none_or(|(sc, _)| cost < sc)
                {
                    second_best = Some((cost, pos));
                }
            }
            true
        };
        let open_seeds = open_loop
            .iter()
            .flat_map(|leaf| leaf.seeds.iter().flatten().copied());
        if self.fast_me >= 2 {
            let open_own = open_loop.and_then(|leaf| leaf.seeds[0]);
            let open_parent = open_loop.and_then(|leaf| leaf.seeds[1]);
            let prioritized = [
                seeds.first().copied(),
                open_own,
                Some(MotionVector::default()),
                seeds.get(1).copied(),
                open_parent,
            ];
            for seed in prioritized
                .into_iter()
                .flatten()
                .chain(seeds.iter().skip(2).copied())
                .chain(open_seeds)
            {
                if !try_seed(seed) {
                    break;
                }
            }
        } else {
            for seed in seeds
                .iter()
                .copied()
                .chain(core::iter::once(MotionVector::default()))
                .chain(open_seeds)
            {
                if !try_seed(seed) {
                    break;
                }
            }
        }
        if best_sad == 0 && full_coverage {
            let exact = decimate == 0 || full_sad(best.1) == Some(0);
            if exact {
                return (best.1, (false, true), best.0, true);
            }
        }
        let sb_is_screen = self
            .screen_map
            .as_ref()
            .is_none_or(|m| m.block_is_screen(block.0, block.1, block.2, block.3));
        if sb_is_screen
            && (self.fast_me < 2
                || self.screen_map.is_some()
                || (u64::from(best_sad) << decimate) > (width * height) as u64 >> 2)
            && (self.fast_me < 2
                || self.screen_map.is_some()
                || ref_frame == 0
                || width.max(height) <= 32)
            && let Some((hpos, hcost, hsad)) =
                self.hash_search_cost_with(mv_rate, ref_frame, block, pred)
        {
            if hsad == 0 {
                let (full_best_cost, best_exact) = if !full_coverage {
                    (best.0, false)
                } else if decimate == 0 {
                    (best.0, best_sad == 0)
                } else if best.0 == u64::MAX {
                    (u64::MAX, false)
                } else {
                    match full_sad(best.1) {
                        Some(sad) => {
                            let mv = MotionVector {
                                row: best.1.1 * FULL,
                                col: best.1.0 * FULL,
                            };
                            (u64::from(sad) + self.rate_with(mv_rate, mv, pred), sad == 0)
                        }
                        None => (u64::MAX, false),
                    }
                };
                if best_exact && full_best_cost < hcost {
                    return (best.1, (false, full_coverage), best.0, full_coverage);
                }
                if hcost <= full_best_cost {
                    return (hpos, (false, full_coverage), hcost, full_coverage);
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
        if limit == 0
            || (self.fast_me >= 3
                && (u64::from(best_sad) << decimate) <= (((width * height) as u64) >> 2))
        {
            return (best.1, (false, full_coverage), best.0, false);
        }
        let origin = best.1;
        let in_range = |(x, y): (i32, i32)| (x - origin.0).abs().max((y - origin.1).abs()) <= limit;
        let diamond = |best: &mut (u64, (i32, i32)), step: i32, max_steps: usize| -> [u64; 4] {
            let mut prev: Option<(i32, i32)> = None;
            let mut last_costs = [u64::MAX; 4];
            for _ in 0..max_steps {
                let center = best.1;
                let mut next = *best;
                last_costs = [u64::MAX; 4];
                let pair = (step == 1 && prev.is_none_or(|p| p.0 == center.0))
                    .then(|| by_depth!(&matched, matched => matched.side_sads(center)))
                    .flatten();
                for (i, &(dr, dc)) in CARDINAL.iter().enumerate() {
                    let pos = (center.0 + dc * step, center.1 + dr * step);
                    if prev == Some(pos) || !in_range(pos) {
                        continue;
                    }
                    let value = match (dc, pair) {
                        (-1, Some([left, _])) => cost(pos, left),
                        (1, Some([_, right])) => cost(pos, right),
                        _ => {
                            let Some(value) = score(pos) else { continue };
                            value
                        }
                    };
                    last_costs[i] = value;
                    if value < next.0 {
                        next = (value, pos);
                    }
                }
                if next.1 == center {
                    break;
                }
                prev = Some(center);
                *best = next;
            }
            last_costs
        };
        let tz_refine = |best: &mut (u64, (i32, i32)), stride8_scan: bool| {
            let start = best.1;
            let mut r = 1i32;
            let mut stale = 0u8;
            while r <= limit {
                let d = (r * 3 + 2) >> 2;
                let ring = [
                    (0, r),
                    (0, -r),
                    (r, 0),
                    (-r, 0),
                    (d, d),
                    (d, -d),
                    (-d, d),
                    (-d, -d),
                ];
                let mut improved = false;
                for (dx, dy) in ring {
                    let pos = (start.0 + dx, start.1 + dy);
                    if !in_range(pos) {
                        continue;
                    }
                    if let Some(c) = score(pos)
                        && c < best.0
                    {
                        *best = (c, pos);
                        improved = true;
                    }
                }
                if improved {
                    stale = 0;
                } else {
                    stale += 1;
                    if r >= 8 && stale >= 2 {
                        break;
                    }
                }
                r <<= 1;
            }
            if stride8_scan && (best.1.0 - start.0).abs().max((best.1.1 - start.1).abs()) >= 8 {
                let anchor = best.1;
                for dy in (-16..=16).step_by(8) {
                    for dx in (-16..=16).step_by(8) {
                        let pos = (anchor.0 + dx, anchor.1 + dy);
                        if in_range(pos)
                            && let Some(c) = score(pos)
                            && c < best.0
                        {
                            *best = (c, pos);
                        }
                    }
                }
            }
            if limit >= 2 {
                diamond(best, 2, (limit / 2).clamp(1, 8) as usize);
            }
            diamond(best, 1, 2);
        };
        let result = match self.fast_me {
            1 => {
                let confident = open_loop
                    .is_some_and(|leaf| leaf.sad <= self.me_seeds.saturating_mul(leaf.samples));
                if confident {
                    diamond(&mut best, 1, 1);
                } else {
                    if limit >= 2 {
                        diamond(&mut best, 2, (limit / 2).clamp(1, 8) as usize);
                    }
                    diamond(&mut best, 1, 2);
                }
                (best.1, (false, full_coverage), best.0, false)
            }
            2 => {
                diamond(&mut best, 1, 3);
                (best.1, (false, full_coverage), best.0, false)
            }
            _ => {
                if self.fast_me == 0 {
                    if best.0 <= (width * height) as u64 {
                        return (best.1, (false, full_coverage), best.0, false);
                    }
                    tz_refine(&mut best, true);
                    (best.1, (false, full_coverage), best.0, false)
                } else {
                    let area = (width * height) as u64;
                    let thresh = area >> if seed_cap <= 4 { 1 } else { 2 };
                    if (u64::from(best_sad) << decimate) <= thresh {
                        return (best.1, (false, full_coverage), best.0, false);
                    }
                    let last_costs = diamond(&mut best, 1, 1);
                    let vertical = if best.1 != origin {
                        best.1.1 != origin.1
                    } else {
                        last_costs[0].min(last_costs[1]) < last_costs[2].min(last_costs[3])
                    };
                    return (best.1, (vertical, full_coverage), best.0, false);
                }
            }
        };
        if self.fast_me == 0
            && let Some(mut alt) = second_best.filter(|&(sc, _)| sc <= best.0 + (best.0 >> 2) + 64)
        {
            diamond(&mut alt, 1, 2);
            if alt.0 < result.2 {
                return (alt.1, (false, full_coverage), alt.0, false);
            }
        }
        result
    }

    /// Fast motion search for `fast_md >= 2`: integer diamond followed by
    /// Bilinear+SAD subpel probing, returning `(mv, best_sad_with_rate)`. Skips
    /// subpel refinement if `fullpel_cost` already exceeds `cutoff_cost` by > 25%.
    pub(crate) fn search_fast_sad_cost(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        seeds: &[MotionVector],
        pred: MotionVector,
        cutoff_cost: u64,
    ) -> Result<(MotionVector, u64)> {
        self.search_fast_sad_cost_with_filter(
            syntax,
            ref_frame,
            block,
            seeds,
            (pred, cutoff_cost),
            InterpolationFilter::EightTap,
        )
    }

    /// Filter-aware [`Self::search_fast_sad_cost`], preserving `filter` (e.g.,
    /// `EightTapSharp`) during 1/8-pel SATD tie-breaking.
    pub(crate) fn search_fast_sad_cost_with_filter(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        seeds: &[MotionVector],
        (pred, cutoff_cost): (MotionVector, u64),
        filter: InterpolationFilter,
    ) -> Result<(MotionVector, u64)> {
        let open_loop = self.open_loop_leaf(ref_frame, block);
        if ref_frame >= self.reference_count() {
            return Err(TileWriterError::Shape("reference frame"));
        }
        let leaf_ref = syntax.ref_backward_mask() != 0;
        let seed_cap = if self.fast_me >= 3 && leaf_ref {
            4
        } else if self.fast_me >= 3 {
            5
        } else if self.fast_me >= 2 {
            7
        } else {
            6
        };
        let mv_rate_ctx = syntax.mv_rate();
        let (fullpel, (vertical_axis, full_coverage), mut fullpel_cost, exact) = self
            .fast_fullpel_capped(
                mv_rate_ctx,
                ref_frame,
                block,
                (seeds, seed_cap),
                open_loop.as_ref(),
                pred,
            );
        let mv = MotionVector {
            row: fullpel.1 * FULL,
            col: fullpel.0 * FULL,
        };
        if exact {
            return Ok((mv, fullpel_cost));
        }
        if !full_coverage && fullpel_cost != u64::MAX {
            let mv_rate = self.rate_with(mv_rate_ctx, mv, pred);
            fullpel_cost = self.mv_sad_strided(syntax, ref_frame, block, mv, 1)? + mv_rate;
        } else if self.fast_me >= 3 && block.3 >= 16 && block.3.is_multiple_of(2) {
            let mv_rate = self.rate_with(mv_rate_ctx, mv, pred);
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
            (vertical_axis, fullpel_cost),
            filter,
        )
    }

    /// Direct luma SAD of `mv` against `ref_frame`, which has the brightness of
    /// the source in a fade, using fast bilinear interpolation on padded
    /// reference planes when available.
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

    /// The SAD of `block` at `vector`, when the search has the samples.
    pub(crate) fn whole_sad(
        &self,
        vector: WholeVector,
        block: (usize, usize, usize, usize),
    ) -> Option<u64> {
        by_depth!(&self.planes, planes => planes.whole_sad(vector, block, View::Search))
    }

    /// The SAD of `block` at the zero vector of an unscaled reference 0.
    pub(crate) fn zero_sad(&self, block: (usize, usize, usize, usize)) -> Option<u64> {
        by_depth!(&self.planes, planes => planes.zero_sad(block))
    }

    /// [`SearchPlanes::vector_sad`] in the sample type of the video.
    fn mv_sad_strided(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        mv: MotionVector,
        row_step: usize,
    ) -> Result<u64> {
        by_depth!(self.with_decoded(syntax)?, (planes, decoded) => {
            planes.vector_sad(&decoded, ref_frame, block, mv, row_step)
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
        Ok(sad + self.rate_with(syntax.mv_rate(), mv, pred))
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
        if let [(ref_frame, mv)] = *lists
            && let Some(satd) = self.integer_satd(ref_frame, block, mv)
        {
            return Ok(satd);
        }
        if (filter == InterpolationFilter::Bilinear
            || (self.fast_me >= 3 && filter != InterpolationFilter::EightTapSharp))
            && let Some(satd) =
                by_depth!(&self.planes, planes => planes.bilinear_satd(lists, block)?)
        {
            return Ok(satd);
        }
        by_depth!(self.with_decoded(syntax)?, (planes, decoded) => {
            planes.decoded_satd(&decoded, lists, filter, block)
        })
    }

    /// The cost of `bits` in the same units as the block's luma SATD.
    pub(crate) fn satd_bits_cost(&self, (w, h): (usize, usize), bits: Bits) -> u64 {
        crate::kernels::satd_tile(w, h) * self.bits_cost(bits)
    }

    /// The cost of `bits` in SAD units.
    pub(crate) fn bits_cost(&self, bits: Bits) -> u64 {
        bits.0.saturating_mul(self.sad_lambda_q8) >> 16
    }

    /// The cost of one bit in SAD units, in Q8.
    pub(crate) const fn sad_lambda_q8(&self) -> u64 {
        self.sad_lambda_q8
    }

    /// Whether the search reads `ref_frame` with the brightness of the source.
    pub(crate) fn matched(&self, ref_frame: usize) -> bool {
        by_depth!(&self.planes, planes => {
            planes.references.get(ref_frame).is_some_and(planes::Pyramid::is_matched)
        })
    }

    /// Whether `ref_frame` has another size than the frame: its predictions
    /// interpolate at vectors of whole samples too.
    pub(crate) fn scaled(&self, ref_frame: usize) -> bool {
        by_depth!(&self.planes, planes => {
            planes.references.get(ref_frame).is_some_and(planes::Pyramid::scaled)
        })
    }

    /// Direct whole-pel luma SATD from `ref_frame`'s full plane without
    /// subpel interpolation; `None` when fractional or out of range.
    pub(crate) fn integer_satd(
        &self,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        mv: MotionVector,
    ) -> Option<u64> {
        by_depth!(&self.planes, planes => planes.integer_satd(ref_frame, block, mv))
    }

    /// Full-pel and subpel probes share this `0.5x` SAD-domain MV rate cost
    /// (`sqrt(lambda)/2`) from the tile-cached [`MvRateLut`] when available,
    /// falling back to a compact shell formula without syntax.
    pub(crate) fn rate_with(
        &self,
        mv_rate: Option<(
            &crate::encoder_syntax::MvRateLut,
            crate::encoder_syntax::MvRateContext,
        )>,
        mv: MotionVector,
        pred: MotionVector,
    ) -> u64 {
        if let Some((lut, ctx)) = mv_rate {
            let cost = self.bits_cost(lut.mvd_bits(mv, pred, ctx.frame_precision, ctx));
            return if self.fast_md < 3 { cost >> 1 } else { cost };
        }
        self.rate(mv, pred)
    }

    /// Exact `1.0x` SAD-domain MV bit cost from the tile-cached [`MvRateLut`]
    /// (for SATD/mode-decision scoring where `satd_tile` restores RD units).
    pub(crate) fn exact_rate_with(
        &self,
        mv_rate: Option<(
            &crate::encoder_syntax::MvRateLut,
            crate::encoder_syntax::MvRateContext,
        )>,
        mv: MotionVector,
        pred: MotionVector,
    ) -> u64 {
        if let Some((lut, ctx)) = mv_rate {
            return self.bits_cost(lut.mvd_bits(mv, pred, ctx.frame_precision, ctx));
        }
        self.rate(mv, pred)
    }

    pub(super) fn rate_raw_bits(&self, mv: MotionVector, pred: MotionVector) -> u64 {
        let shell = ((mv.row - pred.row).unsigned_abs() + (mv.col - pred.col).unsigned_abs())
            / self.mv_step;
        2 * u64::from(log2_q8(shell + 1)) + 256
    }

    pub(crate) fn rate(&self, mv: MotionVector, pred: MotionVector) -> u64 {
        self.bits_cost(Bits(self.rate_raw_bits(mv, pred)))
    }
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

/// Bitmask of references that survive SAD pruning: keeps every unmeasured
/// reference, the best past and best future references when available, and any
/// other reference whose SAD is within `margin` sixteenths of the overall best
/// SAD.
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

#[cfg(test)]
mod tests {
    use super::planes::{Pyramid, matched, next_id};
    use super::*;
    use crate::encoder_syntax::INTERP_FILTERS;
    use crate::hme::Plane;
    use crate::padded_source::PaddedSource;
    use crate::screen::SourceHashTables;
    use splot_recon::ReconSample;

    #[test]
    fn odd_levels_repeat_the_last_sample_and_row() {
        let input = [[1u8, 8, 2], [5, 7, 9], [3, 10, 6]];
        let full = Plane::build(3, 3, 0, |y, out| out.copy_from_slice(&input[y]));
        let built = Pyramid::build(crate::simd_backend(), Arc::new(full), true, false);
        let half = built.level(1).unwrap();
        let quarter = built.level(2).unwrap();

        assert_eq!(half.row(0), &[5, 6]);
        assert_eq!(half.row(1), &[7, 6]);
        assert_eq!(quarter.row(0), &[6]);
        assert_eq!(half.block(-1, -1, 3, 1).unwrap()[..3], [5, 5, 6]);
        assert_eq!(half.block(-1, 2, 4, 1).unwrap()[..4], [7, 7, 6, 6]);
    }

    /// A dimmed reference gets the brightness of the source back, up to the
    /// largest sample of 10 bits; one that only moved stays as it is.
    #[test]
    fn only_a_brightness_change_scales_a_reference() {
        let texture = |x: usize, y: usize| 400 + 200 * ((x / 3 + y / 5) % 4) as u16;
        let plane = |sample: &dyn Fn(usize, usize) -> u16| {
            Plane::build(32, 32, 4, |y, out| {
                for (x, out) in out.iter_mut().enumerate() {
                    *out = sample(x, y);
                }
            })
        };
        let source = plane(&texture);
        let dimmed = plane(&|x, y| texture(x, y) / 2);
        let backend = crate::test_simd_backend();
        let (scaled, gain) = matched(backend, &source, &dimmed, (32, 32)).unwrap();
        assert_eq!(gain, 2 << 12);
        for y in 0..32 {
            assert_eq!(scaled.row(y), source.row(y));
        }
        let peak = matched(
            backend,
            &source,
            &plane(&|x, _| if x == 0 { 700 } else { 300 }),
            (32, 32),
        );
        assert_eq!(peak.unwrap().0.row(0)[0], 1023);
        assert!(
            matched(
                backend,
                &source,
                &plane(&|x, y| texture(x + 1, y)),
                (32, 32)
            )
            .is_none()
        );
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
    fn pyramid_builds_coarse_levels_on_request() {
        let plane = || Plane::build(8, 8, 0, |y, out| out.fill(y as u16));
        let lazy = Pyramid::build(crate::simd_backend(), Arc::new(plane()), false, false);
        assert_eq!(lazy.max_level(), 0);
        assert!(lazy.level(0).is_some());
        assert!(lazy.level(1).is_none());
        assert!(lazy.level(2).is_none());
        let full = Pyramid::build(crate::simd_backend(), Arc::new(plane()), true, false);
        assert_eq!(full.max_level(), MAX_LEVEL);
        assert!(full.level(1).is_some() && full.level(2).is_some());
    }

    fn search_of(
        references: Vec<Pyramid<u16>>,
        source: Pyramid<u16>,
        fast_me: u8,
        range: i32,
    ) -> MotionSearch {
        MotionSearch {
            planes: ByDepth::Ten(SearchPlanes {
                backend: crate::simd_backend(),
                id: next_id(),
                references,
                source,
            }),
            range,
            subpel_depth: 1,
            mv_step: 2,
            sad_lambda_q8: 0,
            open_loop: Vec::new(),
            me_seeds: 4,
            compound_skip_sad: 0,
            fast_me,
            fast_md: 0,
            hash_index: None,
            screen_map: None,
            warp_bits: 0,
        }
    }

    #[test]
    fn the_second_open_loop_vector_is_the_best_of_the_other_side() {
        let plane = || {
            let plane = Plane::build(64, 64, 64, |_, row| row.fill(0));
            Pyramid::build(crate::simd_backend(), Arc::new(plane), false, false)
        };
        let field = |sad, dx| {
            let motion = Motion { sad, mv: [dx, 0] };
            Some(Arc::new(FrameMotion::from_fn((1, 1), |_, _, _| motion)))
        };
        let mut motion = search_of((0..4).map(|_| plane()).collect(), plane(), 1, 0);
        motion.open_loop = vec![
            field(9000, 1),
            field(9500, 2),
            field(9900, 3),
            field(9800, 4),
        ];
        let block = (0, 0, 64, 64);
        let first = (0, (1, 0));
        for (later, other) in [
            (0b1100, Some((3, (4, 0)))),
            (0b0010, Some((1, (2, 0)))),
            (0, None),
        ] {
            assert_eq!(motion.open_loop_vectors(block, later), Some((first, other)));
        }
        motion.compound_skip_sad = 40;
        let alone = motion.open_loop_vectors(block, 0b1100);
        assert_eq!(alone, Some((first, None)));
    }

    /// A single row of equal errors gives one nonzero coefficient per
    /// transform row. Its SATD is the tile side times the row's SAD.
    #[test]
    fn satd_rate_matches_the_kernel_at_both_depths() {
        use crate::kernels::{BlockDims, satd_with};

        let backend = crate::simd_backend();
        let plane = Plane::build(16, 8, 0, |_, row| row.fill(0));
        let source = Pyramid::build(backend, Arc::new(plane), false, false);
        let mut motion = search_of(vec![], source, 0, 0);
        for (w, h) in [(4, 8), (8, 4), (8, 8), (16, 8)] {
            let dims = BlockDims::new(w, h).unwrap();
            let mut row = [0u8; 128];
            row[..w].fill(1);
            let high = row.map(|v| 512 + 4 * u16::from(v));
            let low_satd = satd_with(backend, (&row, w), (&[0; 128], w), dims);
            let high_satd = satd_with(backend, (&high, w), (&[512; 128], w), dims);
            let bits = Bits::whole(w as u32);
            for (step, satd) in [(1, low_satd), (4, high_satd)] {
                motion.sad_lambda_q8 = step << 8;
                assert_eq!(motion.bits_cost(bits), step * w as u64);
                assert_eq!(motion.satd_bits_cost((w, h), bits), satd, "{w}x{h}");
            }
        }
    }

    /// An exact reference two samples away stays, although a quarter-size level
    /// cannot hold its vector and matches a brighter copy at rest better.
    #[test]
    fn reference_pruning_compares_at_full_resolution() {
        let copy = |shift: usize, lift: u16| {
            let plane = Plane::build(48, 48, EDGE, |y, row| {
                for (x, dst) in row.iter_mut().enumerate() {
                    let wave = |at: usize| (at as f64 * core::f64::consts::PI / 8.0).sin();
                    *dst = (400.0 + 200.0 * (wave(x + shift) + wave(y + shift))) as u16 + lift;
                }
            });
            Pyramid::build(crate::simd_backend(), Arc::new(plane), true, false)
        };
        let search = search_of(vec![copy(2, 24), copy(0, 0)], copy(2, 0), 0, 8);
        let at = |samples: i32| crate::encoder_syntax::SingleMvs {
            global: MotionVector {
                row: samples * FULL,
                col: samples * FULL,
            },
            near: Vec::new(),
            new_bases: Vec::new(),
            stack: Vec::new(),
        };
        let mask = search.hme_ref_mask((16, 16, 16, 16), &[at(0), at(2)], None, 0, 6);
        assert_eq!(mask & 0b11, 0b10);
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
            let pyramid =
                |plane| Pyramid::build(crate::simd_backend(), Arc::new(plane), false, false);
            search_of(vec![pyramid(reference)], pyramid(source), fast_me, range)
        };
        let block = (16, 16, 16, 16);
        let zero = MotionVector::default();
        let fullpel = |search: &MotionSearch, block, open: Option<&OpenLoopLeaf>| {
            let (vector, (vertical, _), ..) =
                search.fast_fullpel_capped(None, 0, block, (&[], 16), open, zero);
            (vector, vertical)
        };

        let l1 = make_search(1, 8, (5, 0));
        let (mv1, _) = fullpel(&l1, block, None);
        assert_eq!(mv1, (5, 0), "level 1 step-2 diamond reaches beyond 3 steps");

        let confident_open = OpenLoopLeaf {
            seeds: [Some(zero), None, None, None, None, None],
            sad: 100,
            samples: 256,
        };
        for (sad, expected) in [(100, (1, 0)), (l1.me_seeds * 256 + 1, (5, 0))] {
            let open = OpenLoopLeaf {
                sad,
                ..confident_open
            };
            let (mv, _) = fullpel(&l1, block, Some(&open));
            assert_eq!(mv, expected, "level 1 open-loop SAD {sad}");
        }

        let l2 = make_search(2, 8, (5, 0));
        let (mv2_unseeded, _) = fullpel(&l2, block, None);
        assert!(
            mv2_unseeded.0.abs() + mv2_unseeded.1.abs() <= 3,
            "level 2 bounded to at most 3 small-diamond steps, got {mv2_unseeded:?}"
        );
        let mut open = confident_open;
        open.seeds[0] = Some(MotionVector {
            row: 0,
            col: 4 * FULL,
        });
        let (mv2_seeded, _) = fullpel(&l2, block, Some(&open));
        assert_eq!(mv2_seeded, (5, 0), "level 2 refines from open-loop seed");

        for (shift, vertical) in [((3, 0), false), ((0, -3), true)] {
            let search = make_search(3, 8, shift);
            let (mv, axis) = fullpel(&search, block, None);
            assert!(mv.0.abs() + mv.1.abs() <= 1);
            assert_eq!(axis, vertical, "level 3 shift {shift:?}");
        }
        for shift in [(-1, 0), (1, 0)] {
            let search = make_search(3, 8, shift);
            for block in [(20, 20, 8, 8), (20, 16, 8, 16)] {
                assert_eq!(fullpel(&search, block, None), (shift, false));
            }
        }

        let l3_tie = make_search(3, 8, (0, 0));
        let (mv3_tie, vert_tie) = fullpel(&l3_tie, block, None);
        assert_eq!(mv3_tie, (0, 0));
        assert!(
            !vert_tie,
            "unmoved level 3 selects gentler horizontal gradient axis"
        );

        let l3_zero_range = make_search(3, 0, (1, 0));
        let (mv3_0, _) = fullpel(&l3_zero_range, block, None);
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
                label: "l1_wide",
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

    fn check_hash_search<T: splot_recon::ReconSample>(bd: BitDepth) {
        let make_plane = |pad: usize, ox: usize, oy: usize, delta: u16| {
            Plane::<T>::build(256, 192, pad, |y, row| {
                let sample = |value| T::try_from_u16(value).unwrap();
                row.fill(sample(234));
                if (oy + 8..oy + 16).contains(&y) {
                    let dy = y - (oy + 8);
                    for dx in 0..8 {
                        let dark = (dx + dy * 2).is_multiple_of(3);
                        let value: u16 = if dark { 44 } else { 234 };
                        row[ox + 8 + dx] = sample(if (dx ^ dy) & 1 == 0 {
                            value + delta
                        } else {
                            value - delta
                        });
                    }
                }
            })
        };
        let reference = make_plane(EDGE, 16, 16, 0);
        let source = make_plane(0, 160, 112, 0);
        let tables = SourceHashTables::of_luma(
            crate::simd_backend(),
            reference.visible().unwrap(),
            bd,
            true,
        )
        .map(Arc::new);
        let idx =
            InterHashIndex::build(crate::simd_backend(), &source, [tables], true, false).unwrap();
        let hit = idx.search(&source, &reference, 0, (160, 112, 16, 16), &|_, _| 0);
        assert_eq!(hit, Some(((-144, -96), 0, 0)));

        let noisy_ref = make_plane(EDGE, 16, 16, 1);
        let hit_q = idx.search(&source, &noisy_ref, 0, (160, 112, 16, 16), &|_, _| 0);
        assert_eq!(hit_q.map(|(mv, ..)| mv), Some((-144, -96)));
    }

    #[test]
    fn inter_hash_index_recovers_large_shift_and_quantized_recon() {
        check_hash_search::<u8>(BitDepth::Eight);
        check_hash_search::<u16>(BitDepth::Ten);
    }

    /// The answers of `search` on blocks at every edge of a frame of `size`,
    /// for vectors that leave the frame on each side, at each pyramid level.
    fn answers(search: &MotionSearch, syntax: &IntraTileSyntax, size: (u32, u32)) -> Vec<String> {
        let near = |row, col| MotionVector { row, col };
        let mvs = [
            (0, 0),
            (-26, 11),
            (-600, 5),
            (37, -640),
            (500, 608),
            (96, 900),
        ];
        let none = crate::encoder_syntax::SingleMvs {
            global: near(16, 24),
            near: mvs.map(|(row, col)| near(row, col)).to_vec(),
            new_bases: Vec::new(),
            stack: Vec::new(),
        };
        let mut answers = Vec::new();
        let (right, bottom) = (size.0 as usize, size.1 as usize);
        for block in [
            (0, 0, 8, 8),
            (40, 24, 8, 16),
            (48, 0, 16, 32),
            (right - 64, bottom - 32, 64, 32),
            (right - 16, bottom - 16, 16, 16),
            (right - 8, bottom - 8, 8, 8),
            (right - 4, bottom - 8, 4, 8),
            (0, bottom - 8, 32, 8),
            (8, 8, 128, 64),
        ]
        .into_iter()
        .filter(|(x, y, width, height)| x + width <= right && y + height <= bottom)
        {
            let lists = [none.clone(), none.clone()];
            let mask = search.hme_ref_mask(block, &lists, Some(3), 0, 4);
            answers.push(format!("{block:?} {mask:#x} {:?}", search.zero_sad(block)));
            for (reference, (row, col)) in (0..2).flat_map(|r| mvs.map(|mv| (r, mv))) {
                let (mv, pred) = (near(row, col), near(3, -5));
                let lists = [(reference, mv), (1 - reference, near(col, row))];
                let satds =
                    [InterpolationFilter::Bilinear, InterpolationFilter::EightTap].map(|filter| {
                        [&lists[..1], &lists].map(|lists| {
                            search
                                .prediction_satd(syntax, lists, filter, block)
                                .unwrap()
                        })
                    });
                let levels: Vec<_> = (0..=search.max_level())
                    .map(|level| {
                        let matched = search.block_match(reference, level, block, 1)?;
                        by_depth!(matched, m => m.sad((col >> (3 + level), row >> (3 + level))))
                    })
                    .collect();
                answers.push(format!(
                    "{block:?} {reference} {mv:?}: {:?} {:?} {:?} {:?} {:?} {satds:?} {levels:?}",
                    search
                        .search(syntax, reference, block, &[mv], pred)
                        .unwrap(),
                    search
                        .search_fast_sad_cost(syntax, reference, block, &[mv], pred, u64::MAX)
                        .unwrap(),
                    search.mv_sad(syntax, reference, block, mv).unwrap(),
                    search.integer_satd(reference, block, mv),
                    search.hash_search_cost(reference, block, pred),
                ));
            }
        }
        answers
    }

    /// The SAD at vectors of whole samples that leave the frame is that of a
    /// reference that repeats its edge samples.
    fn check_edges<T: ReconSample>(
        (search, syntax): (&MotionSearch, &IntraTileSyntax),
        source: &PaddedSource<T>,
        decoded: &ReferenceLuma<'_, T>,
    ) {
        let (luma, stride, ..) = source.luma();
        let check = |view: &splot_recon::PlaneSlice<'_, T>, _: &_| {
            let last = (view.width() as i32 - 1, view.height() as i32 - 1);
            for ((x, y), (dx, dy)) in [
                ((0, 0), (-75, -70)),
                ((last.0 - 7, last.1 - 7), (70, 75)),
                ((0, last.1 - 7), (-3, 2)),
                ((last.0 - 7, 0), (5, -9)),
                ((48, 32), (1, 1)),
            ] {
                let sad = |i: i32| {
                    let (x, y) = (x + i % 8, y + i / 8);
                    let moved = ((x + dx).clamp(0, last.0), (y + dy).clamp(0, last.1));
                    let sample = view.row(moved.1 as usize)[moved.0 as usize].to_u16();
                    let source = luma[y as usize * stride + x as usize].to_u16();
                    u32::from(source.abs_diff(sample))
                };
                let expected: u32 = (0..64).map(sad).sum();
                let block = (x as usize, y as usize, 8, 8);
                let mv = MotionVector {
                    row: dy * FULL,
                    col: dx * FULL,
                };
                let found = search.mv_sad_strided(syntax, 0, block, mv, 1).unwrap();
                assert_eq!(found, u64::from(expected), "{block:?} {mv:?}");
                let matched = search.block_match(0, 0, block, 1).unwrap();
                let found = by_depth!(matched, matched => matched.sad((dx, dy)));
                assert_eq!(found.unwrap_or(expected), expected, "{block:?} {mv:?}");
            }
        };
        decoded.read(0, check).unwrap();
    }

    /// The padded planes give the predictions of the decoder, also across and past the frame edges.
    fn check_predictions(search: &MotionSearch, syntax: &IntraTileSyntax, (w, h): (u32, u32)) {
        let (right, bottom) = ((w as usize - 1) & !15, (h as usize - 1) & !15);
        let corners = [(0, 0), (right, 0), (0, bottom), (right, bottom)];
        let vectors = [(3, -5), (-20, 41), (8, 6), (-1300, 700), (900, -2000)];
        let filters = [&INTERP_FILTERS[..], &[InterpolationFilter::Bilinear]].concat();
        let blocks = [(16, 16), (8, 4), (4, 32), (64, 16)];
        let blocks = blocks
            .iter()
            .flat_map(|&(w, h)| corners.map(|(x, y)| (x, y, w, h)));
        for (block, &filter) in blocks.flat_map(|block| filters.iter().map(move |f| (block, f))) {
            for (row, col) in vectors {
                let motion = (MotionVector { row, col }, filter);
                by_depth!(search.with_decoded(syntax).unwrap(), (planes, decoded) => {
                    let [mut padded, mut direct] = [Vec::new(), Vec::new()];
                    SearchPlanes::predict_into(&decoded, (0, &planes.padded(0).unwrap()), block, motion, &mut padded).unwrap();
                    decoded.predict_into(0, block, motion, &mut direct).unwrap();
                    assert!(padded == direct, "{block:?} {motion:?}");
                });
            }
        }
    }

    /// The SATD of a block does not depend on the predictions that the thread
    /// kept from the measures before it.
    fn check_kept(search: &MotionSearch, syntax: &IntraTileSyntax) {
        let satd = |lists: &[_], filter, block| {
            let satd = search.prediction_satd(syntax, lists, filter, block);
            satd.unwrap()
        };
        let list = |i: i32| {
            let (row, col) = (3 * i, 5 - 2 * i);
            ((i % 2) as usize, MotionVector { row, col })
        };
        let block = (40, 24, 16, 16);
        let pairs = [
            (0, 1),
            (0, 0),
            (2, 1),
            (3, 4),
            (1, 5),
            (5, 0),
            (6, 6),
            (1, 2),
        ];
        let measures = pairs.iter().flat_map(|&(a, b)| {
            let filters = [InterpolationFilter::EightTap, InterpolationFilter::Bilinear];
            let lists = [vec![list(a), list(b)], vec![list(b)]];
            lists
                .into_iter()
                .flat_map(move |lists| filters.map(|filter| (lists.clone(), filter)))
        });
        let measures: Vec<_> = measures.collect();
        let kept: Vec<_> = (measures.iter())
            .map(|(lists, filter)| satd(lists, *filter, block))
            .collect();
        for ((lists, filter), kept) in measures.iter().zip(kept) {
            satd(&[list(0)], *filter, (0, 0, 8, 8));
            assert_eq!(kept, satd(lists, *filter, block), "{lists:?} {filter:?}");
        }
        let found = [0, 1].map(|r| {
            let mv = search
                .search(syntax, r, block, &[list(0).1], list(0).1)
                .unwrap();
            (r, mv)
        });
        let warm = satd(&found, InterpolationFilter::EightTap, block);
        satd(&[list(0)], InterpolationFilter::EightTap, (0, 0, 8, 8));
        assert_eq!(warm, satd(&found, InterpolationFilter::EightTap, block));
    }

    /// A texture that moves in both directions and changes its brightness. By
    /// half a sample, one step along an axis finds the first half and the
    /// position beside it the second. The staged search finds every eighth of a
    /// sample from either side. In a fade the search reads the reference
    /// with the brightness of the source, inside and past the padding, and the
    /// SATD reads the decoded samples.
    #[test]
    fn fast_searches_find_the_motion_of_a_texture() {
        use crate::gop::{frame_tools, plan};
        use crate::headers::FrameFilterParams;
        use crate::intra_frame::IntraFrameCoder;
        use crate::preset::PRESETS;
        use crate::tile_writer::KeyFrameTileWriter;

        let mut config = crate::Config::new(64, 64);
        config.rate_control = crate::RateControlMode::ConstantQp { qp: 20 };
        let frame = |shift: f64, brightness: f64| {
            let sizes = config.plane_sizes().unwrap();
            let planes = core::array::from_fn(|plane| {
                let width = sizes[plane].width();
                let sample = |i: usize| {
                    let (x, y) = ((i % width) as f64 + shift, (i / width) as f64 + shift);
                    let texture = 128.0 + 50.0 * (x / 3.0).sin() + 50.0 * (y / 4.0).sin();
                    (brightness * texture) as u16
                };
                (0..width * sizes[plane].height()).map(sample).collect()
            });
            crate::SourceFrame::new(&config, 0, planes).unwrap()
        };
        let context = PresetContext::default();
        let lambda = Lambda::from_qindex(20, config.bit_depth).unwrap();
        let (zero, block) = (MotionVector::default(), (16, 16, 16, 16));
        let staged = [1, 2, 3, 5, 6, 7].map(|eighths| (5, eighths, 1.0, 0));
        let single_pass = [(8, FULL / 2, 1.0, 0), (8, FULL, 0.5, 2)];
        for (preset, eighths, brightness, tolerance) in staged.into_iter().chain(single_pass) {
            let mut coder = IntraFrameCoder::with_preset(&config, &PRESETS[preset]).unwrap();
            coder
                .encode_frame(&frame(0.0, 1.0), &plan(0, config.keyint), 20)
                .unwrap();
            let references = &coder.state.references;
            let tools = frame_tools((&PRESETS[preset], context), &coder.tiles, 20);
            let filters = FrameFilterParams::default();
            let core = plan(1, config.keyint)
                .header(&coder.sequence, references, 20, &filters, tools)
                .unwrap();
            let writer = KeyFrameTileWriter::new(&coder.sequence, &core, references, 0).unwrap();
            let syntax = writer.syntax();
            let moved = frame(f64::from(eighths) / f64::from(FULL), brightness);
            let source = Source::for_tile(&moved, config.chroma, syntax);
            let limits = (&PRESETS[preset], context);
            let search = MotionSearch::new(syntax, &source, limits, lambda, Vec::new())
                .unwrap()
                .unwrap();
            let found = if preset == 5 {
                search.search(syntax, 0, block, &[zero], zero).unwrap()
            } else {
                let cost = search.search_fast_sad_cost(syntax, 0, block, &[zero], zero, u64::MAX);
                cost.unwrap().0
            };
            let off = [found.row, found.col].map(|axis| axis.abs_diff(eighths));
            assert!(
                off.iter().all(|&off| off <= tolerance),
                "{eighths}: {found:?}"
            );
            assert_eq!(search.matched(0), brightness < 1.0);
            if search.matched(0) {
                let sad = |mv| search.mv_sad(syntax, 0, block, mv).unwrap();
                let whole = MotionVector {
                    row: FULL,
                    col: FULL,
                };
                assert!(4 * sad(whole) < search.integer_satd(0, block, whole).unwrap());
                let [near, far] = [70, 200].map(|left| MotionVector {
                    row: 0,
                    col: -left * FULL,
                });
                assert!(sad(near) > 0 && sad(near) == sad(far));
            }
        }
    }

    /// The bytes of 8-bit video give the search the same vectors and costs as
    /// the same samples in words, for the search limits of every preset, with
    /// references of the size of the frame and of a larger one. The SAD at a
    /// vector of whole samples is that of a reference that repeats its edge.
    /// References of another sample type than the source or the sequence are an
    /// error.
    #[test]
    fn bytes_and_words_give_equal_vectors_and_costs() {
        use crate::gop::{frame_tools, plan};
        use crate::headers::FrameFilterParams;
        use crate::intra_frame::IntraFrameCoder;
        use crate::preset::{PRESETS, SCREEN_PRESETS};
        use crate::tile_writer::KeyFrameTileWriter;

        const SIZE: (u32, u32) = (134, 70);
        let mut config = crate::Config::new(SIZE.0, SIZE.1);
        config.rate_control = crate::RateControlMode::ConstantQp { qp: 60 };
        let frames = crate::test_support::moving_frames(&config, 3);
        let lambda = Lambda::from_qindex(60, config.bit_depth).unwrap();
        let context = PresetContext::default();
        let mut coder = IntraFrameCoder::with_preset(&config, &SCREEN_PRESETS[10]).unwrap();
        for (index, frame) in (0..).zip(&frames[..2]) {
            let plan = plan(index, config.keyint);
            coder.encode_frame(frame, &plan, 60).unwrap();
        }
        let (sequence, references) = (&coder.sequence, &coder.state.references);
        for size in [SIZE, (72, 48)] {
            let frame = frames[2]
                .resized_to(crate::simd_backend(), size, &config)
                .unwrap();
            let mut tools = frame_tools((&SCREEN_PRESETS[10], context), &coder.tiles, 60);
            tools.0.frame_size = crate::resize::frame_size_override(&frame, SIZE);
            let core = plan(2, config.keyint)
                .header(
                    sequence,
                    references,
                    60,
                    &FrameFilterParams::default(),
                    tools,
                )
                .unwrap();
            let writer = KeyFrameTileWriter::new(sequence, &core, references, 0).unwrap();
            let syntax = writer.syntax();
            let source = Source::for_tile(&frame, config.chroma, syntax);
            let word_references = references.with_words();
            let word_writer =
                KeyFrameTileWriter::new(sequence, &core, &word_references, 0).unwrap();
            let (word_syntax, word_source) = (word_writer.syntax(), source.with_words());
            let mixed = [(syntax, &word_source), (word_syntax, &source)];
            for (syntax, source) in mixed {
                let preset = (&PRESETS[6], context);
                let search = MotionSearch::new(syntax, source, preset, lambda, Vec::new());
                assert!(matches!(search, Err(TileWriterError::SampleTypes(_))));
            }
            assert!(word_references.fork().is_err());
            for (index, preset) in PRESETS.iter().chain(&SCREEN_PRESETS).enumerate() {
                let search = |syntax, source, references| {
                    let (preset, open_loop) = ((preset, context), Vec::new());
                    let caches = Some(references);
                    MotionSearch::new_cached(syntax, source, preset, lambda, open_loop, caches)
                        .unwrap()
                        .unwrap()
                };
                let bytes = search(syntax, &source, references);
                let words = search(word_syntax, &word_source, &word_references);
                assert!(matches!(bytes.planes, ByDepth::Eight(_)));
                assert!(matches!(words.planes, ByDepth::Ten(_)));
                assert_eq!([bytes.scaled(0), words.scaled(1)], [size != SIZE; 2]);
                let expected = answers(&words, word_syntax, size);
                for (found, expected) in answers(&bytes, syntax, size).iter().zip(&expected) {
                    assert_eq!(found, expected, "preset {index}, size {size:?}");
                }
                check_kept(&bytes, syntax);
                check_kept(&words, word_syntax);
                if size == SIZE {
                    check_predictions(&bytes, syntax, size);
                    check_predictions(&words, word_syntax, size);
                    let pair = source.as_ref().zip(syntax.reference_luma().unwrap());
                    by_depth!(pair.unwrap(), (source, decoded) => {
                        check_edges((&bytes, syntax), source, &decoded);
                    });
                }
            }
        }
    }

    #[test]
    fn sb256_edge_search_on_short_frame() {
        use crate::gop::{frame_tools, plan};
        use crate::headers::FrameFilterParams;
        use crate::intra_frame::IntraFrameCoder;
        use crate::preset::{Levels, PRESETS};
        use crate::tile_writer::KeyFrameTileWriter;

        let mut cfg = crate::Config::new(264, 136);
        cfg.rate_control = crate::RateControlMode::ConstantQp { qp: 120 };
        let preset = PresetParams {
            max_block_log2: 8,
            sb256_min_height: 64,
            min_block_log2: Levels::all(8),
            ..PRESETS[9]
        };
        let mut coder = IntraFrameCoder::with_preset(&cfg, &preset).unwrap();
        let frames = crate::test_support::moving_frames(&cfg, 2);
        let [f0, f1] = [&frames[0], &frames[1]];
        coder.encode_frame(f0, &plan(0, cfg.keyint), 120).unwrap();
        let context = PresetContext::default();
        let tools = frame_tools((&preset, context), &coder.tiles, 120);
        let core = plan(1, cfg.keyint)
            .header(
                &coder.sequence,
                &coder.state.references,
                120,
                &FrameFilterParams::default(),
                tools,
            )
            .unwrap();
        let writer =
            KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
        let syntax = writer.syntax();
        let source = Source::for_tile(f1, cfg.chroma, syntax);
        let lambda = Lambda::from_qindex(120, cfg.bit_depth).unwrap();
        let ms = MotionSearch::new(syntax, &source, (&preset, context), lambda, Vec::new())
            .unwrap()
            .unwrap();
        let block = (0, 0, 256, 256);
        assert!(ms.block_match(0, 0, block, 1).is_some());
        let (_, cost) = ms
            .search_fast_sad_cost(syntax, 0, block, &[], MotionVector::default(), u64::MAX)
            .unwrap();
        assert!(
            cost < u64::MAX,
            "256x256 short-frame ME must stay non-empty"
        );
    }
}
