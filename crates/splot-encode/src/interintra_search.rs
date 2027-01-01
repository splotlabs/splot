// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Inter-intra (§ 5.20.7.15) and block adaptive weighted prediction
//! (§ 5.20.7.6) search: the cheapest single-reference `NEWMV` of a leaf
//! (and, with `bawp_search` 2, each `NEARMV`) also tries each smooth-mask
//! `interintra_mode` and each BAWP scale, scored by the decoder's own
//! prediction, and the best of each joins the RD trials. With
//! `warp_interintra` the best `WARPMV` of a leaf tries `warp_inter_intra`
//! the same way.

use crate::encoder_syntax::{Bawp, InterIntra, WarpModes};

use super::*;

impl TrialCoder<'_, '_> {
    /// Smooth and (when `preset.interintra_search > 0`) wedge `interintra`
    /// winners of `base` (`bawp` cleared) using closed-form luma SSE+RD
    /// (`TileSamples::single_interintra_costs`). Empty where the leaf reads no
    /// `inter_intra` or fails pre-gating.
    pub(super) fn interintra_choice(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        base: InterModes,
        base_satd: u64,
    ) -> Result<[Option<InterModes>; 2]> {
        let _ = motion;
        let (reads, _) = self.syntax.interintra_reads(leaf)?;
        if !reads {
            return Ok([None, None]);
        }
        #[cfg(test)]
        let forced = super::FORCE_INTERINTRA.get();
        #[cfg(not(test))]
        let forced = false;
        let (w, h) = leaf.dimensions()?;
        let area = (w * h) as u64;
        let (avail_up, avail_left) = self.syntax.interintra_availability(leaf);
        if !forced && ((!avail_up && !avail_left) || base_satd <= (area >> 2)) {
            return Ok([None, None]);
        }
        let clean = InterModes {
            bawp: None,
            interintra: None,
            ..base
        };
        let costs = self.syntax.interintra_costs(
            leaf,
            InterPrediction::Single(clean),
            self.lambda,
            self.preset.interintra_search > 0,
            forced,
        )?;
        let wrap = |mode, wedge| InterModes {
            interintra: Some(InterIntra { mode, wedge }),
            ..clean
        };
        Ok([
            costs.best_smooth.map(|(_, mode)| wrap(mode, None)),
            costs
                .best_wedge
                .map(|(_, mode, index)| wrap(mode, Some(index))),
        ])
    }

    /// Unified Stage-B BAWP score `(satd_y + weighted_uv + rate_cost, satd_y)`
    /// via full-plane prediction (`luma_only = false`).
    #[inline(never)]
    pub(crate) fn score_inter_planes(
        syntax: &mut IntraTileSyntax,
        motion: &MotionSearch,
        leaf: &LeafBlock,
        dims: (usize, usize),
        chroma_lambda_pct: u8,
        prediction: InterPrediction,
    ) -> Result<Option<(u64, u64)>> {
        let Some((satd_y, satd_uv)) = codable(
            syntax
                .inter_prediction_satd_planes(leaf, prediction)
                .map_err(Into::into),
        )?
        else {
            return Ok(None);
        };
        let mut sink = RateSink::adapting();
        syntax.price_inter_modes(leaf, prediction, &mut sink)?;
        let uv_weight = satd_uv.saturating_mul(100) / u64::from(chroma_lambda_pct.max(25));
        let rate = motion.satd_bits_cost(dims, sink.bits);
        Ok(Some((
            satd_y.saturating_add(uv_weight).saturating_add(rate),
            satd_y,
        )))
    }

    /// Collects Stage-A/B BAWP candidates for `bases[0]` (and `bases[1]` plus
    /// `NEARMV` per top reference under `preset.bawp_search`), appending only
    /// variants that beat plain `base`.
    #[inline(never)]
    pub(super) fn collect_bawp_candidates(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        bases: &[(u64, u64, MotionVector, InterModes)],
        choices: &mut Vec<LeafChoice>,
    ) -> Result<()> {
        let mut cand_bases: Vec<InterModes> = Vec::with_capacity(6);
        let new_limit = if self.preset.bawp_search >= 1 { 2 } else { 1 };
        cand_bases.extend(bases.iter().take(new_limit).map(|&(.., modes)| modes));
        if self.preset.bawp_search >= 1 {
            let references = self.syntax.reference_count();
            let mut top_refs = [usize::MAX; 2];
            let mut ref_count = 0usize;
            for choice in choices.iter() {
                let Some(InterPrediction::Single(modes)) = choice.inter_pred() else {
                    continue;
                };
                if modes.mode != InterMode::Near
                    || modes.interintra.is_some()
                    || modes.ref_frame >= references
                {
                    continue;
                }
                if self.preset.bawp_search >= 2 {
                    cand_bases.push(modes);
                } else if !top_refs[..ref_count].contains(&modes.ref_frame) {
                    cand_bases.push(modes);
                    if ref_count < top_refs.len() {
                        top_refs[ref_count] = modes.ref_frame;
                        ref_count += 1;
                    }
                    if ref_count == top_refs.len() {
                        break;
                    }
                }
            }
        }
        for base in cand_bases {
            let found = self.bawp_choice(leaf, motion, base)?;
            choices.extend(
                found
                    .into_iter()
                    .flatten()
                    .map(|modes| LeafChoice::inter(InterPrediction::Single(modes))),
            );
        }
        Ok(())
    }

    /// Two-stage BAWP search on `base`: Stage A ranks `explicit_scale` by
    /// luma-only SATD + mode rate (`bawp.chroma = false`), then Stage B
    /// scores the top scale with `chroma = true` vs `false` on unified luma +
    /// chroma SATD + rate, returning BAWP only when it beats plain `base`.
    #[inline(never)]
    pub(super) fn bawp_choice(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        base: InterModes,
    ) -> Result<[Option<InterModes>; 2]> {
        let base = InterModes {
            interintra: None,
            ..base
        };
        if !codable(self.syntax.bawp_reads(leaf, base).map_err(Into::into))?.unwrap_or(false) {
            return Ok([None, None]);
        }
        let dims = leaf.dimensions()?;
        let mut best_stage_a: Option<(u64, Option<bool>)> = None;
        for explicit_scale in [None, Some(true), Some(false)] {
            let modes = InterModes {
                bawp: Some(Bawp {
                    explicit_scale,
                    chroma: false,
                }),
                ..base
            };
            let prediction = InterPrediction::Single(modes);
            let Some(mut cost) = luma_prediction_satd(self.syntax, leaf, prediction)? else {
                continue;
            };
            let mut sink = RateSink::adapting();
            self.syntax.price_inter_modes(leaf, prediction, &mut sink)?;
            cost += motion.satd_bits_cost(dims, sink.bits);
            if best_stage_a.is_none_or(|(c, _)| cost < c) {
                best_stage_a = Some((cost, explicit_scale));
            }
        }
        let Some((stage_a_cost, top_scale)) = best_stage_a else {
            return Ok([None, None]);
        };
        if !leaf.has_chroma() {
            let Some(mut base_cost) =
                luma_prediction_satd(self.syntax, leaf, InterPrediction::Single(base))?
            else {
                return Ok([None, None]);
            };
            let mut sink = RateSink::adapting();
            self.syntax
                .price_inter_modes(leaf, InterPrediction::Single(base), &mut sink)?;
            base_cost += motion.satd_bits_cost(dims, sink.bits);
            let won = stage_a_cost < base_cost;
            let best = won.then_some(InterModes {
                bawp: Some(Bawp {
                    explicit_scale: top_scale,
                    chroma: false,
                }),
                ..base
            });
            return Ok([best, None]);
        }
        let chroma_pct = self.preset.chroma_lambda_pct;
        let Some((base_score, _)) = Self::score_inter_planes(
            self.syntax,
            motion,
            leaf,
            dims,
            chroma_pct,
            InterPrediction::Single(base),
        )?
        else {
            return Ok([None, None]);
        };
        let mut winners: [Option<(u64, InterModes)>; 2] = [None, None];
        for (slot, chroma) in winners.iter_mut().zip([true, false]) {
            let modes = InterModes {
                bawp: Some(Bawp {
                    explicit_scale: top_scale,
                    chroma,
                }),
                ..base
            };
            if let Some((score, _)) = Self::score_inter_planes(
                self.syntax,
                motion,
                leaf,
                dims,
                chroma_pct,
                InterPrediction::Single(modes),
            )? && score < base_score
            {
                *slot = Some((score, modes));
            }
        }
        if let (Some(a), Some(b)) = (winners[0], winners[1])
            && b.0 < a.0
        {
            winners.swap(0, 1);
        } else if winners[0].is_none() && winners[1].is_some() {
            winners.swap(0, 1);
        }
        let out0 = winners[0].map(|(_, m)| m);
        let out1 = winners[1]
            .filter(|_| self.preset.bawp_search > 0)
            .map(|(_, m)| m);
        Ok([out0, out1])
    }

    /// The `WARPMV` `base` with its best smooth-mask `warp_inter_intra`
    /// mode and, with `preset.warp_interintra >= 2`, its best wedge across
    /// all 4 modes x 68 wedges in one closed-form pass; empty where the block
    /// reads none or fails pre-gating.
    #[inline(never)]
    pub(super) fn warp_interintra_choice(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        base: WarpModes,
    ) -> Result<[Option<InterPrediction>; 2]> {
        let _ = motion;
        warp_interintra_candidates(
            self.syntax,
            leaf,
            self.lambda,
            self.preset.warp_interintra,
            base,
        )
    }
}

/// Shared closed-form `WARPMV` inter-intra probe (`smooth` + `wedge` at
/// `level >= 2`) used by both `TrialCoder` and `fast_md::staged`.
#[inline(never)]
pub(crate) fn warp_interintra_candidates(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    lambda: Lambda,
    level: u8,
    base: WarpModes,
) -> Result<[Option<InterPrediction>; 2]> {
    let (reads, _) = syntax.warp_interintra_reads(leaf)?;
    if !reads {
        return Ok([None, None]);
    }
    let (avail_up, avail_left) = syntax.interintra_availability(leaf);
    if !avail_up && !avail_left {
        return Ok([None, None]);
    }
    let clean = WarpModes {
        interintra: None,
        ..base
    };
    let costs = syntax.interintra_costs(
        leaf,
        InterPrediction::Warp(clean),
        lambda,
        level >= 2,
        false,
    )?;
    let wrap = |mode, wedge| {
        InterPrediction::Warp(WarpModes {
            interintra: Some(InterIntra { mode, wedge }),
            ..clean
        })
    };
    Ok([
        costs.best_smooth.map(|(_, mode)| wrap(mode, None)),
        costs
            .best_wedge
            .map(|(_, mode, index)| wrap(mode, Some(index))),
    ])
}
