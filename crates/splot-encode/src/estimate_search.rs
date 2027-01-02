// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The search shortcuts of the fast presets: trials that estimate the
//! residual, the intra gate of inter leaves and the short chroma list.

use crate::encoder_syntax::{LeafBlock, Palette, TransformBlock};
use crate::tile_writer::{ResidualCoder, TileWriterError, TransformDecision};

use super::*;

/// The luma modes a leaf with an intra gate ranks.
pub(super) const GATE_MODES: [IntraMode; 5] = [
    IntraMode::Dc,
    IntraMode::Vertical,
    IntraMode::Horizontal,
    IntraMode::Smooth,
    IntraMode::Paeth,
];

/// Codes every residual as zero and adds up the estimated distortion of the
/// blocks of `planes`, each the lower of its skipped and its coded cost. Later
/// blocks predict from the source samples.
pub(crate) struct EstimateResidualCoder<'a, 'b> {
    pub(crate) coder: &'a mut SourceResidualCoder<'b>,
    pub(crate) lambda: Lambda,
    pub(crate) chroma_lambda: Lambda,
    pub(crate) planes: Range<usize>,
    pub(crate) distortion: u64,
    /// Whether the coded cost of a block is the lower one.
    pub(crate) coded: bool,
}

impl ResidualCoder for EstimateResidualCoder<'_, '_> {
    fn prefers_dct_only(&self) -> bool {
        true
    }

    fn take_last_eob(&mut self) -> Option<usize> {
        Some(0)
    }

    fn code(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        if self.planes.contains(&tx.plane) {
            let size = tx_log2(tx.tx_size)?;
            let skipped = syntax.samples.block_sse(tx)?;
            let satd = syntax.samples.block_satd(tx)?;
            let lambda = [self.lambda, self.chroma_lambda][usize::from(tx.plane != 0)];
            let coded = lambda
                .residual_estimate(satd, size)
                .saturating_add((3 * lambda.sse_per_bit_q16()) >> 16);
            self.coded |= coded < skipped;
            let best = coded.min(skipped);
            let weighted = if tx.plane > 0 && self.planes.start == 0 {
                self.lambda.weight_chroma_sse(self.chroma_lambda, best)
            } else {
                best
            };
            self.distortion = self.distortion.saturating_add(weighted);
        }
        Ok(TransformDecision {
            tx_type: tx.tx_type,
            ist: tx.ist,
            cctx: 0,
            levels: Vec::new(),
        })
    }

    fn reconstructed(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
    ) -> core::result::Result<(), TileWriterError> {
        Ok(syntax.samples.copy_source(tx)?)
    }

    fn palette_map(
        &mut self,
        syntax: &mut IntraTileSyntax,
        leaf: &LeafBlock,
        palette: &Palette,
    ) -> core::result::Result<&[u8], TileWriterError> {
        self.coder.palette_map(syntax, leaf, palette)
    }
}

/// Whether `two_pass_partition` estimates residual costs instead of coding
/// residuals during search: disabled in lossless mode and when lossy screen
/// content tools (`palette`, `fsc`, `idtx_intra`, `intrabc`) are active.
pub(crate) fn uses_estimate(
    preset: &PresetParams,
    syntax: &IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
) -> bool {
    preset.estimate_residual.at(coder.context)
        && !syntax.dpcm_allowed()
        && !(preset.palette || preset.fsc || preset.idtx_intra)
        && coder.intrabc.is_none()
        && !syntax.intrabc_local_area()
}

impl TrialCoder<'_, '_> {
    /// [`Self::trial`] with the costs of [`EstimateResidualCoder`].
    pub(crate) fn estimated_trial(
        &mut self,
        leaf: &LeafBlock,
        choice: LeafChoice,
        planes: Range<usize>,
    ) -> Result<RdCost> {
        let mut sink = RateSink::adapting();
        let mut walk = Walk::trial(self.syntax, &mut sink);
        let chroma_lambda = self.coder.chroma_lambda();
        let mut coder = EstimateResidualCoder {
            coder: &mut *self.coder,
            lambda: self.lambda,
            chroma_lambda,
            planes: planes.clone(),
            distortion: 0,
            coded: false,
        };
        let blocks = walk.write_leaf(leaf, choice, &mut coder, planes.clone())?;
        if choice.inter_pred().is_some() || choice.intrabc_modes().is_some() {
            for tx in blocks.iter().filter(|tx| planes.contains(&tx.plane)) {
                coder.reconstructed(self.syntax, tx)?;
            }
        }
        self.coded = coder.coded;
        Ok(RdCost {
            distortion: coder.distortion,
            rate: sink.bits,
        })
    }

    /// DC, the luma mode and CFL with derived alphas.
    pub(super) fn fast_chroma(&self, leaf: &LeafBlock, modes: IntraModes) -> Vec<IntraModes> {
        let with = |uv_mode| IntraModes { uv_mode, ..modes };
        let mut candidates = vec![with(ChromaMode::Intra(IntraMode::Dc))];
        if modes.y_mode != IntraMode::Dc {
            candidates.push(with(ChromaMode::Intra(modes.y_mode)));
        }
        if self.syntax.cfl_allowed(leaf) {
            candidates.push(with(ChromaMode::CflDerived));
        }
        candidates
    }

    /// The MDS0 cost of the inter `prediction`; `None` when the leaf cannot
    /// code it.
    pub(super) fn prediction_cost(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        prediction: InterPrediction,
    ) -> Result<Option<u64>> {
        self.prediction_cost_with_prec(leaf, motion, prediction, None)
    }

    /// [`Self::prediction_cost`] with optional explicit compound block precision.
    pub(super) fn prediction_cost_with_prec(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        prediction: InterPrediction,
        compound_precision: Option<u8>,
    ) -> Result<Option<u64>> {
        let dims = leaf.dimensions()?;
        Ok(self
            .luma_score_with_prec(leaf, prediction, compound_precision)?
            .map(|(satd, bits)| satd + motion.satd_bits_cost(dims, bits)))
    }

    /// The highest intra luma SATD that still competes with the `inter`
    /// candidates of `leaf` under `preset.intra_gate`; `None` without a gate.
    pub(super) fn intra_gate(
        &mut self,
        leaf: &LeafBlock,
        inter: &[LeafChoice],
    ) -> Result<Option<u64>> {
        let margin = self.preset.intra_gate.at(self.coder.context);
        let Some(motion) = self.motion.filter(|_| margin != u8::MAX) else {
            return Ok(None);
        };
        let mut best: Option<u64> = None;
        for choice in inter {
            let Some(prediction) = choice.inter_pred() else {
                continue;
            };
            if let Some(cost) =
                self.prediction_cost_with_prec(leaf, motion, prediction, choice.compound_precision)?
            {
                best = Some(best.map_or(cost, |best| best.min(cost)));
            }
        }
        Ok(best.map(|best| best * (16 + u64::from(margin)) / 16))
    }

    /// The luma SATD of the inter `prediction` at `leaf` with optional explicit
    /// compound block precision; `None` when the leaf cannot code it.
    pub(super) fn prediction_satd_with_prec(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
        compound_precision: Option<u8>,
    ) -> Result<Option<u64>> {
        if let Some((motion, (refs, filter))) = self.motion.zip(self.plain_lists(prediction)) {
            let mvs = self
                .syntax
                .inter_mvs_with_prec(leaf, prediction, compound_precision);
            let Some(mvs) = codable(mvs.map_err(Into::into))? else {
                return Ok(None);
            };
            let lists = [(refs.0, mvs[0]), (refs.1.unwrap_or(0), mvs[1])];
            let lists = &lists[..=usize::from(refs.1.is_some())];
            let satd = motion.prediction_satd(self.syntax, lists, filter, leaf_rect(leaf)?)?;
            return Ok(Some(satd));
        }
        codable(
            self.syntax
                .luma_prediction_satd_with_prec(leaf, prediction, compound_precision)
                .map_err(Into::into),
        )
    }

    /// The references and the filter of `prediction` when the search only
    /// estimates and the block copies of its one or two references, averaged,
    /// stand for the decoder's prediction.
    fn plain_lists(
        &self,
        prediction: InterPrediction,
    ) -> Option<((usize, Option<usize>), InterpolationFilter)> {
        match prediction {
            InterPrediction::Single(modes)
                if modes.ref_frame < self.syntax.reference_count()
                    && modes.interintra.is_none()
                    && modes.bawp.is_none() =>
            {
                Some(((modes.ref_frame, None), modes.filter))
            }
            InterPrediction::Compound(modes)
                if !modes.local_warp && modes.blend == CompoundType::default() =>
            {
                Some(((modes.refs.0, Some(modes.refs.1)), modes.filter))
            }
            _ => None,
        }
        .filter(|_| self.estimate)
    }
}
