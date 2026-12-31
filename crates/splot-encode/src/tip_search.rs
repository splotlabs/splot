// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! TIP `NEWMV` search (§ 5.20.7.6 `tip_pred_mode`): the motion pyramids hold
//! no TIP frame, so each vector is scored by the decoder's own TIP luma
//! prediction (§ 7.13.3) plus the exact mode and difference rate.

use crate::encoder_syntax::SingleMvs;

use super::*;

/// The pattern steps of the search, in `1/8` samples: two samples down to
/// one eighth; steps finer than the frame precision are skipped.
const STEPS: [i32; 5] = [16, 8, 4, 2, 1];
/// Moves per step before the search goes to the next finer step.
const MOVES: usize = 3;

#[cfg(test)]
thread_local! {
    /// Leaves on this thread whose TIP `NEWMV` search ended on a `NEARMV`
    /// vector and so added no `NEWMV` candidate.
    pub(crate) static TIP_NEWMV_ON_NEAR: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
}

impl TrialCoder<'_, '_> {
    /// The TIP `NEWMV` of `leaf` with the least decoder luma prediction SATD
    /// plus mode rate: a pattern search from the best `NEARMV` vector of the
    /// TIP stack `tip`, with the DRL base whose price is lowest at the end,
    /// and with `preset.tip_amvd` and adaptive MVD its `use_amvd` coding
    /// where that costs less;
    /// `None` where no TIP `NEWMV` is codable or the search ends on a
    /// `NEARMV` vector, which `NEARMV` codes at a lower rate.
    pub(super) fn tip_newmv(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        tip: &SingleMvs,
    ) -> Result<Option<InterModes>> {
        let ref_frame = self.syntax.reference_count();
        let modes = |mode, drl, mv| InterModes {
            ref_frame,
            mode,
            drl,
            mv,
            filter: InterpolationFilter::EightTapSharp,
            precision: None,
            amvd: false,
            interintra: None,
            bawp: None,
        };
        let mut start = (u64::MAX, MotionVector::default());
        for (drl, &mv) in tip.near.iter().enumerate() {
            let near = InterPrediction::Single(modes(InterMode::Near, drl, mv));
            if let Some(cost) = self.prediction_cost(leaf, motion, near)?
                && cost < start.0
            {
                start = (cost, mv);
            }
        }
        let mut best: Option<(u64, InterModes)> = None;
        let mut center = start.1;
        let step_min = self.syntax.mv_step();
        let mut seen = Vec::with_capacity(64);
        for step in STEPS.into_iter().filter(|&step| step >= step_min) {
            for _ in 0..MOVES {
                let mut moved = false;
                let step_center = center;
                for (dr, dc) in core::iter::once((0, 0)).chain(crate::motion_search::NEIGHBOURS) {
                    let mv = MotionVector {
                        row: step_center.row + dr * step,
                        col: step_center.col + dc * step,
                    };
                    let new = InterPrediction::Single(modes(InterMode::New, 0, mv));
                    let Some(InterPrediction::Single(coded)) =
                        codable(snap_prediction(self.syntax, leaf, new))?
                    else {
                        continue;
                    };
                    if seen.contains(&coded.mv) {
                        continue;
                    }
                    seen.push(coded.mv);
                    let Some(cost) =
                        self.prediction_cost(leaf, motion, InterPrediction::Single(coded))?
                    else {
                        continue;
                    };
                    if best.is_none_or(|(c, _)| cost < c) {
                        moved = best.is_some();
                        best = Some((cost, coded));
                        center = coded.mv;
                    }
                }
                if !moved {
                    break;
                }
            }
        }
        let Some((found_cost, found)) = best.filter(|(_, found)| !tip.near.contains(&found.mv))
        else {
            #[cfg(test)]
            TIP_NEWMV_ON_NEAR.set(TIP_NEWMV_ON_NEAR.get() + usize::from(best.is_some()));
            return Ok(None);
        };
        let mut cheapest: Option<(Bits, InterModes)> = None;
        for drl in 0..tip.new_bases.len() {
            let candidate = InterModes { drl, ..found };
            let mut sink = RateSink::adapting();
            if codable(
                self.syntax
                    .price_inter_modes(leaf, InterPrediction::Single(candidate), &mut sink)
                    .map_err(Into::into),
            )?
            .is_some()
                && cheapest.is_none_or(|(bits, _)| sink.bits < bits)
            {
                cheapest = Some((sink.bits, candidate));
            }
        }
        let Some((_, mut coded)) = cheapest else {
            return Ok(None);
        };
        let mut current_cost = (coded.drl == found.drl).then_some(found_cost);
        if self.syntax.per_block_mv_precision() {
            let precisions = self.syntax.newmv_precisions(leaf)?;
            let frame_base = codable(self.syntax.newmv_base(leaf, coded).map_err(Into::into))?;
            let mvd_l1 = frame_base.map_or(0, |b| {
                (found.mv.row - b.row).abs() + (found.mv.col - b.col).abs()
            });
            let qindex = self.syntax.qindex();
            let base_cost = match current_cost {
                Some(c) => c,
                None => self
                    .prediction_cost(leaf, motion, InterPrediction::Single(coded))?
                    .unwrap_or(u64::MAX),
            };
            let mut best = (base_cost, coded);
            for prec in precisions {
                if !crate::mvd_interp_search::retain_precision(prec, mvd_l1, qindex) {
                    continue;
                }
                let tmpl = InterModes {
                    precision: Some(prec),
                    amvd: false,
                    ..coded
                };
                let Some(base) = codable(self.syntax.newmv_base(leaf, tmpl).map_err(Into::into))?
                else {
                    continue;
                };
                let step = self.syntax.newmv_step(&tmpl);
                let (pts, len) = bracket_mv(found.mv, base, Some(step));
                for &mv in &pts[..len] {
                    let cand = InterModes { mv, ..tmpl };
                    if !tip.near.contains(&mv)
                        && let Some(c) =
                            self.prediction_cost(leaf, motion, InterPrediction::Single(cand))?
                        && c < best.0
                    {
                        best = (c, cand);
                        continue;
                    }
                    for (dr, dc) in crate::mvd_interp_search::SIGN_PARITY_STEPS {
                        let alt = MotionVector {
                            row: mv.row + dr * step,
                            col: mv.col + dc * step,
                        };
                        if tip.near.contains(&alt) {
                            continue;
                        }
                        let cand = InterModes { mv: alt, ..tmpl };
                        if let Some(c) =
                            self.prediction_cost(leaf, motion, InterPrediction::Single(cand))?
                            && c < best.0
                        {
                            best = (c, cand);
                        }
                    }
                }
            }
            coded = best.1;
            current_cost = Some(best.0);
        }
        if !self.preset.tip_amvd || !self.syntax.adaptive_mvd() {
            return Ok(Some(coded));
        }
        self.tip_amvd_choice(leaf, motion, tip, coded, current_cost)
            .map(Some)
    }

    /// Adaptive-MVD bracketing search for a TIP `NEWMV` around `coded`.
    #[cold]
    #[inline(never)]
    fn tip_amvd_choice(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        tip: &SingleMvs,
        coded: InterModes,
        known_cost: Option<u64>,
    ) -> Result<InterModes> {
        let initial_cost = match known_cost {
            Some(c) => c,
            None => self
                .prediction_cost(leaf, motion, InterPrediction::Single(coded))?
                .unwrap_or(u64::MAX),
        };
        let mut best = (initial_cost, coded);
        let template = InterModes {
            precision: None,
            amvd: true,
            ..coded
        };
        let Some(base) = codable(self.syntax.newmv_base(leaf, template).map_err(Into::into))?
        else {
            return Ok(coded);
        };
        let (points, len) = bracket_mv(coded.mv, base, None);
        for &mv in &points[..len] {
            if tip.near.contains(&mv) {
                continue;
            }
            let candidate = InterModes { mv, ..template };
            if let Some(cost) =
                self.prediction_cost(leaf, motion, InterPrediction::Single(candidate))?
                && cost < best.0
            {
                best = (cost, candidate);
            }
        }
        Ok(best.1)
    }
}
