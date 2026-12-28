// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Inter-intra (§ 5.20.7.15) and block adaptive weighted prediction
//! (§ 5.20.7.6) search: the cheapest single-reference `NEWMV` of a leaf
//! (and, with `bawp_search` 2, each `NEARMV`) also tries each smooth-mask
//! `interintra_mode` and each BAWP scale, scored by the decoder's own
//! prediction, and the best of each joins the RD trials. With
//! `warp_interintra` the best `WARPMV` of a leaf tries `warp_inter_intra`
//! the same way.

use crate::encoder_syntax::{Bawp, INTERINTRA_MODES, InterIntra, WarpModes};

use super::*;

/// `MAX_WEDGE_TYPES`: the `WedgeIndex` values (§ 5.20.7.18).
const WEDGE_TYPES: u8 = 68;

impl TrialCoder<'_, '_> {
    /// `base` with the smooth-mask `interintra_mode` whose decoder luma
    /// prediction SATD plus mode rate is lowest, and with
    /// `preset.interintra_search` also its best wedge inter-intra
    /// (`wedge_interintra = 1`, § 5.20.7.15): every `WedgeIndex` under that
    /// mode, then every mode under the best index; each joins the full RD
    /// trials of the leaf. Empty where the leaf reads no `inter_intra`.
    pub(super) fn interintra_choice(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        base: InterModes,
    ) -> Result<[Option<InterModes>; 2]> {
        let (reads, reads_wedge) = self.syntax.interintra_reads(leaf)?;
        if !reads {
            return Ok([None, None]);
        }
        let with = |mode, wedge| InterModes {
            interintra: Some(InterIntra { mode, wedge }),
            ..base
        };
        let smooth = (0..INTERINTRA_MODES).map(|mode| with(mode, None));
        let Some(best) = self.cheapest_variant(leaf, motion, smooth)? else {
            return Ok([None, None]);
        };
        let mut out = [Some(best), None];
        let mode = best.interintra.map_or(0, |ii| ii.mode);
        if self.preset.interintra_search == 0 || !reads_wedge {
            return Ok(out);
        }
        let wedges = (0..WEDGE_TYPES).map(|index| with(mode, Some(index)));
        if let Some(wedge) = self.cheapest_variant(leaf, motion, wedges)? {
            let index = wedge.interintra.and_then(|ii| ii.wedge);
            let modes = (0..INTERINTRA_MODES).map(|mode| with(mode, index));
            out[1] = self.cheapest_variant(leaf, motion, modes)?;
        }
        Ok(out)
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
        let variants = [None, Some(true), Some(false)].map(|explicit_scale| InterModes {
            bawp: Some(Bawp {
                explicit_scale,
                chroma: leaf.has_chroma(),
            }),
            ..base
        });
        let Some(best) = self.cheapest_variant(leaf, motion, variants)? else {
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
    /// mode, with `preset.warp_interintra >= 2` its best wedge under that
    /// mode, and with `3` every mode again under the winning wedge
    /// (§ 5.20.7.15), each scored as [`Self::cheapest`] scores them; empty
    /// where the block codes none.
    #[inline(never)]
    pub(super) fn warp_interintra_choice(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        base: WarpModes,
    ) -> Result<[Option<InterPrediction>; 2]> {
        let with = |mode, wedge| {
            InterPrediction::Warp(WarpModes {
                interintra: Some(InterIntra { mode, wedge }),
                ..base
            })
        };
        let best_mode = |this: &mut Self, wedge| {
            let modes = (0..INTERINTRA_MODES).map(|mode| with(mode, wedge));
            this.cheapest(leaf, motion, modes)
        };
        let Some(best) = best_mode(self, None)? else {
            return Ok([None, None]);
        };
        let mut out = [Some(best), None];
        if let (
            2..,
            InterPrediction::Warp(WarpModes {
                interintra: Some(ii),
                ..
            }),
        ) = (self.preset.warp_interintra, best)
        {
            let wedges = (0..WEDGE_TYPES).map(|index| with(ii.mode, Some(index)));
            let wedge = self.cheapest(leaf, motion, wedges)?;
            out[1] = if self.preset.warp_interintra >= 3
                && let Some(InterPrediction::Warp(WarpModes {
                    interintra: Some(winner),
                    ..
                })) = wedge
            {
                best_mode(self, winner.wedge)?
            } else {
                wedge
            };
        }
        Ok(out)
    }

    /// The codable variant of `variants` whose decoder luma prediction SATD
    /// plus mode rate is lowest.
    fn cheapest_variant(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        variants: impl IntoIterator<Item = InterModes>,
    ) -> Result<Option<InterModes>> {
        let found = self.cheapest(
            leaf,
            motion,
            variants.into_iter().map(InterPrediction::Single),
        )?;
        Ok(match found {
            Some(InterPrediction::Single(modes)) => Some(modes),
            _ => None,
        })
    }

    /// The codable prediction of `variants` with the lowest decoder luma
    /// prediction SATD plus mode and warp tail rate.
    fn cheapest(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        variants: impl IntoIterator<Item = InterPrediction>,
    ) -> Result<Option<InterPrediction>> {
        let dims = leaf.dimensions()?;
        let mut best: Option<(u64, InterPrediction)> = None;
        for prediction in variants {
            let Some(mut cost) = luma_prediction_satd(self.syntax, leaf, prediction)? else {
                continue;
            };
            let mut sink = RateSink::adapting();
            self.syntax.price_inter_modes(leaf, prediction, &mut sink)?;
            if matches!(prediction, InterPrediction::Warp(_)) {
                self.syntax
                    .price_interp_filter(leaf, prediction, &mut sink)?;
            }
            cost += motion.satd_bits_cost(dims, sink.bits);
            if best.is_none_or(|(c, _)| cost < c) {
                best = Some((cost, prediction));
            }
        }
        Ok(best.map(|(_, prediction)| prediction))
    }
}
