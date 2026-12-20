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
    pub(crate) psy_rd: u8,
    pub(crate) planes: Range<usize>,
    pub(crate) distortion: u64,
    /// Whether the coded cost of a block is the lower one.
    pub(crate) coded: bool,
}

impl ResidualCoder for EstimateResidualCoder<'_, '_> {
    fn code(
        &mut self,
        _syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        let size = tx_log2(tx.tx_size)?;
        if self.planes.contains(&tx.plane) {
            let mut skipped = self.coder.source.sse(tx, prediction)?;
            let satd = self.coder.source.satd(tx, prediction)?;
            let lambda = if tx.plane == 0 {
                self.lambda
            } else {
                self.chroma_lambda
            };
            let tx_overhead = (3 * lambda.sse_per_bit_q16()) >> 16;
            let coded = lambda
                .residual_estimate(satd, size)
                .saturating_add(tx_overhead);
            if self.psy_rd > 0 && tx.plane == 0 {
                skipped += self.coder.source.ac_loss(tx, prediction, self.psy_rd)?;
            }
            self.coded |= coded < skipped;
            self.distortion += coded.min(skipped);
        }
        Ok(TransformDecision {
            tx_type: tx.tx_type,
            ist: tx.ist,
            cctx: 0,
            levels: vec![0; 1 << (size.0.min(5) + size.1.min(5))],
        })
    }

    fn reconstructed(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
    ) -> core::result::Result<(), TileWriterError> {
        let (source, stride) = self.coder.source.at(tx);
        Ok(syntax.replace_samples(tx, source, stride)?)
    }

    fn palette_map(
        &mut self,
        leaf: &LeafBlock,
        palette: &Palette,
    ) -> core::result::Result<&[u8], TileWriterError> {
        self.coder.palette_map(leaf, palette)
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
        && !preset.palette
        && !preset.fsc
        && !preset.idtx_intra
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
        let (sx, sy) = self.coder.source.subsampling();
        let mut coder = EstimateResidualCoder {
            coder: &mut *self.coder,
            lambda: self.lambda,
            chroma_lambda: self
                .lambda
                .for_chroma(self.preset.chroma_lambda_pct, sx, sy),
            psy_rd: self.preset.psy_rd,
            planes: planes.clone(),
            distortion: 0,
            coded: false,
        };
        let blocks = walk.write_leaf(leaf, choice, &mut coder, planes.clone())?;
        if choice.inter.is_some() || choice.intrabc.is_some() {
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
