// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The partition mask of `fast_md >= 2`, and the first pass of screen content.

use std::sync::Arc;

use super::screen_tree::ScreenTree;
use crate::encoder_syntax::Samples;
use crate::hme::FrameMotion;
use crate::intrabc::BvSearch;
use crate::preset::{PresetContext, PresetParams};
use crate::rd::Lambda;
use crate::rd::partition::{Levels, select_first_pass_levels};
use crate::tile_writer::Partition;

pub(super) enum FastLevels {
    None,
    Full(Levels),
    Mask(FastSplitMask),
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

/// How the squares of a superblock split, one bit each.
#[derive(Clone, Copy)]
pub(super) struct FastSplitMask {
    left: usize,
    top: usize,
    splits: u128,
    /// The squares that split into columns when one of their halves stays whole.
    columns: u128,
    /// The squares whose first and whose second half stays whole.
    halves: [u128; 2],
}

impl FastSplitMask {
    /// The mask of the superblock at `(left, top)` without a split.
    pub(super) fn new(left: usize, top: usize) -> Self {
        Self {
            left,
            top,
            splits: 0,
            columns: 0,
            halves: [0; 2],
        }
    }

    /// The bit of the square `(x, y, side)`; `None` for one that cannot split.
    #[inline]
    fn bit(&self, (x, y, side): (usize, usize, usize)) -> Option<u128> {
        let (dx, dy) = (x.checked_sub(self.left)?, y.checked_sub(self.top)?);
        let base = match side {
            128 => 0,
            64 => 1,
            32 => 5,
            16 => 21,
            _ => return None,
        };
        let index = base + dy / side * (128 / side) + dx / side;
        1u128.checked_shl(index as u32)
    }

    #[inline]
    pub(super) fn set_split(&mut self, square: (usize, usize, usize)) {
        self.splits |= self.bit(square).unwrap_or(0);
    }

    /// Cuts a square in two by `cut`, `HORZ` or `VERT`: a half is one leaf where
    /// `whole` says so, and its two quadrants elsewhere.
    pub(super) fn set_halves(
        &mut self,
        square: (usize, usize, usize),
        cut: Partition,
        whole: [bool; 2],
    ) {
        let bit = self.bit(square).unwrap_or(0);
        self.splits |= bit;
        if cut == Partition::Vert {
            self.columns |= bit;
        }
        for (halves, whole) in self.halves.iter_mut().zip(whole) {
            *halves |= if whole { bit } else { 0 };
        }
    }

    /// The split of a square; `None` for one that stays whole.
    #[inline]
    pub(super) fn split(&self, square: (usize, usize, usize)) -> Option<Partition> {
        let bit = self.bit(square).filter(|bit| self.splits & bit != 0)?;
        Some(if (self.halves[0] | self.halves[1]) & bit == 0 {
            Partition::Split
        } else if self.columns & bit == 0 {
            Partition::Horz
        } else {
            Partition::Vert
        })
    }

    /// Whether the block at `(x, y)` of luma log2 size `(w, h)` is a half that
    /// stays whole.
    pub(super) fn keeps_half(&self, (x, y): (usize, usize), (w, h): (u32, u32)) -> bool {
        let side = 1 << w.max(h);
        let corner = (x & !(side - 1), y & !(side - 1));
        let second = usize::from((x, y) != corner);
        w.abs_diff(h) == 1
            && self.bit((corner.0, corner.1, side)).is_some_and(|bit| {
                self.halves[second] & bit != 0 && (self.columns & bit != 0) == (h > w)
            })
    }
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
        && side <= 128
        && !fields.iter().all(Option::is_none)
        && let Some(mask) = fast_first_pass_levels(
            fields,
            (left, top, side),
            (lambda, depth),
            (preset, context),
        )
    {
        return Ok(FastLevels::Mask(mask));
    }
    let levels =
        select_first_pass_levels(open_loop, source, rect, (lambda, depth), (preset, context))?;
    Ok(levels.map_or(FastLevels::None, FastLevels::Full))
}

fn fast_first_pass_levels(
    fields: &[Option<Arc<FrameMotion>>],
    (left, top, side): (usize, usize, usize),
    (lambda, depth): (Lambda, u32),
    (preset, context): (&PresetParams, PresetContext),
) -> Option<FastSplitMask> {
    let min_side = (1usize << u32::from(preset.min_block_log2.at(context))).clamp(8, 64);
    let leaf_cost = lambda.qp_scaled(u64::from(preset.pd0_leaf_bits)) >> (8 + depth);
    let floor_level = preset.hme_depth_floor.at(context);
    let floor_scale = (floor_level > 0).then(|| lambda.qp_scaled(u64::from(floor_level)));
    let mut mask = FastSplitMask::new(left, top);
    let quarter = side.min(64);
    let mut any_split = false;
    for y in (top..top + side).step_by(quarter) {
        for x in (left..left + side).step_by(quarter) {
            let (_, _, uniform) = fast_first_pass_square(
                fields,
                (x, y, quarter),
                (min_side, leaf_cost),
                (floor_level, floor_scale, depth),
                &mut mask,
            )?;
            any_split |= !uniform || quarter <= min_side;
        }
    }
    if quarter < side && any_split {
        mask.set_split((left, top, side));
    }
    Some(mask)
}

fn fast_first_pass_square(
    fields: &[Option<Arc<FrameMotion>>],
    (x, y, s): (usize, usize, usize),
    (min_side, leaf_cost): (usize, u64),
    floor: (u8, Option<u64>, u32),
    mask: &mut FastSplitMask,
) -> Option<(u64, u64, bool)> {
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
    let leaf = sad.checked_add(leaf_cost)?;
    if s > min_side && s > 8 {
        let half = s / 2;
        let mut split = 0u64;
        let mut min_child_sad = u64::MAX;
        let mut max_child_sad = 0u64;
        let mut all_uniform = true;
        for (dx, dy) in [(0, 0), (half, 0), (0, half), (half, half)] {
            let (child_cost, child_sad, child_uniform) = fast_first_pass_square(
                fields,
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
        let floored = all_uniform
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
