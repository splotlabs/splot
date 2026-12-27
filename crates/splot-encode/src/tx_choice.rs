// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Luma transform choices of the key-frame coder: the frame-header transform
//! mode a preset codes, and the decoded residual a transform-type trial measures.
//! The RD search prices each choice with the writer's own syntax.

use crate::encoder_syntax::{
    IntraTileSyntax, Ist, TransformBlock, TxType, recon_params_for_segment, tx_log2,
};
use crate::headers::KeyFrameTxParams;
use crate::intra_frame::SourceResidualCoder;
use splot_core::headers::frame::TxMode;
use splot_recon::{BitDepth, PlaneId, transform_block_residual_with};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use crate::preset::{PresetContext, PresetParams};
use crate::tile_writer::{
    ResidualCoder, Result, TileWriterError, TransformDecision,
    coeffs::{adjusted_log2, eob},
};

/// The frame-header transform choices of `preset` in `context`: `TX_MODE_SELECT` when it
/// searches transform partitions, and every intra type (`reduced_tx_set = 0`)
/// when it searches types, otherwise every luma block infers `DCT_DCT`, unless
/// the preset sets `reduced_tx_set`. Key
/// frames code `allow_intrabc` with the preset's IntraBC search.
pub(crate) fn key_frame_tx_params(
    preset: &PresetParams,
    context: PresetContext,
) -> KeyFrameTxParams {
    KeyFrameTxParams {
        tx_mode: if preset.tx_partition_search.at(context) {
            TxMode::Select
        } else {
            TxMode::Largest
        },
        reduced_tx_set: match preset.reduced_tx_set {
            set @ 0..=3 => set,
            _ if preset.tx_type_depth.at(context) == 0 => 2,
            _ => 0,
        },
        allow_intrabc: preset.intrabc,
        allow_local_intrabc: preset.intrabc_local,
        ..KeyFrameTxParams::default()
    }
}

/// The § 5.18.6.2 level `qm_y = qm_u = qm_v` of a frame at `qindex`:
/// `min + qindex * (max - min + 1) / (MaxQ + 1)` over the built-in band of
/// [`PresetParams::quant_matrices`] (`1..=3`), [`crate::user_qm::USER_QM_LEVEL`]
/// for `4` (user-defined matrices), or `None` (`using_qmatrix = 0`) for `0`.
pub(crate) fn qm_level(preset: &PresetParams, qindex: u32, bit_depth: BitDepth) -> Option<u8> {
    if preset.quant_matrices == 4 {
        return Some(crate::user_qm::USER_QM_LEVEL);
    }
    let (min, max) = match preset.quant_matrices {
        1 => (10, 14),
        2 => (5, 9),
        3 => (0, 14),
        _ => return None,
    };
    let range = u32::from(crate::rate_control::max_qindex(bit_depth)) + 1;
    Some(min + (qindex.min(range - 1) * u32::from(max - min + 1) / range) as u8)
}

/// The number of offered luma types `preset` tries in `context`: `2 * tx_type_depth + 1`.
pub(crate) const fn tx_type_candidates(preset: &PresetParams, context: PresetContext) -> usize {
    2 * preset.tx_type_depth.at(context) as usize + 1
}

/// Luma transform-type search plan for one transform block.
pub(crate) struct LumaTypePlan<'a> {
    /// Offered luma transform types capped to the preset's depth.
    pub(crate) offered: &'a [TxType],
    /// Number of offered types to evaluate with exact RD cost.
    pub(crate) keep: usize,
    /// Number of secondary transforms to code for each type of this block.
    pub(crate) ist_trials: u8,
    /// Minimum `eob` probe passed to [`IntraTileSyntax::ist_coded`].
    pub(crate) ist_probe: usize,
    /// Whether the type search uses scalar quantization before re-coding the winner.
    pub(crate) scalar_types: bool,
    /// Residual-guided early-exit level (`PresetParams::tx_eob_skip`).
    pub(crate) eob_skip: u8,
}

/// Builds the luma transform-type search plan for `preset` in `context` and `tx_types`.
pub(crate) fn plan_luma_types<'a>(
    (preset, context): (&PresetParams, PresetContext),
    tx_types: &'a [TxType],
    inter: bool,
    trial: bool,
) -> LumaTypePlan<'a> {
    let count = tx_type_candidates(preset, context).min(tx_types.len());
    let offered = &tx_types[..count];
    let deadzone_trial = trial && preset.full_trials.at(context) == 0;
    let keep = match preset.tx_type_model_keep.at(context) {
        0 => count,
        keep => usize::from(keep).min(count),
    };
    let keep = if deadzone_trial && preset.tcq_type_trellis && keep > 2 {
        2
    } else {
        keep
    };
    let (ist_probe, ist_trials) = match (inter, trial) {
        (true, true) => (4, 0),
        (true, false) => (4, preset.inter_ist_trials),
        (false, true) => (2, preset.intra_ist_trials.min(preset.intra_ist_mode_trials)),
        (false, false) => (2, preset.intra_ist_trials),
    };
    LumaTypePlan {
        offered,
        keep,
        ist_trials,
        ist_probe,
        scalar_types: (keep > 1 || ist_trials > 0)
            && (!preset.tcq_type_trellis || (deadzone_trial && count > 2)),
        eob_skip: preset.tx_eob_skip,
    }
}

impl LumaTypePlan<'_> {
    /// `tx` with the first offered type where the block codes that type
    /// without a type or IST search.
    pub(crate) fn direct(&self, candidate: bool, tx: &TransformBlock) -> Option<TransformBlock> {
        (candidate || (self.offered.len() == 1 && self.ist_trials == 0)).then(|| TransformBlock {
            tx_type: self.offered[0],
            ..*tx
        })
    }

    /// Whether `DCT_DCT` should be probed first for residual-guided early exit.
    pub(crate) fn can_eob_skip(&self) -> bool {
        self.eob_skip > 0 && self.offered.len() > 1 && self.offered.contains(&TxType::DctDct)
    }
}

/// Whether a `DCT_DCT` decision with quantized `eob` triggers early exit at
/// `level`: `0` never, `1` when `eob == 0`, `2` when `eob <= 1`.
pub(crate) const fn tx_eob_skip_accepts(level: u8, eob: usize) -> bool {
    eob < level as usize
}

/// The transform type and the secondary transform of a luma block.
type LumaType = (TxType, Ist);

/// The types that the search of a superblock chose for its luma blocks, by
/// [`SourceResidualCoder::type_key`].
#[derive(Default)]
pub(crate) struct TypeMemo {
    types: Arc<HashMap<u64, LumaType>>,
    /// What a trial on another thread did, in a memo of [`Self::for_trials`].
    trial: Option<TrialTypes>,
}

/// What a trial read from the memo it started with, and what it adds to it.
#[derive(Default)]
pub(crate) struct TrialTypes {
    seen: Vec<(u64, Option<LumaType>)>,
    added: Vec<(u64, LumaType)>,
}

impl TypeMemo {
    /// This memo for a coder on another thread, which keeps its additions apart.
    pub(crate) fn for_trials(&self) -> Self {
        Self {
            types: Arc::clone(&self.types),
            trial: Some(TrialTypes::default()),
        }
    }

    pub(crate) fn take_trial(&mut self) -> TrialTypes {
        self.trial.as_mut().map(core::mem::take).unwrap_or_default()
    }

    /// Adds the types of `trial`; `false`, without them, when the memo no longer
    /// has what the trial read.
    pub(crate) fn merge(&mut self, trial: TrialTypes) -> Result<bool> {
        let mut seen = trial.seen.iter();
        let same = seen.all(|(key, known)| self.types.get(key) == known.as_ref());
        if same && !trial.added.is_empty() {
            self.own()?.extend(trial.added);
        }
        Ok(same)
    }

    pub(crate) fn clear(&mut self) -> Result<()> {
        self.own()?.clear();
        Ok(())
    }

    /// The types, which no trial reads any more.
    fn own(&mut self) -> Result<&mut HashMap<u64, LumaType>> {
        Arc::get_mut(&mut self.types).ok_or(TileWriterError::Shape("type memo in use by a trial"))
    }

    pub(crate) fn get(&mut self, key: u64) -> Option<LumaType> {
        let known = self.types.get(&key).copied();
        let Some(TrialTypes { seen, added }) = &mut self.trial else {
            return known;
        };
        let own = added.iter().rev().find(|(other, _)| *other == key);
        own.map(|&(_, chosen)| chosen).or_else(|| {
            seen.push((key, known));
            known
        })
    }

    pub(crate) fn insert(&mut self, key: u64, chosen: LumaType) -> Result<()> {
        if let Some(trial) = &mut self.trial {
            trial.added.push((key, chosen));
        } else {
            self.own()?.insert(key, chosen);
        }
        Ok(())
    }
}

impl SourceResidualCoder<'_> {
    /// The hash of what the type search of `tx` with `plan` reads, except the
    /// rates and the coefficient contexts; `None` in a coder without a memo.
    /// A mode trial and a final coding keep their own types.
    pub(crate) fn type_key(
        &self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        plan: &LumaTypePlan<'_>,
    ) -> Result<Option<u64>> {
        if self.types.is_none() {
            return Ok(None);
        }
        let mut key = DefaultHasher::new();
        (tx.x, tx.y, tx.tx_size).hash(&mut key);
        (self.qindex, self.lambda.sse_per_bit_q16()).hash(&mut key);
        (syntax.leaf_is_inter(), self.trial).hash(&mut key);
        (plan.keep, plan.ist_trials).hash(&mut key);
        if plan.ist_trials > 0 && !syntax.leaf_is_inter() {
            syntax.planned_luma_context()?.hash(&mut key);
        }
        plan.offered.iter().for_each(|&t| key.write_u8(t as u8));
        syntax.samples.hash_block(tx, &mut key)?;
        Ok(Some(key.finish()))
    }

    /// `tx` coded with the type of `key` in the memo; `None` without one or
    /// where the block does not code that type.
    pub(crate) fn code_known_type(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        (key, plan): (Option<u64>, &LumaTypePlan<'_>),
    ) -> Result<Option<TransformDecision>> {
        let known = key.and_then(|key| self.types.as_mut()?.get(key));
        let Some((tx_type, ist)) = known else {
            return Ok(None);
        };
        let tx = TransformBlock {
            tx_type,
            ist,
            ..*tx
        };
        if ist != Ist::OFF && !syntax.ist_coded(&tx, plan.ist_probe)? {
            return Ok(None);
        }
        let decision = self.code(syntax, &tx)?;
        let coded = codes_type(
            syntax,
            &tx,
            eob(syntax.samples.backend(), &tx, &decision.levels)?,
        )?;
        #[cfg(test)]
        TYPE_MEMO_HITS.set(TYPE_MEMO_HITS.get() + usize::from(coded));
        Ok(coded.then_some(decision))
    }

    /// Keeps the type of `tx` for `key`.
    pub(crate) fn remember_type(&mut self, key: Option<u64>, tx: &TransformBlock) -> Result<()> {
        match (&mut self.types, key) {
            (Some(types), Some(key)) => types.insert(key, (tx.tx_type, tx.ist)),
            _ => Ok(()),
        }
    }
}

/// Whether the decoder reads the type and the secondary transform of luma
/// block `tx` with `eob`, or infers the same type.
pub(crate) fn codes_type(
    syntax: &mut IntraTileSyntax,
    tx: &TransformBlock,
    eob: usize,
) -> Result<bool> {
    let inferred = syntax.inferred_luma_tx_type(tx, eob)?;
    Ok((eob == 0 || inferred.is_none_or(|t| t == tx.tx_type))
        && (tx.ist == Ist::OFF || syntax.ist_coded(tx, eob)?))
}

/// The first `most_probable_stx_set` values, which a search ranks. A ranking of
/// all seven saves no more bits.
pub(crate) const RANKED_IST_SETS: u8 = 4;
/// The secondary transforms of those sets, three `sec_tx_type` kernels in each.
pub(crate) const IST_KERNELS: usize = 3 * RANKED_IST_SETS as usize;

#[cfg(test)]
thread_local! {
    /// Luma transform blocks accepted early by `tx_eob_skip` (tests only).
    pub(crate) static TX_EOB_SKIPS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Luma transform-type evaluations executed by `code_luma` and `model_order` (tests only).
    pub(crate) static TX_TYPE_EVALS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Luma blocks that code the type of an earlier search of their block (tests only).
    pub(crate) static TYPE_MEMO_HITS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn record_eob_skip() {
    TX_EOB_SKIPS.set(TX_EOB_SKIPS.get() + 1);
}

#[cfg(test)]
pub(crate) fn record_tx_evals(count: usize) {
    TX_TYPE_EVALS.set(TX_TYPE_EVALS.get() + count);
}

/// Writes the row-major residual of block `tx` (with its `tx_type` and `ist`)
/// coded as `levels` at the front of `residual`, with the decoder's
/// dequantization and inverse transforms.
pub(crate) fn decode_residual(
    syntax: &mut IntraTileSyntax,
    tx: &TransformBlock,
    (levels, known_eob): (&[i32], Option<usize>),
    (qindex, bit_depth): (u32, BitDepth),
    [residual, dequant]: [&mut Vec<i32>; 2],
) -> Result<()> {
    let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
    let (adj_w, adj_h) = adjusted_log2(tx.tx_size)?;
    let tcq = syntax.uses_tcq(tx);
    let (params, transform) = recon_params_for_segment(
        qindex,
        [PlaneId::Y, PlaneId::U, PlaneId::V][tx.plane.min(2)],
        (log2_w, log2_h),
        (tx.tx_type, tcq, syntax.uses_ddt()),
        (
            bit_depth,
            syntax.quant_matrices(),
            syntax.quantizer_deltas(),
        ),
        syntax.user_quant_matrices(),
        syntax.leaf_segment_id(),
    )?;
    let sizes = [1 << (log2_w + log2_h), 32 * 32 + (1 << (adj_w + adj_h))];
    let [residual, dequant] = [(residual, sizes[0]), (dequant, sizes[1])].map(|(buffer, len)| {
        if buffer.len() < len {
            buffer.resize(len, 0);
        }
        &mut buffer[..len]
    });
    let (transform_scratch, dequant) = dequant
        .split_first_chunk_mut()
        .ok_or(TileWriterError::Shape("a short transform buffer"))?;
    let backend = syntax.samples.backend();
    let secondary = syntax.secondary_transform(tx)?;
    let mut run = |quant: &[i32]| {
        transform_block_residual_with(
            backend,
            quant,
            &params,
            &transform,
            secondary.as_ref(),
            (dequant, transform_scratch),
            residual,
        )
        .map_err(TileWriterError::from)
    };
    if !tcq || levels.is_empty() {
        return run(levels);
    }
    let mut quant_buf = core::mem::take(&mut syntax.residual.quant);
    let res = syntax
        .decoder_quant_into(tx, levels, known_eob, &mut quant_buf)
        .map_err(TileWriterError::from)
        .and_then(run);
    syntax.residual.quant = quant_buf;
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preset::PRESETS;

    #[test]
    fn a_trial_merges_only_while_the_memo_has_what_it_read() {
        let (dct, idtx) = ((TxType::DctDct, Ist::OFF), (TxType::Idtx, Ist::OFF));
        let mut memo = TypeMemo::default();
        memo.insert(1, dct).unwrap();
        let [mut first, mut second, mut third] = [(); 3].map(|()| memo.for_trials());
        assert_eq!((first.get(1), first.get(2)), (Some(dct), None));
        first.insert(2, idtx).unwrap();
        assert_eq!(first.get(2), Some(idtx));
        assert_eq!(second.get(2), None);
        assert_eq!(third.get(1), Some(dct));
        third.insert(3, dct).unwrap();
        assert!(memo.insert(4, dct).is_err(), "trials still read the memo");
        let [first, second, third] = [first, second, third].map(|mut trial| trial.take_trial());
        assert!(memo.merge(first).unwrap());
        assert!(!memo.merge(second).unwrap(), "a miss that is now a hit");
        assert!(memo.merge(third).unwrap());
        assert_eq!(
            [1, 2, 3].map(|key| memo.get(key)),
            [dct, idtx, dct].map(Some)
        );
    }

    #[test]
    fn tx_eob_skip_thresholds_and_plan_guard() {
        assert!(!tx_eob_skip_accepts(0, 0));
        assert!(!tx_eob_skip_accepts(0, 1));
        assert!(tx_eob_skip_accepts(1, 0));
        assert!(!tx_eob_skip_accepts(1, 1));
        assert!(!tx_eob_skip_accepts(1, 2));
        assert!(tx_eob_skip_accepts(2, 0));
        assert!(tx_eob_skip_accepts(2, 1));
        assert!(!tx_eob_skip_accepts(2, 2));

        let (mut params, context) = (PRESETS[6], PresetContext::default());
        let offered = [TxType::AdstAdst, TxType::DctDct, TxType::FlipadstDct];
        assert!(!plan_luma_types((&params, context), &offered, false, false).can_eob_skip());

        params.tx_eob_skip = 1;
        assert!(plan_luma_types((&params, context), &offered, false, false).can_eob_skip());
        assert!(
            !plan_luma_types((&params, context), &[TxType::DctDct], false, false).can_eob_skip()
        );
        assert!(
            !plan_luma_types(
                (&params, context),
                &[TxType::AdstAdst, TxType::Idtx],
                false,
                false
            )
            .can_eob_skip()
        );
    }
}
