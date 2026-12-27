// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fast transform-type and secondary-transform model ranking helpers.

use super::first_pass::{LEVEL_COST, coefficient_cost};
use super::*;
use crate::encoder_syntax::{ParityHiding, tx_log2};
use crate::intra_frame::PrimaryBlock;
use crate::tx_choice;

/// The price of a luma type other than `DCT_DCT` in 1/256 bit. Preset 10 gives
/// the same rate within 0.1% for each value from 0 to 2048 (two clips).
const TYPE_COST: f32 = 1024.0;
/// The price of a `DCT_DCT` that is taken without a look at the other types: a
/// transform keeps the energy, so another type can only save levels, and a block
/// of ten levels has few to save. At one level the choice is exact.
const DCT_COST: f32 = TYPE_COST + 10.0 * LEVEL_COST as f32;

impl SourceResidualCoder<'_> {
    /// The luma type of `types` whose coefficients of the started
    /// block `tx` cost least by [`coefficient_cost`]. The block keeps them.
    pub(crate) fn cheapest_type(
        &mut self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        types: &[TxType],
    ) -> core::result::Result<TxType, TileWriterError> {
        let mut buffers = self.block.take().unwrap_or_default();
        let mut spare = core::mem::take(&mut self.scratch[1]);
        let found = self.cheapest(syntax, tx, types, (&mut buffers.0, &mut spare));
        self.scratch[1] = spare;
        self.block = Some(buffers);
        found
    }

    fn cheapest(
        &self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        types: &[TxType],
        (block, coeffs): (&mut PrimaryBlock, &mut Vec<i32>),
    ) -> core::result::Result<TxType, TileWriterError> {
        let first = types.first().copied().unwrap_or(TxType::DctDct);
        let mut best = (f32::INFINITY, first);
        if block.empty {
            return Ok(first);
        }
        let size = tx_log2(tx.tx_size)?;
        let backend = syntax.samples.backend();
        for &tx_type in types {
            #[cfg(test)]
            tx_choice::record_tx_evals(1);
            let tx = TransformBlock { tx_type, ..*tx };
            let mut made = None;
            let (_, forward) =
                self.forward_residual(&tx, syntax, false, &block.residual, coeffs, &mut made)?;
            let len = forward.coeff_width() * forward.coeff_height();
            let mut cost = coefficient_cost(backend, &coeffs[..len], self.lambda, size)[0];
            if tx_type != TxType::DctDct {
                cost += TYPE_COST;
            }
            if cost < best.0 {
                best = (cost, tx_type);
                core::mem::swap(&mut block.coeffs, coeffs);
                (block.kind, block.transform) = (Some((tx_type, false)), made);
            }
            if tx_type == TxType::DctDct && cost <= DCT_COST {
                break;
            }
        }
        Ok(best.1)
    }

    /// The offered luma `types` of `tx`: the `keep` with the lowest
    /// [`Self::model_cost`] in symbol order, then the others in symbol order.
    pub(crate) fn model_order(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        types: &[TxType],
        keep: usize,
    ) -> core::result::Result<splot_core::tile::InlineVec<TxType, 16>, TileWriterError> {
        #[cfg(test)]
        tx_choice::record_tx_evals(types.len());
        let mut ranked = self.model_ranking(syntax, tx, types)?;
        let (best, rest) = ranked.split_at_mut(keep);
        best.sort_unstable_by_key(|&(_, index)| index);
        rest.sort_unstable_by_key(|&(_, index)| index);
        let mut ordered = splot_core::tile::InlineVec::empty(TxType::DctDct);
        for &(_, index) in &ranked {
            ordered
                .push(types[index])
                .ok_or(TileWriterError::Shape("more luma transform types than 16"))?;
        }
        Ok(ordered)
    }

    /// `(model cost, index)` of each of `types` for the started block `tx`,
    /// lowest cost first (ties in symbol order). `DCT_DCT`, the most frequent
    /// winner, comes last, because the coding that follows can use its transform.
    pub(crate) fn model_ranking(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        types: &[TxType],
    ) -> core::result::Result<splot_core::tile::InlineVec<(u128, usize), 16>, TileWriterError> {
        let mut ranked = splot_core::tile::InlineVec::empty((0u128, 0usize));
        if types.is_empty() {
            return Ok(ranked);
        }
        let mut buffers = self.block.take().unwrap_or_default();
        syntax.set_scalar_trial(true);
        let found = types
            .iter()
            .enumerate()
            .rev()
            .try_for_each(|(index, &tx_type)| {
                let tx = TransformBlock { tx_type, ..*tx };
                let cost = self.model_cost(syntax, &tx, &mut buffers)?;
                ranked
                    .push((cost.unwrap_or(u128::MAX), index))
                    .ok_or(TileWriterError::Shape("more luma transform types than 16"))
            });
        syntax.set_scalar_trial(self.candidate || self.trial || self.scalar);
        self.block = Some(buffers);
        found?;
        ranked.sort_unstable();
        Ok(ranked)
    }

    /// Model cost in RDOQ units for one transform of the started block.
    fn model_cost(
        &self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        (block, [levels, dequant]): &mut (PrimaryBlock, [Vec<i32>; 2]),
    ) -> core::result::Result<Option<u128>, TileWriterError> {
        let (params, forward, coeffs) = self.primary(syntax, tx, block)?;
        let len = coeffs.len();
        let mut user_4x4 = [0u8; 16];
        let block = self.rdoq_block(tx, params, forward, &mut user_4x4)?;
        let lambda_q8 = self.coeff_lambda_q8(tx)?;
        let quantizer = block.quantizer(DEADZONE_ROUNDING_Q8).map_err(kernel)?;
        levels.resize(len, 0);
        if dequant.len() < len {
            dequant.resize(len, 0);
        }
        let dequant_slice = &mut dequant[..len];
        let (nonzero, error) = kernels()
            .quantize_error(
                syntax.samples.backend(),
                &quantizer,
                coeffs,
                levels,
                dequant_slice,
            )
            .map_err(kernel)?;
        let parity = syntax
            .parity_hiding(tx)
            .filter(|_| nonzero >= ParityHiding::MIN_AC as usize);
        let moved = hide::<CdfCoeffRates>(
            parity,
            (&block, coeffs, lambda_q8),
            None,
            (levels, dequant_slice),
        )?;
        let eob = match nonzero {
            0 => 0,
            1 if levels[0] != 0 => 1,
            _ => eob(syntax.samples.backend(), tx, levels)?,
        };
        if eob > 0
            && syntax
                .inferred_luma_tx_type(tx, eob)?
                .is_some_and(|t| t != tx.tx_type)
        {
            return Ok(None);
        }
        let mut sink = RateSink::frozen();
        let rate = block_rate(syntax, &mut sink, tx, levels, false, Some(eob))?;
        if rate == Bits::IMPOSSIBLE {
            return Ok(None);
        }
        let error = u128::try_from((i128::from(error) << 16) + moved).unwrap_or(0);
        Ok(Some(error + u128::from(lambda_q8) * u128::from(rate.0)))
    }

    /// The secondary transform of the first `sets` sets whose outputs keep the
    /// most energy of the primary coefficients of the started block `tx`.
    pub(crate) fn ist_choice(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        sets: u8,
    ) -> core::result::Result<Ist, TileWriterError> {
        let sets = sets.min(syntax.ist_sets(tx)?);
        let mut buffers = self.block.take().unwrap_or_default();
        let found = self.best_ist(syntax, tx, sets, &mut buffers.0);
        self.block = Some(buffers);
        found
    }

    fn best_ist(
        &self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        sets: u8,
        block: &mut PrimaryBlock,
    ) -> core::result::Result<Ist, TileWriterError> {
        let (_, _, coeffs) = self.primary(syntax, tx, block)?;
        let backend = syntax.samples.backend();
        let mut best = (0, Ist::OFF);
        for set in 0..sets {
            for sec_tx_type in 1..=3 {
                let ist = Ist { sec_tx_type, set };
                let Some(params) = syntax.secondary_transform(&TransformBlock { ist, ..*tx })?
                else {
                    continue;
                };
                let layout = secondary_transform_layout(&params)?;
                let energy =
                    crate::kernels::ist::energy(backend, &layout, coeffs).map_err(kernel)?;
                if energy > best.0 {
                    best = (energy, ist);
                }
            }
        }
        Ok(best.1)
    }

    /// `D + lambda * R` of luma block `tx` coded as `levels`, from its exact
    /// reconstruction and the frozen CDF rows; `None` when the decoder would
    /// infer another type for the levels, or when the cost is not below `limit`.
    pub(crate) fn luma_cost(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        (levels, eob): (&[i32], Option<usize>),
        limit: u128,
    ) -> core::result::Result<Option<u128>, TileWriterError> {
        let eob = known_eob(syntax.samples.backend(), tx, levels, eob)?;
        if !tx_choice::codes_type(syntax, tx, eob)? {
            return Ok(None);
        }
        let lambda = self.lambda;
        let below = |distortion, rate| {
            Some(RdCost { distortion, rate }.cost(lambda)).filter(|&cost| cost < limit)
        };
        let known = match self.rdoq_rate {
            Some(untyped) => Some(typed_rate(syntax, tx, eob, untyped)?),
            None => None,
        };
        let least = known.unwrap_or(Bits(0));
        if below(0, least).is_none() {
            return Ok(None);
        }
        let distortion = self.coded_sse(syntax, tx, levels, eob)?;
        if below(distortion, least).is_none() {
            return Ok(None);
        }
        let mut sink = RateSink::frozen();
        let mut walked = || block_rate(syntax, &mut sink, tx, levels, false, Some(eob));
        let rate = match known {
            Some(rate) => {
                debug_assert_eq!(walked()?, rate);
                rate
            }
            None => walked()?,
        };
        Ok(below(distortion, rate))
    }

    /// The squared error of `tx` coded as `levels` with `eob`.
    pub(crate) fn coded_sse(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        levels: &[i32],
        eob: usize,
    ) -> core::result::Result<u64, TileWriterError> {
        if eob == 0 {
            return Ok(syntax.samples.block_sse(tx)?);
        }
        let quant = (self.qindex, self.bit_depth);
        let [residual, _, dequant] = &mut self.scratch;
        tx_choice::decode_residual(syntax, tx, (levels, Some(eob)), quant, [residual, dequant])?;
        Ok(syntax.samples.residual_sse(tx, residual)?)
    }
}
