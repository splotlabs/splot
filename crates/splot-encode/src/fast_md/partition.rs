// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fast first-pass partition mask selection (`fast_md >= 2`).

use std::sync::Arc;

use crate::hme::FrameMotion;
use crate::intrabc::BvSearch;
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
        self.preferred_split(origin, (w, h)).is_some()
    }

    #[inline]
    pub(super) fn preferred_split(
        &self,
        origin: (usize, usize),
        (w, h): (u32, u32),
    ) -> Option<crate::tile_writer::Partition> {
        match self {
            Self::None => None,
            Self::Full(levels) => levels
                .cell_bounds(origin, (w, h))
                .is_some_and(|(lo, _)| lo < (w + h) as u8)
                .then_some(crate::tile_writer::Partition::Split),
            Self::Mask(mask) => (w == h)
                .then(|| mask.preferred_partition(origin.0, origin.1, 1usize << w))
                .flatten(),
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
    horz: u128,
    vert: u128,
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
    fn set_partition(
        &mut self,
        x: usize,
        y: usize,
        side: usize,
        part: crate::tile_writer::Partition,
    ) {
        if let (Some(dx), Some(dy)) = (x.checked_sub(self.left), y.checked_sub(self.top))
            && let Some(bit) = Self::bit_index(dx, dy, side)
            && bit < 128
        {
            let mask = 1u128 << bit;
            self.splits |= mask;
            match part {
                crate::tile_writer::Partition::Horz => self.horz |= mask,
                crate::tile_writer::Partition::Vert => self.vert |= mask,
                _ => {}
            }
        }
    }

    #[inline]
    fn should_split(&self, x: usize, y: usize, side: usize) -> bool {
        self.preferred_partition(x, y, side).is_some()
    }

    #[inline]
    fn preferred_partition(
        &self,
        x: usize,
        y: usize,
        side: usize,
    ) -> Option<crate::tile_writer::Partition> {
        let dx = x.checked_sub(self.left)?;
        let dy = y.checked_sub(self.top)?;
        let bit = Self::bit_index(dx, dy, side)?;
        if bit >= 128 {
            return None;
        }
        let mask = 1u128 << bit;
        if (self.splits & mask) == 0 {
            return None;
        }
        if (self.horz & mask) != 0 {
            Some(crate::tile_writer::Partition::Horz)
        } else if (self.vert & mask) != 0 {
            Some(crate::tile_writer::Partition::Vert)
        } else {
            Some(crate::tile_writer::Partition::Split)
        }
    }
}

pub(super) fn select_fast_levels(
    fast_md_level: u8,
    motion: Option<&MotionSearch>,
    open_loop: Option<&[Option<Arc<FrameMotion>>]>,
    ((luma, stride, ..), copies): ((&[u16], usize, usize, usize), Option<&BvSearch>),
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
        ((luma, stride), copies),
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
    let noise = if qindex >= 132 {
        u64::from((qindex - 112) >> 4).max(1)
    } else {
        0
    };
    let mut mask = FastSplitMask {
        left,
        top,
        splits: 0,
        horz: 0,
        vert: 0,
    };
    let quarter = side.min(64);
    let mut any_split = false;
    for y in (top..top + side).step_by(quarter) {
        for x in (left..left + side).step_by(quarter) {
            let sad = motion.colocated_sad((x, y, quarter, quarter))?;
            let (_, child_split) = fast_first_pass_screen_square(
                motion,
                (x, y, quarter),
                sad,
                min_side,
                noise,
                &mut mask,
            )?;
            any_split |= child_split || sad > ((quarter * quarter) as u64 >> 1);
        }
    }
    if quarter < side && any_split {
        mask.set_split(left, top, side);
    }
    Some(mask)
}

/// The luma SAD of a square against the first reference and whether the square
/// around it must split. A square that a hash match predicts stays whole, but
/// the squares around it do not share its displacement.
fn fast_first_pass_screen_square(
    motion: &MotionSearch,
    (x, y, s): (usize, usize, usize),
    sad: u64,
    min_side: usize,
    noise: u64,
    mask: &mut FastSplitMask,
) -> Option<(u64, bool)> {
    let area = (s * s) as u64;
    if s <= min_side || s <= 8 || sad <= (area >> 4) {
        return Some((sad, false));
    }
    if s >= 32
        && sad > area.saturating_mul(2)
        && let Some((_, _, hsad)) = motion.hash_search_cost(
            0,
            (x, y, s, s),
            crate::encoder_syntax::MotionVector::default(),
        )
        && u64::from(hsad) <= (area >> 1)
    {
        return Some((u64::from(hsad), true));
    }
    let half = s / 2;
    let s0 = motion.colocated_sad((x, y, half, half))?;
    let s1 = motion.colocated_sad((x + half, y, half, half))?;
    let s2 = motion.colocated_sad((x, y + half, half, half))?;
    let s3 = sad.saturating_sub(s0 + s1 + s2);
    let csads = [s0, s1, s2, s3];
    let mut min_child_sad = u64::MAX;
    let mut max_child_sad = 0u64;
    let mut child_split = false;
    for (i, (dx, dy)) in [(0, 0), (half, 0), (0, half), (half, half)]
        .into_iter()
        .enumerate()
    {
        let (csad, csplit) = fast_first_pass_screen_square(
            motion,
            (x + dx, y + dy, half),
            csads[i],
            min_side,
            noise,
            mask,
        )?;
        min_child_sad = min_child_sad.min(csad);
        max_child_sad = max_child_sad.max(csad);
        child_split |= csplit;
    }
    let half_area = (half * half) as u64;
    let noise_area = if s >= 32 {
        area.saturating_mul(2)
    } else {
        area.saturating_mul(1 + noise)
    };
    let non_uniform = sad > (area >> 3)
        && max_child_sad
            > min_child_sad
                .saturating_mul(3)
                .saturating_add(half_area >> 1);
    let split = child_split
        || non_uniform
        || sad > noise_area
        || sad
            > area.saturating_mul(if s == 16 && noise == 0 {
                1
            } else if noise > 0 {
                4
            } else {
                2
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
        horz: 0,
        vert: 0,
    };
    let quarter = side.min(64);
    let mut any_split = false;
    for y in (top..top + side).step_by(quarter) {
        for x in (left..left + side).step_by(quarter) {
            let (_, _, uni, _) = fast_first_pass_square(
                fields,
                (x, y, quarter),
                min_side,
                leaf_cost,
                (
                    floor_level,
                    floor_scale,
                    depth,
                    qindex,
                    screen,
                    context.frame,
                ),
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
    floor: (u8, Option<u64>, u32, u32, bool, FrameKind),
    mask: &mut FastSplitMask,
) -> Option<(u64, u64, bool, Option<[i16; 2]>)> {
    let size = s.ilog2() as usize - 3;
    let mut sad = u64::MAX;
    let mut best_mv: Option<[i16; 2]> = None;
    for field in fields.iter().flatten() {
        let (stride, blocks) = field.blocks(size);
        let found = blocks
            .get((y / s) * stride + x / s)
            .filter(|_| x / s < stride)?;
        if found.sad != u32::MAX && u64::from(found.sad) < sad {
            sad = u64::from(found.sad);
            best_mv = Some(found.mv);
        }
    }
    let leaf = sad.checked_add(leaf_cost)?;
    if s > min_side && s > 8 {
        let half = s / 2;
        let mut split = 0u64;
        let mut min_child_sad = u64::MAX;
        let mut max_child_sad = 0u64;
        let mut all_uniform = true;
        let mut children = [(0u64, 0u64, None::<[i16; 2]>); 4];
        for (i, (dx, dy)) in [(0, 0), (half, 0), (0, half), (half, half)]
            .into_iter()
            .enumerate()
        {
            let (child_cost, child_sad, child_uniform, child_mv) = fast_first_pass_square(
                fields,
                (x + dx, y + dy, half),
                min_side,
                leaf_cost,
                floor,
                mask,
            )?;
            children[i] = (child_cost, child_sad, child_mv);
            split = split.saturating_add(child_cost);
            min_child_sad = min_child_sad.min(child_sad);
            max_child_sad = max_child_sad.max(child_sad);
            all_uniform &= child_uniform;
        }
        let (floor_level, floor_scale, depth, qindex, screen, frame_kind) = floor;
        let is_leaf = frame_kind == FrameKind::Leaf;
        let is_mid = frame_kind == FrameKind::Mid;
        let half_area = (half * half) as u64;
        let flat_hq = !screen
            && qindex >= 144
            && s >= 32
            && max_child_sad
                <= min_child_sad
                    .saturating_mul(2)
                    .saturating_add(half_area >> 1)
            && max_child_sad <= half_area.saturating_mul(u64::from(qindex / 48));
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
        if !floored && split < leaf {
            let unsplit = |idx: usize| {
                let (dx, dy) = [(0, 0), (half, 0), (0, half), (half, half)][idx];
                !mask.should_split(x + dx, y + dy, half)
            };
            let pair_ok = |a: usize, b: usize| {
                if !unsplit(a) || !unsplit(b) {
                    return false;
                }
                let (_, sa, ma) = children[a];
                let (_, sb, mb) = children[b];
                let mv_ok = match (ma, mb) {
                    (Some(va), Some(vb)) => (va[0] - vb[0]).abs() + (va[1] - vb[1]).abs() <= 4,
                    _ => false,
                };
                mv_ok && sa.max(sb) <= sa.min(sb).saturating_mul(2).saturating_add(half_area)
            };
            let horz_ok = pair_ok(0, 1) && pair_ok(2, 3);
            let vert_ok = pair_ok(0, 2) && pair_ok(1, 3);
            let uniform_motion = horz_ok && vert_ok;
            let area = (s * s) as u64;
            if !screen
                && uniform_motion
                && ((s == 64 && (is_leaf || is_mid) && sad <= area.saturating_mul(2))
                    || (s == 32 && is_leaf && sad <= area))
            {
                return Some((leaf, sad, true, best_mv));
            }
            let homogeneous =
                max_child_sad <= min_child_sad.saturating_mul(2).saturating_add(half_area);
            let split_gain = if screen {
                0
            } else if uniform_motion || (homogeneous && (is_leaf || is_mid || qindex >= 112)) {
                if s >= 64 {
                    if qindex >= 112 {
                        if is_leaf {
                            sad >> 3
                        } else if is_mid || uniform_motion {
                            sad >> 4
                        } else {
                            0
                        }
                    } else if uniform_motion && (is_leaf || is_mid) {
                        sad >> 4
                    } else {
                        0
                    }
                } else if s == 32 {
                    if is_leaf {
                        if qindex >= 144 || uniform_motion {
                            sad >> 4
                        } else {
                            0
                        }
                    } else if is_mid {
                        if uniform_motion || qindex >= 144 {
                            sad >> 3
                        } else {
                            sad >> 4
                        }
                    } else if uniform_motion {
                        sad >> 4
                    } else {
                        0
                    }
                } else if s == 16 {
                    if is_leaf || is_mid || qindex >= 128 || uniform_motion {
                        sad >> 4
                    } else {
                        0
                    }
                } else {
                    0
                }
            } else {
                0
            };
            let part = if horz_ok && !vert_ok {
                crate::tile_writer::Partition::Horz
            } else if vert_ok && !horz_ok {
                crate::tile_writer::Partition::Vert
            } else {
                crate::tile_writer::Partition::Split
            };
            let gain = if !uniform_motion && !matches!(part, crate::tile_writer::Partition::Split) {
                split_gain >> 2
            } else {
                split_gain
            };
            if split.saturating_add(gain) < leaf {
                mask.set_partition(x, y, s, part);
                return Some((split, sad, false, best_mv));
            }
        }
        return Some((leaf, sad, floored, best_mv));
    }
    Some((leaf, sad, s <= min_side || s == 8, best_mv))
}

pub(super) fn is_flat_screen_luma(
    (luma, stride, lw, lh): (&[u16], usize, usize, usize),
    (x0, y0, nw, nh): (usize, usize, usize, usize),
    tol: u16,
) -> bool {
    if x0 + nw > lw || y0 + nh > lh {
        return false;
    }
    let first = luma[y0 * stride + x0];
    (0..nh).all(|dy| {
        luma[(y0 + dy) * stride + x0..(y0 + dy) * stride + x0 + nw]
            .iter()
            .all(|&px| px.abs_diff(first) <= tol)
    })
}
