// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The partition mask of a first pass, and the levels that guide a search.

use std::sync::Arc;

use super::FirstPass;
use super::screen_tree::ScreenTree;
use crate::encoder_syntax::{IntraTileSyntax, Samples};
use crate::hme::FrameMotion;
use crate::intra_frame::SourceResidualCoder;
use crate::intrabc::BvSearch;
use crate::motion_search::MotionSearch;
use crate::preset::{PresetContext, PresetParams};
use crate::rd::Lambda;
use crate::rd::partition::{Levels, effective_pd_window, select_first_pass_levels};
use crate::tile_writer::{Partition, TileWriterError};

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
    let leaf_cost = lambda.qp_scaled(u64::from(preset.pd0_leaf_bits)) >> (8 + depth);
    let floor_level = preset.hme_depth_floor.at(context);
    let floor_scale = (floor_level > 0).then(|| lambda.qp_scaled(u64::from(floor_level)));
    let mut mask = FastSplitMask::new(left, top);
    let in_frame = |x: usize, y: usize| samples.stores_luma((x, y, 1, 1)).unwrap_or(false);
    fast_first_pass_square(
        fields,
        &in_frame,
        (left, top, side),
        (min_side, leaf_cost),
        (floor_level, floor_scale, depth),
        &mut mask,
    )?;
    Some(mask)
}

fn fast_first_pass_square(
    fields: &[Option<Arc<FrameMotion>>],
    in_frame: &dyn Fn(usize, usize) -> bool,
    (x, y, s): (usize, usize, usize),
    (min_side, leaf_cost): (usize, u64),
    floor: (u8, Option<u64>, u32),
    mask: &mut FastSplitMask,
) -> Option<(u64, u64, bool)> {
    if !in_frame(x, y) {
        return Some((0, 0, true));
    }
    let half = s / 2;
    let whole = s <= 64 || in_frame(x + half, y + half);
    let (sad, spread_ok, leaf) = if !whole {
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
                (min_side, leaf_cost),
                floor,
                mask,
            )?;
            split = split.saturating_add(child_cost);
            min_child_sad = min_child_sad.min(child_sad);
            max_child_sad = max_child_sad.max(child_sad);
            all_uniform &= child_uniform;
        }
        let (floor_level, floor_scale, depth) = floor;
        let floored = whole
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
        if !floored && split < leaf {
            mask.set_split((x, y, s));
            return Some((split, sad, false));
        }
        return Some((leaf, sad, floored));
    }
    Some((leaf, sad, s <= min_side || s == 8))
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
