// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fast transform-type and secondary-transform model ranking helpers.

use splot_core::tile::InlineVec;

use super::first_pass::{LEVEL_COST, coefficient_cost, coefficient_unit};
use super::*;
use crate::encoder_syntax::{ParityHiding, tx_log2};
use crate::intra_frame::PrimaryBlock;
use crate::kernels::Quantizer;
use crate::kernels::ist::{self, Corner};
use crate::tx_choice::{self, IST_KERNELS, RANKED_IST_SETS};

/// The price of a luma type other than `DCT_DCT` in 1/256 bit. Preset 10 gives
/// the same rate within 0.1% for each value from 0 to 2048 (two clips).
const TYPE_COST: f32 = 1024.0;
/// The price of a `DCT_DCT` that is taken without a look at the other types: a
/// transform keeps the energy, so another type can only save levels, and a block
/// of ten levels has few to save. At one level the choice is exact.
const DCT_COST: f32 = TYPE_COST + 10.0 * LEVEL_COST as f32;

/// The price of a step to the next `most_probable_stx_set` value in 1/256 bit.
const SET_COST: f32 = 256.0;

/// Secondary transforms with their energy above [`LEVEL_COST`].
type IstCandidates = InlineVec<(u64, Ist), IST_KERNELS>;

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
            let (_, forward) = self.forward_residual(
                &tx,
                syntax,
                false,
                Some(&block.residual),
                coeffs,
                &mut made,
            )?;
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
        crate::sort_small_by_key(best, |&(_, index)| index);
        crate::sort_small_by_key(rest, |&(_, index)| index);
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
        crate::sort_small(&mut ranked);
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

    /// The `trials` secondary transforms of the started block `tx` whose outputs
    /// have the most energy above [`LEVEL_COST`] after [`SET_COST`], with that
    /// energy, best first. An output below the cost of a level codes none, so it
    /// does not speak for a kernel. Nothing is ranked if each kernel gets a trial.
    pub(crate) fn ist_candidates(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        trials: usize,
    ) -> core::result::Result<IstCandidates, TileWriterError> {
        let sets = syntax.ist_sets(tx)?.min(RANKED_IST_SETS);
        let mut buffers = self.block.take().unwrap_or_default();
        let ranked = self.ranked_ist(syntax, tx, (sets, trials), &mut buffers.0);
        self.block = Some(buffers);
        let mut ranked = ranked?;
        ranked.truncate(trials);
        Ok(ranked)
    }

    fn ranked_ist(
        &self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        (sets, trials): (u8, usize),
        block: &mut PrimaryBlock,
    ) -> core::result::Result<IstCandidates, TileWriterError> {
        let (_, _, coeffs) = self.primary(syntax, tx, block)?;
        let backend = syntax.samples.backend();
        let unit = coefficient_unit(self.lambda, tx_log2(tx.tx_size)?);
        let [floor, set_cost] = [LEVEL_COST as f32, SET_COST].map(|cost| (cost / unit) as u64);
        let mut ranked = InlineVec::empty((0, Ist::OFF));
        let mut corner = None;
        let ranks = trials < 3 * usize::from(sets);
        for set in 0..sets {
            for sec_tx_type in 1..=3 {
                let ist = Ist { sec_tx_type, set };
                let Some(params) = syntax.secondary_transform(&TransformBlock { ist, ..*tx })?
                else {
                    continue;
                };
                let excess = if ranks {
                    let layout = secondary_transform_layout(&params)?;
                    let corner = match &corner {
                        Some(corner) => corner,
                        None => {
                            corner.insert(Corner::new(backend, &layout, coeffs).map_err(kernel)?)
                        }
                    };
                    ist::excess(backend, &layout, corner, floor)
                        .saturating_sub(u64::from(set) * set_cost)
                } else {
                    1
                };
                if excess > 0 {
                    ranked
                        .push((excess, ist))
                        .ok_or(TileWriterError::Unsupported(
                            "more IST kernels than IST_KERNELS",
                        ))?;
                }
            }
        }
        crate::sort_small_by_key(&mut ranked, |&(excess, _)| core::cmp::Reverse(excess));
        Ok(ranked)
    }

    /// `D + lambda * R` of luma block `tx` coded as `levels`, from its exact
    /// reconstruction and the frozen CDF rows; `None` when the decoder would
    /// infer another type for the levels, or when the cost is not below `limit`.
    /// The `energy` of a residual that is all visible gives the error of the
    /// levels before the inverse transform. Kernels in integers miss up to
    /// 1/128 of the energy, rounding to samples hides up to a quarter for each,
    /// and an eighth of the error covers most samples that clip.
    pub(crate) fn luma_cost(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        (levels, eob): (&[i32], Option<usize>),
        (limit, energy): (u128, Option<u64>),
    ) -> core::result::Result<Option<u128>, TileWriterError> {
        let eob = known_eob(syntax.samples.backend(), tx, levels, eob)?;
        if !tx_choice::codes_type(syntax, tx, eob)? {
            return Ok(None);
        }
        let lambda = self.lambda;
        let below = |distortion, rate| {
            Some(RdCost { distortion, rate }.cost(lambda)).filter(|&cost| cost < limit)
        };
        let known = match self.coded {
            Some((untyped, _)) => Some(typed_rate(syntax, tx, (levels, eob), untyped)?),
            None => None,
        };
        let least = known.unwrap_or(Bits(0));
        let bound = match (self.coded, energy) {
            (Some((_, error)), Some(energy)) => {
                let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
                let dq = i64::from(Quantizer::dq_denom_without_tcq(log2_w, log2_h));
                let error = energy.saturating_add_signed(error * dq * dq / 64);
                let rounding = energy / 128 + (1 << (log2_w + log2_h)) / 4;
                (error / 8 * 7).saturating_sub(rounding)
            }
            _ => 0,
        };
        if below(bound, least).is_none() {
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
