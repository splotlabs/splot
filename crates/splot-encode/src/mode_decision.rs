// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! RD mode decision, intra, single-reference, compound and skip-mode inter,
//! and the trial coder of the partition search.
//!
//! A trial codes through the tile writer's own [`Walk`] into a [`RateSink`],
//! so its rate is the exact symbol cost of the final stream, and its
//! distortion is the squared error of the facade's reconstruction. The search
//! rolls trials back with facade snapshots; the symbol encoder never sees a
//! trial.

use core::hash::{Hash, Hasher};
use core::ops::Range;
use std::borrow::Cow;
use std::sync::Arc;

use crate::encoder_syntax::{
    ChromaMode, Dip, EncoderSyntaxError, IntraMode, IntraModes, IntraTileSyntax,
    JMVD_AMVD_SCALE_MODES, LeafBlock, Mrl, PartitionNode, SingleMvs, SyntaxSnapshot, TxPartition,
    WarpModel, tx_log2,
};
use splot_recon::InterpolationFilter;

use crate::coded_state::IntraCells;
use crate::fast_hash::FastMap;
use crate::fast_md::{FastMdInputs, ScreenTree, allows_none_breakout, region_rescue_candidate};
use crate::hme::FrameMotion;
use crate::intra_frame::SourceResidualCoder;
use crate::intra_frame::codable_children;
use crate::loop_filter::FrameDecisions;
use crate::motion_search::MotionSearch;
use crate::preset::PresetParams;
use crate::rd::coeff_rate::RateSink;
use crate::rd::partition::{
    Candidates, Levels, PartitionMemo, PartitionSearch, select_first_pass_levels,
};
use crate::rd::stages::{CandidateClass, StageLimits};
use crate::rd::{Bits, Lambda, RdCost};
use crate::tile_writer::{
    CompoundMode, CompoundModes, CompoundType, INTRA_MODES, InterMode, InterModes, InterPrediction,
    LeafChoice, MotionVector, PARTITIONS, Partition, PartitionTree, Result, TileWriterError, Walk,
    bracket_mv, snap_mv, snap_prediction,
};
use crate::trace::{ModeOutcome, ModeStage, PartitionOutcome, SearchTrace};

/// The largest `|AngleDeltaY|` (§ 5.20.5.5).
pub(crate) const MAX_ANGLE_DELTA: i8 = 3;
/// Every MRL line past the adjacent one, without and with the secondary blend.
const MRL_LINES: [Mrl; 6] = {
    let mut lines = [Mrl::OFF; 6];
    let mut i = 0;
    while i < 6 {
        lines[i] = Mrl {
            index: 1 + i as u8 / 2,
            secondary: i % 2 == 1,
        };
        i += 1;
    }
    lines
};
/// A test-only [`PresetParams::compound_types`] that forces compound types
/// on the compound candidates by leaf position and makes them a leaf's only
/// candidates when it has any.
#[cfg(test)]
pub(crate) const FORCED_COMPOUND_TYPES: u8 = 3;
#[cfg(test)]
thread_local! {
    /// Makes the inter-intra candidate of a leaf its only inter candidate on
    /// this thread.
    pub(crate) static FORCE_INTERINTRA: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
    /// Makes the IntraBC candidate of a leaf its only candidate on this
    /// thread.
    pub(crate) static FORCE_INTRABC: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
    /// Makes the `lossless_tx_size = 1` FSC candidate of a lossless intra
    /// leaf its only luma candidate on this thread.
    pub(crate) static FORCE_LOSSLESS_FSC: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
    /// Makes the `GLOBAL_GLOBALMV` candidate of a leaf's first reference
    /// pair its only compound candidate on this thread.
    pub(crate) static FORCE_GLOBAL_GLOBAL: core::cell::Cell<bool> =
        const { core::cell::Cell::new(false) };
    /// Ranked compound candidates on this thread: refined, not refined, and
    /// refined `GLOBAL_GLOBALMV`.
    pub(crate) static RANKED_REFINED: core::cell::Cell<[usize; 3]> =
        const { core::cell::Cell::new([0; 3]) };
}
#[cfg(test)]
thread_local! {
    /// References that skipped the `NEWMV` search on this thread.
    pub(crate) static NEWMV_PRUNED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// References pruned by coarse open-loop/pyramid SAD on this thread.
    pub(crate) static HME_REF_PRUNED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Inter leaves that broke out early on a zero-coefficient skip candidate
    /// on this thread.
    pub(crate) static SKIP_EARLY_BREAKOUTS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Inter candidates that MDS0 dropped on this thread.
    pub(crate) static MDS0_PRUNED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Leaves that skipped the intra search by the reference statistics on
    /// this thread.
    pub(crate) static INTRA_SKIPPED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Frames on this thread that read reference intra cells of a frame
    /// that itself skipped intra searches.
    pub(crate) static CHAINED_REFERENCES: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// First partition passes run on this thread.
    pub(crate) static PD0_PASSES: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Candidates that MDS1 dropped on this thread.
    pub(crate) static MDS1_PRUNED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Chroma pairs that the final write coded with CCTX on this thread.
    pub(crate) static CCTX_RECORDED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Leaves on this thread that coded a reused intra choice.
    pub(crate) static REUSED_INTRA: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}
/// The compound shortlist and `use_refinemv` helpers live in `compound_search.rs`.
/// A deadzone trial codes the residual of an IntraBC copy with `DCT_DCT`. A
/// palette or an FSC leaf does not have this loss on text. When one wins, the
/// full trials decide if the best copy costs at most this many times the
/// winner. On two screen clips the other copies are 34 to 49% of the samples
/// and 5 to 8% of the gain.
const COPY_TRIAL_RATIO: u128 = 3;
/// One luma sample in `1/8` units.
pub(crate) const FULL_PEL: i32 = 8;
/// Luma planes, chroma planes, and all planes of a leaf trial.
const LUMA: Range<usize> = 0..1;
const CHROMA: Range<usize> = 1..3;
const ALL: Range<usize> = 0..3;

/// Per-superblock scratch buffers reused across [`TrialCoder`] runs in a tile.
#[derive(Default)]
pub(crate) struct TrialScratch {
    pub(crate) luma: FastMap<u64, Partition>,
    scored: Vec<(InterPrediction, Option<u8>, u64, Bits)>,
    pub(crate) leaves: SearchedLeaves,
    modes: md_cache::MdModeCache,
    pub(crate) memo: PartitionMemo<PartitionNode>,
}

impl TrialScratch {
    pub(crate) fn clear(&mut self) {
        self.luma.clear();
        self.scored.clear();
        self.leaves.clear();
        self.modes.clear();
    }
}

/// Codes partition and leaf trials into the facade of one superblock search.
pub(crate) struct TrialCoder<'a, 'b> {
    pub(crate) syntax: &'a mut IntraTileSyntax,
    pub(crate) coder: &'a mut SourceResidualCoder<'b>,
    pub(crate) preset: &'a PresetParams,
    pub(crate) lambda: Lambda,
    pub(crate) motion: Option<&'a MotionSearch>,
    /// The partition of each node of the coded luma tree, by key, while a
    /// chroma tree is searched.
    luma: FastMap<u64, Partition>,
    /// The luma prediction SATD and mode and filter rate of the inter
    /// candidates of the current leaf whose search measured them.
    pub(super) scored: Vec<(InterPrediction, Option<u8>, u64, Bits)>,
    /// The intra cells of the primary reference: a leaf that can code inter
    /// and has none near skips the intra search.
    pub(crate) reference_intra: Option<&'a IntraCells>,
    /// Whether the last trial coded a nonzero coefficient.
    pub(crate) coded: bool,
    /// Whether trials estimate the residual (`preset.estimate_residual`).
    pub(crate) estimate: bool,
    /// The decisions of the last [`Self::code_leaf`], which then codes as the
    /// tile writer does. `None` in a search that keeps none.
    kept: Option<FrameDecisions>,
    leaves: SearchedLeaves,
    /// Per-superblock winning leaf choices reused when a partition revisit
    /// searches the same block again.
    modes: md_cache::MdModeCache,
    /// The only partition of each luma node of a screen key frame.
    tree: Option<ScreenTree>,
    /// What a first search found, which limits the shapes of this one.
    guide: Arc<Guide>,
    /// Open-loop frame motion fields for superblock homogeneity breakout checks.
    open_loop: &'a [Option<Arc<FrameMotion>>],
    /// This search among those of its superblock, when other threads take part.
    shape_search: Option<ShapeSearch>,
}

impl<'a, 'b> TrialCoder<'a, 'b> {
    #[cfg(test)]
    pub(crate) fn new(
        syntax: &'a mut IntraTileSyntax,
        coder: &'a mut SourceResidualCoder<'b>,
        preset: &'a PresetParams,
        lambda: Lambda,
        motion: Option<&'a MotionSearch>,
    ) -> Self {
        Self::with_scratch(
            syntax,
            coder,
            preset,
            lambda,
            motion,
            TrialScratch::default(),
        )
    }

    fn with_scratch(
        syntax: &'a mut IntraTileSyntax,
        coder: &'a mut SourceResidualCoder<'b>,
        preset: &'a PresetParams,
        lambda: Lambda,
        motion: Option<&'a MotionSearch>,
        scratch: TrialScratch,
    ) -> Self {
        Self {
            syntax,
            coder,
            preset,
            lambda,
            motion,
            luma: scratch.luma,
            scored: scratch.scored,
            reference_intra: None,
            coded: true,
            estimate: false,
            kept: None,
            leaves: scratch.leaves,
            modes: scratch.modes,
            tree: None,
            guide: Arc::default(),
            open_loop: &[],
            shape_search: None,
        }
    }

    fn into_scratch(self) -> TrialScratch {
        TrialScratch {
            luma: self.luma,
            scored: self.scored,
            leaves: self.leaves,
            modes: self.modes,
            memo: PartitionMemo::default(),
        }
    }

    /// Codes the `planes` of `leaf` under `choice` into the live state.
    fn trial(
        &mut self,
        leaf: &LeafBlock,
        choice: LeafChoice,
        planes: Range<usize>,
    ) -> Result<RdCost> {
        if self.estimate {
            return self.estimated_trial(leaf, choice, planes);
        }
        self.coded_trial(leaf, choice, planes, None)
    }

    /// [`Self::trial`] with the residual coded; `kept` takes its decisions.
    fn coded_trial(
        &mut self,
        leaf: &LeafBlock,
        choice: LeafChoice,
        planes: Range<usize>,
        kept: Option<&mut FrameDecisions>,
    ) -> Result<RdCost> {
        let mut sink = RateSink::adapting();
        let mut walk = Walk::trial(self.syntax, &mut sink);
        let blocks = if let Some(kept) = kept {
            walk.write_leaf(leaf, choice, &mut kept.recorder(self.coder), planes.clone())?
        } else {
            walk.write_leaf(leaf, choice, self.coder, planes.clone())?
        };
        self.coded = walk.coded;
        let chroma_lambda = if planes.start == 0 {
            self.coder.chroma_lambda()
        } else {
            self.lambda
        };
        let mut distortion = 0u64;
        for tx in blocks.iter().filter(|tx| planes.contains(&tx.plane)) {
            let sse = self.syntax.samples.block_sse(tx)?;
            let weighted = if tx.plane > 0 && planes.start == 0 {
                self.lambda.weight_chroma_sse(chroma_lambda, sse)
            } else {
                sse
            };
            distortion = distortion.saturating_add(weighted);
        }
        Ok(RdCost {
            distortion,
            rate: sink.bits,
        })
    }

    /// The prediction SATD of the `planes` of `leaf` under `modes`.
    fn satd(&mut self, leaf: &LeafBlock, modes: IntraModes, planes: Range<usize>) -> Result<u64> {
        Ok(self.plane_satd(leaf, modes, planes)?.iter().sum())
    }

    /// The SATD of each plane in `planes` with one plan of `leaf`.
    fn plane_satd(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
        planes: Range<usize>,
    ) -> Result<[u64; 3]> {
        let mut cost = [0; 3];
        for (index, tx) in self.syntax.plan_leaf(leaf, modes)?.iter().enumerate() {
            if let Some(slot) = cost.get_mut(tx.plane)
                && planes.contains(&tx.plane)
            {
                self.syntax.predict(index)?;
                *slot += self.syntax.samples.block_satd(tx)?;
            }
        }
        Ok(cost)
    }

    /// `candidates` with their SATD over `planes`, appended to `ranked`.
    fn rank(
        &mut self,
        leaf: &LeafBlock,
        candidates: impl IntoIterator<Item = IntraModes>,
        planes: Range<usize>,
        ranked: &mut Vec<(u64, IntraModes)>,
    ) -> Result<()> {
        for modes in candidates {
            ranked.push((self.satd(leaf, modes, planes.clone())?, modes));
        }
        Ok(())
    }

    /// The entries of `ranked` with the lowest SATD, best first: as many as
    /// `preset.intra_modes` gives the frame; ties keep candidate order, so
    /// the ranking is deterministic.
    /// [`Self::shortlist`] helper.
    fn shortlist(&self, mut ranked: Vec<(u64, IntraModes)>) -> Vec<LeafChoice> {
        sort_by_satd(&mut ranked);
        let budget = self.preset.intra_modes.at(self.coder.context);
        ranked.truncate(usize::from(budget.max(1)));
        ranked
            .into_iter()
            .map(|(_, modes)| LeafChoice::largest(modes))
            .collect()
    }

    /// The candidate with the lowest `D + lambda * R` over `planes`; each
    /// trial starts from `start`, and the state is `start` after.
    fn best(
        &mut self,
        leaf: &LeafBlock,
        candidates: &[LeafChoice],
        planes: Range<usize>,
        start: &SyntaxSnapshot,
    ) -> Result<LeafChoice> {
        Ok(self.best_scored(leaf, candidates, planes, start)?.1)
    }

    /// [`Self::best`] with its `D + lambda * R`; `None` for a lone candidate,
    /// which gets no trial.
    fn best_scored(
        &mut self,
        leaf: &LeafBlock,
        candidates: &[LeafChoice],
        planes: Range<usize>,
        start: &SyntaxSnapshot,
    ) -> Result<(Option<u128>, LeafChoice)> {
        if let [only] = candidates {
            return Ok((None, *only));
        }
        let candidates = self.mds1(leaf, candidates, planes.clone(), start)?;
        let candidates = if planes == ALL
            && !self.estimate
            && self.preset.tcq_type_trellis
            && self.preset.tx_type_depth.at(self.coder.context) >= 2
            && !self.syntax.dpcm_allowed()
            && !md_cache::screen_tools_enabled(self.preset)
            && md_cache::staged_md_active(self.preset, self.coder.context)
            && candidates.len() > 3
        {
            self.estimate = true;
            let mut ranked: Vec<(u128, usize)> = Vec::with_capacity(candidates.len());
            for (index, &choice) in candidates.iter().enumerate() {
                let cost = self.staged_trial_cost(leaf, choice, planes.clone(), start, true)?;
                ranked.push((cost, index));
            }
            self.estimate = false;
            crate::sort_small(&mut ranked);
            ranked.truncate(2);
            crate::sort_small_by_key(&mut ranked, |&(_, index)| index);
            Cow::Owned(
                ranked
                    .into_iter()
                    .map(|(_, index)| candidates[index])
                    .collect(),
            )
        } else {
            candidates
        };
        let mut candidate = self.preset.full_trials.at(self.coder.context) == 0;
        let (best, traced, winner) = loop {
            let mut best: Option<(u128, LeafChoice)> = None;
            let mut copy = u128::MAX;
            let traced = self.coder.trace.as_ref().map_or(0, SearchTrace::len);
            let mut winner = 0;
            let costs = self.trial_costs(leaf, &candidates, &planes, start, candidate)?;
            for (index, (&choice, j)) in candidates.iter().zip(costs).enumerate() {
                if choice.intrabc_modes().is_some() {
                    copy = copy.min(j);
                }
                if best.is_none_or(|(best_j, _)| j < best_j) {
                    best = Some((j, choice));
                    winner = index;
                }
            }
            let copy_can_win = best.is_some_and(|(j, choice)| {
                let modes = choice.intra_modes();
                (modes.palette.is_some() || modes.fsc) && copy <= j.saturating_mul(COPY_TRIAL_RATIO)
            });
            if !candidate || !copy_can_win {
                break (best, traced, winner);
            }
            candidate = false;
            if let Some(trace) = &mut self.coder.trace {
                let outcomes = (ModeOutcome::Advanced, ModeOutcome::Pruned);
                trace.settle(traced, 0..candidates.len(), outcomes);
            }
        };
        if let Some(trace) = &mut self.coder.trace {
            let outcomes = (ModeOutcome::Selected, ModeOutcome::Rejected);
            trace.settle(traced, [winner], outcomes);
        }
        self.syntax.restore(start)?;
        best.map(|(j, choice)| (Some(j), choice))
            .ok_or(TileWriterError::Shape("no leaf candidate"))
    }

    /// The `preset.full_trials` of `candidates` with the least
    /// `D + lambda * R` over `planes` in a `DCT_DCT` deadzone trial, in
    /// order; every candidate when there are no more or the preset gives
    /// none a full trial.
    fn mds1<'c>(
        &mut self,
        leaf: &LeafBlock,
        candidates: &'c [LeafChoice],
        planes: Range<usize>,
        start: &SyntaxSnapshot,
    ) -> Result<Cow<'c, [LeafChoice]>> {
        let keep = match self.preset.full_trials.at(self.coder.context) {
            u8::MAX => usize::MAX,
            keep => usize::from(keep),
        };
        if keep == 0 || candidates.len() <= keep {
            return Ok(Cow::Borrowed(candidates));
        }
        let traced = self.coder.trace.as_ref().map_or(0, SearchTrace::len);
        let costs = self.trial_costs(leaf, candidates, &planes, start, true)?;
        let mut ranked: Vec<(u128, usize)> = costs.into_iter().zip(0..).collect();
        crate::sort_small(&mut ranked);
        let limit = if (3..usize::MAX).contains(&keep)
            && !md_cache::screen_tools_enabled(self.preset)
            && ranked[0].0 > 0
        {
            let cutoff = ranked[0].0.saturating_add(ranked[0].0 >> 1);
            let within = ranked[..keep]
                .iter()
                .take_while(|&&(c, _)| c <= cutoff)
                .count();
            within.max(2)
        } else {
            keep
        };
        #[cfg(test)]
        MDS1_PRUNED.set(MDS1_PRUNED.get() + ranked.len() - limit);
        ranked.truncate(limit);
        if let Some(trace) = &mut self.coder.trace {
            let kept = ranked.iter().map(|&(_, index)| index);
            trace.settle(traced, kept, (ModeOutcome::Advanced, ModeOutcome::Pruned));
        }
        crate::sort_small_by_key(&mut ranked, |&(_, index)| index);
        Ok(Cow::Owned(
            ranked
                .into_iter()
                .map(|(_, index)| candidates[index])
                .collect(),
        ))
    }

    /// The trial `D + lambda * R` of `choice` over `planes` from `start`,
    /// a deadzone trial when `preset.full_trials` is 0 and a full trial
    /// otherwise; the state is the trial's after.
    pub(crate) fn trial_cost(
        &mut self,
        leaf: &LeafBlock,
        choice: LeafChoice,
        planes: Range<usize>,
        start: &SyntaxSnapshot,
    ) -> Result<u128> {
        let candidate = self.preset.full_trials.at(self.coder.context) == 0;
        self.staged_trial_cost(leaf, choice, planes, start, candidate)
    }

    /// [`Self::trial_cost`], a `DCT_DCT` deadzone trial when `candidate`.
    fn staged_trial_cost(
        &mut self,
        leaf: &LeafBlock,
        choice: LeafChoice,
        planes: Range<usize>,
        start: &SyntaxSnapshot,
        candidate: bool,
    ) -> Result<u128> {
        self.syntax.restore(start)?;
        let prev_cctx_trial = self.coder.cctx_mode_trial;
        (self.coder.candidate, self.coder.cctx_mode_trial) = (candidate, true);
        self.coder.trial = candidate || !self.preset.tcq_type_trellis;
        let cost = self.trial(leaf, choice, planes.clone());
        (self.coder.candidate, self.coder.trial) = (false, false);
        self.coder.cctx_mode_trial = prev_cctx_trial;
        self.syntax.set_scalar_trial(false);
        let cost = cost?;
        let lambda = if planes.start > 0 {
            self.coder.chroma_lambda()
        } else {
            self.lambda
        };
        if let Some(trace) = &mut self.coder.trace {
            let stage = if candidate {
                ModeStage::Deadzone
            } else {
                ModeStage::Full
            };
            trace.mode_trial(leaf, choice, (planes, stage), (cost, lambda));
        }
        Ok(cost.cost(lambda))
    }
}

impl TrialCoder<'_, '_> {
    /// The vectors of `leaf` in each reference, the mask of the references that
    /// its candidates may use, and that of those that get a motion search. Both
    /// keep the reference that the partition was chosen for.
    fn search_references(&mut self, leaf: &LeafBlock) -> Result<(Vec<SingleMvs>, u16, u16)> {
        let all_mvs = (0..self.syntax.reference_count())
            .map(|ref_frame| self.syntax.single_mvs(leaf, ref_frame))
            .collect::<core::result::Result<Vec<_>, _>>()?;
        let bru_ref = self.syntax.bru_ref();
        let rect = leaf_rect(leaf)?;
        let tree = self.tree.as_ref();
        let chosen = tree.map_or(0, |tree| tree.reference(rect));
        let hme_mask = if self.preset.hme_ref_prune > 0
            && let Some(motion) = self.motion
        {
            let mask = chosen
                | motion.hme_ref_mask(
                    rect,
                    &all_mvs,
                    bru_ref,
                    self.syntax.ref_backward_mask(),
                    self.preset.hme_ref_prune,
                );
            #[cfg(test)]
            {
                let active = (0..all_mvs.len().min(16))
                    .filter(|&r| bru_ref != Some(r))
                    .count();
                let kept = (0..all_mvs.len().min(16))
                    .filter(|&r| bru_ref != Some(r) && (mask >> r) & 1 != 0)
                    .count();
                HME_REF_PRUNED.set(HME_REF_PRUNED.get() + active.saturating_sub(kept));
            }
            mask
        } else {
            u16::MAX
        };
        let searches = chosen | self.newmv_references(leaf, &all_mvs, hme_mask)?;
        Ok((all_mvs, hme_mask, searches))
    }

    /// Single-reference primary motion search wrapper for leaf refinement.
    pub(super) fn search_reference(
        &mut self,
        leaf: &LeafBlock,
        reference: (usize, &SingleMvs),
        searches: u16,
    ) -> Result<Option<MotionVector>> {
        Ok(self
            .search_reference_drl(leaf, reference, searches)?
            .map(|(cands, _)| cands[0]))
    }

    /// The vectors that the motion search of `leaf` finds in `ref_frame` from
    /// the § 7.12 stack of `mvs` (ranking `new_bases` before ME and trying a
    /// distant secondary DRL origin when within margin); `None` for a reference
    /// outside `searches` and for the one that BRU updates.
    fn search_reference_drl(
        &mut self,
        leaf: &LeafBlock,
        (ref_frame, mvs): (usize, &SingleMvs),
        searches: u16,
    ) -> Result<Option<([MotionVector; 2], usize)>> {
        let bru = self.syntax.bru_ref() == Some(ref_frame);
        let (Some(motion), false) = (self.motion, bru) else {
            return Ok(None);
        };
        if ref_frame < 16 && (searches >> ref_frame) & 1 == 0 {
            return Ok(None);
        }
        let mut seeds = mvs.near.clone();
        for &mv in &mvs.stack {
            if !seeds.contains(&mv) {
                seeds.push(mv);
            }
        }
        let rect = leaf_rect(leaf)?;
        let drl_cap = self.syntax.drl_count();
        let (primary_idx, secondary_idx) = crate::mvd_interp_search::select_drl_bases(
            self.syntax,
            motion,
            ref_frame,
            rect,
            mvs,
            drl_cap,
        )?;
        let pred = mvs.new_bases.get(primary_idx).copied().unwrap_or_default();
        let seed0 = seeds.first().copied();
        let use_mv_cache = md_cache::staged_md_active(self.preset, self.coder.context);
        let stack_hash = if use_mv_cache {
            let prec_cfg = u64::from(self.syntax.mv_precision())
                | (u64::from(self.syntax.per_block_mv_precision()) << 8)
                | (u64::from(self.syntax.adaptive_mvd()) << 9);
            md_cache::mvp_stack_hash(mvs, prec_cfg)
        } else {
            0
        };
        let found0 = if use_mv_cache
            && let Some(cached) = self.modes.get_mv(ref_frame, leaf, pred, seed0, stack_hash)
        {
            cached
        } else {
            let mv = motion.search(self.syntax, ref_frame, rect, &seeds, pred)?;
            if use_mv_cache {
                self.modes
                    .record_mv(ref_frame, leaf, pred, seed0, stack_hash, mv);
            }
            mv
        };
        let mut cands = [found0, MotionVector::default()];
        let mut len = 1usize;
        if let Some(sec_idx) = secondary_idx
            && let Some(&sec_pred) = mvs.new_bases.get(sec_idx)
        {
            let found1 = if use_mv_cache
                && let Some(cached) = self
                    .modes
                    .get_mv(ref_frame, leaf, sec_pred, seed0, stack_hash)
            {
                cached
            } else {
                let mv = motion.search(self.syntax, ref_frame, rect, &seeds, sec_pred)?;
                if use_mv_cache {
                    self.modes
                        .record_mv(ref_frame, leaf, sec_pred, seed0, stack_hash, mv);
                }
                mv
            };
            if found1 != found0 {
                cands[1] = found1;
                len = 2;
            }
        }
        Ok(Some((cands, len)))
    }

    /// The inter candidates of `leaf`: top `K_near` deduplicated
    /// `GLOBALMV`/`NEARMV` candidates across active references ranked by
    /// `SATD + rate`, `NEWMV` with multi-DRL ME + post-ME DRL re-selection
    /// and flexible/AMVD bracketing, `TIP`, `interintra`, `BAWP`, `WARP`,
    /// `SKIP_MODE`, and the compound shortlist.
    fn inter_candidates(&mut self, leaf: &LeafBlock) -> Result<Vec<LeafChoice>> {
        let mut mvp_pool: Vec<((usize, MotionVector), Bits, InterModes, bool)> = Vec::new();
        let mut new_pool: Vec<(MotionVector, InterModes)> = Vec::new();
        let mut out: Vec<((usize, MotionVector, bool), LeafChoice)> = Vec::new();
        let syntax_global_model = |syntax: &IntraTileSyntax, modes: InterModes| {
            modes.mode == InterMode::Global && syntax.has_global_model(modes.ref_frame)
        };
        let syntax_global_warp = |syntax: &IntraTileSyntax, modes: InterModes| {
            modes.mode == InterMode::Global && syntax.has_global_warp(modes.ref_frame)
        };
        let mut push_choice = |mv: MotionVector, modes: InterModes, is_global_warp: bool| {
            let key = (modes.ref_frame, mv, is_global_warp);
            if out.iter().all(|&(seen, _)| seen != key) {
                out.push((key, LeafChoice::inter(InterPrediction::Single(modes))));
            }
        };
        let mut searched = Vec::new();
        let mut bases: Vec<(u64, u64, MotionVector, InterModes)> = Vec::new();
        let (all_mvs, hme_mask, searches) = self.search_references(leaf)?;
        let bru_ref = self.syntax.bru_ref();
        let rect = leaf_rect(leaf)?;
        for (ref_frame, mvs) in all_mvs.into_iter().enumerate() {
            if bru_ref == Some(ref_frame)
                || (hme_mask != u16::MAX && ref_frame < 16 && (hme_mask >> ref_frame) & 1 == 0)
            {
                searched.push(None);
                continue;
            }
            let mode = |mode, drl| InterModes {
                ref_frame,
                mode,
                drl,
                mv: MotionVector::default(),
                filter: InterpolationFilter::EightTap,
                precision: None,
                amvd: false,
                interintra: None,
                bawp: None,
            };
            let mut add_mvp = |mv: MotionVector, modes: InterModes| -> Result<()> {
                let is_global = syntax_global_model(self.syntax, modes);
                let key = (modes.ref_frame, mv);
                let mut sink = RateSink::adapting();
                if codable(
                    self.syntax
                        .price_inter_modes(leaf, InterPrediction::Single(modes), &mut sink)
                        .map_err(Into::into),
                )?
                .is_none()
                {
                    return Ok(());
                }
                match mvp_pool.iter_mut().find(|(seen, ..)| *seen == key) {
                    Some(entry) if !entry.3 && (is_global || sink.bits < entry.1) => {
                        *entry = (key, sink.bits, modes, is_global);
                    }
                    Some(_) => {}
                    None => mvp_pool.push((key, sink.bits, modes, is_global)),
                }
                Ok(())
            };
            add_mvp(mvs.global, mode(InterMode::Global, 0))?;
            for (drl, &mv) in mvs.near.iter().enumerate() {
                add_mvp(mv, mode(InterMode::Near, drl))?;
            }
            let found_pair = self.search_reference_drl(leaf, (ref_frame, &mvs), searches)?;
            let Some((found_cands, found_len)) = found_pair else {
                searched.push(None);
                continue;
            };
            let Some(motion) = self.motion else {
                searched.push(None);
                continue;
            };
            let drl_cap = self.syntax.drl_count();
            let best_new = crate::mvd_interp_search::reselect_single_drl(
                self.syntax,
                motion,
                leaf,
                rect,
                (ref_frame, &mvs),
                &found_cands[..found_len],
                drl_cap,
            )?;
            let Some((best_drl, snapped_mv, _)) = best_new else {
                searched.push(Some(found_cands[0]));
                continue;
            };
            let raw_found = if found_len > 1
                && snap_mv(
                    found_cands[0],
                    mvs.new_bases[best_drl],
                    self.syntax.mv_step(),
                ) != snapped_mv
            {
                found_cands[1]
            } else {
                found_cands[0]
            };
            searched.push(Some(raw_found));
            let modes = InterModes {
                mv: snapped_mv,
                ..mode(InterMode::New, best_drl)
            };
            let ((coded_cost, satd, mode_bits, coded), alt) =
                crate::mvd_interp_search::mvd_choice_scored(
                    self.syntax,
                    motion,
                    leaf,
                    modes,
                    raw_found,
                    (mvs.global, &mvs.near),
                    true,
                )?;
            new_pool.push((coded.mv, coded));
            if let Some((.., alt)) = alt {
                new_pool.push((alt.mv, alt));
            }
            if (self.preset.warp > 0 || self.preset.interintra || self.preset.bawp)
                && coded_cost != u64::MAX
            {
                let mut sink = RateSink::adapting();
                self.syntax
                    .price_interp_filter(leaf, InterPrediction::Single(coded), &mut sink)?;
                let rate = motion.satd_bits_cost((rect.2, rect.3), mode_bits + sink.bits);
                bases.push((satd + rate, satd, raw_found, coded));
            }
        }
        let mut best_mvp: Option<(u64, u64, InterModes)> = None;
        let k_near = match self.preset.fast_me.at(self.coder.context) {
            0 => 4,
            1 => 3,
            _ => 2,
        };
        if let Some(motion) = self.motion
            && !(self.preset.palette
                || self.coder.allow_screen_content_tools
                || self.coder.intrabc.is_some())
            && mvp_pool.len() > k_near
        {
            let dims = (rect.2, rect.3);
            let mut scored_mvp: Vec<(u64, usize)> = Vec::with_capacity(mvp_pool.len());
            for (idx, &((ref_frame, mv), bits, modes, _)) in mvp_pool.iter().enumerate() {
                let is_warp = syntax_global_warp(self.syntax, modes);
                let satd = if is_warp {
                    luma_prediction_satd(self.syntax, leaf, InterPrediction::Single(modes))?
                        .unwrap_or(u64::MAX / 2)
                } else {
                    motion.prediction_satd(
                        self.syntax,
                        &[(ref_frame, mv)],
                        InterpolationFilter::EightTap,
                        rect,
                    )?
                };
                let cost = satd.saturating_add(motion.satd_bits_cost(dims, bits));
                if modes.mode == InterMode::Near && best_mvp.is_none_or(|(bc, ..)| cost < bc) {
                    best_mvp = Some((cost, satd, modes));
                }
                scored_mvp.push((cost, idx));
            }
            crate::sort_small_by_key(&mut scored_mvp, |&(cost, _)| cost);
            let mut keep = vec![false; mvp_pool.len()];
            for (rank, &(_, idx)) in scored_mvp.iter().enumerate() {
                if rank < k_near || syntax_global_model(self.syntax, mvp_pool[idx].2) {
                    keep[idx] = true;
                }
            }
            for (idx, ((_, mv), _, modes, _)) in mvp_pool.into_iter().enumerate() {
                if keep[idx] {
                    push_choice(mv, modes, syntax_global_warp(self.syntax, modes));
                }
            }
        } else {
            if let Some(motion) = self.motion
                && self.preset.interintra
            {
                let dims = (rect.2, rect.3);
                for &((ref_frame, mv), bits, modes, _) in &mvp_pool {
                    if modes.mode == InterMode::Near {
                        let satd = motion.prediction_satd(
                            self.syntax,
                            &[(ref_frame, mv)],
                            InterpolationFilter::EightTap,
                            rect,
                        )?;
                        let cost = satd.saturating_add(motion.satd_bits_cost(dims, bits));
                        if best_mvp.is_none_or(|(bc, ..)| cost < bc) {
                            best_mvp = Some((cost, satd, modes));
                        }
                    }
                }
            }
            for ((_, mv), _, modes, _) in mvp_pool {
                push_choice(mv, modes, syntax_global_warp(self.syntax, modes));
            }
        }
        for (mv, modes) in new_pool {
            push_choice(mv, modes, false);
        }
        if self.preset.tip > 0 && self.syntax.tip_allowed(leaf)? {
            let ref_frame = self.syntax.reference_count();
            let tip = self.syntax.single_mvs(leaf, ref_frame)?;
            for (drl, &mv) in tip.near.iter().enumerate() {
                push_choice(
                    mv,
                    InterModes {
                        ref_frame,
                        mode: InterMode::Near,
                        drl,
                        mv: MotionVector::default(),
                        filter: InterpolationFilter::EightTap,
                        precision: None,
                        amvd: false,
                        interintra: None,
                        bawp: None,
                    },
                    false,
                );
            }
            if let (true, Some(motion)) = (self.preset.tip_newmv, self.motion)
                && let Some(modes) = self.tip_newmv(leaf, motion, &tip)?
            {
                push_choice(modes.mv, modes, false);
            }
        }
        crate::sort_small_by_key(&mut bases, |&(cost, ..)| cost);
        let interintra_base = bases
            .first()
            .map(|&(cost, satd, _, modes)| (cost, satd, modes));
        let mut choices: Vec<LeafChoice> = out.into_iter().map(|(_, choice)| choice).collect();
        let mvp_eligible = best_mvp
            .filter(|&(mvp_cost, ..)| {
                interintra_base.is_none_or(|(nc, ..)| mvp_cost * 16 < nc * 17)
            })
            .map(|(_, satd, base)| (satd, base));
        if self.motion.is_some() && self.preset.interintra {
            #[cfg(test)]
            let forced = FORCE_INTERINTRA.get();
            #[cfg(not(test))]
            let forced = false;
            for (satd, base) in [interintra_base.map(|(_, s, b)| (s, b)), mvp_eligible]
                .into_iter()
                .flatten()
            {
                let interintra = single_interintra_candidates(
                    self.syntax,
                    leaf,
                    self.lambda,
                    base,
                    (satd, 2),
                    (self.preset.interintra_search > 0, forced),
                )?;
                #[cfg(test)]
                if let (Some(modes), true) = (interintra[0], forced) {
                    return Ok(vec![LeafChoice::inter(InterPrediction::Single(modes))]);
                }
                choices.extend(
                    interintra
                        .into_iter()
                        .flatten()
                        .map(|modes| LeafChoice::inter(InterPrediction::Single(modes))),
                );
            }
        }
        if let (Some(motion), true) = (self.motion, self.preset.bawp) {
            self.collect_bawp_candidates(leaf, motion, &bases, &mut choices)?;
        }
        bases.truncate(match self.preset.warp {
            0 => 0,
            1 | 2 => 1,
            _ => usize::MAX,
        });
        let beat = bases.first().map_or(0, |&(cost, ..)| cost);
        let mut ii_warps = 0usize;
        for (index, &(_, _, found, modes)) in bases.iter().enumerate() {
            let Some(motion) = self.motion else { break };
            let mut warps = crate::warp::search(
                self.syntax,
                motion,
                leaf,
                (modes.ref_frame, found, beat),
                self.preset.warp,
            )?;
            if index > 0 {
                warps.truncate(1);
            }
            let mut candidates = [None; 2];
            let mut cand_len = 0usize;
            for &(.., warp) in &warps {
                if let InterPrediction::Warp(wm) = warp
                    && wm.model == WarpModel::Candidate
                    && cand_len < 2
                {
                    candidates[cand_len] = Some(wm);
                    cand_len += 1;
                }
            }
            choices.extend(warps.into_iter().map(|(.., warp)| LeafChoice::inter(warp)));
            if self.preset.warp_interintra > 0 {
                for base in candidates.into_iter().flatten() {
                    if ii_warps >= 2 {
                        break;
                    }
                    let found = self.warp_interintra_choice(leaf, motion, base)?;
                    choices.extend(found.into_iter().flatten().map(LeafChoice::inter));
                    ii_warps += 1;
                }
            }
        }
        if self.preset.compound_candidates > 0 && self.syntax.skip_mode_allowed(leaf) {
            let mut cheapest: Vec<([MotionVector; 2], Bits, InterPrediction)> = Vec::new();
            for drl in 0..self.syntax.drl_count() {
                let prediction = InterPrediction::SkipMode { drl };
                let mvs = self.syntax.inter_mvs(leaf, prediction)?;
                let mut sink = RateSink::adapting();
                self.syntax.price_inter_modes(leaf, prediction, &mut sink)?;
                match cheapest.iter_mut().find(|(seen, ..)| *seen == mvs) {
                    Some(entry) if sink.bits < entry.1 => *entry = (mvs, sink.bits, prediction),
                    Some(_) => {}
                    None => cheapest.push((mvs, sink.bits, prediction)),
                }
            }
            choices.extend(
                cheapest
                    .into_iter()
                    .map(|(.., prediction)| LeafChoice::inter(prediction)),
            );
        }
        let compound = self.compound_candidates(leaf, &searched, hme_mask)?;
        #[cfg(test)]
        if self.preset.compound_types == FORCED_COMPOUND_TYPES && !compound.is_empty() {
            return Ok(compound);
        }
        choices.extend(compound);
        Ok(choices)
    }

    /// `choice`, the leaf's winner of trial cost `cost`, refined via two-tier
    /// interpolation filter search when it is an inter leaf reading
    /// `interp_filter`. With `interp_filter_search == 1` picks the Tier-1
    /// SATD winner (with micro-polish on fractional `NEWMV`); with `2`
    /// confirms top-2 filters in full RD (`txfm` + `TCQ`/`RDOQ`).
    fn refine_filter(
        &mut self,
        leaf: &LeafBlock,
        (cost, choice): (Option<u128>, LeafChoice),
        start: &SyntaxSnapshot,
    ) -> Result<LeafChoice> {
        let Some(motion) = self.motion else {
            return Ok(choice);
        };
        let Some(prediction) = choice
            .inter_pred()
            .filter(|_| self.preset.interp_filter_search > 0)
        else {
            return Ok(choice);
        };
        let Some([first, second]) = crate::mvd_interp_search::rank_filters(
            self.syntax,
            motion,
            leaf,
            prediction,
            choice.compound_precision,
            None,
        )?
        else {
            return Ok(choice);
        };
        let c1 = LeafChoice {
            prediction: crate::tile_writer::LeafPrediction::Inter(first.3),
            ..choice
        };
        if self.preset.interp_filter_search < 2 || second.3 == first.3 {
            return Ok(c1);
        }
        let c2 = LeafChoice {
            prediction: crate::tile_writer::LeafPrediction::Inter(second.3),
            ..choice
        };
        let mut rd_of = |cand: LeafChoice| -> Result<u128> {
            if cand == choice
                && let Some(known) = cost
            {
                return Ok(known);
            }
            self.trial_cost(leaf, cand, ALL, start)
        };
        let j1 = rd_of(c1)?;
        let j2 = rd_of(c2)?;
        self.syntax.restore(start)?;
        Ok(if j2 < j1 { c2 } else { c1 })
    }

    /// The cheaper of the inter or IntraBC `choice` and `choice` with
    /// `lossless_tx_size = 1` when `leaf` of a lossless frame may code it.
    #[cold]
    #[inline(never)]
    fn lossless_tx_size(
        &mut self,
        leaf: &LeafBlock,
        choice: LeafChoice,
        start: &SyntaxSnapshot,
    ) -> Result<LeafChoice> {
        if choice.inter_pred().is_none() && choice.intrabc_modes().is_none()
            || !self.syntax.lossless_tx_size_allowed(leaf)
        {
            return Ok(choice);
        }
        let large = LeafChoice {
            lossless_tx_size: true,
            ..choice
        };
        self.best(leaf, &[choice, large], ALL, start)
    }

    /// The `candidates` of `leaf` that survive the preset's MDS0 limits by
    /// luma prediction SATD plus mode rate, in order; intra, IntraBC and
    /// palette candidates always survive. The rate counts the SATD tile
    /// side times, as the SATD kernel's Hadamard tiles scale a sample error
    /// by their side.
    fn mds0(&mut self, leaf: &LeafBlock, candidates: Vec<LeafChoice>) -> Result<Vec<LeafChoice>> {
        let explicit = StageLimits {
            budgets: self.preset.mds0_budgets.at(self.coder.context),
            light_margin: self.preset.light_leaf.at(self.coder.context),
        };
        let staged_open = explicit.keeps_all()
            && md_cache::staged_md_active(self.preset, self.coder.context)
            && !self.estimate
            && (self.preset.tcq_type_trellis
                || self.preset.cctx
                || md_cache::screen_tools_enabled(self.preset));
        let limits = if staged_open {
            StageLimits {
                budgets: md_cache::effective_mds0_budgets(self.preset, self.coder.context),
                light_margin: explicit.light_margin,
            }
        } else {
            explicit
        };
        let Some(motion) = self.motion.filter(|_| !limits.keeps_all()) else {
            return Ok(candidates);
        };
        let mut scored = Vec::with_capacity(candidates.len());
        let mut is_bawp = Vec::with_capacity(candidates.len());
        for choice in &candidates {
            let Some(prediction) = choice.inter_pred() else {
                scored.push(None);
                is_bawp.push(false);
                continue;
            };
            let cost = self.prediction_cost_with_prec(
                leaf,
                motion,
                prediction,
                choice.compound_precision,
            )?;
            scored.push(cost.map(|cost| (candidate_class(prediction), cost)));
            is_bawp.push(matches!(
                prediction,
                InterPrediction::Single(modes) if modes.bawp.is_some()
            ));
        }
        let keep = limits.survivors(&scored, &is_bawp);
        #[cfg(test)]
        if !staged_open {
            MDS0_PRUNED.set(MDS0_PRUNED.get() + keep.iter().filter(|&&keep| !keep).count());
        }
        Ok(candidates
            .into_iter()
            .zip(keep)
            .filter_map(|(choice, keep)| keep.then_some(choice))
            .collect())
    }

    /// The luma prediction SATD and mode and filter rate of the inter
    /// `prediction` at `leaf`, measured once per leaf; `None` when the leaf
    /// cannot code it.
    pub(super) fn luma_score(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
    ) -> Result<Option<(u64, Bits)>> {
        self.luma_score_with_prec(leaf, prediction, None)
    }

    /// [`Self::luma_score`] with optional explicit compound block precision.
    pub(super) fn luma_score_with_prec(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
        compound_precision: Option<u8>,
    ) -> Result<Option<(u64, Bits)>> {
        if let Some(&(_, _, satd, bits)) = self
            .scored
            .iter()
            .find(|(p, prec, ..)| *p == prediction && *prec == compound_precision)
        {
            return Ok(Some((satd, bits)));
        }
        let Some(satd) = self.prediction_satd_with_prec(leaf, prediction, compound_precision)?
        else {
            return Ok(None);
        };
        let mut sink = RateSink::adapting();
        if codable(
            self.syntax
                .price_inter_modes_with_prec(leaf, prediction, compound_precision, &mut sink)
                .map_err(Into::into),
        )?
        .is_none()
        {
            return Ok(None);
        }
        self.syntax.price_interp_filter_with_prec(
            leaf,
            prediction,
            compound_precision,
            &mut sink,
        )?;
        self.scored
            .push((prediction, compound_precision, satd, sink.bits));
        Ok(Some((satd, sink.bits)))
    }

    /// Bitmask of references that search `NEWMV` at `leaf`: `allowed` unless
    /// `preset.newmv_ref_margin` prunes further; then the two surviving
    /// references whose `GLOBALMV` and `NEARMV` candidates (`all_mvs`) score
    /// lowest in MDS0 terms, and each surviving reference within the margin,
    /// in 1/16, of the best.
    fn newmv_references(
        &mut self,
        leaf: &LeafBlock,
        all_mvs: &[SingleMvs],
        allowed: u16,
    ) -> Result<u16> {
        let (margin, is_explicit) =
            md_cache::effective_newmv_ref_margin(self.preset, self.coder.context);
        let (true, Some(motion)) = (margin != u8::MAX, self.motion) else {
            return Ok(allowed);
        };
        let count = all_mvs.len().min(16);
        let active = if allowed == u16::MAX {
            count
        } else {
            (0..count).filter(|&r| (allowed >> r) & 1 != 0).count()
        };
        if active <= 2 {
            return Ok(allowed);
        }
        let mut scores = [u64::MAX; 16];
        for (ref_frame, mvs) in all_mvs.iter().take(count).enumerate() {
            if (allowed >> ref_frame) & 1 == 0 {
                continue;
            }
            let mut best = u64::MAX;
            let mut seen = [MotionVector::default(); 16];
            let mut seen_len = 0;
            let modes = core::iter::once((mvs.global, InterMode::Global, 0)).chain(
                mvs.near
                    .iter()
                    .enumerate()
                    .map(|(drl, &mv)| (mv, InterMode::Near, drl)),
            );
            for (mv, mode, drl) in modes {
                if seen[..seen_len].contains(&mv) {
                    continue;
                }
                if seen_len < seen.len() {
                    seen[seen_len] = mv;
                    seen_len += 1;
                }
                let prediction = InterPrediction::Single(InterModes {
                    ref_frame,
                    mode,
                    drl,
                    mv: MotionVector::default(),
                    filter: InterpolationFilter::EightTap,
                    precision: None,
                    amvd: false,
                    interintra: None,
                    bawp: None,
                });
                if let Some(cost) = self.prediction_cost(leaf, motion, prediction)? {
                    best = best.min(cost);
                }
            }
            scores[ref_frame] = best;
        }
        let mut ranked = scores;
        crate::sort_small(&mut ranked[..count]);
        let (first, second) = (ranked[0], ranked[1]);
        let bound = u128::from(first) * (16 + u128::from(margin));
        let mut mask = 0u16;
        let mut pruned = 0usize;
        for (ref_frame, &score) in scores[..count].iter().enumerate() {
            if (allowed >> ref_frame) & 1 == 0 {
                continue;
            }
            if score <= second || u128::from(score) * 16 <= bound {
                mask |= 1u16 << ref_frame;
            } else {
                pruned += 1;
            }
        }
        #[cfg(test)]
        if is_explicit {
            NEWMV_PRUNED.set(NEWMV_PRUNED.get() + pruned);
        }
        #[cfg(not(test))]
        let _ = (pruned, is_explicit);
        Ok(mask)
    }
}

/// The partition tree of the superblock at `root`, searched with `preset`
/// at `lambda`, using [`select_first_pass_levels`] for PD0 guidance.
pub(crate) fn two_pass_partition(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    (preset, lambda): (&PresetParams, Lambda),
    (motion, open_loop): (Option<&MotionSearch>, &[Option<Arc<FrameMotion>>]),
    (root, reference_intra): (PartitionNode, Option<&IntraCells>),
) -> Result<PartitionTree> {
    if syntax.leaf_segment_forces_globalmv() {
        return crate::segmentation::forced_globalmv_tree(syntax, root, preset);
    }
    let mut first_pass = coder.first_pass.take();
    let presets = (preset, coder.context);
    let tree = ScreenTree::search(&mut first_pass, syntax, coder, presets, root, motion)?;
    coder.first_pass = first_pass;
    let levels = root.dimensions().ok().filter(|_| tree.is_none());
    let levels = select_first_pass_levels(
        motion.map(|_| open_loop),
        (&syntax.samples, coder.intrabc),
        levels.map(|(w, _)| (root.col4() * 4, root.row4() * 4, w)),
        (lambda, u32::from(coder.bit_depth.bits()) - 8),
        presets,
    )?;
    #[cfg(test)]
    PD0_PASSES.set(PD0_PASSES.get() + usize::from(levels.is_some()));
    guided_partition_with_open_loop(
        syntax,
        coder,
        (preset, lambda),
        (motion, open_loop),
        (root, reference_intra),
        (levels.as_ref(), tree, None),
    )
}

/// The partition tree of the superblock at `root`, searched with `preset` at
/// `lambda` in the `levels` of a first pass, along the `tree` of a screen first
/// pass, or among the best shapes of the guide of `coder`, which searches `guided` first.
pub(crate) fn guided_partition(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    (preset, lambda): (&PresetParams, Lambda),
    motion: Option<&MotionSearch>,
    (root, reference_intra): (PartitionNode, Option<&IntraCells>),
    (levels, tree, guided): (
        Option<&Levels>,
        Option<ScreenTree>,
        Option<&FastMdInputs<'_>>,
    ),
) -> Result<PartitionTree> {
    let open_loop = guided.map_or(&[][..], |inputs| inputs.open_loop);
    guided_partition_with_open_loop(
        syntax,
        coder,
        (preset, lambda),
        (motion, open_loop),
        (root, reference_intra),
        (levels, tree, guided),
    )
}

fn guided_partition_with_open_loop(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    (preset, lambda): (&PresetParams, Lambda),
    (motion, open_loop): (Option<&MotionSearch>, &[Option<Arc<FrameMotion>>]),
    (root, reference_intra): (PartitionNode, Option<&IntraCells>),
    (levels, tree, guided): (
        Option<&Levels>,
        Option<ScreenTree>,
        Option<&FastMdInputs<'_>>,
    ),
) -> Result<PartitionTree> {
    let mut scratch = core::mem::take(&mut coder.trial_scratch);
    scratch.clear();
    if preset.tx_partition_search.at(coder.context) {
        coder.types.get_or_insert_default().clear()?;
    }
    let mut memo = core::mem::take(&mut scratch.memo);
    let mut trial = TrialCoder::with_scratch(syntax, coder, preset, lambda, motion, scratch);
    trial.reference_intra = reference_intra;
    trial.tree = tree;
    trial.open_loop = open_loop;
    trial.estimate = estimate_search::uses_estimate(preset, trial.syntax, trial.coder);
    let context = trial.coder.context;
    let alone_only =
        trial.estimate || trial.tree.is_some() || md_cache::staged_md_active(preset, context);
    let result = trial.search_shapes(root, (levels, guided), !alone_only, &mut memo);
    trial.parts().end_tasks();
    let mut scratch = trial.into_scratch();
    scratch.memo = memo;
    coder.trial_scratch = scratch;
    Ok(result?.0)
}

/// The luma rectangle `(x, y, width, height)` of `leaf`.
pub(crate) fn leaf_rect(leaf: &LeafBlock) -> Result<(usize, usize, usize, usize)> {
    let (w, h) = leaf.dimensions()?;
    Ok((leaf.col4() * 4, leaf.row4() * 4, w, h))
}

/// Sorts `ranked` by the SATD, lowest first; ties keep their order. Each
/// closure given to a sort makes a copy of the sort, so all callers share one.
fn sort_by_satd(ranked: &mut [(u64, IntraModes)]) {
    crate::sort_small_by_key(ranked, |&(satd, _)| satd);
}

/// The [`CandidateClass`] of `prediction`.
fn candidate_class(prediction: InterPrediction) -> CandidateClass {
    match prediction {
        InterPrediction::Single(modes) if modes.mode != InterMode::New => CandidateClass::Mvp,
        InterPrediction::SkipMode { .. } => CandidateClass::Mvp,
        InterPrediction::Single(_) | InterPrediction::Warp(_) => CandidateClass::Newmv,
        InterPrediction::Compound(_) => CandidateClass::Compound,
    }
}

/// `Some` result, `None` for a candidate the leaf cannot code.
pub(crate) fn codable<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(TileWriterError::Syntax(EncoderSyntaxError::Unsupported(_))) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The SATD of the decoder's luma prediction of `prediction` at `leaf`, `None`
/// where the leaf cannot code it.
pub(crate) fn luma_prediction_satd(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    prediction: InterPrediction,
) -> Result<Option<u64>> {
    codable(
        syntax
            .luma_prediction_satd(leaf, prediction)
            .map_err(Into::into),
    )
}

/// The key of the position and the size of `node`.
pub(crate) fn node_hash(node: PartitionNode) -> u64 {
    let (w, h) = node.dimensions().unwrap_or_default();
    (node.row4() as u64) << 40 | (node.col4() as u64) << 16 | (w as u64) << 8 | h as u64
}

impl Hash for PartitionNode {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(node_hash(*self));
    }
}

/// Whether `tree` can be coded again after other blocks. One with an IntraBC leaf always can only
/// in a frame without the local area, whose vectors depend on what is coded before the leaf.
pub(crate) fn replays(syntax: &IntraTileSyntax, tree: &PartitionTree) -> bool {
    !syntax.intrabc_local_area()
        || tree.count_leaves(&|choice: &LeafChoice| choice.intrabc_modes().is_some()) == 0
}

/// Records the partitions of a coded luma tree into `luma`, or clears it when `None`.
pub(crate) fn follow_luma(
    syntax: &IntraTileSyntax,
    luma: &mut FastMap<u64, Partition>,
    tree: Option<(PartitionNode, &PartitionTree)>,
) -> Result<()> {
    fn record(
        syntax: &IntraTileSyntax,
        luma: &mut FastMap<u64, Partition>,
        node: PartitionNode,
        tree: &PartitionTree,
    ) -> Result<()> {
        match tree {
            PartitionTree::Split { kind, children } => {
                luma.insert(node_hash(node), *kind);
                for (child, subtree) in syntax.children(node, *kind)?.into_iter().zip(children) {
                    record(syntax, luma, child, subtree)?;
                }
            }
            PartitionTree::Leaf(_) => {
                luma.insert(node_hash(node), Partition::None);
            }
            _ => {}
        }
        Ok(())
    }
    luma.clear();
    if let Some((root, tree)) = tree {
        record(syntax, luma, root, tree)?;
    }
    Ok(())
}

/// Codable partitions of `node`, merged against `luma` on SDP chroma nodes
/// when `sdp_chroma_search == 0`.
pub(crate) fn allowed_partitions(
    syntax: &IntraTileSyntax,
    node: PartitionNode,
    luma: &FastMap<u64, Partition>,
    sdp_chroma_search: u8,
) -> Result<Candidates<PartitionNode>> {
    let options = syntax.partition_options(node)?;
    if let Some(implied) = options.implied().filter(|&p| options.allows(p)) {
        let children = match implied {
            Partition::None => Vec::new(),
            _ => syntax.children(node, implied)?,
        };
        return Ok(vec![(implied, children)]);
    }
    let mut allowed = Vec::with_capacity(PARTITIONS.len());
    for partition in PARTITIONS.into_iter().filter(|&p| options.allows(p)) {
        if let Some(children) = codable_children(syntax, node, partition)? {
            allowed.push((partition, children));
        }
    }
    if node.is_chroma_part() && !luma.is_empty() && sdp_chroma_search == 0 {
        let luma_part = luma.get(&node_hash(node)).copied();
        let merges = |&(p, _): &(Partition, _)| p == Partition::None || Some(p) == luma_part;
        if allowed.iter().any(merges) {
            allowed.retain(merges);
        }
    }
    Ok(allowed)
}

/// Trial rate of coding `region_type` at `node` after `partition`, or `None`.
pub(crate) fn region_rate(
    syntax: &mut IntraTileSyntax,
    node: PartitionNode,
    partition: Partition,
    intra: bool,
) -> Result<Option<Bits>> {
    if !syntax.codes_region_type(node, partition)? {
        return Ok(None);
    }
    let mut sink = RateSink::adapting();
    syntax.write_region_type(node, partition, intra, &mut sink)?;
    Ok(Some(sink.bits))
}

impl PartitionSearch for TrialCoder<'_, '_> {
    fn replays(&self, tree: &PartitionTree) -> bool {
        replays(self.syntax, tree)
    }

    fn preferred_nsq(&self, node: PartitionNode) -> Result<Option<Partition>> {
        let (w, h) = self.block_log2(node)?;
        if node.is_chroma_part() || w.max(h) > 6 || w.min(h) < 3 || w.abs_diff(h) > 2 {
            return Ok(None);
        }
        let (x, y) = self.origin(node);
        let rect = (x, y, 1 << w, 1 << h);
        let [rows, cols] = self.syntax.samples.luma_line_variances(rect)?;
        let least = 4u64 << (2 * (w + h));
        Ok(if rows > cols.saturating_mul(2) && rows > least {
            Some(Partition::Horz)
        } else if cols > rows.saturating_mul(2) && cols > least {
            Some(Partition::Vert)
        } else {
            None
        })
    }

    type Node = PartitionNode;
    type Saved = SyntaxSnapshot;
    type Error = TileWriterError;

    fn context(&self) -> crate::preset::PresetContext {
        self.coder.context
    }

    fn in_frame(&self, node: PartitionNode) -> bool {
        self.syntax.in_frame(node)
    }

    fn sdp_roots(&self, node: PartitionNode) -> Option<(PartitionNode, PartitionNode)> {
        self.syntax.sdp_roots(node)
    }

    fn partitions(&self, node: PartitionNode) -> Result<Candidates<PartitionNode>> {
        let mut allowed =
            allowed_partitions(self.syntax, node, &self.luma, self.preset.sdp_chroma_search)?;
        if let Some(tree) = self.tree.as_ref().filter(|_| !node.is_chroma_part()) {
            let keep = [tree.partition(node), Partition::None]
                .iter()
                .find_map(|kind| allowed.iter().position(|(allowed, _)| allowed == kind));
            allowed.swap(0, keep.unwrap_or(0));
            allowed.truncate(1);
        }
        Ok(allowed)
    }

    fn follow_luma(&mut self, luma: Option<(PartitionNode, &PartitionTree)>) -> Result<()> {
        follow_luma(self.syntax, &mut self.luma, luma)
    }

    fn children(&self, node: PartitionNode, partition: Partition) -> Result<Vec<PartitionNode>> {
        Ok(self.syntax.children(node, partition)?)
    }

    fn block_log2(&self, node: PartitionNode) -> Result<(u32, u32)> {
        let (w, h) = node.dimensions()?;
        Ok((w.ilog2(), h.ilog2()))
    }

    fn origin(&self, node: PartitionNode) -> (usize, usize) {
        (node.col4() * 4, node.row4() * 4)
    }

    fn evaluate_leaf(&mut self, node: PartitionNode) -> Result<(RdCost, LeafChoice)> {
        if self
            .coder
            .cancel
            .is_some_and(crate::cancel::CancelToken::is_cancelled)
        {
            return Err(TileWriterError::Cancelled);
        }
        self.find_leaf(node)
    }

    fn try_code_leaf(&mut self, node: PartitionNode, choice: LeafChoice) -> Result<Option<RdCost>> {
        codable(self.code_leaf(node, choice))
    }

    fn code_leaf(&mut self, node: PartitionNode, choice: LeafChoice) -> Result<RdCost> {
        let code = |this: &mut Self| Ok(((this.code_choice(node, choice)?, choice), false));
        let ((cost, _), _) = self.code_named(node, LeafInput::Choice(choice), code)?;
        Ok(cost)
    }

    fn partition_rate(&mut self, node: PartitionNode, partition: Partition) -> Result<Bits> {
        let mut sink = RateSink::adapting();
        Walk::trial(self.syntax, &mut sink).write_partition(node, partition)?;
        Ok(sink.bits)
    }

    fn codes_region_type(&self, node: PartitionNode, partition: Partition) -> Result<bool> {
        Ok(self.syntax.codes_region_type(node, partition)?)
    }

    fn region_rate(
        &mut self,
        node: PartitionNode,
        partition: Partition,
        intra: bool,
    ) -> Result<Option<Bits>> {
        region_rate(self.syntax, node, partition, intra)
    }

    fn region_children(
        &self,
        node: PartitionNode,
        partition: Partition,
    ) -> Result<(Vec<PartitionNode>, PartitionNode)> {
        Ok(self.syntax.region_children(node, partition)?)
    }

    fn save(
        &mut self,
        node: PartitionNode,
        start: Option<&SyntaxSnapshot>,
    ) -> Result<SyntaxSnapshot> {
        Ok(match start {
            Some(start) => self.syntax.snapshot_since(start, node)?,
            None => self.syntax.snapshot(node)?,
        })
    }

    fn restore(&mut self, saved: &SyntaxSnapshot) -> Result<()> {
        Ok(self.syntax.restore(saved)?)
    }

    fn leaf_coded(&self) -> bool {
        self.coded
    }

    fn admits(&self, node: PartitionNode, partition: Partition) -> bool {
        self.guide.admits(node, partition)
    }

    fn trace_partition(
        &mut self,
        node: PartitionNode,
        partition: Partition,
        cost: Option<RdCost>,
        outcome: PartitionOutcome,
    ) -> Option<usize> {
        let trace = self.coder.trace.as_mut()?;
        trace.partition_trial(node, partition, cost, self.lambda, outcome)
    }

    fn trace_selected(&mut self, trial: usize) {
        if let Some(trace) = &mut self.coder.trace {
            trace.select_partition(trial);
        }
    }

    fn traces(&self) -> bool {
        self.coder.trace.is_some()
    }

    fn is_chroma_node(&self, node: PartitionNode) -> bool {
        node.is_chroma_part()
    }

    fn samples(&self) -> Option<&crate::encoder_syntax::Samples> {
        Some(&self.syntax.samples)
    }

    fn region_rescue_candidate(
        &self,
        node: PartitionNode,
        _partition: Partition,
        split: Option<(&PartitionTree, RdCost)>,
        lambda: Lambda,
    ) -> bool {
        region_rescue_candidate(self.syntax, self.coder.subsampling, node, split, lambda)
    }

    fn allows_none_breakout(&self, node: PartitionNode) -> bool {
        allows_none_breakout(self.open_loop, node)
    }
}

impl<'b> SharesShapes<'b> for TrialCoder<'_, 'b> {
    fn parts(&mut self) -> ShapeParts<'_, 'b> {
        let reuse = self.preset.leaf_reuse.at(self.coder.context);
        ShapeParts {
            syntax: self.syntax,
            coder: self.coder,
            leaves: &mut self.leaves,
            luma: &self.luma,
            costs: None,
            reuse,
            least: 0,
            search: &mut self.shape_search,
        }
    }
}

impl TrialCoder<'_, '_> {
    /// Codes `node` as one leaf with `choice`.
    fn code_choice(&mut self, node: PartitionNode, choice: LeafChoice) -> Result<RdCost> {
        let leaf = self.syntax.leaf(node)?;
        let code = |this: &mut Self| {
            if this.kept.is_some() {
                let mut kept = FrameDecisions::default();
                let cost = this.coded_trial(&leaf, choice, ALL, Some(&mut kept));
                this.kept = Some(kept);
                return cost;
            }
            this.coder.scalar = !this.preset.tcq_search_trellis;
            let prev_pt = core::mem::replace(
                &mut this.coder.partition_trial,
                !this.preset.rdoq_every_type,
            );
            let cost = this.trial(&leaf, choice, ALL);
            this.coder.partition_trial = prev_pt;
            this.coder.scalar = false;
            cost
        };
        self.at_leaf_lambda(&leaf, code, |cost| cost)
    }

    /// Runs `code` at the lambda of `leaf` and puts its `cost` on the scale of
    /// the lambda of the superblock. A call inside another one for the same
    /// leaf changes nothing.
    fn at_leaf_lambda<T>(
        &mut self,
        leaf: &LeafBlock,
        code: impl FnOnce(&mut Self) -> Result<T>,
        cost: impl FnOnce(&mut T) -> &mut RdCost,
    ) -> Result<T> {
        let outer = self.lambda;
        crate::tile_writer::ResidualCoder::start_leaf(self.coder, leaf)?;
        self.lambda = self.coder.lambda;
        let result = code(self);
        let own = core::mem::replace(&mut self.lambda, outer);
        self.coder.set_quantizer(self.coder.qindex, outer);
        let mut result = result?;
        let cost = cost(&mut result);
        *cost = cost.weighted(own, outer);
        Ok(result)
    }

    /// Scores the cheapest zero-MVD inter candidates (`SkipMode` DRL 0, plus
    /// `GLOBALMV` and `NEARMV` DRL 0 on the first active non-BRU reference)
    /// and returns the coded leaf early when the best candidate passes the
    /// QP-scaled SATD pre-check, codes zero residual coefficients across all
    /// planes, and stays within `(level / 64) * lambda` distortion per luma
    /// sample.
    #[cold]
    #[inline(never)]
    fn try_early_skip_breakout(
        &mut self,
        node: PartitionNode,
        leaf: &LeafBlock,
        start: &SyntaxSnapshot,
        level: u8,
    ) -> Result<Option<(RdCost, LeafChoice)>> {
        #[cfg(test)]
        if self.preset.compound_types == FORCED_COMPOUND_TYPES
            || FORCE_INTERINTRA.get()
            || FORCE_INTRABC.get()
        {
            return Ok(None);
        }
        let (w, h) = leaf.dimensions()?;
        let samples = u128::from(w as u64 * h as u64);
        let tile = crate::kernels::satd_tile(w, h);
        let lambda_q16 = u128::from(self.lambda.sse_per_bit_q16());
        let sad_lambda_q8 = self.lambda.sse_per_bit_q16().isqrt();
        let mut best: Option<(u64, u64, InterPrediction)> = None;
        let mut consider = |this: &mut Self, prediction: InterPrediction| -> Result<()> {
            if let Some((satd, bits)) = this.luma_score(leaf, prediction)? {
                let score = satd + tile * ((bits.0 * sad_lambda_q8) >> 16);
                if best.is_none_or(|(best_score, ..)| score < best_score) {
                    best = Some((score, satd, prediction));
                }
            }
            Ok(())
        };
        if self.preset.compound_candidates > 0 && self.syntax.skip_mode_allowed(leaf) {
            consider(self, InterPrediction::SkipMode { drl: 0 })?;
        }
        let bru_ref = self.syntax.bru_ref();
        if let Some(ref_frame) =
            (0..self.syntax.reference_count()).find(|&ref_frame| bru_ref != Some(ref_frame))
        {
            let mvs = self.syntax.single_mvs(leaf, ref_frame)?;
            let global = InterModes {
                ref_frame,
                mode: InterMode::Global,
                drl: 0,
                mv: MotionVector::default(),
                filter: InterpolationFilter::EightTap,
                precision: None,
                amvd: false,
                interintra: None,
                bawp: None,
            };
            consider(self, InterPrediction::Single(global))?;
            if let Some(&near_mv) = mvs.near.first()
                && near_mv != mvs.global
            {
                consider(
                    self,
                    InterPrediction::Single(InterModes {
                        mode: InterMode::Near,
                        ..global
                    }),
                )?;
            }
        }
        let Some((_, satd, prediction)) = best else {
            return Ok(None);
        };
        let satd_limit_q8 = (u128::from(level) * lambda_q16).isqrt();
        if (u128::from(satd) << 12) > u128::from(tile) * samples * satd_limit_q8 {
            return Ok(None);
        }
        let choice = LeafChoice::inter(prediction);
        let cost = self.code_choice(node, choice)?;
        if !self.coded
            && (u128::from(cost.distortion) << 22) <= u128::from(level) * lambda_q16 * samples
        {
            #[cfg(test)]
            SKIP_EARLY_BREAKOUTS.set(SKIP_EARLY_BREAKOUTS.get() + 1);
            return Ok(Some((cost, choice)));
        }
        self.syntax.set_scalar_trial(false);
        self.syntax.restore(start)?;
        Ok(None)
    }

    /// RD-chooses the intra choice of the leaf, then compares it with the
    /// inter candidates over all planes, then codes the whole leaf.
    fn search_leaf(&mut self, node: PartitionNode) -> Result<(RdCost, LeafChoice)> {
        let leaf = self.syntax.leaf(node)?;
        let start = self.save(node, None)?;
        if leaf.is_chroma_part() {
            let choice = self.chroma_choice(&leaf, &start)?;
            return Ok((self.code_choice(node, choice)?, choice));
        }
        self.scored.clear();
        let (w, h) = leaf.dimensions()?;
        let inter = self.syntax.inter_allowed(&leaf) && (self.preset.large_inter || w.max(h) <= 64);
        if inter {
            let level = self.preset.skip_early_breakout.at(self.coder.context);
            if level > 0
                && let Some(early) = self.try_early_skip_breakout(node, &leaf, &start, level)?
            {
                return Ok(early);
            }
        }
        let staged = md_cache::staged_md_active(self.preset, self.coder.context);
        let use_mode_cache = staged;
        #[cfg(test)]
        let test_forced = self.preset.compound_types == FORCED_COMPOUND_TYPES;
        #[cfg(not(test))]
        let test_forced = false;
        if use_mode_cache
            && !test_forced
            && let Some(cached) = self.modes.get(&leaf)
        {
            let mut snapshot = [None; 3];
            for (dst, &src) in snapshot.iter_mut().zip(cached) {
                *dst = src;
            }
            let mut candidates = Vec::with_capacity(5);
            let vectors = self.syntax.intrabc_vectors(&leaf);
            for choice in snapshot.into_iter().flatten() {
                if choice.inter_pred().is_some() && !inter {
                    continue;
                }
                if let Some(ibc) = choice.intrabc_modes() {
                    if let Some(ref vecs) = vectors
                        && vecs.valid(ibc.bv)
                        && (!ibc.morph
                            || (self.syntax.intrabc_morph_coded() && vecs.morph_valid(ibc.bv)))
                    {
                        candidates.push(choice);
                    }
                    continue;
                }
                if choice.inter_pred().is_none() && !self.syntax.intra_allowed(&leaf) {
                    continue;
                }
                candidates.push(choice);
            }
            if inter && self.syntax.skip_mode_allowed(&leaf) && self.preset.compound_candidates > 0
            {
                let skip = LeafChoice::inter(InterPrediction::SkipMode { drl: 0 });
                if !candidates.contains(&skip) {
                    candidates.push(skip);
                }
            }
            #[cfg(test)]
            if FORCE_INTRABC.get() && candidates.iter().any(|c| c.intrabc_modes().is_some()) {
                candidates.retain(|c| c.intrabc_modes().is_some());
            }
            if !candidates.is_empty() {
                let scored = self.best_scored(&leaf, &candidates, ALL, &start)?;
                let choice = self.refine_filter(&leaf, scored, &start)?;
                let choice = self.uneven_split(&leaf, choice, &start)?;
                let choice = if self.preset.lossless_inter_tx == 2 {
                    self.lossless_tx_size(&leaf, choice, &start)?
                } else {
                    choice
                };
                return Ok((self.code_choice(node, choice)?, choice));
            }
        }
        let mut candidates = Vec::new();
        let skip_intra = inter
            && self.reference_intra.is_some_and(|cells| {
                leaf_rect(&leaf).is_ok_and(|rect| !cells.near(rect, self.preset.ref_intra_margin))
            });
        #[cfg(test)]
        INTRA_SKIPPED
            .set(INTRA_SKIPPED.get() + usize::from(self.syntax.intra_allowed(&leaf) && skip_intra));
        let mut inter_choices = if inter {
            self.inter_candidates(&leaf)?
        } else {
            Vec::new()
        };
        if self.syntax.intra_allowed(&leaf) && !skip_intra {
            let gate = self.intra_gate(&leaf, &inter_choices)?;
            let cross_gate = if gate.is_none()
                && staged
                && !self.syntax.dpcm_allowed()
                && self.preset.intra_gate.at(self.coder.context) == u8::MAX
                && let Some(motion) = self.motion
            {
                let mut best: Option<u64> = None;
                for choice in &inter_choices {
                    let Some(prediction) = choice.inter_pred() else {
                        continue;
                    };
                    if let Some(cost) = self.prediction_cost_with_prec(
                        &leaf,
                        motion,
                        prediction,
                        choice.compound_precision,
                    )? {
                        best = Some(best.map_or(cost, |b| b.min(cost)));
                    }
                }
                best.map(|b| b.saturating_add(b / 2))
            } else {
                None
            };
            candidates.extend(self.intra_choice(node, &leaf, &start, gate, cross_gate)?);
        }
        crate::intrabc::intrabc_choices(
            self.syntax,
            self.coder,
            &leaf,
            (
                self.preset.intrabc_small,
                self.preset.intrabc_subpel,
                self.preset.intrabc_morph,
                self.preset.intrabc_drl,
            ),
            self.lambda,
            &mut candidates,
        )?;
        if inter {
            #[cfg(test)]
            if self.preset.compound_types == FORCED_COMPOUND_TYPES
                && inter_choices
                    .iter()
                    .any(|c| matches!(c.inter_pred(), Some(InterPrediction::Compound(_))))
                || FORCE_INTERINTRA.get()
                    && inter_choices.iter().any(|c| {
                        matches!(c.inter_pred(), Some(InterPrediction::Single(s)) if s.interintra.is_some())
                    })
            {
                candidates.clear();
            }
            candidates.append(&mut inter_choices);
        }
        #[cfg(test)]
        if FORCE_INTRABC.get() && candidates.iter().any(|c| c.intrabc_modes().is_some()) {
            candidates.retain(|c| c.intrabc_modes().is_some());
        }
        let candidates = self.mds0(&leaf, candidates)?;
        let scored = self.best_scored(&leaf, &candidates, ALL, &start)?;
        let choice = self.refine_filter(&leaf, scored, &start)?;
        let choice = self.uneven_split(&leaf, choice, &start)?;
        let choice = if self.preset.lossless_inter_tx == 2 {
            self.lossless_tx_size(&leaf, choice, &start)?
        } else {
            choice
        };
        if use_mode_cache && !test_forced {
            self.modes.record(&leaf, &candidates, choice);
        }
        Ok((self.code_choice(node, choice)?, choice))
    }
}

#[cfg(test)]
impl TrialCoder<'_, '_> {
    /// Records `choice` as the searched choice of `leaf`.
    pub(crate) fn remember_leaf(&mut self, leaf: LeafBlock, choice: LeafChoice) {
        self.parts().keep_leaf(&leaf, choice);
    }
}

#[path = "compound_search.rs"]
mod compound_search;
#[cfg(test)]
pub(crate) use compound_search::{
    COMPOUND_DEDUP_REPLACED, SAME_REF_PARTNER_STATS, TYPED_DROPPED, TYPED_REFINED, TYPED_UNITS,
};
pub(crate) use compound_search::{choose_opfl_refine_type, opfl_refs_allowed};
#[path = "estimate_search.rs"]
pub(crate) mod estimate_search;
#[path = "interintra_search.rs"]
mod interintra_search;
pub(crate) use interintra_search::{
    search_bawp, single_interintra_candidates, warp_interintra_candidates,
};
#[path = "leaf_refine.rs"]
mod leaf_refine;
pub(crate) use leaf_refine::refine_tree;
#[path = "tip_search.rs"]
mod tip_search;
#[cfg(test)]
pub(crate) use tip_search::TIP_NEWMV_ON_NEAR;
pub(crate) use tip_search::tip_newmv_search;
#[path = "md_cache.rs"]
pub(crate) mod md_cache;
#[path = "md_intra.rs"]
mod md_intra;
#[path = "par_md.rs"]
mod par_md;
pub(crate) use par_md::TrialWorkers;
#[path = "leaf_reuse.rs"]
mod leaf_reuse;
use leaf_reuse::LeafInput;
pub(crate) use leaf_reuse::SearchedLeaves;
#[path = "shape_search.rs"]
mod shape_search;
pub(crate) use shape_search::{Bound, Fork, ShapeSearch};
#[path = "shape_guide.rs"]
mod shape_guide;
pub(crate) use shape_guide::Guide;
#[path = "shape_tasks.rs"]
mod shape_tasks;
pub(crate) use shape_tasks::{ShapeParts, SharesShapes, run_search};
