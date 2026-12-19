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

/// Codes every residual as zero and keeps the palettes of the wrapped coder.
struct NoResidual<'a, C>(&'a mut C);

impl<C: ResidualCoder> ResidualCoder for NoResidual<'_, C> {
    fn code(
        &mut self,
        _syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        _prediction: &[u16],
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        Ok(TransformDecision {
            tx_type: tx.tx_type,
            ist: tx.ist,
            cctx: 0,
            levels: vec![0; 1 << (log2_w.min(5) + log2_h.min(5))],
        })
    }

    fn palette_map(
        &mut self,
        leaf: &LeafBlock,
        palette: &Palette,
    ) -> core::result::Result<&[u8], TileWriterError> {
        self.0.palette_map(leaf, palette)
    }
}

impl TrialCoder<'_, '_> {
    /// [`Self::trial`] without a residual: each transform block costs the
    /// lower of its skipped and its estimated coded cost, and later blocks
    /// predict from its source samples.
    pub(super) fn estimated_trial(
        &mut self,
        leaf: &LeafBlock,
        choice: LeafChoice,
        planes: Range<usize>,
    ) -> Result<RdCost> {
        let mut sink = RateSink::adapting();
        let mut walk = Walk::trial(self.syntax, &mut sink);
        let mut coder = NoResidual(&mut *self.coder);
        let blocks = walk.write_leaf(leaf, choice, &mut coder, planes.clone())?;
        self.coded = false;
        let mut distortion = 0;
        for tx in blocks.iter().filter(|tx| planes.contains(&tx.plane)) {
            self.syntax.reconstruction_into(tx, &mut self.samples)?;
            let skipped = self.coder.source.sse(tx, &self.samples)?;
            let satd = self.coder.source.satd(tx, &self.samples)?;
            let coded = self.lambda.residual_estimate(satd, tx_log2(tx.tx_size)?);
            self.coded |= coded < skipped;
            distortion += coded.min(skipped);
            let (source, stride) = self.coder.source.at(tx);
            self.syntax.replace_samples(tx, source, stride)?;
        }
        Ok(RdCost {
            distortion,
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
        let (w, h) = leaf.dimensions()?;
        let rate_scale = if w.min(h) >= 8 { 8 } else { 4 };
        let score = self.luma_score(leaf, prediction)?;
        Ok(score.map(|(satd, bits)| satd + rate_scale * motion.bits_cost(bits)))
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
        for prediction in inter.iter().filter_map(|choice| choice.inter) {
            if let Some(cost) = self.prediction_cost(leaf, motion, prediction)? {
                best = Some(best.map_or(cost, |best| best.min(cost)));
            }
        }
        Ok(best.map(|best| best * (16 + u64::from(margin)) / 16))
    }

    /// The luma SATD of the inter `prediction` at `leaf`; `None` when the leaf
    /// cannot code it.
    pub(super) fn prediction_satd(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
    ) -> Result<Option<u64>> {
        if let Some((motion, (refs, filter))) = self.motion.zip(self.plain_lists(prediction)) {
            let mvs = self.syntax.inter_mvs(leaf, prediction);
            let Some(mvs) = codable(mvs.map_err(Into::into))? else {
                return Ok(None);
            };
            let lists = [(refs.0, mvs[0]), (refs.1.unwrap_or(0), mvs[1])];
            let lists = &lists[..=usize::from(refs.1.is_some())];
            let satd = motion.prediction_satd(self.syntax, lists, filter, leaf_rect(leaf)?)?;
            return Ok(Some(satd));
        }
        let blocks = self.syntax.luma_prediction(leaf, prediction);
        let Some(blocks) = codable(blocks.map_err(Into::into))? else {
            return Ok(None);
        };
        let mut satd = 0;
        for (tx, samples) in &blocks {
            satd += self.coder.source.satd(tx, samples)?;
        }
        Ok(Some(satd))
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
