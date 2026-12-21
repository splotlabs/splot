// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fast first-pass partition mask selection (`fast_md >= 2`).

use std::sync::Arc;

use crate::hme::FrameMotion;
use crate::motion_search::MotionSearch;
use crate::preset::{FrameKind, PresetContext, PresetParams};
use crate::rd::Lambda;
use crate::rd::partition::{Levels, select_first_pass_levels};

pub(super) enum FastLevels {
    None,
    Full(Levels),
    Mask(FastSplitMask),
}

impl FastLevels {
    #[inline]
    pub(super) fn wants_split(&self, origin: (usize, usize), (w, h): (u32, u32)) -> bool {
        match self {
            Self::None => false,
            Self::Full(levels) => levels
                .cell_bounds(origin, (w, h))
                .is_some_and(|(lo, _)| lo < (w + h) as u8),
            Self::Mask(mask) => w == h && mask.should_split(origin.0, origin.1, 1usize << w),
        }
    }

    #[inline]
    pub(super) fn allows_child(&self, origin: (usize, usize), (w, h): (u32, u32)) -> bool {
        match self {
            Self::None | Self::Mask(_) => true,
            Self::Full(levels) => levels.allows_floor(origin, (w, h)),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct FastSplitMask {
    left: usize,
    top: usize,
    splits: u128,
}

impl FastSplitMask {
    #[inline]
    fn bit_index(dx: usize, dy: usize, side: usize) -> Option<u32> {
        let base = match side {
            128 => return Some(0),
            64 => 1,
            32 => 5,
            16 => 21,
            _ => return None,
        };
        let shift = side.ilog2();
        let row_cols = 128 >> shift;
        u32::try_from(base + (dy >> shift) * row_cols + (dx >> shift)).ok()
    }

    #[inline]
    fn set_split(&mut self, x: usize, y: usize, side: usize) {
        if let (Some(dx), Some(dy)) = (x.checked_sub(self.left), y.checked_sub(self.top))
            && let Some(bit) = Self::bit_index(dx, dy, side)
            && bit < 128
        {
            self.splits |= 1u128 << bit;
        }
    }

    #[inline]
    fn should_split(&self, x: usize, y: usize, side: usize) -> bool {
        if let (Some(dx), Some(dy)) = (x.checked_sub(self.left), y.checked_sub(self.top))
            && let Some(bit) = Self::bit_index(dx, dy, side)
            && bit < 128
        {
            (self.splits & (1u128 << bit)) != 0
        } else {
            false
        }
    }
}

pub(super) fn select_fast_levels(
    fast_md_level: u8,
    motion: Option<&MotionSearch>,
    open_loop: Option<&[Option<Arc<FrameMotion>>]>,
    (luma, stride, _, _): (&[u16], usize, usize, usize),
    rect: Option<(usize, usize, usize)>,
    (lambda, depth, qindex): (Lambda, u32, u32),
    (preset, context): (&PresetParams, PresetContext),
) -> FastLevels {
    if fast_md_level >= 2
        && let Some(fields) = open_loop
        && let Some((left, top, side)) = rect
        && side <= 128
    {
        if !fields.iter().all(Option::is_none)
            && let Some(mask) = fast_first_pass_levels(
                fields,
                (left, top, side),
                (lambda, depth, qindex),
                (preset, context),
            )
        {
            return FastLevels::Mask(mask);
        }
        if fields.iter().all(Option::is_none)
            && let Some(motion) = motion
            && let Some(mask) =
                fast_first_pass_screen_levels(motion, (left, top, side), qindex, (preset, context))
        {
            return FastLevels::Mask(mask);
        }
    }
    let part_lambda = lambda;
    match select_first_pass_levels(
        open_loop,
        (luma, stride),
        rect,
        (part_lambda, depth),
        (preset, context),
    ) {
        Some(levels) => FastLevels::Full(levels),
        None => FastLevels::None,
    }
}

fn fast_first_pass_screen_levels(
    motion: &MotionSearch,
    (left, top, side): (usize, usize, usize),
    qindex: u32,
    (preset, context): (&PresetParams, PresetContext),
) -> Option<FastSplitMask> {
    let min_side = (1usize << preset.min_block_log2.at(context)).clamp(8, 64);
    let min_side = if qindex >= 132 && context.frame == FrameKind::Leaf {
        min_side.max(16)
    } else {
        min_side
    };
    let noise = if qindex >= 132 {
        u64::from((qindex - 112) >> 5).max(1)
    } else {
        0
    };
    let mut mask = FastSplitMask {
        left,
        top,
        splits: 0,
    };
    let quarter = side.min(64);
    let mut any_split = false;
    for y in (top..top + side).step_by(quarter) {
        for x in (left..left + side).step_by(quarter) {
            let (sad, child_split) =
                fast_first_pass_screen_square(motion, (x, y, quarter), min_side, noise, &mut mask)?;
            any_split |= child_split || sad > 0;
        }
    }
    if quarter < side && any_split {
        mask.set_split(left, top, side);
    }
    Some(mask)
}

fn fast_first_pass_screen_square(
    motion: &MotionSearch,
    (x, y, s): (usize, usize, usize),
    min_side: usize,
    noise: u64,
    mask: &mut FastSplitMask,
) -> Option<(u64, bool)> {
    let sad = motion.colocated_sad((x, y, s, s))?;
    let area = (s * s) as u64;
    if s <= min_side
        || s <= 8
        || sad == 0
        || (s >= 16 && noise > 0 && sad <= area.saturating_mul(noise))
    {
        return Some((sad, false));
    }
    let half = s / 2;
    let mut min_child_sad = u64::MAX;
    let mut max_child_sad = 0u64;
    let mut child_split = false;
    for (dx, dy) in [(0, 0), (half, 0), (0, half), (half, half)] {
        let (csad, csplit) =
            fast_first_pass_screen_square(motion, (x + dx, y + dy, half), min_side, noise, mask)?;
        min_child_sad = min_child_sad.min(csad);
        max_child_sad = max_child_sad.max(csad);
        child_split |= csplit;
    }
    let non_uniform = max_child_sad > min_child_sad.saturating_mul(2).saturating_add(area >> 2);
    let split = child_split
        || non_uniform
        || sad
            > area.saturating_mul(if noise > 0 {
                if s == 16 { 4 } else { 2 }
            } else {
                1
            });
    if split {
        mask.set_split(x, y, s);
    }
    Some((sad, split))
}

fn fast_first_pass_levels(
    fields: &[Option<Arc<FrameMotion>>],
    (left, top, side): (usize, usize, usize),
    (lambda, depth, qindex): (Lambda, u32, u32),
    (preset, context): (&PresetParams, PresetContext),
) -> Option<FastSplitMask> {
    let min_side = (1usize << u32::from(preset.min_block_log2.at(context))).clamp(8, 64);
    let screen = preset.palette || preset.fsc;
    let leaf_cost = lambda.qp_scaled(u64::from(preset.pd0_leaf_bits)) >> (8 + depth);
    let floor_level = preset.hme_depth_floor.at(context);
    let floor_scale = (floor_level > 0).then(|| lambda.qp_scaled(u64::from(floor_level)));
    let mut mask = FastSplitMask {
        left,
        top,
        splits: 0,
    };
    let quarter = side.min(64);
    let mut any_split = false;
    for y in (top..top + side).step_by(quarter) {
        for x in (left..left + side).step_by(quarter) {
            let (_, _, uni) = fast_first_pass_square(
                fields,
                (x, y, quarter),
                min_side,
                leaf_cost,
                (floor_level, floor_scale, depth, qindex, screen),
                &mut mask,
            )?;
            any_split |= !uni || quarter <= min_side;
        }
    }
    if quarter < side && any_split {
        mask.set_split(left, top, side);
    }
    Some(mask)
}

fn fast_first_pass_square(
    fields: &[Option<Arc<FrameMotion>>],
    (x, y, s): (usize, usize, usize),
    min_side: usize,
    leaf_cost: u64,
    floor: (u8, Option<u64>, u32, u32, bool),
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
                min_side,
                leaf_cost,
                floor,
                mask,
            )?;
            split = split.saturating_add(child_cost);
            min_child_sad = min_child_sad.min(child_sad);
            max_child_sad = max_child_sad.max(child_sad);
            all_uniform &= child_uniform;
        }
        let (floor_level, floor_scale, depth, qindex, screen) = floor;
        let flat_hq = !screen
            && qindex >= 144
            && s >= 32
            && max_child_sad <= ((half * half) as u64).saturating_mul(u64::from(qindex / 48));
        let floored = flat_hq
            || (all_uniform
                && floor_scale.is_some_and(|scale| {
                    let samples = u128::from((s * s) as u64);
                    let thresh = (u128::from(scale) * samples) >> (12 + depth);
                    let spread = u128::from(max_child_sad.saturating_sub(min_child_sad));
                    u128::from(sad) <= thresh
                        && u128::from(max_child_sad) * 4 <= thresh
                        && spread * 16
                            <= u128::from(min_child_sad) * u128::from(floor_level) + thresh
                }));
        let split_gain = if screen {
            0
        } else if s == 16 {
            if depth >= 2 {
                sad >> 1
            } else if depth > 0 {
                sad >> 2
            } else {
                sad >> 3
            }
        } else if s == 32 && depth >= 2 {
            if max_child_sad <= min_child_sad.saturating_mul(2) {
                sad >> 2
            } else {
                sad >> 3
            }
        } else if s == 32 && depth == 1 {
            if max_child_sad <= min_child_sad.saturating_mul(2) {
                sad >> 3
            } else {
                sad >> 4
            }
        } else {
            0
        };
        if !floored && split.saturating_add(split_gain) < leaf {
            mask.set_split(x, y, s);
            return Some((split, sad, false));
        }
        return Some((leaf, sad, floored));
    }
    Some((leaf, sad, s <= min_side || s == 8))
}
