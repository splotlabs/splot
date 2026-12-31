// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Sub-pixel motion refinement with 2D separable parabolic pruning and
//! `fast_md >= 2` 1/8-pel Hadamard tie-breaking.

use splot_recon::InterpolationFilter;

use super::planes::{self, Rect};
use super::{CARDINAL, FULL, MotionSearch, ProbedPlanes, cheaper_sides, offset_by};
use crate::encoder_syntax::{IntraTileSyntax, MotionVector};
use crate::frame::by_depth;
use crate::tile_writer::Result;

/// Moves `best` with `probe`, which returns the cost of a vector and keeps the
/// best one. The first of `steps` probes both sides of each axis and the
/// diagonal between the cheaper ones. A later step probes one side per axis,
/// and their diagonal after a gain: the minimum of an axis lies between the
/// best vector and its cheaper side, so a move turns that side around.
pub(crate) fn one_sided_steps(
    steps: &[i32],
    best: &mut (u64, MotionVector),
    mut probe: impl FnMut(&mut (u64, MotionVector), MotionVector) -> Result<u64>,
) -> Result<()> {
    let mut side = (0, 0);
    for (index, &step) in steps.iter().enumerate() {
        let center = best.1;
        if index == 0 {
            let mut costs = [0; CARDINAL.len()];
            for (cost, offset) in costs.iter_mut().zip(CARDINAL) {
                *cost = probe(best, offset_by(center, offset, step))?;
            }
            side = cheaper_sides(&costs);
        } else {
            probe(best, offset_by(center, (side.0, 0), step))?;
            probe(best, offset_by(center, (0, side.1), step))?;
        }
        if index == 0 || best.1 != center {
            probe(best, offset_by(center, side, step))?;
        }
        if best.1.row != center.row {
            side.0 = -side.0;
        }
        if best.1.col != center.col {
            side.1 = -side.1;
        }
    }
    Ok(())
}

impl MotionSearch {
    #[inline]
    pub(super) fn subpel_eval_filter(&self, filter: InterpolationFilter) -> InterpolationFilter {
        if filter == InterpolationFilter::EightTapSharp {
            InterpolationFilter::EightTapSharp
        } else if self.fast_me >= 3 && self.fast_md >= 2 {
            InterpolationFilter::Bilinear
        } else {
            filter
        }
    }

    /// Sub-pixel refinement: 2D separable parabolic quadrant-pruned 8-neighbour
    /// search when `!fast`, [`one_sided_steps`] across `1/2..=1/8` pel when
    /// `fast && fast_me <= 2`, and single-axis half-pel probe when `fast_me >= 3`.
    #[inline(never)]
    pub(super) fn subpel_refine_with(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: Rect,
        (mv, pred): (MotionVector, MotionVector),
        filter: InterpolationFilter,
        (fast, vertical_axis): (bool, bool),
    ) -> Result<MotionVector> {
        if self.subpel_depth == 0 {
            return Ok(mv);
        }
        let eval_filter = self.subpel_eval_filter(filter);
        let steps = [FULL / 2, FULL / 4, FULL / 8];
        let depth = if !fast || self.fast_me <= 2 {
            usize::from(self.subpel_depth).min(steps.len())
        } else {
            1
        };
        let mut best = (u64::MAX, mv);
        let mv_rate = syntax.mv_rate();
        let decoded = by_depth!(map self.with_decoded(syntax)?, (planes, decoded) => {
            (planes, decoded, planes.padded(ref_frame)?)
        });
        let probe = |best: &mut _, cand| {
            self.subpel_probe(
                &decoded,
                mv_rate,
                (ref_frame, block, eval_filter, cand),
                pred,
                best,
            )
        };
        probe(&mut best, mv)?;
        if fast && (self.fast_me == 1 || self.fast_me == 2) {
            one_sided_steps(&steps[..depth], &mut best, probe)?;
        } else if fast && self.fast_me >= 3 {
            let offsets = if vertical_axis {
                &CARDINAL[..2]
            } else {
                &CARDINAL[2..]
            };
            for &offset in offsets {
                probe(&mut best, offset_by(mv, offset, steps[0]))?;
            }
        } else {
            for &step in &steps[..depth] {
                let center = best.1;
                for &offset in &CARDINAL {
                    probe(&mut best, offset_by(center, offset, step))?;
                }
                for &offset in &[(-1, -1), (-1, 1), (1, -1), (1, 1)] {
                    probe(&mut best, offset_by(center, offset, step))?;
                }
            }
        }
        planes::commit_probe();
        Ok(best.1)
    }

    #[inline(never)]
    pub(super) fn subpel_probe(
        &self,
        decoded: &ProbedPlanes<'_>,
        mv_rate: Option<(
            &crate::encoder_syntax::MvRateLut,
            crate::encoder_syntax::MvRateContext,
        )>,
        (ref_frame, block, filter, cand): (usize, Rect, InterpolationFilter, MotionVector),
        pred: MotionVector,
        best: &mut (u64, MotionVector),
    ) -> Result<u64> {
        let (satd, uncached) = if let Some(s) = self.integer_satd(ref_frame, block, cand) {
            (s, false)
        } else {
            by_depth!(decoded, (planes, decoded, padded) => {
                planes.probe_satd((decoded, padded), (ref_frame, cand), filter, block)
            })?
        };
        let cost = satd + self.rate_with(mv_rate, cand, pred);
        if cost < best.0 {
            *best = (cost, cand);
            planes::promote_probe(uncached);
        }
        Ok(cost)
    }

    /// 5-point cross `{center, (±step, 0), (0, ±step)}` subpel polish under `filter`.
    pub(crate) fn polish_subpel_filter(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: Rect,
        (mv, pred): (MotionVector, MotionVector),
        filter: InterpolationFilter,
        step: i32,
    ) -> Result<MotionVector> {
        if step <= 0 || self.subpel_depth == 0 {
            return Ok(mv);
        }
        let mv_rate = syntax.mv_rate();
        let decoded = by_depth!(map self.with_decoded(syntax)?, (planes, decoded) => {
            (planes, decoded, planes.padded(ref_frame)?)
        });
        let mut best = (u64::MAX, mv);
        let probe = |best: &mut _, cand| {
            self.subpel_probe(
                &decoded,
                mv_rate,
                (ref_frame, block, filter, cand),
                pred,
                best,
            )
        };
        probe(&mut best, mv)?;
        for &offset in &CARDINAL {
            probe(&mut best, offset_by(mv, offset, step))?;
        }
        planes::commit_probe();
        Ok(best.1)
    }

    /// Fast SAD-domain subpel refinement for `fast_md >= 2`, with parabolic
    /// quadrant pruning at 1/2 and 1/4-pel and Hadamard SATD tie-breaking on the
    /// top-2 `1/8-pel` candidates when permitted.
    #[inline(never)]
    pub(super) fn fast_subpel_sad(
        &self,
        syntax: &IntraTileSyntax,
        ref_frame: usize,
        block: Rect,
        (mut mv, pred): (MotionVector, MotionVector),
        (vertical_axis, fullpel_cost): (bool, u64),
        filter: InterpolationFilter,
    ) -> Result<(MotionVector, u64)> {
        let mut best_cost = if fullpel_cost != u64::MAX {
            fullpel_cost
        } else {
            self.subpel_sad_cost(syntax, ref_frame, block, mv, pred)?
        };
        if self.subpel_depth == 0 || (self.fast_me >= 3 && self.hash_index.is_some()) {
            return Ok((mv, best_cost));
        }
        let row_step = if self.fast_me >= 3 { 2 } else { 1 };
        let leaf_ref = syntax.ref_backward_mask() != 0;
        let single_axis = self.fast_me >= 3 && (leaf_ref || block.2.min(block.3) >= 32);
        let max_depth = if single_axis {
            1
        } else {
            usize::from(self.subpel_depth).min(3)
        };
        let offsets: &[(i32, i32)] = if single_axis {
            if vertical_axis {
                &CARDINAL[..2]
            } else {
                &CARDINAL[2..]
            }
        } else {
            &CARDINAL
        };
        let mv_rate = syntax.mv_rate();
        let mut last_sides = (1i32, 1i32);
        for depth in 0..max_depth.min(2) {
            let step = FULL >> (depth + 1);
            let center = mv;
            let mut cardinal_costs = [u64::MAX; CARDINAL.len()];
            let mut slot = 0usize;
            for pair in offsets.as_chunks::<2>().0 {
                let halves = if depth == 0 {
                    let vertical = pair[0].1 == 0;
                    by_depth!(&self.planes, planes => {
                        planes.half_sads(ref_frame, block, center, vertical, row_step)
                    })
                } else {
                    None
                };
                for (side, &(dr, dc)) in pair.iter().enumerate() {
                    let candidate = offset_by(center, (dr, dc), step);
                    let cost = match halves {
                        Some(sads) => sads[side] + self.rate_with(mv_rate, candidate, pred),
                        None => self.subpel_sad_cost(syntax, ref_frame, block, candidate, pred)?,
                    };
                    if slot < cardinal_costs.len() {
                        cardinal_costs[slot] = cost;
                        slot += 1;
                    }
                    if cost < best_cost {
                        (best_cost, mv) = (cost, candidate);
                    }
                }
            }
            if !single_axis && mv != center {
                last_sides = cheaper_sides(&cardinal_costs);
                let beside = |d: i32| {
                    if mv.row == center.row {
                        MotionVector {
                            row: mv.row + d,
                            col: mv.col,
                        }
                    } else {
                        MotionVector {
                            row: mv.row,
                            col: mv.col + d,
                        }
                    }
                };
                if self.fast_me < 3 {
                    for cand in [beside(-step), beside(step)] {
                        let c = self.subpel_sad_cost(syntax, ref_frame, block, cand, pred)?;
                        if c < best_cost {
                            (best_cost, mv) = (c, cand);
                        }
                    }
                }
            }
        }
        if max_depth >= 3 && self.fast_me < 3 {
            let step = FULL / 8;
            let raw = [
                (offset_by(mv, (last_sides.0, 0), step), 0u64),
                (offset_by(mv, (0, last_sides.1), step), 0u64),
                (offset_by(mv, last_sides, step), 0u64),
            ];
            let mut scored = raw.map(|(cand, _)| cand);
            let mut sad_costs = [0u64; 3];
            for (cand, cost) in scored.iter().zip(&mut sad_costs) {
                *cost = self.subpel_sad_cost(syntax, ref_frame, block, *cand, pred)?;
            }
            if sad_costs[1] < sad_costs[0] {
                scored.swap(0, 1);
                sad_costs.swap(0, 1);
            }
            if sad_costs[2] < sad_costs[1] {
                scored[1] = scored[2];
                sad_costs[1] = sad_costs[2];
                if sad_costs[1] < sad_costs[0] {
                    scored.swap(0, 1);
                    sad_costs.swap(0, 1);
                }
            }
            let eval_filter = if filter == InterpolationFilter::EightTapSharp {
                InterpolationFilter::EightTapSharp
            } else {
                InterpolationFilter::Bilinear
            };
            let rate_q8 = |cand: MotionVector| match mv_rate {
                Some((lut, ctx)) => lut.mvd_bits(cand, pred, ctx.frame_precision, ctx),
                None => crate::rd::Bits(self.rate_raw_bits(cand, pred)),
            };
            let satd_total = |cand: MotionVector| -> Result<u64> {
                let satd =
                    self.prediction_satd(syntax, &[(ref_frame, cand)], eval_filter, block)?;
                Ok(satd + self.satd_bits_cost((block.2, block.3), rate_q8(cand)))
            };
            let base_satd = satd_total(mv)?;
            let mut best_satd = base_satd;
            let mut chosen: Option<(MotionVector, u64)> = None;
            for (&cand, &sad_c) in scored[..2].iter().zip(&sad_costs[..2]) {
                let c_satd = satd_total(cand)?;
                if c_satd < best_satd {
                    best_satd = c_satd;
                    chosen = Some((cand, sad_c));
                }
            }
            if let Some((cand, sad_c)) = chosen {
                mv = cand;
                best_cost = sad_c;
            }
        }
        Ok((mv, best_cost))
    }
}
