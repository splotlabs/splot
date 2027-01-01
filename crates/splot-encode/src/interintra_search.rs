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

    /// `base` with the BAWP scale (implicit, or explicit up or down) whose
    /// decoder luma prediction SATD plus mode rate is lowest, with chroma
    /// weighting where the block has chroma, for the full RD trial of the
    /// leaf; with `preset.bawp_search` also that scale without chroma
    /// weighting (`use_bawp_chroma = 0`), which luma cannot rank. Empty
    /// where the leaf reads no `use_bawp`.
    pub(super) fn bawp_choice(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        base: InterModes,
    ) -> Result<[Option<InterModes>; 2]> {
        if !codable(self.syntax.bawp_reads(leaf, base).map_err(Into::into))?.unwrap_or(false) {
            return Ok([None, None]);
        }
        let dims = leaf.dimensions()?;
        let mut best: Option<(u64, InterModes)> = None;
        for explicit_scale in [None, Some(true), Some(false)] {
            let modes = InterModes {
                bawp: Some(Bawp {
                    explicit_scale,
                    chroma: leaf.has_chroma(),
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
            if best.is_none_or(|(c, _)| cost < c) {
                best = Some((cost, modes));
            }
        }
        let Some((_, best)) = best else {
            return Ok([None, None]);
        };
        let mut out = [Some(best), None];
        if let (true, Some(bawp)) = (self.preset.bawp_search > 0, best.bawp)
            && bawp.chroma
        {
            out[1] = Some(InterModes {
                bawp: Some(Bawp {
                    chroma: false,
                    ..bawp
                }),
                ..best
            });
        }
        Ok(out)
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
