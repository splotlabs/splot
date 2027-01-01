// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The partition mask of a first pass, and the levels that guide a search.

use std::sync::Arc;

use super::FirstPass;
use super::screen_tree::ScreenTree;
use crate::encoder_syntax::{IntraTileSyntax, PartitionNode, Samples};
use crate::fast_hash::FastMap;
use crate::hme::FrameMotion;
use crate::intra_frame::SourceResidualCoder;
use crate::intrabc::BvSearch;
use crate::motion_search::MotionSearch;
use crate::preset::{PresetContext, PresetParams};
use crate::rd::partition::{Levels, effective_pd_window, select_first_pass_levels};
use crate::rd::{Lambda, RdCost};
use crate::tile_writer::{Partition, PartitionTree, TileWriterError};

pub(super) enum FastLevels {
    None,
    Full(Box<Levels>),
    Mask(Box<FastSplitMask>),
    /// The luma partitions of a lossy screen frame.
    Tree(ScreenTree),
}

impl FastLevels {
    #[inline]
    pub(super) fn wants_split(&self, origin: (usize, usize), (w, h): (u32, u32)) -> bool {
        self.preferred_split(origin, (w, h)).is_some()
    }

    #[inline]
    pub(super) fn preferred_split(
        &self,
        origin: (usize, usize),
        (w, h): (u32, u32),
    ) -> Option<Partition> {
        match self {
            Self::None | Self::Tree(_) => None,
            Self::Full(levels) => levels
                .cell_bounds(origin, (w, h))
                .is_some_and(|(lo, _)| lo < (w + h) as u8)
                .then_some(Partition::Split),
            Self::Mask(mask) => (w == h)
                .then(|| mask.split((origin.0, origin.1, 1 << w)))
                .flatten(),
        }
    }

    /// Whether the rectangle at `origin` is half a square, and one leaf.
    pub(super) fn keeps_half(&self, origin: (usize, usize), size: (u32, u32)) -> bool {
        matches!(self, Self::Mask(mask) if mask.keeps_half(origin, size))
    }

    #[inline]
    pub(super) fn allows_child(&self, origin: (usize, usize), (w, h): (u32, u32)) -> bool {
        match self {
            Self::None | Self::Mask(_) | Self::Tree(_) => true,
            Self::Full(levels) => levels.allows_floor(origin, (w, h)),
        }
    }
}

const SQ_SPLIT: u8 = 1 << 0;
const SQ_COLUMNS: u8 = 1 << 1;
const SQ_WHOLE0: u8 = 1 << 2;
const SQ_WHOLE1: u8 = 1 << 3;
const SQ_FLAT: u8 = 1 << 4;

/// How one square of a superblock splits, bit-packed in one byte.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Square(u8);

/// How the squares of a superblock split, from 256 to 16 samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FastSplitMask {
    left: usize,
    top: usize,
    squares: [Square; 341],
}

impl FastSplitMask {
    /// No splits in the superblock at `(left, top)`.
    pub(crate) fn new(left: usize, top: usize) -> Self {
        Self {
            left,
            top,
            squares: [Square::default(); 341],
        }
    }

    /// The place of the square `(x, y, side)`; `None` for one that cannot split.
    #[inline]
    fn place(&self, (x, y, side): (usize, usize, usize)) -> Option<usize> {
        let (dx, dy) = (x.checked_sub(self.left)?, y.checked_sub(self.top)?);
        let (first, log2) = match side {
            256 => (0, 8),
            128 => (1, 7),
            64 => (5, 6),
            32 => (21, 5),
            16 => (85, 4),
            _ => return None,
        };
        (dx.max(dy) < 256).then(|| first + (dy >> log2 << (8 - log2)) + (dx >> log2))
    }

    #[inline]
    fn square(&self, square: (usize, usize, usize)) -> Option<&Square> {
        self.squares.get(self.place(square)?)
    }

    fn square_mut(&mut self, square: (usize, usize, usize)) -> Option<&mut Square> {
        let place = self.place(square)?;
        self.squares.get_mut(place)
    }

    #[inline]
    pub(crate) fn set_split(&mut self, square: (usize, usize, usize)) {
        self.set_halves(square, Partition::Split, [false; 2]);
    }

    pub(crate) fn set_flat(&mut self, square: (usize, usize, usize)) {
        if let Some(square) = self.square_mut(square) {
            square.0 |= SQ_FLAT;
        }
    }

    /// Cuts a square in two by `cut`, `HORZ` or `VERT`: a half is one leaf where
    /// `whole` says so, and its two quadrants elsewhere.
    pub(crate) fn set_halves(
        &mut self,
        square: (usize, usize, usize),
        cut: Partition,
        whole: [bool; 2],
    ) {
        if let Some(square) = self.square_mut(square) {
            let bits = SQ_SPLIT
                | (u8::from(cut == Partition::Vert) * SQ_COLUMNS)
                | (u8::from(whole[0]) * SQ_WHOLE0)
                | (u8::from(whole[1]) * SQ_WHOLE1);
            square.0 = (square.0 & SQ_FLAT) | bits;
        }
    }

    /// The split of a square; `None` for one that stays whole.
    #[inline]
    pub(crate) fn split(&self, square: (usize, usize, usize)) -> Option<Partition> {
        let bits = self
            .square(square)
            .map(|s| s.0)
            .filter(|b| b & SQ_SPLIT != 0)?;
        Some(
            match (bits & (SQ_WHOLE0 | SQ_WHOLE1), bits & SQ_COLUMNS != 0) {
                (0, _) => Partition::Split,
                (_, true) => Partition::Vert,
                (_, false) => Partition::Horz,
            },
        )
    }

    /// Whether a square costs too little for a split.
    pub(crate) fn is_flat(&self, square: (usize, usize, usize)) -> bool {
        self.square(square)
            .is_some_and(|square| square.0 & SQ_FLAT != 0)
    }

    /// Whether the block at `(x, y)` of luma log2 size `(w, h)` is a half that
    /// stays whole.
    pub(crate) fn keeps_half(&self, (x, y): (usize, usize), (w, h): (u32, u32)) -> bool {
        let side = 1 << w.max(h);
        let corner = (x & !(side - 1), y & !(side - 1));
        let whole_bit = if (x, y) != corner {
            SQ_WHOLE1
        } else {
            SQ_WHOLE0
        };
        w.abs_diff(h) == 1
            && self
                .square((corner.0, corner.1, side))
                .is_some_and(|s| s.0 & whole_bit != 0 && (s.0 & SQ_COLUMNS != 0) == (h > w))
    }
}

/// The levels that guide the partition search of the superblock `rect`: those of
/// the transforms of [`FirstPass`] for lossy camera content, and those of
/// [`select_first_pass_levels`] elsewhere. Frames
/// without lookahead motion have levels only with `fast_partition` above 0.
pub(super) fn guide_levels(
    first_pass: &mut Option<FirstPass>,
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    (motion, open_loop): (Option<&MotionSearch>, &[Option<Arc<FrameMotion>>]),
    rect: Option<(usize, usize, usize)>,
    lambda: Lambda,
    (preset, context): (&PresetParams, PresetContext),
) -> core::result::Result<Option<Levels>, TileWriterError> {
    let window = effective_pd_window(preset, context);
    if window != u8::MAX
        && let Some(rect) = rect
        && FirstPass::serves(preset, coder.lossless)
        && (motion.is_some() || preset.fast_partition.at(context) > 0)
    {
        let mask = first_pass
            .get_or_insert_with(|| FirstPass::new(coder.bit_depth))
            .split_mask(
                syntax,
                lambda,
                motion,
                rect,
                (
                    preset,
                    context,
                    coder.opfl_refine_type != crate::gop::REFINE_NONE,
                ),
            )?;
        let floor = preset.hme_depth_floor.at(context) > 0;
        return Ok(Some(Levels::of_mask(&mask, rect, window, floor)));
    }
    Ok(select_first_pass_levels(
        motion.map(|_| open_loop),
        (&syntax.samples, coder.intrabc),
        rect,
        (lambda, u32::from(coder.bit_depth.bits()) - 8),
        (preset, context),
    )?)
}

pub(super) fn select_fast_levels(
    fast_md_level: u8,
    open_loop: Option<&[Option<Arc<FrameMotion>>]>,
    source: (&Samples, Option<&BvSearch>),
    rect: Option<(usize, usize, usize)>,
    (lambda, depth): (Lambda, u32),
    (preset, context): (&PresetParams, PresetContext),
) -> crate::encoder_syntax::Result<FastLevels> {
    if fast_md_level >= 2
        && let Some(fields) = open_loop
        && let Some((left, top, side)) = rect
        && side <= 256
        && !fields.iter().all(Option::is_none)
        && let Some(mask) = fast_first_pass_levels(
            fields,
            source.0,
            (left, top, side),
            (lambda, depth),
            (preset, context),
        )
    {
        return Ok(FastLevels::Mask(Box::new(mask)));
    }
    let levels =
        select_first_pass_levels(open_loop, source, rect, (lambda, depth), (preset, context))?;
    Ok(levels.map_or(FastLevels::None, |l| FastLevels::Full(Box::new(l))))
}

/// The mask from the open-loop SADs of a superblock up to 256x256 samples.
fn fast_first_pass_levels(
    fields: &[Option<Arc<FrameMotion>>],
    samples: &Samples,
    (left, top, side): (usize, usize, usize),
    (lambda, depth): (Lambda, u32),
    (preset, context): (&PresetParams, PresetContext),
) -> Option<FastSplitMask> {
    let min_side = (1usize << u32::from(preset.min_block_log2.at(context))).clamp(8, 64);
    let max_side = 1usize << preset.max_block_log2;
    let leaf_cost = lambda.qp_scaled(u64::from(preset.pd0_leaf_bits)) >> (8 + depth);
    let floor_level = preset.hme_depth_floor.at(context);
    let floor_scale = (floor_level > 0).then(|| lambda.qp_scaled(u64::from(floor_level)));
    let mut mask = FastSplitMask::new(left, top);
    let in_frame = |x: usize, y: usize| samples.stores_luma((x, y, 1, 1)).unwrap_or(false);
    fast_first_pass_square(
        fields,
        &in_frame,
        (left, top, side),
        (min_side, max_side, leaf_cost),
        (floor_level, floor_scale, depth),
        &mut mask,
    )?;
    Some(mask)
}

fn fast_first_pass_square(
    fields: &[Option<Arc<FrameMotion>>],
    in_frame: &dyn Fn(usize, usize) -> bool,
    (x, y, s): (usize, usize, usize),
    (min_side, max_side, leaf_cost): (usize, usize, u64),
    floor: (u8, Option<u64>, u32),
    mask: &mut FastSplitMask,
) -> Option<(u64, u64, bool)> {
    if s > 64 && !in_frame(x, y) {
        return Some((0, 0, true));
    }
    let half = s / 2;
    let whole = s <= 64 || in_frame(x + half, y + half);
    let can_leaf = s <= max_side && whole;
    let (sad, spread_ok, leaf) = if !can_leaf {
        (0, false, u64::MAX)
    } else if s > 64 {
        let region = fields
            .iter()
            .flatten()
            .filter_map(|field| field.region_stats((x, y, s)))
            .min_by_key(|region| region.sum_sad)?;
        (
            region.sum_sad,
            region.max_mv_l1_spread <= 4,
            region.sum_sad.saturating_add(leaf_cost),
        )
    } else {
        let size = s.ilog2() as usize - 3;
        let mut sad = u64::MAX;
        for field in fields.iter().flatten() {
            let (stride, blocks) = field.blocks(size);
            let found = blocks
                .get((y / s) * stride + x / s)
                .filter(|_| x / s < stride)?;
            if found.sad != u32::MAX {
                sad = sad.min(u64::from(found.sad));
            }
        }
        (sad, true, sad.checked_add(leaf_cost)?)
    };
    if s > min_side && s > 8 {
        let mut split = 0u64;
        let mut min_child_sad = u64::MAX;
        let mut max_child_sad = 0u64;
        let mut all_uniform = true;
        for (dx, dy) in [(0, 0), (half, 0), (0, half), (half, half)] {
            let (child_cost, child_sad, child_uniform) = fast_first_pass_square(
                fields,
                in_frame,
                (x + dx, y + dy, half),
                (min_side, max_side, leaf_cost),
                floor,
                mask,
            )?;
            split = split.saturating_add(child_cost);
            min_child_sad = min_child_sad.min(child_sad);
            max_child_sad = max_child_sad.max(child_sad);
            all_uniform &= child_uniform;
        }
        let (floor_level, floor_scale, depth) = floor;
        let floored = can_leaf
            && spread_ok
            && all_uniform
            && floor_scale.is_some_and(|scale| {
                let samples = u128::from((s * s) as u64);
                let thresh = (u128::from(scale) * samples) >> (12 + depth);
                let spread = u128::from(max_child_sad.saturating_sub(min_child_sad));
                u128::from(sad) <= thresh
                    && u128::from(max_child_sad) * 4 <= thresh
                    && spread * 16 <= u128::from(min_child_sad) * u128::from(floor_level) + thresh
            });
        let split_wins = if s > max_side {
            !all_uniform
        } else {
            split < leaf
        };
        if !floored && split_wins {
            mask.set_split((x, y, s));
            return Some((split, sad, false));
        }
        return Some((
            if s > max_side { split } else { leaf },
            sad,
            floored || s > max_side,
        ));
    }
    Some((leaf, sad, s <= min_side || s == 8))
}

/// Guards `none_breakout` on `128x128` / `256x256` blocks against breaking out
/// early when open-loop superblock motion has `max_mv_l1_spread > 4`.
pub(crate) fn allows_none_breakout(
    open_loop: &[Option<Arc<FrameMotion>>],
    node: PartitionNode,
) -> bool {
    let Ok((w, h)) = node.dimensions() else {
        return true;
    };
    if w != h || w < 128 {
        return true;
    }
    let rect = (node.col4() * 4, node.row4() * 4, w);
    open_loop
        .iter()
        .flatten()
        .filter_map(|field| field.region_stats(rect))
        .min_by_key(|region| region.sum_sad)
        .is_none_or(|region| region.max_mv_l1_spread <= 4)
}

fn has_forced_inter_sub8x8(
    syntax: &IntraTileSyntax,
    node: PartitionNode,
    tree: &PartitionTree,
) -> bool {
    match tree {
        PartitionTree::Leaf(choice) => {
            choice.inter_pred().is_some() && node.dimensions().is_ok_and(|(w, h)| w.min(h) < 8)
        }
        PartitionTree::Split { kind, children } => {
            syntax.children(node, *kind).is_ok_and(|nodes| {
                nodes
                    .into_iter()
                    .zip(children)
                    .any(|(child, sub)| has_forced_inter_sub8x8(syntax, child, sub))
            })
        }
        PartitionTree::Sdp { .. } | PartitionTree::Region { .. } => false,
    }
}

/// Extra rescue check for `extended_sdp == 1`: rescues 4:2:0 sub-`8x8` shared
/// leaves (`8x4`/`4x8`) forced inter when distortion exceeds the QP floor.
pub(crate) fn region_rescue_candidate(
    syntax: &IntraTileSyntax,
    subsampling: (u8, u8),
    node: PartitionNode,
    split: Option<(&PartitionTree, RdCost)>,
    lambda: Lambda,
) -> bool {
    if subsampling != (1, 1) {
        return false;
    }
    let Some((tree, cost)) = split else {
        return false;
    };
    if !has_forced_inter_sub8x8(syntax, node, tree) {
        return false;
    }
    let Ok((nw, nh)) = node.dimensions() else {
        return false;
    };
    let scale = u128::from(lambda.qp_scaled(16));
    (u128::from(cost.distortion) << 20) > scale * scale * u128::from(nw as u64 * nh as u64)
}

/// Fast-MD `INTRA_REGION` heuristic comparing open-loop inter block SAD
/// against source intra residual SAD for `extended_sdp > 0`.
pub(crate) fn should_use_intra_region(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    node: PartitionNode,
    partition: Partition,
    (motion, open_loop): (Option<&MotionSearch>, &[Option<Arc<FrameMotion>>]),
    lambda: Lambda,
    preset: &PresetParams,
) -> bool {
    let Ok((nw, nh)) = node.dimensions() else {
        return false;
    };
    if nw.max(nh) > 64 {
        return false;
    }
    let (x, y) = (node.col4() * 4, node.row4() * 4);
    if motion.is_some_and(|m| m.zero_sad((x, y, nw, nh)) == Some(0)) {
        return false;
    }
    let Ok((luma_calls, _)) = syntax.region_children(node, partition) else {
        return false;
    };
    let sub_8x8_420 = coder.subsampling == (1, 1)
        && luma_calls
            .iter()
            .filter(|&&c| syntax.in_frame(c))
            .any(|c| c.dimensions().is_ok_and(|(cw, ch)| cw.min(ch) < 8));

    let area = (nw * nh) as u64;
    let mut inter_sad = 0u64;
    let mut covered = 0u64;
    'open: for by in (y / 8)..(y + nh).div_ceil(8) {
        for bx in (x / 8)..(x + nw).div_ceil(8) {
            let mut best = u32::MAX;
            for field in open_loop.iter().flatten() {
                let (stride, blocks) = field.blocks(0);
                if let Some(m) = blocks.get(by * stride + bx).filter(|_| bx < stride)
                    && m.sad != u32::MAX
                {
                    best = best.min(m.sad);
                }
            }
            if best == u32::MAX {
                covered = 0;
                break 'open;
            }
            inter_sad = inter_sad.saturating_add(u64::from(best));
            covered += 64;
        }
    }
    let inter_sad = if let Some(scaled) = inter_sad.saturating_mul(area).checked_div(covered) {
        scaled
    } else if let Some(motion) = motion {
        let mut seeds = [crate::tile_writer::MotionVector::default(); 4];
        let mut len = 1usize;
        if let Ok(leaf) = syntax.leaf(node)
            && syntax.reference_count() > 0
            && let Ok(mvs) = syntax.single_mvs(&leaf, 0)
        {
            seeds[0] = mvs.global;
            for &mv in mvs.near.iter().take(3) {
                if !seeds[..len].contains(&mv) {
                    seeds[len] = mv;
                    len += 1;
                }
            }
        }
        let Ok((_, sad)) = motion.search_fast_sad_cost(
            syntax,
            0,
            (x, y, nw, nh),
            &seeds[..len],
            seeds[0],
            u64::MAX,
        ) else {
            return false;
        };
        if sad == u64::MAX {
            return false;
        }
        sad
    } else {
        return false;
    };

    let scratch = &mut coder.scratch[0];
    let mut intra_sad = 0u64;
    for &child in &luma_calls {
        if !syntax.in_frame(child) {
            continue;
        }
        let Ok((cw, ch)) = child.dimensions() else {
            return false;
        };
        let (cx, cy) = (child.col4() * 4, child.row4() * 4);
        scratch.resize(cw * ch, 0);
        if syntax
            .samples
            .open_loop_residual((cx, cy, cw, ch), None, scratch)
            .unwrap_or(false)
        {
            intra_sad = intra_sad
                .saturating_add(scratch.iter().map(|&e| u64::from(e.unsigned_abs())).sum());
        }
    }
    let sad_per_bit = (lambda.sse_per_bit_q16().isqrt() >> 8).max(1);
    let overhead = sad_per_bit.saturating_mul(if sub_8x8_420 { 4 } else { 12 });
    if preset.extended_sdp == 1 {
        if sub_8x8_420 {
            intra_sad.saturating_add(overhead) < inter_sad
        } else {
            intra_sad.saturating_mul(4) < inter_sad.saturating_mul(3)
        }
    } else {
        intra_sad.saturating_add(overhead) < inter_sad
    }
}

/// The row and column of a node in 4x4 units, its width and its height.
pub(crate) type NodeKey = (usize, usize, usize, usize);

pub(crate) fn node_key(node: PartitionNode) -> crate::tile_writer::Result<NodeKey> {
    let (w, h) = node.dimensions()?;
    Ok((node.row4(), node.col4(), w, h))
}

/// The least cost that a first search completed at each node, by [`node_key`]
/// and whether the node belongs to `LUMA_PART`, and for each shape there; a
/// chroma tree has none.
#[derive(Default, Clone)]
pub(crate) struct ShapeCosts {
    costs: FastMap<((NodeKey, u8), Option<Partition>), u128>,
    /// How much more than the best shape of its node a shape may cost, in
    /// percent.
    pub(crate) margin: u8,
}

impl ShapeCosts {
    pub(crate) fn new(margin: u8) -> Self {
        Self {
            costs: FastMap::default(),
            margin,
        }
    }

    pub(crate) fn clear(&mut self) {
        self.costs.clear();
    }

    /// Adds the costs of `other`.
    pub(crate) fn extend(&mut self, other: &Self) {
        for (&at, &cost) in &other.costs {
            self.lower(at, cost);
        }
    }

    fn lower(&mut self, at: ((NodeKey, u8), Option<Partition>), cost: u128) {
        let least = self.costs.entry(at).or_insert(cost);
        *least = cost.min(*least);
    }

    /// The most that a shape may cost beside one of cost `best`.
    pub(crate) fn most(&self, best: u128) -> u128 {
        best * (100 + u128::from(self.margin)) / 100
    }

    pub(crate) fn record(&mut self, node: PartitionNode, shape: Partition, cost: u128) {
        if let (false, Ok(key)) = (node.is_chroma_part(), node_key(node)) {
            let tree = u8::from(node.is_luma_part());
            self.lower(((key, tree), None), cost);
            self.lower(((key, tree), Some(shape)), cost);
        }
    }

    /// Whether the margin admits `shape` at `node`; a node that the first
    /// search has no cost for admits every shape.
    pub(crate) fn admits(&self, node: PartitionNode, shape: Partition) -> bool {
        let key = node_key(node)
            .ok()
            .filter(|_| !node.is_chroma_part())
            .map(|key| (key, u8::from(node.is_luma_part())));
        let cost = |shape| self.costs.get(&(key?, shape)).copied();
        cost(None).is_none_or(|best| cost(Some(shape)).is_some_and(|cost| cost <= self.most(best)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_square_of_a_superblock_has_its_own_split() {
        let squares: Vec<_> = [256, 128, 64, 32, 16]
            .into_iter()
            .flat_map(|s| {
                (0..(256 / s) * (256 / s)).map(move |i| (256 + i * s % 256, i * s / 256 * s, s))
            })
            .collect();
        assert_eq!(squares.len(), 341);
        for &square in &squares {
            let mut mask = FastSplitMask::new(256, 0);
            mask.set_halves(square, Partition::Vert, [false, true]);
            mask.set_flat(square);
            for &(x, y, s) in &squares {
                let own = (x, y, s) == square;
                let log2 = s.ilog2();
                assert_eq!(mask.split((x, y, s)), own.then_some(Partition::Vert));
                assert_eq!(mask.is_flat((x, y, s)), own);
                assert_eq!(mask.keeps_half((x + s / 2, y), (log2 - 1, log2)), own);
                assert!(!mask.keeps_half((x, y), (log2 - 1, log2)));
            }
        }
    }
}
