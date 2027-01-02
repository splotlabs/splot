// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Luma transform choices of the key-frame coder: the frame-header transform
//! mode a preset codes, and the decoded residual a transform-type trial measures.
//! The RD search prices each choice with the writer's own syntax.

use crate::encoder_syntax::{
    IntraTileSyntax, Ist, TransformBlock, TxType, recon_params_for_segment, tx_log2,
};
use crate::fast_hash::{FastHasher, FastMap};
use crate::headers::KeyFrameTxParams;
#[cfg(test)]
use crate::intra_frame::{IST_LATER_KERNELS, MODEL_RANKS};
use crate::intra_frame::{SourceResidualCoder, kernel};
use crate::kernels::kernels;
use core::ops::Range;
use splot_core::headers::frame::TxMode;
use splot_recon::{BitDepth, PlaneId, secondary_transform_layout, transform_block_residual_with};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::kernels::rdoq::Coded;
use crate::placed::Placed;
use crate::preset::{PresetContext, PresetParams};
use crate::tile_writer::{
    ResidualCoder, Result, TileWriterError, TransformDecision,
    coeffs::{adjusted_log2, eob, known_eob},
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

/// The § 5.18.6.2 level `qm_y` of a frame at `qindex`:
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

/// Inclusive QM level band `(min, max)` associated with `quant_matrices`.
pub(crate) const fn qm_band(quant_matrices: u8) -> (u8, u8) {
    match quant_matrices {
        1 | 4 => (10, 14),
        2 => (5, 9),
        _ => (0, 14),
    }
}

/// Resolves the § 5.18.6.2 frame-header `(qm_y, qm_u, qm_v)` level triple for
/// `preset`, `qindex`, `kind`, `chroma`, and optional active `user_qm`.
///
/// Returns `None` for lossless frames, disabled QM, or screen-content tools
/// (`palette || integer_mv`), and keeps `qm_u = qm_v = 0` for monochrome.
pub(crate) fn frame_qm_levels(
    preset: &PresetParams,
    qindex: u32,
    bit_depth: BitDepth,
    kind: crate::preset::FrameKind,
    chroma: splot_core::headers::sequence::ChromaFormatIdc,
    user_qm: Option<&crate::user_qm::UserQmConfig>,
) -> Option<splot_core::headers::frame::QmSetLevels> {
    use crate::preset::FrameKind;
    use splot_core::headers::frame::QmSetLevels;
    use splot_core::headers::sequence::ChromaFormatIdc;

    if qindex == 0 || preset.quant_matrices == 0 || preset.palette || preset.integer_mv {
        return None;
    }
    let range = u32::from(crate::rate_control::max_qindex(bit_depth)) + 1;
    let q_clamped = qindex.min(range - 1);
    let q8 = crate::rd::qindex_8bit(qindex, bit_depth);
    let base_10_14 = 10 + (q_clamped * 5 / range) as u8;
    let min_uv = qm_band(preset.quant_matrices).0;
    let (qm_y, mut qm_uv) = if preset.is_psnr_qm() {
        match preset.quant_matrices {
            1 => {
                let qm_y = if preset.segmentation == 2 || q8 < 180 {
                    14
                } else {
                    15
                };
                (qm_y, base_10_14.clamp(11, 13))
            }
            4 => (base_10_14, base_10_14.saturating_sub(1).clamp(10, 14)),
            2 | 3 => {
                let qm_y = qm_level(preset, qindex, bit_depth)?;
                (qm_y, qm_y.saturating_sub(1).clamp(min_uv, 14))
            }
            _ => return None,
        }
    } else {
        let qm_y = match preset.quant_matrices {
            1 | 4 => {
                let base_y = if q8 >= 192 {
                    13 + u8::from(q8 >= 224)
                } else {
                    base_10_14
                };
                match kind {
                    FrameKind::Key | FrameKind::Base => base_y.max(11),
                    FrameKind::Mid | FrameKind::Leaf => base_y,
                }
            }
            2 | 3 => qm_level(preset, qindex, bit_depth)?,
            _ => return None,
        };
        let uv_offset = if chroma == ChromaFormatIdc::Yuv420 {
            2
        } else {
            1
        };
        (qm_y, qm_y.saturating_sub(uv_offset).clamp(min_uv, 14))
    };
    let mono = chroma.is_monochrome();
    if mono {
        qm_uv = 0;
    }
    if preset.quant_matrices == 4
        && let Some(user) = user_qm
    {
        let mask = user.available_mask();
        if mask == 0 {
            return None;
        }
        let pick = |lvl: u8| {
            if lvl >= 15 || (mask & (1u16 << lvl)) != 0 {
                lvl
            } else {
                (0..15u8)
                    .filter(|&bit| mask & (1u16 << bit) != 0)
                    .min_by_key(|&bit| bit.abs_diff(lvl))
                    .unwrap_or(user.level)
            }
        };
        let uv = if mono { 0 } else { pick(qm_uv) };
        return Some(QmSetLevels {
            qm_y: pick(qm_y),
            qm_u: uv,
            qm_v: uv,
        });
    }
    Some(QmSetLevels {
        qm_y,
        qm_u: qm_uv,
        qm_v: qm_uv,
    })
}

/// Whether high-quality RDO refinements are active (full-trial presets 0..=4).
#[inline]
pub(crate) fn is_hq_rdo(preset: &PresetParams) -> bool {
    preset.deblock_rd
        && !preset.chroma_fast.values().contains(&true)
        && preset.full_trials.values().iter().any(|&v| v > 0)
}

/// Perceptual RDOQ/TCQ frequency-weighting percentage (`0..=100`) for `tx`.
#[cold]
#[inline(never)]
pub(crate) fn perceptual_rdo_alpha(
    preset: &PresetParams,
    tx: &TransformBlock,
    qindex: u32,
    bit_depth: BitDepth,
    is_screen: bool,
) -> u8 {
    if preset.quant_matrices != 0 {
        return preset.active_qm_rdo_alpha();
    }
    if tx.plane != 0
        || !is_hq_rdo(preset)
        || preset.is_psnr_qm()
        || preset.palette
        || preset.integer_mv
        || is_screen
        || tx.ist != Ist::OFF
        || qindex == 0
    {
        return 0;
    }
    let q8 = crate::rd::qindex_8bit(qindex, bit_depth);
    if q8 <= 88 {
        return 0;
    }
    if q8 <= 148 {
        ((q8 - 88) * 18 / 60) as u8
    } else {
        (18 - (q8 - 148).min(64) * 12 / 64) as u8
    }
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
/// `level`: `0` never, `1` when `eob == 0`, from `2` when `eob <= 1`.
pub(crate) const fn tx_eob_skip_accepts(level: u8, eob: usize) -> bool {
    eob < if level > 2 { 2 } else { level as usize }
}

/// The transform type and the secondary transform of a luma block.
type LumaType = (TxType, Ist);

/// The types that the search of a superblock chose for its luma blocks, by
/// [`SourceResidualCoder::type_key`].
#[derive(Default)]
pub(crate) struct TypeMemo {
    types: Arc<FastMap<u64, LumaType>>,
    /// What a trial or a shape task on another thread did.
    log: Option<TypeLog>,
    /// Whether the additions stay in the log, in a memo of [`Self::for_trials`].
    apart: bool,
    /// The types of all searches of the superblock.
    shared: Option<Shared>,
    /// What the current leaf did, between [`Self::start_leaf`] and [`Self::end_leaf`].
    leaf: Option<TypeLog>,
}

/// What a trial, a leaf or a shape task read from the memo it started with, and what it adds.
#[derive(Default)]
pub(crate) struct TypeLog {
    seen: Vec<(u64, Option<LumaType>)>,
    added: Vec<(u64, LumaType)>,
}

impl TypeLog {
    /// Whether the search codes alike when it reads `now` for `key` instead of `known`. A type that
    /// it searched can be known by now: the block then codes alike with the same type.
    fn stands(&self, key: u64, known: Option<LumaType>, now: Option<LumaType>) -> bool {
        let own = || self.added.iter().find(|(added, _)| *added == key);
        now == known || known.is_none() && now == own().map(|&(_, chosen)| chosen)
    }

    fn read(&mut self, key: u64, known: Option<LumaType>) {
        let own = |&(added, chosen): &(u64, LumaType)| added == key && known == Some(chosen);
        if !self.seen.contains(&(key, known)) && !self.added.iter().any(own) {
            self.seen.push((key, known));
        }
    }
}

/// The types that the searches of one superblock add, each with the place that did.
#[derive(Default)]
pub(crate) struct SharedTypes {
    types: RwLock<Placed<u64, LumaType>>,
    /// The keys that got different types at two places, and their number.
    disputed: Mutex<Vec<u64>>,
    disputes: AtomicUsize,
}

impl SharedTypes {
    /// The type that the last search before `place` gave `key`.
    fn before(&self, key: u64, place: u128) -> Option<LumaType> {
        let types = self.types.read().ok()?;
        types.last_before(place, key).copied()
    }

    /// Drops the types that a search with the places `range` added.
    pub(crate) fn drop_places(&self, range: &Range<u128>) {
        if let Ok(mut types) = self.types.write() {
            types.drop_places(range);
        }
    }

    fn add(&self, place: u128, added: &[(u64, LumaType)]) {
        let Ok(mut types) = self.types.write() else {
            return;
        };
        for &(key, chosen) in added {
            if types.all(key).any(|(_, other)| *other != chosen)
                && let Ok(mut disputed) = self.disputed.lock()
            {
                disputed.push(key);
                self.disputes.store(disputed.len(), Ordering::Release);
            }
            types.insert(place, key, chosen);
        }
    }
}

/// The shared types that a memo adds to.
#[derive(Clone)]
struct Shared {
    types: Arc<SharedTypes>,
    /// The place of the current node.
    place: u128,
    /// The first place of the task, and how many disputes it knows.
    from: u128,
    known: usize,
}

impl TypeMemo {
    /// This memo for a coder on another thread, which keeps its additions apart.
    pub(crate) fn for_trials(&self) -> Self {
        Self {
            types: Arc::clone(&self.types),
            log: Some(TypeLog::default()),
            apart: true,
            shared: self.shared.clone().filter(|_| self.log.is_some()),
            leaf: None,
        }
    }

    /// The memo of a shape task, which reads the types that `types` has from before its place;
    /// `from` is its first one.
    pub(crate) fn for_task(types: Arc<SharedTypes>, from: u128) -> Self {
        let known = types.disputes.load(Ordering::Acquire);
        Self {
            log: Some(TypeLog::default()),
            shared: Some(Shared {
                types,
                place: from,
                from,
                known,
            }),
            ..Self::default()
        }
    }

    /// Gives what this memo adds from `place` on to the shape tasks too.
    pub(crate) fn share(&mut self, types: &Arc<SharedTypes>, place: u128) {
        match &mut self.shared {
            Some(shared) if Arc::ptr_eq(&shared.types, types) => shared.place = place,
            shared => {
                *shared = Some(Shared {
                    types: Arc::clone(types),
                    place,
                    from: 0,
                    known: 0,
                });
            }
        }
    }

    /// Whether a search before this task gave a block another type than the task read.
    pub(crate) fn disputed(&mut self) -> bool {
        let (Some(shared), Some(log)) = (&mut self.shared, &self.log) else {
            return false;
        };
        let disputes = shared.types.disputes.load(Ordering::Acquire);
        if disputes == shared.known {
            return false;
        }
        let keys = shared.types.disputed.lock();
        let keys = keys.map_or(Vec::new(), |keys| keys[shared.known..].to_vec());
        shared.known += keys.len();
        keys.iter().any(|&key| {
            let read = log.seen.iter().find(|(seen, _)| *seen == key);
            let now = read.and_then(|_| shared.types.before(key, shared.from));
            now.is_some() && read.is_some_and(|&(_, known)| !log.stands(key, known, now))
        })
    }

    /// Starts the log of a leaf that a task can code again.
    pub(crate) fn start_leaf(&mut self) {
        self.leaf = Some(TypeLog::default());
    }

    pub(crate) fn end_leaf(&mut self) -> Option<TypeLog> {
        self.leaf.take()
    }

    pub(crate) fn take_log(&mut self) -> TypeLog {
        self.log.as_mut().map(core::mem::take).unwrap_or_default()
    }

    /// Adds the types of `log`; `false`, without them, when the memo no longer has what its search
    /// read.
    pub(crate) fn merge(&mut self, log: &TypeLog, of_trial: bool) -> Result<bool> {
        for (key, known) in &log.seen {
            let now = self.find(*key);
            if !log.stands(*key, *known, now) {
                return Ok(false);
            }
        }
        if self.log.is_some() {
            for &(key, known) in &log.seen {
                if !self.types.contains_key(&key) {
                    self.note(key, known)?;
                }
            }
        }
        if let Some(leaf) = &mut self.leaf {
            for &(key, known) in &log.seen {
                leaf.read(key, known);
            }
        }
        for own in [&mut self.log, &mut self.leaf].into_iter().flatten() {
            own.added.extend_from_slice(&log.added);
        }
        if !log.added.is_empty() {
            if let Some(shared) = self.shared.as_ref().filter(|_| of_trial) {
                shared.types.add(shared.place, &log.added);
            }
            self.own()?.extend(log.added.iter().copied());
        }
        Ok(true)
    }

    pub(crate) fn clear(&mut self) -> Result<()> {
        self.shared = None;
        self.own()?.clear();
        Ok(())
    }

    /// The type of `key` in this memo, or in a task, of the searches before its place.
    fn find(&self, key: u64) -> Option<LumaType> {
        let shared = self.shared.as_ref().filter(|_| self.log.is_some());
        let before = || shared.and_then(|shared| shared.types.before(key, shared.place));
        self.types.get(&key).copied().or_else(before)
    }

    /// Logs that `key`, which this memo does not have, was `known` to the searches before it.
    fn note(&mut self, key: u64, known: Option<LumaType>) -> Result<()> {
        if let Some(log) = &mut self.log {
            log.seen.push((key, known));
        }
        if let Some(known) = known {
            self.own()?.insert(key, known);
        }
        Ok(())
    }

    /// The types, which no trial reads any more.
    fn own(&mut self) -> Result<&mut FastMap<u64, LumaType>> {
        Arc::get_mut(&mut self.types).ok_or(TileWriterError::Shape("type memo in use by a trial"))
    }

    pub(crate) fn get(&mut self, key: u64) -> Result<Option<LumaType>> {
        if !self.apart {
            let mut known = self.types.get(&key).copied();
            if known.is_none() && self.log.is_some() {
                known = self.find(key);
                self.note(key, known)?;
            }
            if let Some(leaf) = &mut self.leaf {
                leaf.read(key, known);
            }
            return Ok(known);
        }
        let added = self.log.iter().flat_map(|log| log.added.iter().rev());
        let own = added.copied().find(|(other, _)| *other == key);
        if let Some((_, chosen)) = own {
            return Ok(Some(chosen));
        }
        let known = self.find(key);
        if let Some(log) = &mut self.log {
            log.seen.push((key, known));
        }
        Ok(known)
    }

    pub(crate) fn insert(&mut self, key: u64, chosen: LumaType) -> Result<()> {
        for log in [&mut self.log, &mut self.leaf].into_iter().flatten() {
            log.added.push((key, chosen));
        }
        if !self.apart {
            self.own()?.insert(key, chosen);
            if let Some(shared) = &self.shared {
                shared.types.add(shared.place, &[(key, chosen)]);
            }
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
        let mut key = FastHasher::default();
        (tx.x, tx.y, tx.tx_size).hash(&mut key);
        (self.qindex, self.lambda.sse_per_bit_q16()).hash(&mut key);
        (syntax.leaf_is_inter(), self.trial).hash(&mut key);
        (
            plan.keep,
            plan.ist_trials,
            plan.scalar_types,
            plan.eob_skip,
            syntax.uses_ddt(),
        )
            .hash(&mut key);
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
        let known = match (key, &mut self.types) {
            (Some(key), Some(types)) => types.get(key)?,
            _ => None,
        };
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

    /// Reads the residual of `tx` for the [`Self::code_type`] calls that follow.
    pub(crate) fn start_block(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
    ) -> Result<()> {
        self.rates.0.invalidate();
        let (block, _) = &mut **self.block.get_or_insert_default();
        (block.kind, block.empty) = (None, false);
        syntax.samples.block_residual(tx, &mut block.residual)?;
        if self.fast_zero_cache.is_enabled() {
            self.find_empty(syntax, tx)?;
        }
        Ok(())
    }

    /// The started block `tx` coded with its type and secondary transform.
    pub(crate) fn code_type(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
    ) -> Result<TransformDecision> {
        let mut levels = core::mem::take(&mut self.lost_levels);
        let (tx_type, ist, cctx) = self.code_type_into(syntax, tx, &mut levels)?;
        Ok(TransformDecision {
            tx_type,
            ist,
            cctx,
            levels,
        })
    }

    #[cold]
    #[inline(never)]
    fn swap_tu_lambda(&mut self, tx: &TransformBlock) -> Result<Option<crate::rd::Lambda>> {
        let Some(importance) = self.importance else {
            return Ok(None);
        };
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let (sx, sy) = if tx.plane == 0 {
            (0, 0)
        } else {
            self.subsampling
        };
        let rect = (
            tx.x << sx,
            tx.y << sy,
            (1usize << log2_w) << sx,
            (1usize << log2_h) << sy,
        );
        let tu_lambda = importance.leaf_lambda(rect);
        if tu_lambda == self.lambda {
            return Ok(None);
        }
        let saved = self.lambda;
        self.set_quantizer(self.qindex, tu_lambda);
        Ok(Some(saved))
    }

    #[cold]
    #[inline(never)]
    fn restore_tu_lambda(&mut self, saved: crate::rd::Lambda) {
        self.set_quantizer(self.qindex, saved);
    }

    #[inline]
    fn with_tu_lambda<T>(
        &mut self,
        tx: &TransformBlock,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let prev = if self.hq_rdo && !tx.fills_block && !self.candidate && self.importance.is_some()
        {
            self.swap_tu_lambda(tx)?
        } else {
            None
        };
        let res = f(self);
        if let Some(saved) = prev {
            self.restore_tu_lambda(saved);
        }
        res
    }

    /// [`Self::code_type`] writing levels directly into `out`.
    pub(crate) fn code_type_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        out: &mut Vec<i32>,
    ) -> Result<(TxType, Ist, u8)> {
        self.with_tu_lambda(tx, |coder| {
            syntax.set_scalar_trial(coder.candidate || coder.trial || coder.scalar);
            let mut buffers = coder.block.take().unwrap_or_default();
            let (block, [secondary, dequant]) = &mut *buffers;
            let tcq_on = syntax.uses_tcq(tx);
            if block.empty && !tcq_on {
                coder.block = Some(buffers);
                coder.coded = None;
                if tx.plane == 1 {
                    coder.eob_u_nonzero = false;
                }
                coder.fast_zero_cache.set_last_eob(Some(0));
                out.clear();
                return Ok((tx.tx_type, tx.ist, 0));
            }
            let res = coder.primary(syntax, tx, block).and_then(|primary| {
                let (params, forward, mut coeffs) = primary;
                if let Some(params) = syntax.secondary_transform(tx)? {
                    if secondary.len() < coeffs.len() {
                        secondary.resize(coeffs.len(), 0);
                    }
                    let out = &mut secondary[..coeffs.len()];
                    kernels()
                        .forward_ist(
                            syntax.samples.backend(),
                            &secondary_transform_layout(&params)?,
                            coeffs,
                            out,
                        )
                        .map_err(kernel)?;
                    coeffs = out;
                }
                if tcq_on {
                    coder.trellis_into(syntax, tx, (params, forward), coeffs, out)?;
                } else {
                    coder.levels_into(syntax, tx, (params, forward), coeffs, dequant, out)?;
                }
                Ok(())
            });
            coder.block = Some(buffers);
            res?;
            Ok((tx.tx_type, tx.ist, 0))
        })
    }

    /// Selects and codes a luma block into `out`, returning `(tx_type, ist, cctx)`.
    pub(crate) fn choose_luma_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        tx_types: &[TxType],
        out: &mut Vec<i32>,
    ) -> Result<(TxType, Ist, u8)> {
        let mut plan = plan_luma_types(
            (self.preset, self.context),
            tx_types,
            syntax.leaf_is_inter(),
            self.trial,
        );
        if self.ist_mode_trial && !syntax.leaf_is_inter() {
            plan.ist_trials = plan.ist_trials.min(self.preset.intra_ist_mode_trials);
        }
        if let Some(tx) = plan.direct(self.candidate, tx) {
            return self.code_into(syntax, &tx, out);
        }
        let d = self.choose_luma(syntax, tx, tx_types)?;
        self.lost_levels = core::mem::replace(out, d.levels);
        Ok((d.tx_type, d.ist, d.cctx))
    }

    /// The offered type of the preset's leading `tx_types` with the lowest
    /// `D + lambda * R`, with the exact coefficient and type rate.
    pub(crate) fn choose_luma(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        tx_types: &[TxType],
    ) -> Result<TransformDecision> {
        self.with_tu_lambda(tx, |coder| coder.choose_luma_inner(syntax, tx, tx_types))
    }

    fn choose_luma_inner(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        tx_types: &[TxType],
    ) -> Result<TransformDecision> {
        let mut plan = plan_luma_types(
            (self.preset, self.context),
            tx_types,
            syntax.leaf_is_inter(),
            self.trial,
        );
        if self.ist_mode_trial && !syntax.leaf_is_inter() {
            plan.ist_trials = plan.ist_trials.min(self.preset.intra_ist_mode_trials);
        }
        if let Some(tx) = plan.direct(self.candidate, tx) {
            return self.code(syntax, &tx);
        }
        let cheapest;
        if plan.keep == 1 && plan.offered.len() > 1 {
            self.start_block(syntax, tx)?;
            cheapest = [self.cheapest_type(syntax, tx, plan.offered)?];
            plan.offered = &cheapest;
            if let Some(tx) = plan.direct(false, tx) {
                return self.code_type(syntax, &tx);
            }
        }
        let key = self.type_key(syntax, tx, &plan)?;
        if let Some(known) = self.code_known_type(syntax, tx, (key, &plan))? {
            return Ok(known);
        }
        self.start_block(syntax, tx)?;
        let scalar = self.scalar;
        self.scalar |= plan.scalar_types;
        let (mut dct_cached, mut idtx_cached) = (None, None);
        if plan.can_eob_skip() {
            match self.probe_eob_skip(syntax, tx, &mut plan, key, scalar)? {
                EobProbe::Accept(decision) => return Ok(decision),
                EobProbe::Search(dct, idtx) => {
                    dct_cached = Some(dct);
                    idtx_cached = idtx;
                }
            }
        }
        let mut energy: Option<Option<u64>> = None;
        let mut best: Option<(u128, TransformDecision, Option<usize>)> = None;
        let (ranked_order, proxy_costs);
        let (order, proxy_costs) = if plan.keep < plan.offered.len() {
            (ranked_order, proxy_costs) =
                self.model_order_with_costs(syntax, tx, plan.offered, plan.keep, plan.eob_skip)?;
            (&*ranked_order, Some(proxy_costs))
        } else {
            (plan.offered, None)
        };
        #[cfg(test)]
        let exact = core::cell::RefCell::new(Vec::new());
        #[cfg(test)]
        let mut best_first_ist: Option<Ist> = None;
        for (tried, &tx_type) in order.iter().enumerate() {
            if tried >= plan.keep && best.is_some() {
                break;
            }
            if tried >= 2
                && let Some(&(best_rd, ref best_d, ..)) = best.as_ref()
                && let Some(costs) = proxy_costs.as_ref()
                && !is_protected_tx(syntax, tx_type, plan.eob_skip)
            {
                let best_proxy = costs[best_d.tx_type as usize];
                let ref_cost = if best_proxy < u128::MAX {
                    best_proxy
                } else {
                    best_rd
                };
                let cand_proxy = costs[tx_type as usize];
                let margin = if plan.keep <= 3 { 15u128 } else { 25u128 };
                if cand_proxy == u128::MAX
                    || (ref_cost > 0
                        && cand_proxy.saturating_mul(100) > ref_cost.saturating_mul(100 + margin))
                {
                    break;
                }
            }
            let tx = TransformBlock { tx_type, ..*tx };
            let (decision, cand_eob) = if tx_type == TxType::DctDct
                && let Some((decision, eob, coded)) = dct_cached.take()
            {
                self.coded = coded;
                (decision, eob)
            } else if tx_type == TxType::Idtx
                && let Some((decision, eob, coded)) = idtx_cached.take()
            {
                self.coded = coded;
                (decision, eob)
            } else {
                #[cfg(test)]
                record_tx_evals(1);
                let d = self.code_type(syntax, &tx)?;
                (d, self.fast_zero_cache.take_last_eob())
            };
            let plain_eob = known_eob(syntax.samples.backend(), &tx, &decision.levels, cand_eob)?;
            let ist =
                plan.ist_trials > 0 && plain_eob > 1 && syntax.ist_coded(&tx, plan.ist_probe)?;
            if plan.offered.len() == 1 && !ist {
                self.scalar = scalar;
                if plan.scalar_types {
                    return self.finish_scalar_winner(syntax, &tx, plan.offered, &tx, None);
                }
                self.fast_zero_cache.set_last_eob(cand_eob);
                return Ok(decision);
            }
            let consider = |coder: &mut Self,
                            syntax: &mut IntraTileSyntax,
                            decision: TransformDecision,
                            cand_eob: Option<usize>,
                            best: &mut Option<(u128, TransformDecision, Option<usize>)>,
                            energy: &mut Option<Option<u64>>| {
                let coded = TransformBlock {
                    ist: decision.ist,
                    ..tx
                };
                let levels = (&*decision.levels, cand_eob);
                #[cfg(test)]
                exact.borrow_mut().extend(
                    coder
                        .luma_cost(syntax, &coded, levels, (u128::MAX, None))?
                        .map(|cost| (tx_type, cost)),
                );
                let both_empty = cand_eob == Some(0) && matches!(best, Some((.., Some(0))));
                let cost = if both_empty {
                    None
                } else {
                    let limit = best.as_ref().map_or(u128::MAX, |&(cost, ..)| cost);
                    let block_energy = if coder.coded.is_some() {
                        match *energy {
                            Some(e) => e,
                            None => *energy.insert(syntax.samples.whole_sse(&tx)?),
                        }
                    } else {
                        None
                    };
                    coder.luma_cost(syntax, &coded, levels, (limit, block_energy))?
                };
                let lost = match cost {
                    Some(cost) => best.replace((cost, decision, cand_eob)).map(|(_, d, _)| d),
                    None => Some(decision),
                };
                if let Some(lost) = lost {
                    coder.lost_levels = lost.levels;
                }
                Ok::<_, TileWriterError>(())
            };
            consider(self, syntax, decision, cand_eob, &mut best, &mut energy)?;
            if ist {
                let block_energy = match energy {
                    Some(e) => e,
                    None => *energy.insert(syntax.samples.whole_sse(&tx)?),
                };
                let best_cost = best.as_ref().map_or(u128::MAX, |&(cost, ..)| cost);
                let candidates = self.ist_candidates(
                    syntax,
                    &tx,
                    (plan.ist_probe, plan.ist_trials.into()),
                    (block_energy, best_cost),
                )?;
                if let Some(&(g_best, _)) = candidates.first() {
                    #[cfg(test)]
                    let first_ist = candidates[0].1;
                    let margin =
                        ist_margins_q8(plan.ist_trials, syntax.leaf_is_inter()).map(|(_, m)| m);
                    for (tried, &(g_k, ist)) in candidates.iter().enumerate() {
                        if tried >= 1
                            && margin.is_some_and(|margin| g_best.saturating_sub(g_k) > margin)
                        {
                            break;
                        }
                        let d = self.code_type(syntax, &TransformBlock { ist, ..tx })?;
                        let cand_eob = self.fast_zero_cache.take_last_eob();
                        #[cfg(test)]
                        let prev_cost = best.as_ref().map(|&(c, ..)| c);
                        consider(self, syntax, d, cand_eob, &mut best, &mut energy)?;
                        #[cfg(test)]
                        if best.as_ref().is_some_and(|&(c, ..)| Some(c) != prev_cost) {
                            best_first_ist = Some(first_ist);
                        }
                    }
                }
            }
        }
        self.scalar = scalar;
        let (_, decision, winner_eob) =
            best.ok_or(TileWriterError::Shape("no luma transform type"))?;
        let chosen = TransformBlock {
            tx_type: decision.tx_type,
            ist: decision.ist,
            ..*tx
        };
        #[cfg(test)]
        if !self.trial && decision.ist != Ist::OFF && best_first_ist != Some(decision.ist) {
            let mut later = IST_LATER_KERNELS.get();
            later[usize::from(decision.ist.set)] += 1;
            IST_LATER_KERNELS.set(later);
        }
        #[cfg(test)]
        if plan.keep == plan.offered.len() && plan.offered.len() > 1 {
            let ranked = self.model_ranking(syntax, tx, plan.offered)?;
            let rank = ranked
                .iter()
                .position(|&(_, index)| plan.offered[index] == decision.tx_type);
            let best_of = |top: usize| {
                exact
                    .borrow()
                    .iter()
                    .filter(|(t, _)| ranked[..top].iter().any(|&(_, i)| plan.offered[i] == *t))
                    .map(|&(_, cost)| cost)
                    .min()
            };
            if let (Some(all), Some(two)) = (best_of(plan.offered.len()), best_of(2)) {
                MODEL_RANKS.with_borrow_mut(|ranks| {
                    ranks.push((rank.unwrap_or(plan.offered.len()), all, two));
                });
            }
        }
        if plan.scalar_types {
            return self.finish_scalar_winner(syntax, tx, plan.offered, &chosen, key);
        }
        self.remember_type(key, &chosen)?;
        self.fast_zero_cache.set_last_eob(winner_eob);
        Ok(decision)
    }

    fn reclaim_levels(&mut self, levels: Vec<i32>) {
        if levels.capacity() > self.lost_levels.capacity() {
            self.lost_levels = levels;
        }
    }

    fn finish_scalar_winner(
        &mut self,
        syntax: &mut IntraTileSyntax,
        base_tx: &TransformBlock,
        offered: &[TxType],
        chosen: &TransformBlock,
        key: Option<u64>,
    ) -> Result<TransformDecision> {
        let mut best_tx = *chosen;
        let mut best = self.code_type(syntax, chosen)?;
        let last = self.fast_zero_cache.take_last_eob();
        let backend = syntax.samples.backend();
        let mut best_eob = known_eob(backend, chosen, &best.levels, last)?;
        let fallback = (chosen.tx_type != TxType::DctDct || chosen.ist != Ist::OFF)
            && syntax.uses_tcq(chosen)
            && (best_eob <= 1 || !codes_type(syntax, chosen, best_eob)?);
        if fallback {
            let mut best_cost = self.luma_cost(
                syntax,
                chosen,
                (&best.levels, Some(best_eob)),
                (u128::MAX, None),
            )?;
            let mut has_zero = best_eob == 0;
            if self.hq_rdo && chosen.ist != Ist::OFF && chosen.tx_type != TxType::DctDct {
                let plain_tx = TransformBlock {
                    tx_type: chosen.tx_type,
                    ist: Ist::OFF,
                    ..*base_tx
                };
                let d = self.code_type(syntax, &plain_tx)?;
                let l = self.fast_zero_cache.take_last_eob();
                let eob = known_eob(backend, &plain_tx, &d.levels, l)?;
                has_zero |= eob == 0;
                let limit = best_cost.unwrap_or(u128::MAX);
                if let Some(cost) =
                    self.luma_cost(syntax, &plain_tx, (&d.levels, Some(eob)), (limit, None))?
                {
                    let prev = core::mem::replace(&mut best, d);
                    self.reclaim_levels(prev.levels);
                    (best_tx, best_eob, best_cost) = (plain_tx, eob, Some(cost));
                } else {
                    self.reclaim_levels(d.levels);
                }
            }
            let dct_offered = offered.contains(&TxType::DctDct);
            if dct_offered {
                let dct_tx = TransformBlock {
                    tx_type: TxType::DctDct,
                    ist: Ist::OFF,
                    ..*base_tx
                };
                let d = self.code_type(syntax, &dct_tx)?;
                let l = self.fast_zero_cache.take_last_eob();
                let eob = known_eob(backend, &dct_tx, &d.levels, l)?;
                has_zero |= eob == 0;
                let limit = best_cost.unwrap_or(u128::MAX);
                if let Some(cost) =
                    self.luma_cost(syntax, &dct_tx, (&d.levels, Some(eob)), (limit, None))?
                {
                    let prev = core::mem::replace(&mut best, d);
                    self.reclaim_levels(prev.levels);
                    (best_tx, best_eob, best_cost) = (dct_tx, eob, Some(cost));
                } else {
                    self.reclaim_levels(d.levels);
                }
            }
            if !has_zero {
                let tx_type = if dct_offered {
                    TxType::DctDct
                } else {
                    offered[0]
                };
                let zero_tx = TransformBlock {
                    tx_type,
                    ist: Ist::OFF,
                    ..*base_tx
                };
                self.coded = None;
                let limit = best_cost.unwrap_or(u128::MAX);
                if self
                    .luma_cost(syntax, &zero_tx, (&[], Some(0)), (limit, None))?
                    .is_some()
                {
                    let empty = TransformDecision {
                        tx_type,
                        ist: Ist::OFF,
                        cctx: 0,
                        levels: Vec::new(),
                    };
                    let prev = core::mem::replace(&mut best, empty);
                    self.reclaim_levels(prev.levels);
                    (best_tx, best_eob) = (zero_tx, 0);
                }
            }
        }
        self.remember_type(key, &best_tx)?;
        self.fast_zero_cache.set_last_eob(Some(best_eob));
        Ok(best)
    }

    fn finish_eob_skip(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        decision: TransformDecision,
        eob: Option<usize>,
        scalar: bool,
        scalar_types: bool,
    ) -> Result<TransformDecision> {
        self.scalar = scalar;
        if scalar_types {
            return self.finish_scalar_winner(syntax, tx, &[TxType::DctDct], tx, None);
        }
        self.fast_zero_cache.set_last_eob(eob);
        Ok(decision)
    }

    fn eob1_dc_acceptable(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        dct_tx: &TransformBlock,
        offered: &[TxType],
        levels: &[i32],
        dct_coded: Option<Coded>,
    ) -> Result<bool> {
        let dc_rd = self.luma_cost(syntax, dct_tx, (levels, Some(1)), (u128::MAX, None))?;
        self.coded = dct_coded;
        let costs = syntax.cached_intra_tx_type_costs(tx, &mut self.rates.0)?;
        let min_other = offered
            .iter()
            .filter(|&&t| t != TxType::DctDct)
            .map(|&t| costs[t as usize])
            .filter(|&c| c < u32::MAX)
            .min();
        let Some(min_other) = min_other else {
            return Ok(true);
        };
        let min_rd = crate::rd::RdCost {
            distortion: 0,
            rate: crate::rd::Bits(u64::from(min_other)),
        }
        .cost(self.lambda);
        Ok(dc_rd.is_some_and(|rd| rd < min_rd))
    }

    /// Probes `DCT_DCT` for [`PresetParams::tx_eob_skip`], returning early when
    /// `DCT_DCT` is accepted (or when both `DCT_DCT` and the FSC identity have
    /// zero levels), otherwise returning the cached decisions for the search loop.
    pub(crate) fn probe_eob_skip(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        plan: &mut LumaTypePlan<'_>,
        key: Option<u64>,
        scalar: bool,
    ) -> Result<EobProbe> {
        let dct_tx = TransformBlock {
            tx_type: TxType::DctDct,
            ..*tx
        };
        #[cfg(test)]
        record_tx_evals(1);
        let decision = self.code_type(syntax, &dct_tx)?;
        let dct_eob = self.fast_zero_cache.take_last_eob();
        let dct_len = known_eob(syntax.samples.backend(), &dct_tx, &decision.levels, dct_eob)?;
        let dct_coded = self.coded;
        if tx_eob_skip_accepts(plan.eob_skip, dct_len) {
            let identity = TransformBlock {
                tx_type: TxType::Idtx,
                ..*tx
            };
            let empty = self
                .block
                .as_ref()
                .is_some_and(|b| b.0.empty && !syntax.uses_tcq(&identity));
            if plan.eob_skip < 3
                || empty
                || !plan.offered.contains(&TxType::Idtx)
                || !syntax.uses_fsc(&identity)
            {
                let accept = !(plan.eob_skip == 2
                    && dct_len == 1
                    && !syntax.leaf_is_inter()
                    && !self.lossless
                    && !syntax.uses_fsc(&dct_tx))
                    || self.eob1_dc_acceptable(
                        syntax,
                        tx,
                        &dct_tx,
                        plan.offered,
                        &decision.levels,
                        dct_coded,
                    )?;
                if accept {
                    #[cfg(test)]
                    record_eob_skip();
                    return Ok(EobProbe::Accept(self.finish_eob_skip(
                        syntax,
                        &dct_tx,
                        decision,
                        Some(dct_len),
                        scalar,
                        plan.scalar_types,
                    )?));
                }
            } else {
                #[cfg(test)]
                record_eob_skip();
                plan.offered = &[TxType::DctDct, TxType::Idtx];
                plan.keep = plan.offered.len();
                if dct_len == 0 {
                    #[cfg(test)]
                    record_tx_evals(1);
                    let idtx_d = self.code_type(syntax, &identity)?;
                    let idtx_eob = self.fast_zero_cache.take_last_eob();
                    let idtx_len = known_eob(
                        syntax.samples.backend(),
                        &identity,
                        &idtx_d.levels,
                        idtx_eob,
                    )?;
                    if idtx_len == 0 {
                        self.reclaim_levels(idtx_d.levels);
                        self.remember_type(key, &dct_tx)?;
                        return Ok(EobProbe::Accept(self.finish_eob_skip(
                            syntax,
                            &dct_tx,
                            decision,
                            Some(0),
                            scalar,
                            plan.scalar_types,
                        )?));
                    }
                    return Ok(EobProbe::Search(
                        (decision, Some(0), dct_coded),
                        Some((idtx_d, Some(idtx_len), self.coded)),
                    ));
                }
            }
        }
        Ok(EobProbe::Search((decision, Some(dct_len), dct_coded), None))
    }
}

#[inline]
pub(crate) fn is_protected_tx(syntax: &IntraTileSyntax, tx_type: TxType, eob_skip: u8) -> bool {
    tx_type == TxType::DctDct
        || (tx_type == TxType::Idtx && eob_skip == 3)
        || (tx_type == TxType::AdstAdst && !syntax.leaf_is_inter() && syntax.intra_ist_enabled())
}

/// Cached `(decision, eob, coded)` from an early `tx_eob_skip` probe.
pub(crate) type CachedType = (TransformDecision, Option<usize>, Option<Coded>);

/// Outcome of [`SourceResidualCoder::probe_eob_skip`].
pub(crate) enum EobProbe {
    Accept(TransformDecision),
    Search(CachedType, Option<CachedType>),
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

/// The `most_probable_stx_set` values that a search ranks (`0..7`).
pub(crate) const RANKED_IST_SETS: u8 = 7;
/// The secondary transforms of those sets, three `sec_tx_type` kernels in each.
pub(crate) const IST_KERNELS: usize = 3 * RANKED_IST_SETS as usize;

/// Zero-gain slack and early-stop margin (in 1/256-bit `q8` units) for IST search,
/// or `None` on exhaustive presets (`trials >= 12` intra / `>= 3` inter).
pub(crate) const fn ist_margins_q8(trials: u8, is_inter: bool) -> Option<(i64, i64)> {
    if (is_inter && trials >= 3) || trials >= 12 {
        None
    } else if trials >= 6 {
        Some((8 * 256, 10 * 256))
    } else if trials >= 3 {
        Some((6 * 256, 6 * 256))
    } else if trials == 2 {
        Some((4 * 256, 4 * 256))
    } else {
        Some((2 * 256, 3 * 256))
    }
}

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
    use crate::preset::{PRESETS, SCREEN_PRESETS};

    #[test]
    fn perceptual_rdo_alpha_gates_psnr_screen_low_qp_and_ist() {
        let luma = TransformBlock {
            tx_type: TxType::DctDct,
            plane: 0,
            x: 0,
            y: 0,
            tx_size: 2,
            fills_block: true,
            ist: Ist::OFF,
            cctx: 0,
        };
        let chroma = TransformBlock { plane: 1, ..luma };
        let ist_tx = TransformBlock {
            ist: Ist {
                sec_tx_type: 1,
                set: 0,
            },
            ..luma
        };
        let nat = &PRESETS[0];
        let psnr = PresetParams {
            xpsnr_aq: 0,
            ..*nat
        };
        assert_eq!(
            perceptual_rdo_alpha(&psnr, &luma, 160, BitDepth::Eight, false),
            0
        );
        assert_eq!(
            perceptual_rdo_alpha(&SCREEN_PRESETS[0], &luma, 160, BitDepth::Eight, false),
            0
        );
        assert_eq!(
            perceptual_rdo_alpha(nat, &luma, 160, BitDepth::Eight, true),
            0
        );
        assert_eq!(
            perceptual_rdo_alpha(nat, &ist_tx, 160, BitDepth::Eight, false),
            0
        );
        assert_eq!(
            perceptual_rdo_alpha(nat, &luma, 0, BitDepth::Eight, false),
            0
        );
        assert_eq!(
            perceptual_rdo_alpha(nat, &luma, 80, BitDepth::Eight, false),
            0
        );
        assert_eq!(
            perceptual_rdo_alpha(nat, &luma, 88, BitDepth::Eight, false),
            0
        );

        let mid = perceptual_rdo_alpha(nat, &luma, 118, BitDepth::Eight, false);
        let peak = perceptual_rdo_alpha(nat, &luma, 148, BitDepth::Eight, false);
        let extreme = perceptual_rdo_alpha(nat, &luma, 212, BitDepth::Eight, false);
        let chroma_peak = perceptual_rdo_alpha(nat, &chroma, 148, BitDepth::Eight, false);
        assert!(mid > 0 && mid < peak && peak == 18);
        assert!(extreme > 0 && extreme < peak);
        assert_eq!(chroma_peak, 0);
        for p in 5..=10 {
            assert_eq!(
                perceptual_rdo_alpha(&PRESETS[p], &luma, 148, BitDepth::Eight, false),
                0
            );
        }

        let qm_preset = PresetParams {
            quant_matrices: 1,
            qm_rdo_alpha: 60,
            ..*nat
        };
        assert_eq!(
            perceptual_rdo_alpha(&qm_preset, &luma, 80, BitDepth::Eight, false),
            60
        );
    }
}
