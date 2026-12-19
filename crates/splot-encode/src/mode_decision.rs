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

use core::ops::Range;
use std::collections::HashMap;
use std::sync::Arc;

use crate::encoder_syntax::{
    ChromaMode, Dip, Dpcm, EncoderSyntaxError, INTERP_FILTERS, IntraMode, IntraModes,
    IntraTileSyntax, JMVD_AMVD_SCALE_MODES, LeafBlock, MAX_CFL_ALPHA, Mrl, PALETTE_COLORS,
    PartitionNode, SingleMvs, SyntaxSnapshot, TxPartition, WarpModel, tx_log2,
};
use splot_recon::InterpolationFilter;

use crate::coded_state::IntraCells;
use crate::hme::FrameMotion;
use crate::intra_frame::codable_children;
use crate::intra_frame::{PaddedSource, SourceResidualCoder};
use crate::kernels::{BlockDims, kernels};
use crate::motion_search::MotionSearch;
use crate::preset::PresetParams;
use crate::rd::coeff_rate::RateSink;
use crate::rd::partition::{
    PartitionMemo, PartitionSearch, first_pass_levels, search_guided_with_memo,
};
use crate::rd::stages::{CandidateClass, StageLimits};
use crate::rd::{Bits, Lambda, RdCost};
use crate::tile_writer::{
    CompoundMode, CompoundModes, CompoundType, INTRA_MODES, InterMode, InterModes, InterPrediction,
    LeafChoice, MotionVector, PARTITIONS, Partition, PartitionTree, Result, TileWriterError, Walk,
    bracket_mv, snap_mv, snap_prediction,
};
use crate::trace::{ModeOutcome, PartitionOutcome, SearchTrace};

/// The largest `|AngleDeltaY|` (§ 5.20.5.5).
const MAX_ANGLE_DELTA: i8 = 3;
/// The four orthogonal unit steps tried when MVD sign derivation rejects a
/// lattice vector (§ 5.20.7.13).
const SIGN_PARITY_STEPS: [(i32, i32); 4] = [(0, 1), (0, -1), (1, 0), (-1, 0)];
/// The best directional modes of the luma shortlist whose MRL lines are ranked.
const MRL_MODES: usize = 2;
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
    /// Memoized trees that this thread searched again instead of replaying.
    pub(crate) static SKIPPED_REPLAYS: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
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
    /// `NEAR_NEARMV` DRL pairs whose batched vectors were checked on this
    /// thread.
    pub(crate) static NEAR_NEAR_CHECKED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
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
/// The compound shortlist prices the syntax of this many times as many of
/// its lowest-SATD candidates as it keeps.
const PRICED_COMPOUND_SHARE: usize = 2;
/// One luma sample in `1/8` units.
const FULL_PEL: i32 = 8;
/// Luma planes, chroma planes, and all planes of a leaf trial.
const LUMA: Range<usize> = 0..1;
const CHROMA: Range<usize> = 1..3;
const ALL: Range<usize> = 0..3;

/// Per-superblock scratch buffers reused across [`TrialCoder`] runs in a tile.
#[derive(Default)]
pub(crate) struct TrialScratch {
    luma: HashMap<u64, Partition>,
    compound: compound_search::CompoundScratch,
    scored: Vec<(InterPrediction, u64, Bits)>,
    samples: Vec<u16>,
    leaves: HashMap<(usize, usize, usize), Vec<(LeafBlock, LeafChoice)>>,
    memo: PartitionMemo<PartitionNode>,
}

/// Codes partition and leaf trials into the facade of one superblock search.
pub(crate) struct TrialCoder<'a, 'b> {
    syntax: &'a mut IntraTileSyntax,
    coder: &'a mut SourceResidualCoder<'b>,
    preset: &'a PresetParams,
    lambda: Lambda,
    motion: Option<&'a MotionSearch>,
    /// The partition of each node of the coded luma tree, by key, while a
    /// chroma tree is searched.
    luma: HashMap<u64, Partition>,
    compound: compound_search::CompoundScratch,
    /// The luma prediction SATD and mode and filter rate of the inter
    /// candidates of the current leaf whose search measured them.
    scored: Vec<(InterPrediction, u64, Bits)>,
    /// The samples of one transform block, reused across blocks.
    samples: Vec<u16>,
    /// The intra cells of the primary reference: a leaf that can code inter
    /// and has none near skips the intra search.
    pub(crate) reference_intra: Option<&'a IntraCells>,
    /// Whether the last trial coded a nonzero coefficient.
    coded: bool,
    /// Whether trials estimate the residual (`preset.estimate_residual`).
    estimate: bool,
    /// The choice of each leaf searched so far, by position and block size:
    /// a partition path that reaches the same block again may code it
    /// (`preset.leaf_reuse`).
    leaves: HashMap<(usize, usize, usize), Vec<(LeafBlock, LeafChoice)>>,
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
            compound: scratch.compound,
            scored: scratch.scored,
            samples: scratch.samples,
            reference_intra: None,
            coded: true,
            estimate: false,
            leaves: scratch.leaves,
        }
    }

    fn into_scratch(self) -> TrialScratch {
        TrialScratch {
            luma: self.luma,
            compound: self.compound,
            scored: self.scored,
            samples: self.samples,
            leaves: self.leaves,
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
        let mut sink = RateSink::adapting();
        let mut walk = Walk::trial(self.syntax, &mut sink);
        let blocks = walk.write_leaf(leaf, choice, self.coder, planes.clone())?;
        self.coded = walk.coded;
        let mut distortion = 0;
        for tx in blocks.iter().filter(|tx| planes.contains(&tx.plane)) {
            self.syntax.reconstruction_into(tx, &mut self.samples)?;
            distortion += self.coder.source.sse(tx, &self.samples)?;
            if self.preset.psy_rd > 0 && tx.plane == 0 {
                distortion += self
                    .coder
                    .source
                    .ac_loss(tx, &self.samples, self.preset.psy_rd)?;
            }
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
                self.syntax.predict_into(index, &mut self.samples)?;
                *slot += self.coder.source.satd(tx, &self.samples)?;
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
    fn shortlist(&self, mut ranked: Vec<(u64, IntraModes)>) -> Vec<LeafChoice> {
        ranked.sort_by_key(|&(satd, _)| satd);
        let budget = self.preset.intra_modes.at(self.coder.context);
        ranked.truncate(usize::from(budget.max(1)));
        ranked
            .into_iter()
            .map(|(_, modes)| LeafChoice::largest(modes))
            .collect()
    }

    /// The luma shortlist: every mode without an angle delta, then the angle
    /// deltas of the shortlisted directional modes; then the
    /// `preset.mrl_trials` MRL lines of the [`MRL_MODES`] best directional
    /// modes with the lowest SATD, appended so they displace no line-0 mode.
    /// With a `gate` only the [`GATE_MODES`] are ranked, and the list is empty
    /// when the lowest SATD exceeds the gate.
    fn luma_shortlist(&mut self, leaf: &LeafBlock, gate: Option<u64>) -> Result<Vec<LeafChoice>> {
        let modes: &[IntraMode] = if gate.is_some() {
            &estimate_search::GATE_MODES
        } else {
            &INTRA_MODES
        };
        let base = modes.iter().map(|&y_mode| IntraModes {
            y_mode,
            ..IntraModes::DC
        });
        let mut ranked = Vec::with_capacity(INTRA_MODES.len());
        self.rank(leaf, base, LUMA, &mut ranked)?;
        ranked.sort_by_key(|&(satd, _)| satd);
        if let (Some(gate), Some(&(satd, _))) = (gate, ranked.first())
            && satd > gate
        {
            return Ok(Vec::new());
        }
        let budget = usize::from(self.preset.intra_modes.at(self.coder.context).max(1));
        let mut directional = [IntraModes::DC; INTRA_MODES.len()];
        let mut dir_len = 0;
        for &(_, modes) in ranked.iter().take(budget) {
            if modes.y_mode.is_directional() {
                directional[dir_len] = modes;
                dir_len += 1;
            }
        }
        let deltas = directional[..dir_len].iter().copied().flat_map(|modes| {
            (-MAX_ANGLE_DELTA..=MAX_ANGLE_DELTA)
                .filter(|&delta| delta != 0)
                .map(move |angle_delta| IntraModes {
                    angle_delta,
                    ..modes
                })
        });
        self.rank(leaf, deltas, LUMA, &mut ranked)?;
        let angular = self.preset.dip.then(|| {
            ranked
                .iter()
                .filter(|(_, modes)| modes.y_mode.is_directional())
                .map(|&(satd, _)| satd)
                .min()
        });
        let mut shortlist = self.shortlist(ranked);
        if let Some(Some(angular)) = angular {
            shortlist.extend(self.dip_candidate(leaf, angular)?);
        }
        if self.preset.mrl_trials > 0 {
            let blend = leaf.dimensions()? != (4, 4); // § 7.13.2.7 `not4x4`
            let mut dir = [IntraModes::DC; MRL_MODES];
            let mut dir_len = 0;
            for choice in &shortlist {
                if choice.modes.y_mode.is_directional() {
                    dir[dir_len] = choice.modes;
                    dir_len += 1;
                    if dir_len == MRL_MODES {
                        break;
                    }
                }
            }
            let lines = dir[..dir_len].iter().copied().flat_map(|modes| {
                MRL_LINES
                    .into_iter()
                    .filter(move |mrl| blend || !mrl.secondary)
                    .map(move |mrl| IntraModes { mrl, ..modes })
            });
            let mut ranked = Vec::with_capacity(dir_len * MRL_LINES.len());
            self.rank(leaf, lines, LUMA, &mut ranked)?;
            ranked.sort_by_key(|&(satd, _)| satd);
            ranked.truncate(usize::from(self.preset.mrl_trials));
            shortlist.extend(
                ranked
                    .into_iter()
                    .map(|(_, modes)| LeafChoice::largest(modes)),
            );
        }
        Ok(shortlist)
    }

    /// The DIP predictions of `leaf` with the lowest SATD: one, when it beats
    /// the best angular SATD `angular`, or the preset's `dip_trials` best
    /// when it asks for more than one.
    fn dip_candidate(&mut self, leaf: &LeafBlock, angular: u64) -> Result<Vec<LeafChoice>> {
        if !self.syntax.dip_allowed(leaf, IntraModes::DC) {
            return Ok(Vec::new());
        }
        let modes = self.syntax.dip_modes()?;
        let candidates = (0..modes).flat_map(|mode| {
            [false, true].map(|transpose| IntraModes {
                dip: Some(Dip { mode, transpose }),
                ..IntraModes::DC
            })
        });
        let mut ranked = Vec::with_capacity(usize::from(modes) * 2);
        self.rank(leaf, candidates, LUMA, &mut ranked)?;
        ranked.sort_by_key(|&(satd, _)| satd);
        let trials = usize::from(self.preset.dip_trials.max(1));
        #[cfg(test)]
        if trials > 1 {
            let key = (leaf.row4(), leaf.col4(), leaf.block_size());
            let new = ranked
                .iter()
                .take(trials)
                .enumerate()
                .filter(|&(rank, &(satd, _))| rank > 0 || satd >= angular)
                .filter_map(|(_, &(_, modes))| modes.dip.map(|dip| (key, dip)));
            crate::tile_writer::DIP_NEW.with_borrow_mut(|set| set.extend(new));
        }
        if trials == 1 {
            ranked.retain(|&(satd, _)| satd < angular);
        }
        Ok(ranked
            .into_iter()
            .take(trials)
            .map(|(_, modes)| LeafChoice::largest(modes))
            .collect())
    }

    /// The candidate with the lowest `D + lambda * R` over `planes`; each
    /// trial starts from `start`, and the state is `start` after.
    fn best(
        &mut self,
        leaf: &LeafBlock,
        candidates: Vec<LeafChoice>,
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
        candidates: Vec<LeafChoice>,
        planes: Range<usize>,
        start: &SyntaxSnapshot,
    ) -> Result<(Option<u128>, LeafChoice)> {
        if let [only] = candidates.as_slice() {
            return Ok((None, *only));
        }
        let candidates = self.mds1(leaf, candidates, planes.clone(), start)?;
        let candidate = self.preset.full_trials == 0;
        let mut best: Option<(u128, LeafChoice)> = None;
        let traced = self.coder.trace.as_ref().map_or(0, SearchTrace::len);
        let mut winner = 0;
        for (index, choice) in candidates.into_iter().enumerate() {
            let j = self.staged_trial_cost(leaf, choice, planes.clone(), start, candidate)?;
            if best.is_none_or(|(best_j, _)| j < best_j) {
                best = Some((j, choice));
                winner = index;
            }
        }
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
    fn mds1(
        &mut self,
        leaf: &LeafBlock,
        candidates: Vec<LeafChoice>,
        planes: Range<usize>,
        start: &SyntaxSnapshot,
    ) -> Result<Vec<LeafChoice>> {
        let keep = match self.preset.full_trials {
            u8::MAX => usize::MAX,
            keep => usize::from(keep),
        };
        if keep == 0 || candidates.len() <= keep {
            return Ok(candidates);
        }
        let mut ranked = Vec::with_capacity(candidates.len());
        let traced = self.coder.trace.as_ref().map_or(0, SearchTrace::len);
        for (index, &choice) in candidates.iter().enumerate() {
            let cost = self.staged_trial_cost(leaf, choice, planes.clone(), start, true)?;
            ranked.push((cost, index));
        }
        ranked.sort_unstable();
        #[cfg(test)]
        MDS1_PRUNED.set(MDS1_PRUNED.get() + ranked.len() - keep);
        ranked.truncate(keep);
        if let Some(trace) = &mut self.coder.trace {
            let kept = ranked.iter().map(|&(_, index)| index);
            trace.settle(traced, kept, (ModeOutcome::Advanced, ModeOutcome::Pruned));
        }
        ranked.sort_unstable_by_key(|&(_, index)| index);
        Ok(ranked
            .into_iter()
            .map(|(_, index)| candidates[index])
            .collect())
    }

    /// The trial `D + lambda * R` of `choice` over `planes` from `start`,
    /// a deadzone trial when `preset.full_trials` is 0 and a full trial
    /// otherwise; the state is the trial's after.
    fn trial_cost(
        &mut self,
        leaf: &LeafBlock,
        choice: LeafChoice,
        planes: Range<usize>,
        start: &SyntaxSnapshot,
    ) -> Result<u128> {
        let candidate = self.preset.full_trials == 0;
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
        self.coder.candidate = candidate;
        self.coder.trial = true;
        let cost = self.trial(leaf, choice, planes.clone());
        (self.coder.candidate, self.coder.trial) = (false, false);
        self.syntax.set_scalar_trial(false);
        let cost = cost?;
        let lambda = if planes.start > 0 {
            let (sx, sy) = self.coder.source.subsampling();
            self.lambda
                .for_chroma(self.preset.chroma_lambda_pct, sx, sy)
        } else {
            self.lambda
        };
        let j = cost.cost(lambda);
        if let Some(trace) = &mut self.coder.trace {
            trace.mode_trial(leaf, choice, (planes, candidate), (cost, j));
        }
        Ok(j)
    }

    /// Every chroma mode, CFL with derived alphas, CFL with the explicit
    /// alphas of the lowest SATD per plane (alpha 0, `CFL_SIGN_ZERO`, in at
    /// most one plane, § 5.20.7.32), and the MHCCP directions.
    fn chroma_candidates(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
    ) -> Result<Vec<IntraModes>> {
        let with = |uv_mode| IntraModes { uv_mode, ..modes };
        if self.preset.chroma_fast.at(self.coder.context) {
            return Ok(self.fast_chroma(leaf, modes));
        }
        let mut candidates: Vec<IntraModes> = INTRA_MODES
            .map(|mode| with(ChromaMode::Intra(mode)))
            .to_vec();
        if !self.syntax.cfl_allowed(leaf) {
            return Ok(candidates);
        }
        candidates.push(with(ChromaMode::CflDerived));
        let cfl = |alpha_u, alpha_v| with(ChromaMode::Cfl { alpha_u, alpha_v });
        let mut alpha_u = (u64::MAX, 0);
        let mut alpha_v = (u64::MAX, 0);
        for alpha in (-MAX_CFL_ALPHA..=MAX_CFL_ALPHA).filter(|&alpha| alpha != 0) {
            let [_, u, v] = self.plane_satd(leaf, cfl(alpha, alpha), 1..3)?;
            alpha_u = alpha_u.min((u, alpha));
            alpha_v = alpha_v.min((v, alpha));
        }
        if self.preset.cfl_zero_alpha {
            let [_, zero_u, _] = self.plane_satd(leaf, cfl(0, alpha_v.1), 1..2)?;
            let [_, _, zero_v] = self.plane_satd(leaf, cfl(alpha_u.1, 0), 2..3)?;
            let gain = |zero: u64, (best, _): (u64, i8)| best.saturating_sub(zero);
            let (gain_u, gain_v) = (gain(zero_u, alpha_u), gain(zero_v, alpha_v));
            if gain_u > 0 && gain_u >= gain_v {
                alpha_u.1 = 0;
            } else if gain_v > 0 {
                alpha_v.1 = 0;
            }
        }
        candidates.push(cfl(alpha_u.1, alpha_v.1));
        if self.preset.mhccp && self.syntax.mhccp_allowed(leaf) {
            candidates.extend((0..3).map(|direction| with(ChromaMode::Mhccp { direction })));
        }
        Ok(candidates)
    }
}

impl TrialCoder<'_, '_> {
    /// The inter candidates of `leaf`: for every reference `GLOBALMV`,
    /// `NEARMV` of each DRL index, and `NEWMV` with the vector searched from
    /// the whole § 7.12 stack over the DRL base whose mode and difference
    /// syntax costs least (candidates with a reference and vector already
    /// listed are dropped); then, per distinct skip-mode vector pair, the
    /// skip-DRL index of the lowest exact price, and the compound shortlist.
    fn inter_candidates(&mut self, leaf: &LeafBlock) -> Result<Vec<LeafChoice>> {
        let mut out: Vec<((usize, MotionVector), LeafChoice)> = Vec::new();
        let mut push = |mv: MotionVector, modes: InterModes| {
            let key = (modes.ref_frame, mv);
            if out.iter().all(|&(seen, _)| seen != key) {
                out.push((key, LeafChoice::inter(InterPrediction::Single(modes))));
            }
        };
        let mut searched = Vec::new();
        let mut warp_base: Option<(u64, usize, MotionVector)> = None;
        let mut interintra_base: Option<InterModes> = None;
        let all_mvs = (0..self.syntax.reference_count())
            .map(|ref_frame| self.syntax.single_mvs(leaf, ref_frame))
            .collect::<core::result::Result<Vec<_>, _>>()?;
        let bru_ref = self.syntax.bru_ref();
        let hme_mask = if self.preset.hme_ref_prune > 0
            && let Some(motion) = self.motion
        {
            let mask = motion.hme_ref_mask(
                leaf_rect(leaf)?,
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
        let searches = self.newmv_references(leaf, &all_mvs, hme_mask)?;
        let mut seeds = Vec::new();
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
            push(mvs.global, mode(InterMode::Global, 0));
            seeds.clear();
            for (drl, &mv) in mvs.near.iter().enumerate() {
                seeds.push(mv);
                push(mv, mode(InterMode::Near, drl));
            }
            let Some(motion) = self.motion else {
                continue;
            };
            if ref_frame < 16 && (searches >> ref_frame) & 1 == 0 {
                searched.push(None);
                continue;
            }
            for &mv in &mvs.stack {
                if !seeds.contains(&mv) {
                    seeds.push(mv);
                }
            }
            let bases = mvs.new_bases;
            let pred = bases.first().copied().unwrap_or_default();
            let found = motion.search(self.syntax, ref_frame, leaf_rect(leaf)?, &seeds, pred)?;
            searched.push(Some(found));
            let mut best: Option<(Bits, InterModes)> = None;
            for (drl, &base) in bases.iter().enumerate() {
                let modes = InterModes {
                    mv: snap_mv(found, base, self.syntax.mv_step()),
                    ..mode(InterMode::New, drl)
                };
                let mut sink = RateSink::adapting();
                self.syntax
                    .price_single_modes(leaf, (modes, base), &mut sink)?;
                if best.is_none_or(|(bits, _)| sink.bits < bits) {
                    best = Some((sink.bits, modes));
                }
            }
            if let Some((_, modes)) = best {
                let (coded, alt) = self.mvd_choice(leaf, modes, found, (mvs.global, &mvs.near))?;
                push(coded.mv, coded);
                if let Some(alt) = alt {
                    push(alt.mv, alt);
                }
                if (self.preset.warp > 0 || self.preset.interintra || self.preset.bawp)
                    && let Some(cost) = self.newmv_cost(leaf, coded)?
                {
                    let mut filter = RateSink::adapting();
                    self.syntax.price_interp_filter(
                        leaf,
                        InterPrediction::Single(coded),
                        &mut filter,
                    )?;
                    let cost = cost + motion.bits_cost(filter.bits);
                    if warp_base.is_none_or(|(best, ..)| cost < best) {
                        warp_base = Some((cost, ref_frame, found));
                        interintra_base = Some(coded);
                    }
                }
            }
        }
        if self.preset.tip > 0 && self.syntax.tip_allowed(leaf)? {
            let ref_frame = self.syntax.reference_count();
            let tip = self.syntax.single_mvs(leaf, ref_frame)?;
            for (drl, &mv) in tip.near.iter().enumerate() {
                push(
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
                );
            }
            if let (true, Some(motion)) = (self.preset.tip_newmv, self.motion)
                && let Some(modes) = self.tip_newmv(leaf, motion, &tip)?
            {
                push(modes.mv, modes);
            }
        }
        let mut choices: Vec<LeafChoice> = out.into_iter().map(|(_, choice)| choice).collect();
        if let (Some(motion), Some(base), true) =
            (self.motion, interintra_base, self.preset.interintra)
        {
            let interintra = self.interintra_choice(leaf, motion, base)?;
            #[cfg(test)]
            if let (Some(modes), true) = (interintra[0], FORCE_INTERINTRA.get()) {
                return Ok(vec![LeafChoice::inter(InterPrediction::Single(modes))]);
            }
            choices.extend(
                interintra
                    .into_iter()
                    .flatten()
                    .map(|modes| LeafChoice::inter(InterPrediction::Single(modes))),
            );
        }
        if let (Some(motion), true) = (self.motion, self.preset.bawp) {
            let mut bases: Vec<InterModes> = interintra_base.into_iter().collect();
            if self.preset.bawp_search >= 2 {
                let references = self.syntax.reference_count();
                bases.extend(choices.iter().filter_map(|choice| match choice.inter {
                    Some(InterPrediction::Single(modes))
                        if modes.mode == InterMode::Near && modes.ref_frame < references =>
                    {
                        Some(modes)
                    }
                    _ => None,
                }));
            }
            for base in bases {
                let found = self.bawp_choice(leaf, motion, base)?;
                choices.extend(
                    found
                        .into_iter()
                        .flatten()
                        .map(|modes| LeafChoice::inter(InterPrediction::Single(modes))),
                );
            }
        }
        let warp_base = warp_base.filter(|_| self.preset.warp > 0);
        if let (Some(motion), Some((cost, ref_frame, found))) = (self.motion, warp_base) {
            let warps = crate::warp::search(
                self.syntax,
                motion,
                leaf,
                (ref_frame, found, cost),
                usize::from(self.preset.warp),
            )?;
            let candidate = warps.iter().find_map(|&(_, warp)| match warp {
                InterPrediction::Warp(modes) if modes.model == WarpModel::Candidate => Some(modes),
                _ => None,
            });
            choices.extend(warps.into_iter().map(|(_, warp)| LeafChoice::inter(warp)));
            if let (Some(base), true) = (candidate, self.preset.warp_interintra > 0) {
                let found = self.warp_interintra_choice(leaf, motion, base)?;
                choices.extend(found.into_iter().flatten().map(LeafChoice::inter));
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

    /// The cheapest exact-MV coding of the frame-precision `NEWMV` `modes`
    /// searched to `found`, plus the winning shifted bracketing candidate when
    /// a coarser block precision or adaptive-MVD vector beats it in luma SATD
    /// plus Hadamard-scaled exact mode and difference rate.
    fn mvd_choice(
        &mut self,
        leaf: &LeafBlock,
        modes: InterModes,
        found: MotionVector,
        existing: (MotionVector, &[MotionVector]),
    ) -> Result<(InterModes, Option<InterModes>)> {
        let precisions = self.syntax.newmv_precisions(leaf)?;
        if precisions.is_empty() && !self.syntax.adaptive_mvd() {
            return Ok((modes, None));
        }
        self.mvd_choice_search(leaf, modes, found, &precisions, existing)
    }

    /// Cold bracketing lattice search for [`Self::mvd_choice`] when flexible
    /// precision or adaptive MVD is enabled.
    #[cold]
    #[inline(never)]
    fn mvd_choice_search(
        &mut self,
        leaf: &LeafBlock,
        modes: InterModes,
        found: MotionVector,
        precisions: &[u8],
        (global, near): (MotionVector, &[MotionVector]),
    ) -> Result<(InterModes, Option<InterModes>)> {
        let Some(motion) = self.motion else {
            return Ok((modes, None));
        };
        let rect = leaf_rect(leaf)?;
        let rate_scale = if rect.2.min(rect.3) >= 8 { 4 } else { 2 };
        let mut satds: Vec<(MotionVector, u64)> = Vec::new();
        let Some(base_cost) =
            self.mvd_candidate_cost(leaf, motion, rect, rate_scale, modes, &mut satds)?
        else {
            return Ok((modes, None));
        };
        let mut best_exact = (base_cost, modes);
        let mut best = (base_cost, modes);
        let duplicate = |mv: MotionVector| mv != modes.mv && (mv == global || near.contains(&mv));
        let mut consider = |cost: u64, candidate: InterModes| {
            if candidate.mv == modes.mv && cost < best_exact.0 {
                best_exact = (cost, candidate);
            }
            if cost < best.0 {
                best = (cost, candidate);
            }
        };
        for &precision in precisions {
            let template = InterModes {
                precision: Some(precision),
                amvd: false,
                ..modes
            };
            let Some(base) = codable(self.syntax.newmv_base(leaf, template).map_err(Into::into))?
            else {
                continue;
            };
            let step = self.syntax.newmv_step(&template);
            let (points, len) = bracket_mv(found, base, Some(step));
            let mut tried = Vec::with_capacity(len + SIGN_PARITY_STEPS.len());
            tried.extend_from_slice(&points[..len]);
            for &mv in &points[..len] {
                if duplicate(mv) {
                    continue;
                }
                let candidate = InterModes { mv, ..template };
                if let Some(cost) =
                    self.mvd_candidate_cost(leaf, motion, rect, rate_scale, candidate, &mut satds)?
                {
                    consider(cost, candidate);
                    continue;
                }
                for (dr, dc) in SIGN_PARITY_STEPS {
                    let alt = MotionVector {
                        row: mv.row + dr * step,
                        col: mv.col + dc * step,
                    };
                    if duplicate(alt) || tried.contains(&alt) {
                        continue;
                    }
                    tried.push(alt);
                    let candidate = InterModes {
                        mv: alt,
                        ..template
                    };
                    if let Some(cost) = self
                        .mvd_candidate_cost(leaf, motion, rect, rate_scale, candidate, &mut satds)?
                    {
                        consider(cost, candidate);
                    }
                }
            }
        }
        if self.syntax.adaptive_mvd() {
            let template = InterModes {
                precision: None,
                amvd: true,
                ..modes
            };
            if let Some(base) = codable(self.syntax.newmv_base(leaf, template).map_err(Into::into))?
            {
                let (points, len) = bracket_mv(found, base, None);
                for &mv in &points[..len] {
                    if duplicate(mv) {
                        continue;
                    }
                    let candidate = InterModes { mv, ..template };
                    if let Some(cost) = self
                        .mvd_candidate_cost(leaf, motion, rect, rate_scale, candidate, &mut satds)?
                    {
                        consider(cost, candidate);
                    }
                }
            }
        }
        let alt = (best.1.mv != best_exact.1.mv).then_some(best.1);
        Ok((best_exact.1, alt))
    }

    /// `SATD + rate_scale * rate` of the `NEWMV` `modes` at `leaf`, caching
    /// luma prediction SATD per vector; `None` when the leaf cannot code it.
    fn mvd_candidate_cost(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        rect: (usize, usize, usize, usize),
        rate_scale: u64,
        modes: InterModes,
        satds: &mut Vec<(MotionVector, u64)>,
    ) -> Result<Option<u64>> {
        let mut sink = RateSink::adapting();
        let priced = self
            .syntax
            .price_inter_modes(leaf, InterPrediction::Single(modes), &mut sink);
        if codable(priced.map_err(Into::into))?.is_none() {
            return Ok(None);
        }
        let satd = if let Some(&(_, satd)) = satds.iter().find(|&&(mv, _)| mv == modes.mv) {
            satd
        } else {
            let satd = motion.prediction_satd(
                self.syntax,
                &[(modes.ref_frame, modes.mv)],
                InterpolationFilter::EightTap,
                rect,
            )?;
            satds.push((modes.mv, satd));
            satd
        };
        Ok(Some(satd + rate_scale * motion.bits_cost(sink.bits)))
    }

    /// `SATD + rate` of the `NEWMV` `modes` at `leaf`, in SAD units; `None`
    /// when the leaf cannot code it.
    fn newmv_cost(&mut self, leaf: &LeafBlock, modes: InterModes) -> Result<Option<u64>> {
        let Some(motion) = self.motion else {
            return Ok(None);
        };
        let mut sink = RateSink::adapting();
        let priced = self
            .syntax
            .price_inter_modes(leaf, InterPrediction::Single(modes), &mut sink);
        if codable(priced.map_err(Into::into))?.is_none() {
            return Ok(None);
        }
        let rate = motion.bits_cost(sink.bits);
        let satd = motion.prediction_satd(
            self.syntax,
            &[(modes.ref_frame, modes.mv)],
            InterpolationFilter::EightTap,
            leaf_rect(leaf)?,
        )?;
        Ok(Some(satd + rate))
    }

    /// Sets the filter of `prediction` at `leaf`, which reads one, to the
    /// [`INTERP_FILTERS`] entry whose luma prediction SATD at the decoded
    /// vectors plus `interp_filter` rate is lowest; ties keep the earlier.
    /// Full-pel vectors predict luma alike with every filter, so their SATD
    /// is not computed.
    fn choose_filter(&mut self, leaf: &LeafBlock, prediction: &mut InterPrediction) -> Result<()> {
        let Some(motion) = self.motion else {
            return Ok(());
        };
        let (refs, list_len) = match *prediction {
            InterPrediction::Single(modes) => ([modes.ref_frame, 0], 1),
            InterPrediction::Compound(modes) => ([modes.refs.0, modes.refs.1], 2),
            InterPrediction::SkipMode { .. } | InterPrediction::Warp(_) => return Ok(()),
        };
        let mvs = self.syntax.inter_mvs(leaf, *prediction)?;
        let lists_buf = [(refs[0], mvs[0]), (refs[1], mvs[1])];
        let lists = &lists_buf[..list_len];
        let full_pel = lists
            .iter()
            .all(|(_, mv)| mv.row % FULL_PEL == 0 && mv.col % FULL_PEL == 0);
        let mut best: Option<(u64, InterpolationFilter)> = None;
        for filter in INTERP_FILTERS {
            let candidate = with_filter(*prediction, filter);
            let mut sink = RateSink::adapting();
            if !self
                .syntax
                .price_interp_filter(leaf, candidate, &mut sink)?
            {
                return Ok(());
            }
            let satd = if full_pel {
                0
            } else {
                motion.prediction_satd(self.syntax, lists, filter, leaf_rect(leaf)?)?
            };
            let cost = satd + motion.bits_cost(sink.bits);
            if best.is_none_or(|(best_cost, _)| cost < best_cost) {
                best = Some((cost, filter));
            }
        }
        if let Some((_, filter)) = best {
            *prediction = with_filter(*prediction, filter);
        }
        Ok(())
    }

    /// `choice`, the leaf's winner of trial cost `cost`, with the filter of
    /// [`Self::choose_filter`] when it is an inter leaf that reads
    /// `interp_filter`. With `interp_filter_search` 2 a filter other than
    /// the winner's must also lower the trial cost. The state is `start`
    /// after.
    fn refine_filter(
        &mut self,
        leaf: &LeafBlock,
        (cost, choice): (Option<u128>, LeafChoice),
        start: &SyntaxSnapshot,
    ) -> Result<LeafChoice> {
        let Some(prediction) = choice
            .inter
            .filter(|_| self.preset.interp_filter_search > 0)
        else {
            return Ok(choice);
        };
        let mut picked = prediction;
        self.choose_filter(leaf, &mut picked)?;
        let other = LeafChoice::inter(picked);
        if picked == prediction || self.preset.interp_filter_search < 2 {
            return Ok(other);
        }
        let cost = match cost {
            Some(cost) => cost,
            None => self.trial_cost(leaf, choice, ALL, start)?,
        };
        let other_cost = self.trial_cost(leaf, other, ALL, start)?;
        self.syntax.restore(start)?;
        Ok(if other_cost < cost { other } else { choice })
    }

    /// The best luma transform partition of the inter `choice` when one
    /// quadrant of its luma prediction residual holds more than
    /// `preset.inter_tx_split / 64` of the energy: a leaf of a frame with luma
    /// transform partitions, both sides at least 8, whose largest luma
    /// transform fills it; `choice` otherwise. The gate reads the prediction
    /// before the leaf's final trial, so that trial runs once.
    fn uneven_split(
        &mut self,
        leaf: &LeafBlock,
        choice: LeafChoice,
        start: &SyntaxSnapshot,
    ) -> Result<LeafChoice> {
        let (w, h) = leaf.dimensions()?;
        let Some(prediction) = choice.inter.filter(|_| {
            self.preset.inter_tx_split > 0
                && w.min(h) >= 8
                && choice.tx_partition == TxPartition::None
        }) else {
            return Ok(choice);
        };
        let partitions = self.syntax.luma_tx_partitions(leaf)?;
        if partitions.len() < 2 {
            return Ok(choice);
        }
        let prediction = snap_prediction(self.syntax, leaf, prediction)?;
        let blocks = self.syntax.luma_prediction(leaf, prediction)?;
        let Some((tx, samples)) = blocks.iter().find(|(tx, _)| tx.fills_block) else {
            return Ok(choice);
        };
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let rect = (tx.x, tx.y, 1 << log2_w, 1 << log2_h);
        let quadrants = quadrant_sse(self.coder.source, rect, samples)?;
        let total: u64 = quadrants.iter().sum();
        let max = quadrants.iter().copied().max().unwrap_or(0);
        if max * 64 <= total * u64::from(self.preset.inter_tx_split) {
            return Ok(choice);
        }
        let candidates = partitions
            .into_iter()
            .map(|tx_partition| LeafChoice {
                tx_partition,
                ..choice
            })
            .collect();
        self.best(leaf, candidates, ALL, start)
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
        if choice.inter.is_none() && choice.intrabc.is_none()
            || !self.syntax.lossless_tx_size_allowed(leaf)
        {
            return Ok(choice);
        }
        let large = LeafChoice {
            lossless_tx_size: true,
            ..choice
        };
        self.best(leaf, vec![choice, large], ALL, start)
    }

    /// Luma SATD of compound candidate `trial` with derived vectors `mvs`
    /// (the decoder's prediction with `preset.implicit_mask` or `REFINE_ALL`
    /// optical flow; the plain average otherwise).
    fn compound_candidate_satd(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        trial: CompoundModes,
        mvs: [MotionVector; 2],
    ) -> Result<Option<u64>> {
        let refined = self.coder.opfl_refine_type == crate::gop::REFINE_ALL
            && codable(
                self.syntax
                    .compound_refinements(leaf, trial)
                    .map_err(Into::into),
            )?
            .is_some_and(|(.., refined)| refined);
        #[cfg(test)]
        RANKED_REFINED.set({
            let global = trial.mode == CompoundMode::GlobalGlobal;
            let [yes, no, global_yes] = RANKED_REFINED.get();
            [
                yes + usize::from(refined),
                no + usize::from(!refined),
                global_yes + usize::from(refined && global),
            ]
        });
        if self.preset.implicit_mask || refined {
            let prediction = InterPrediction::Compound(trial);
            Ok(self.luma_score(leaf, prediction)?.map(|(satd, _)| satd))
        } else {
            Ok(Some(motion.prediction_satd(
                self.syntax,
                &[(trial.refs.0, mvs[0]), (trial.refs.1, mvs[1])],
                InterpolationFilter::EightTap,
                leaf_rect(leaf)?,
            )?))
        }
    }

    /// The `preset.compound_candidates` compound predictions of `leaf` with
    /// the lowest luma SATD (of the decoder's prediction with
    /// `preset.implicit_mask`, whose `COMPOUND_AVERAGE` blends with the
    /// implicit mask, § 7.13.3.14; of the plain average otherwise) plus the
    /// exact rate of their mode and difference
    /// syntax, DRL indices included (priced for the [`PRICED_COMPOUND_SHARE`]
    /// times as many lowest-SATD ones; when `jmvd_scales > 1` or
    /// `same_ref_modes` is enabled, deduplication and shortlist ranking use
    /// exact mode rate so cheaper codings replace pricier ones at identical
    /// vectors and high-rate modes cannot evict low-rate modes), over the
    /// reference pairs of the first `preset.compound_refs` references (the
    /// § 7.7 map ranks the closest first). Each pair tries `NEAR_NEARMV` over
    /// the DRL indices, and a pair of distinct references also
    /// `GLOBAL_GLOBALMV` and the `NEWMV` modes, `JOINT_NEWMV` with each of
    /// the first `preset.jmvd_scales` `jmvd_scale_mode` values (locally
    /// refined when `jmvd_scales > 1`), whose lists take the single-reference
    /// search results `searched` (one per reference, `None` where the
    /// reference searched no `NEWMV`). With `preset.same_ref_modes` a
    /// same-reference pair also tries `NEAR_NEWMV` over the list-0 DRL
    /// indices and `NEW_NEWMV` with [`Self::same_ref_partner`] (§ 5.20.7.6
    /// `compound_mode_same_refs`); its `GLOBAL_GLOBALMV` predicts the samples
    /// of `GLOBALMV` at a higher rate, so it is not tried. With
    /// `preset.compound_local_warp` each kept `NEW_NEWMV` also enters with
    /// `use_local_warp`.
    fn compound_candidates(
        &mut self,
        leaf: &LeafBlock,
        searched: &[Option<MotionVector>],
        allowed: u16,
    ) -> Result<Vec<LeafChoice>> {
        let (Some(motion), true) = (self.motion, self.syntax.compound_allowed(leaf)) else {
            return Ok(Vec::new());
        };
        if self.preset.compound_candidates == 0
            || (self.preset.compound_skip_sad > 0 && motion.skips_compound(leaf_rect(leaf)?))
        {
            return Ok(Vec::new());
        }
        let rate_aware = self.preset.jmvd_scales > 1 || self.preset.same_ref_modes;
        let mut ranked: Vec<(u64, [MotionVector; 2], CompoundModes)> = Vec::new();
        let mut ranked_rates: Vec<(u64, Bits)> = Vec::new();
        let bru_ref = self.syntax.bru_ref();
        for refs in self.syntax.compound_pairs() {
            if refs.1 >= usize::from(self.preset.compound_refs)
                || bru_ref.is_some_and(|bru| refs.0 == bru || refs.1 == bru)
                || (allowed != u16::MAX
                    && ((refs.0 < 16 && (allowed >> refs.0) & 1 == 0)
                        || (refs.1 < 16 && (allowed >> refs.1) & 1 == 0)))
            {
                continue;
            }
            let modes = |mode, drl, mvs| CompoundModes {
                refs,
                mode,
                drl,
                mvs,
                jmvd_scale_mode: 0,
                amvd: false,
                filter: InterpolationFilter::EightTap,
                optflow: false,
                refinemv: false,
                local_warp: false,
                blend: CompoundType::default(),
            };
            let zero = [MotionVector::default(); 2];
            let mut derived: Vec<(CompoundModes, Option<[MotionVector; 2]>)> = self
                .syntax
                .near_near_mvs(leaf, refs)?
                .into_iter()
                .map(|(drl, mvs)| (modes(CompoundMode::NearNear, drl, zero), Some(mvs)))
                .collect();
            #[cfg(test)]
            self.check_near_near(leaf, &derived)?;
            let mut trials = Vec::new();
            let found = (searched.get(refs.0), searched.get(refs.1));
            if refs.0 != refs.1 {
                trials.push(modes(CompoundMode::GlobalGlobal, [0; 2], zero));
                if let (Some(&Some(first)), Some(&Some(second))) = found {
                    for mode in [
                        CompoundMode::NewNew,
                        CompoundMode::NearNew,
                        CompoundMode::NewNear,
                    ] {
                        trials.push(modes(mode, [0; 2], [first, second]));
                    }
                    if self.preset.jmvd_scales > 1 {
                        self.push_refined_joint_new(
                            leaf,
                            motion,
                            refs,
                            [first, second],
                            &mut trials,
                        )?;
                    } else {
                        for jmvd_scale_mode in 0..self.preset.jmvd_scales {
                            trials.push(CompoundModes {
                                jmvd_scale_mode,
                                ..modes(CompoundMode::JointNew, [0; 2], [first, second])
                            });
                        }
                    }
                }
            } else if let (true, Some(&Some(first))) = (self.preset.same_ref_modes, found.0) {
                for drl in 0..self.syntax.drl_count() {
                    trials.push(modes(CompoundMode::NearNew, [drl, 0], [first; 2]));
                }
                if let Some(partner) = self.same_ref_partner(leaf, motion, refs.0, first)? {
                    trials.push(modes(CompoundMode::NewNew, [0; 2], [first, partner]));
                }
            }
            if self.preset.compound_amvd && self.syntax.adaptive_mvd() {
                let mut amvd_input = trials.clone();
                if refs.0 != refs.1
                    && self.preset.jmvd_scales > 1
                    && let (Some(&Some(first)), Some(&Some(second))) = found
                {
                    for jmvd_scale_mode in 0..self.preset.jmvd_scales.min(JMVD_AMVD_SCALE_MODES) {
                        if !amvd_input.iter().any(|t| {
                            t.mode == CompoundMode::JointNew && t.jmvd_scale_mode == jmvd_scale_mode
                        }) {
                            amvd_input.push(CompoundModes {
                                jmvd_scale_mode,
                                ..modes(CompoundMode::JointNew, [0; 2], [first, second])
                            });
                        }
                    }
                }
                let amvd = self.compound_amvd_trials(leaf, &amvd_input)?;
                trials.extend(amvd);
            }
            derived.extend(trials.into_iter().map(|trial| (trial, None)));
            for (trial, mvs) in derived {
                let trial =
                    if mvs.is_some() || trial.mode == CompoundMode::GlobalGlobal || trial.amvd {
                        trial
                    } else {
                        let Some(InterPrediction::Compound(trial)) = codable(snap_prediction(
                            self.syntax,
                            leaf,
                            InterPrediction::Compound(trial),
                        ))?
                        else {
                            continue;
                        };
                        trial
                    };
                let mvs = match mvs {
                    Some(mvs) => mvs,
                    None => match codable(
                        self.syntax
                            .inter_mvs(leaf, InterPrediction::Compound(trial))
                            .map_err(Into::into),
                    )? {
                        Some(mvs) => mvs,
                        None => continue,
                    },
                };
                #[cfg(test)]
                if trial.mode == CompoundMode::GlobalGlobal && FORCE_GLOBAL_GLOBAL.get() {
                    return Ok(vec![LeafChoice::inter(InterPrediction::Compound(trial))]);
                }
                if rate_aware {
                    self.rank_compound_rate_aware(
                        leaf,
                        motion,
                        trial,
                        mvs,
                        &mut ranked,
                        &mut ranked_rates,
                    )?;
                    continue;
                }
                if ranked.iter().any(|(_, seen, other)| {
                    *seen == mvs && other.refs == refs && other.amvd == trial.amvd
                }) {
                    continue;
                }
                let Some(satd) = self.compound_candidate_satd(leaf, motion, trial, mvs)? else {
                    continue;
                };
                ranked.push((satd, mvs, trial));
            }
        }
        let keep = usize::from(self.preset.compound_candidates);
        ranked.sort_by_key(|&(cost, ..)| cost);
        ranked.truncate(keep * PRICED_COMPOUND_SHARE);
        let mut priced = Vec::with_capacity(ranked.len());
        for (mut cost, _, trial) in ranked {
            if !rate_aware {
                let mut sink = RateSink::adapting();
                self.syntax
                    .price_inter_modes(leaf, InterPrediction::Compound(trial), &mut sink)?;
                cost += motion.bits_cost(sink.bits);
            }
            let optflow_blocks = if self.preset.optflow_typed_rank
                && self.coder.opfl_refine_type == crate::gop::REFINE_SWITCHABLE
            {
                match self.switchable_optflow(leaf, motion, trial)? {
                    Some((optflow_cost, blocks)) if optflow_cost < cost => {
                        cost = optflow_cost;
                        Some(blocks)
                    }
                    _ => None,
                }
            } else {
                None
            };
            let (average, typed) =
                self.typed_variants(leaf, motion, trial, optflow_blocks.as_deref())?;
            if let Some(best) = typed.iter().map(|&(sse, _)| sse).min() {
                cost = scaled_cost(cost, best, average);
            }
            priced.push((cost, trial, typed));
        }
        priced.sort_by_key(|&(cost, ..)| cost);
        priced.truncate(keep);
        let mut out = Vec::with_capacity(priced.len());
        for (_, trial, typed) in priced {
            let local = InterPrediction::Compound(CompoundModes {
                local_warp: true,
                filter: InterpolationFilter::EightTap,
                optflow: false,
                refinemv: false,
                blend: CompoundType::default(),
                ..trial
            });
            if self.preset.compound_local_warp
                && trial.mode == CompoundMode::NewNew
                && codable(self.syntax.inter_mvs(leaf, local).map_err(Into::into))?.is_some()
            {
                out.push(LeafChoice::inter(local));
            }
            let trial = self.refined(leaf, motion, trial, &typed)?;
            #[cfg(test)]
            let trial = self.forced_type(leaf, trial)?;
            out.push(LeafChoice::inter(InterPrediction::Compound(trial)));
        }
        Ok(out)
    }

    /// Adaptive-MVD compound trials bracketing each eligible trial's coded
    /// vector(s) on the AMVD lattice.
    #[cold]
    #[inline(never)]
    fn compound_amvd_trials(
        &mut self,
        leaf: &LeafBlock,
        trials: &[CompoundModes],
    ) -> Result<Vec<CompoundModes>> {
        let mut out = Vec::new();
        for &trial in trials {
            if trial.mode == CompoundMode::GlobalGlobal
                || trial.jmvd_scale_mode >= JMVD_AMVD_SCALE_MODES
            {
                continue;
            }
            let amvd = CompoundModes {
                amvd: true,
                ..trial
            };
            let Some(bases) = codable(self.syntax.compound_bases(leaf, &amvd).map_err(Into::into))?
            else {
                continue;
            };
            match bases {
                [Some(b0), None] => {
                    let (pts, len) = bracket_mv(trial.mvs[0], b0, None);
                    for &mv0 in &pts[..len] {
                        out.push(CompoundModes {
                            mvs: [mv0, trial.mvs[1]],
                            ..amvd
                        });
                    }
                }
                [None, Some(b1)] => {
                    let (pts, len) = bracket_mv(trial.mvs[1], b1, None);
                    for &mv1 in &pts[..len] {
                        out.push(CompoundModes {
                            mvs: [trial.mvs[0], mv1],
                            ..amvd
                        });
                    }
                }
                [Some(b0), Some(b1)] => {
                    let (p0, n0) = bracket_mv(trial.mvs[0], b0, None);
                    let (p1, n1) = bracket_mv(trial.mvs[1], b1, None);
                    for &mv0 in &p0[..n0] {
                        for &mv1 in &p1[..n1] {
                            out.push(CompoundModes {
                                mvs: [mv0, mv1],
                                ..amvd
                            });
                        }
                    }
                }
                [None, None] => {}
            }
        }
        Ok(out)
    }

    /// The facade's batched `NEAR_NEARMV` vectors `derived` of one reference
    /// pair agree with [`IntraTileSyntax::inter_mvs`] of each DRL pair, and
    /// no codable DRL pair is missing; counts the checked pairs.
    #[cfg(test)]
    fn check_near_near(
        &mut self,
        leaf: &LeafBlock,
        derived: &[(CompoundModes, Option<[MotionVector; 2]>)],
    ) -> Result<()> {
        let Some((first, _)) = derived.first() else {
            return Ok(());
        };
        let drls = self.syntax.drl_count();
        let mut listed = derived.iter();
        for index in 0..drls * drls {
            let modes = CompoundModes {
                drl: [index / drls, index % drls],
                ..*first
            };
            let one = codable(
                self.syntax
                    .inter_mvs(leaf, InterPrediction::Compound(modes))
                    .map_err(Into::into),
            )?;
            if let Some(mvs) = one {
                let batched = listed.next().filter(|(seen, _)| seen.drl == modes.drl);
                if batched.and_then(|&(_, mvs)| mvs) != Some(mvs) {
                    return Err(TileWriterError::Shape("batched NEAR_NEARMV vectors differ"));
                }
                NEAR_NEAR_CHECKED.set(NEAR_NEAR_CHECKED.get() + 1);
            }
        }
        if listed.next().is_some() {
            return Err(TileWriterError::Shape(
                "a batched NEAR_NEARMV pair is not codable",
            ));
        }
        Ok(())
    }

    /// With [`FORCED_COMPOUND_TYPES`], `trial` without refinement flags and
    /// with a wedge, a difference-weighted mask or a `cwp_idx` weight by the
    /// leaf position, where the block reads it.
    #[cfg(test)]
    fn forced_type(&mut self, leaf: &LeafBlock, trial: CompoundModes) -> Result<CompoundModes> {
        if self.preset.compound_types != FORCED_COMPOUND_TYPES {
            return Ok(trial);
        }
        let base = CompoundModes {
            optflow: false,
            refinemv: false,
            ..trial
        };
        let Some(types) = codable(self.syntax.compound_types(leaf, base).map_err(Into::into))?
        else {
            return Ok(trial);
        };
        let key = leaf.row4() + leaf.col4();
        let blends = [
            types.wedge.then_some(CompoundType::Wedge {
                index: (key % 68) as u8,
                sign: key % 2 == 1,
            }),
            types.masked.then_some(CompoundType::DiffWeighted {
                inverse: key.is_multiple_of(2),
            }),
            types.cwp.is_some().then_some(CompoundType::Average {
                cwp: 1 + (key % 4) as u8,
            }),
        ];
        Ok((0..3)
            .find_map(|i| blends[(key + i) % 3])
            .map_or(trial, |blend| CompoundModes { blend, ..base }))
    }

    /// `trial` with the `use_optflow` and `use_refinemv` it reads, or one of
    /// its [`Self::typed_variants`], whose decoder prediction has the least
    /// luma SATD plus mode and filter rate; each variant is predicted once,
    /// by the decoder's own refinement and blend.
    fn refined(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        trial: CompoundModes,
        typed: &[(i64, CompoundModes)],
    ) -> Result<CompoundModes> {
        let mut variants = [trial; 7];
        let mut len = 1;
        if self.coder.opfl_refine_type == crate::gop::REFINE_SWITCHABLE || self.preset.refinemv {
            let (reads_optflow, ..) = self.syntax.compound_refinements(leaf, trial)?;
            if reads_optflow {
                variants[len] = CompoundModes {
                    optflow: true,
                    ..trial
                };
                len += 1;
            }
            let base = len;
            for index in 0..base {
                let variant = variants[index];
                if self.syntax.compound_refinements(leaf, variant)?.1 {
                    variants[len] = CompoundModes {
                        refinemv: true,
                        ..variant
                    };
                    len += 1;
                }
            }
        }
        for &(_, variant) in typed {
            if len < variants.len() {
                variants[len] = variant;
                len += 1;
            }
        }
        if len == 1 {
            return Ok(trial);
        }
        let mut best = (u64::MAX, trial, 0, Bits::default());
        for &variant in &variants[..len] {
            let prediction = InterPrediction::Compound(variant);
            let Some(blocks) = codable(
                self.syntax
                    .luma_prediction(leaf, prediction)
                    .map_err(Into::into),
            )?
            else {
                continue;
            };
            let mut satd = 0;
            for (tx, samples) in &blocks {
                satd += self.coder.source.satd(tx, samples)?;
            }
            let mut sink = RateSink::adapting();
            self.syntax.price_inter_modes(leaf, prediction, &mut sink)?;
            self.syntax
                .price_interp_filter(leaf, prediction, &mut sink)?;
            let cost = satd + motion.bits_cost(sink.bits);
            let cost = if variant.refinemv {
                cost.saturating_mul(100) / REFINEMV_MARGIN_PCT
            } else {
                cost
            };
            if cost < best.0 {
                best = (cost, variant, satd, sink.bits);
            }
        }
        if best.0 < u64::MAX {
            self.scored
                .push((InterPrediction::Compound(best.1), best.2, best.3));
        }
        Ok(best.1)
    }

    /// The `candidates` of `leaf` that survive the preset's MDS0 limits by
    /// luma prediction SATD plus mode rate, in order; intra, IntraBC and
    /// palette candidates always survive. The rate counts the SATD tile
    /// side times, as the SATD kernel's Hadamard tiles scale a sample error
    /// by their side.
    fn mds0(&mut self, leaf: &LeafBlock, candidates: Vec<LeafChoice>) -> Result<Vec<LeafChoice>> {
        let limits = StageLimits {
            budgets: self.preset.mds0_budgets.at(self.coder.context),
            light_margin: self.preset.light_leaf.at(self.coder.context),
        };
        let Some(motion) = self.motion.filter(|_| !limits.keeps_all()) else {
            return Ok(candidates);
        };
        let mut scored = Vec::with_capacity(candidates.len());
        for choice in &candidates {
            let Some(prediction) = choice.inter else {
                scored.push(None);
                continue;
            };
            let cost = self.prediction_cost(leaf, motion, prediction)?;
            scored.push(cost.map(|cost| (candidate_class(prediction), cost)));
        }
        let keep = limits.survivors(&scored);
        #[cfg(test)]
        MDS0_PRUNED.set(MDS0_PRUNED.get() + keep.iter().filter(|&&keep| !keep).count());
        Ok(candidates
            .into_iter()
            .zip(keep)
            .filter_map(|(choice, keep)| keep.then_some(choice))
            .collect())
    }

    /// The luma prediction SATD and mode and filter rate of the inter
    /// `prediction` at `leaf`, measured once per leaf; `None` when the leaf
    /// cannot code it.
    fn luma_score(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
    ) -> Result<Option<(u64, Bits)>> {
        if let Some(&(_, satd, bits)) = self.scored.iter().find(|(p, ..)| *p == prediction) {
            return Ok(Some((satd, bits)));
        }
        let Some(satd) = self.prediction_satd(leaf, prediction)? else {
            return Ok(None);
        };
        let mut sink = RateSink::adapting();
        self.syntax.price_inter_modes(leaf, prediction, &mut sink)?;
        self.syntax
            .price_interp_filter(leaf, prediction, &mut sink)?;
        self.scored.push((prediction, satd, sink.bits));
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
        let margin = self.preset.newmv_ref_margin.at(self.coder.context);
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
        let (w, h) = leaf.dimensions()?;
        let rate_scale = if w.min(h) >= 8 { 8 } else { 4 };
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
                if let Some((satd, bits)) = self.luma_score(leaf, prediction)? {
                    best = best.min(satd + rate_scale * motion.bits_cost(bits));
                }
            }
            scores[ref_frame] = best;
        }
        let mut ranked = scores;
        ranked[..count].sort_unstable();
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
        NEWMV_PRUNED.set(NEWMV_PRUNED.get() + pruned);
        #[cfg(not(test))]
        let _ = pruned;
        Ok(mask)
    }

    /// Adds to `candidates` the `V_PRED` and `H_PRED` DPCM luma (`luma`) or
    /// chroma of `base` when the preset searches DPCM in a lossless frame.
    fn push_dpcm(&self, candidates: &mut Vec<LeafChoice>, base: LeafChoice, luma: bool) {
        if !self.preset.lossless_dpcm || !self.syntax.dpcm_allowed() {
            return;
        }
        candidates.extend([IntraMode::Vertical, IntraMode::Horizontal].map(|mode| {
            if luma {
                LeafChoice {
                    modes: IntraModes {
                        y_mode: mode,
                        ..base.modes
                    },
                    dpcm: Dpcm {
                        y: true,
                        ..base.dpcm
                    },
                    ..base
                }
            } else {
                LeafChoice {
                    modes: IntraModes {
                        uv_mode: ChromaMode::Intra(mode),
                        ..base.modes
                    },
                    dpcm: Dpcm {
                        uv: true,
                        ..base.dpcm
                    },
                    ..base
                }
            }
        }));
    }

    /// The best chroma mode of the `CHROMA_PART` leaf `leaf` over its
    /// collocated luma: the shortlist of chroma SATD, then RD trials.
    fn chroma_choice(&mut self, leaf: &LeafBlock, start: &SyntaxSnapshot) -> Result<LeafChoice> {
        let modes = self.chroma_candidates(leaf, IntraModes::DC)?;
        let mut ranked = Vec::new();
        self.rank(leaf, modes, CHROMA, &mut ranked)?;
        let mut candidates = self.shortlist(ranked);
        self.push_dpcm(&mut candidates, LeafChoice::DC, false);
        self.best(leaf, candidates, CHROMA, start)
    }

    /// The partitions of each node of the luma `tree` at `node`, by key.
    fn record_luma(&mut self, node: PartitionNode, tree: &PartitionTree) -> Result<()> {
        let PartitionTree::Split { kind, children } = tree else {
            self.luma.insert(self.key(node), Partition::None);
            return Ok(());
        };
        self.luma.insert(self.key(node), *kind);
        for (child, tree) in self.syntax.children(node, *kind)?.into_iter().zip(children) {
            self.record_luma(child, tree)?;
        }
        Ok(())
    }

    /// The best intra choice of `leaf`: luma modes on luma alone, the winner
    /// against a palette, the winner with FSC, then the luma transform
    /// partition, then the chroma mode over the coded luma. `None` when no
    /// luma mode passes the SATD `gate`.
    fn intra_choice(
        &mut self,
        node: PartitionNode,
        leaf: &LeafBlock,
        start: &SyntaxSnapshot,
        gate: Option<u64>,
    ) -> Result<Option<LeafChoice>> {
        let luma = self.luma_shortlist(leaf, gate)?;
        if luma.is_empty() {
            return Ok(None);
        }
        let mut choice = self.best(leaf, luma, LUMA, start)?;
        if self.preset.palette
            && self.syntax.palette_allowed(leaf)
            && self.coder.palette.count(self.coder.source, leaf)? >= 2
        {
            let mut candidates = vec![choice];
            for size in (2..=PALETTE_COLORS).rev() {
                if let Some(palette) = self.coder.palette.palette(size) {
                    let palette = LeafChoice::largest(IntraModes {
                        palette: Some(palette),
                        ..IntraModes::DC
                    });
                    if !candidates.contains(&palette) {
                        candidates.push(palette);
                    }
                }
            }
            choice = self.best(leaf, candidates, LUMA, start)?;
        }
        if self.preset.lossless_dpcm && self.syntax.dpcm_allowed() {
            let mut candidates = vec![choice];
            self.push_dpcm(&mut candidates, LeafChoice::DC, true);
            choice = self.best(leaf, candidates, LUMA, start)?;
        }
        if (self.preset.fsc || self.preset.idtx_intra) && self.syntax.fsc_allowed(leaf) {
            let fsc = LeafChoice::largest(IntraModes {
                fsc: true,
                ..choice.modes
            });
            let mut candidates = vec![choice, fsc];
            if self.syntax.lossless_tx_size_allowed(leaf) {
                candidates.push(LeafChoice {
                    lossless_tx_size: true,
                    ..fsc
                });
                #[cfg(test)]
                if FORCE_LOSSLESS_FSC.get() {
                    candidates.drain(..2);
                }
            }
            choice = self.best(leaf, candidates, LUMA, start)?;
        }
        if self.preset.tx_partition_search.at(self.coder.context) {
            let partitions = self.syntax.luma_tx_partitions(leaf)?;
            let candidates = partitions
                .into_iter()
                .map(|tx_partition| LeafChoice {
                    tx_partition,
                    ..choice
                })
                .collect();
            choice = self.best(leaf, candidates, LUMA, start)?;
        }
        if leaf.has_chroma() {
            self.coder.scalar = !self.preset.tcq_type_trellis;
            let luma = self.trial(leaf, choice, LUMA);
            self.coder.scalar = false;
            luma?;
            let luma = self.save(node, None)?;
            let modes = self.chroma_candidates(leaf, choice.modes)?;
            let mut ranked = Vec::new();
            self.rank(leaf, modes, CHROMA, &mut ranked)?;
            let mut chroma: Vec<LeafChoice> = self
                .shortlist(ranked)
                .into_iter()
                .map(|candidate| LeafChoice {
                    modes: candidate.modes,
                    ..choice
                })
                .collect();
            self.push_dpcm(&mut chroma, choice, false);
            choice = self.best(leaf, chroma, CHROMA, &luma)?;
            self.syntax.restore(start)?;
        }
        Ok(Some(choice))
    }
}

/// The squared error between the luma source and the row-major `prediction`
/// of the luma rectangle `(x, y, w, h)` in each quadrant, in raster order.
pub(crate) fn quadrant_sse(
    source: &PaddedSource,
    (x, y, w, h): (usize, usize, usize, usize),
    prediction: &[u16],
) -> Result<[u64; 4]> {
    let (luma, stride, ..) = source.luma();
    let dims = BlockDims::new(w / 2, h / 2).map_err(TileWriterError::Kernel)?;
    let mut out = [0; 4];
    for (index, sse) in out.iter_mut().enumerate() {
        let (dx, dy) = (index % 2 * w / 2, index / 2 * h / 2);
        let at = (y + dy) * stride + x + dx;
        let (Some(source), Some(predicted)) = (luma.get(at..), prediction.get(dy * w + dx..))
        else {
            return Err(TileWriterError::Shape("quadrant outside the source"));
        };
        *sse = kernels().sse(source, stride, predicted, w, dims);
    }
    Ok(out)
}

/// The partition tree of the superblock at `root`, searched with `preset`
/// at `lambda`. With `preset.pd_window`, a superblock of an inter frame
/// with lookahead motion `open_loop` searches only the partitions near the
/// levels of [`first_pass_levels`]; intra frames search every partition.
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
    let levels = motion
        .filter(|_| preset.pd_window.at(coder.context) != u8::MAX)
        .and_then(|_| {
            let (w, _) = root.dimensions().ok()?;
            let depth = u32::from(coder.bit_depth.bits()) - 8;
            first_pass_levels(
                open_loop,
                (root.col4() * 4, root.row4() * 4, w),
                (lambda, depth),
                (preset, coder.context),
            )
        });
    #[cfg(test)]
    PD0_PASSES.set(PD0_PASSES.get() + usize::from(levels.is_some()));
    let mut scratch = core::mem::take(&mut coder.trial_scratch);
    scratch.luma.clear();
    scratch.scored.clear();
    scratch.leaves.clear();
    let mut memo = core::mem::take(&mut scratch.memo);
    let mut trial = TrialCoder::with_scratch(syntax, coder, preset, lambda, motion, scratch);
    trial.reference_intra = reference_intra;
    trial.estimate =
        preset.estimate_residual.at(trial.coder.context) && !trial.syntax.dpcm_allowed();
    let result =
        search_guided_with_memo(&mut trial, root, preset, lambda, levels.as_ref(), &mut memo);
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

/// The shortlist cost `cost` of a compound candidate scaled by the ratio of
/// the squared error `best` of its best compound type to that of its
/// average, `average`.
fn scaled_cost(cost: u64, best: i64, average: i64) -> u64 {
    match (u128::try_from(best), u128::try_from(average)) {
        (Ok(best), Ok(average)) if average > 0 => {
            u64::try_from(u128::from(cost) * best / average).unwrap_or(cost)
        }
        _ => cost,
    }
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

/// `prediction` with `interp_filter = filter`.
fn with_filter(prediction: InterPrediction, filter: InterpolationFilter) -> InterPrediction {
    match prediction {
        InterPrediction::Single(modes) => InterPrediction::Single(InterModes { filter, ..modes }),
        InterPrediction::Compound(modes) => {
            InterPrediction::Compound(CompoundModes { filter, ..modes })
        }
        other @ (InterPrediction::SkipMode { .. } | InterPrediction::Warp(_)) => other,
    }
}

/// A `use_refinemv` variant wins only below this percentage of the cost of
/// the best other variant.
const REFINEMV_MARGIN_PCT: u64 = 97;

/// `Some` result, `None` for a candidate the leaf cannot code.
fn codable<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(TileWriterError::Syntax(EncoderSyntaxError::Unsupported(_))) => Ok(None),
        Err(error) => Err(error),
    }
}

impl PartitionSearch for TrialCoder<'_, '_> {
    /// A tree with an IntraBC leaf replays only in a frame without the
    /// local area, whose vectors depend on what is coded before the leaf.
    fn replays(&self, tree: &PartitionTree) -> bool {
        let replays = !self.syntax.intrabc_local_area()
            || tree.count_leaves(&|choice: &LeafChoice| choice.intrabc.is_some()) == 0;
        #[cfg(test)]
        SKIPPED_REPLAYS.set(SKIPPED_REPLAYS.get() + usize::from(!replays));
        replays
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

    /// The allowed partitions of `node`, without those with a leaf that can
    /// code neither an intra nor an inter block.
    fn partitions(&self, node: PartitionNode) -> Result<Vec<Partition>> {
        let options = self.syntax.partition_options(node)?;
        if let Some(implied) = options.implied().filter(|&p| options.allows(p)) {
            return Ok(vec![implied]);
        }
        let mut allowed = Vec::with_capacity(PARTITIONS.len());
        for partition in PARTITIONS.into_iter().filter(|&p| options.allows(p)) {
            if codable_children(self.syntax, node, partition)? {
                allowed.push(partition);
            }
        }
        if node.is_chroma_part() && !self.luma.is_empty() && self.preset.sdp_chroma_search == 0 {
            let luma = self.luma.get(&self.key(node)).copied();
            let merges: Vec<Partition> = allowed
                .iter()
                .copied()
                .filter(|&p| p == Partition::None || Some(p) == luma)
                .collect();
            if merges.is_empty() {
                return Err(TileWriterError::Shape(
                    "a chroma node that cannot merge luma",
                ));
            }
            return Ok(merges);
        }
        Ok(allowed)
    }

    fn follow_luma(&mut self, luma: Option<(PartitionNode, &PartitionTree)>) -> Result<()> {
        self.luma.clear();
        match luma {
            Some((root, tree)) => self.record_luma(root, tree),
            None => Ok(()),
        }
    }

    fn children(&self, node: PartitionNode, partition: Partition) -> Result<Vec<PartitionNode>> {
        Ok(self.syntax.children(node, partition)?)
    }

    fn key(&self, node: PartitionNode) -> u64 {
        let (w, h) = node.dimensions().unwrap_or_default();
        (node.row4() as u64) << 40 | (node.col4() as u64) << 16 | (w as u64) << 8 | h as u64
    }

    fn block_log2(&self, node: PartitionNode) -> Result<(u32, u32)> {
        let (w, h) = node.dimensions()?;
        Ok((w.ilog2(), h.ilog2()))
    }

    fn origin(&self, node: PartitionNode) -> (usize, usize) {
        (node.col4() * 4, node.row4() * 4)
    }

    /// Codes a leaf that an earlier partition path searched with the
    /// choice it found when `preset.leaf_reuse` keeps that choice and it
    /// codes here, else searches it.
    fn evaluate_leaf(&mut self, node: PartitionNode) -> Result<(RdCost, LeafChoice)> {
        if self
            .coder
            .cancel
            .is_some_and(crate::cancel::CancelToken::is_cancelled)
        {
            return Err(TileWriterError::Cancelled);
        }
        let leaf = self.syntax.leaf(node)?;
        let reuse = self.preset.leaf_reuse.at(self.coder.context);
        let key = (leaf.row4(), leaf.col4(), leaf.block_size());
        let seen = self.leaves.get(&key).and_then(|seen| {
            seen.iter()
                .find(|(block, _)| block.same_block(&leaf))
                .map(|&(_, choice)| choice)
        });
        if let Some(choice) = seen.filter(|choice| reuse > 1 || choice.inter.is_some()) {
            let start = self.save(node, None)?;
            match self.code_leaf(node, choice) {
                Ok(cost) => {
                    #[cfg(test)]
                    REUSED_INTRA.set(REUSED_INTRA.get() + usize::from(choice.inter.is_none()));
                    return Ok((cost, choice));
                }
                Err(
                    TileWriterError::Unsupported(_)
                    | TileWriterError::Syntax(EncoderSyntaxError::Unsupported(_)),
                ) => {
                    self.restore(&start)?;
                }
                Err(error) => return Err(error),
            }
        }
        let found = self.search_leaf(node)?;
        if reuse > 0 {
            let seen = self.leaves.entry(key).or_default();
            match seen.iter_mut().find(|(block, _)| block.same_block(&leaf)) {
                Some(entry) => entry.1 = found.1,
                None => seen.push((leaf, found.1)),
            }
        }
        Ok(found)
    }

    fn code_leaf(&mut self, node: PartitionNode, choice: LeafChoice) -> Result<RdCost> {
        let leaf = self.syntax.leaf(node)?;
        self.coder.scalar = !self.preset.tcq_search_trellis;
        let cost = self.trial(&leaf, choice, ALL);
        self.coder.scalar = false;
        cost
    }

    fn partition_rate(&mut self, node: PartitionNode, partition: Partition) -> Result<Bits> {
        let mut sink = RateSink::adapting();
        Walk::trial(self.syntax, &mut sink).write_partition(node, partition)?;
        Ok(sink.bits)
    }

    fn region_rate(
        &mut self,
        node: PartitionNode,
        partition: Partition,
        intra: bool,
    ) -> Result<Option<Bits>> {
        if !self.syntax.codes_region_type(node, partition)? {
            return Ok(None);
        }
        let mut sink = RateSink::adapting();
        self.syntax
            .write_region_type(node, partition, intra, &mut sink)?;
        Ok(Some(sink.bits))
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

    fn trace_partition(
        &mut self,
        node: PartitionNode,
        partition: Partition,
        cost: Option<RdCost>,
        outcome: PartitionOutcome,
    ) -> Option<usize> {
        let (lambda, trace) = (self.lambda, self.coder.trace.as_mut()?);
        let cost = cost.map(|cost| (cost, cost.cost(lambda)));
        trace.partition_trial(node, partition, cost, outcome)
    }

    fn trace_selected(&mut self, trial: usize) {
        if let Some(trace) = &mut self.coder.trace {
            trace.select_partition(trial);
        }
    }

    fn traces(&self) -> bool {
        self.coder.trace.is_some()
    }
}

impl TrialCoder<'_, '_> {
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
        let tile = if w.min(h) >= 8 { 8u64 } else { 4u64 };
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
        let cost = self.code_leaf(node, choice)?;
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
            return Ok((self.code_leaf(node, choice)?, choice));
        }
        self.scored.clear();
        let mut candidates = Vec::new();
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
            candidates.extend(self.intra_choice(node, &leaf, &start, gate)?);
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
            &mut self.samples,
            &mut candidates,
        )?;
        if inter {
            #[cfg(test)]
            if self.preset.compound_types == FORCED_COMPOUND_TYPES
                && inter_choices
                    .iter()
                    .any(|choice| matches!(choice.inter, Some(InterPrediction::Compound(_))))
                || FORCE_INTERINTRA.get()
                    && inter_choices.iter().any(|choice| {
                        matches!(choice.inter, Some(InterPrediction::Single(single)) if single.interintra.is_some())
                    })
            {
                candidates.clear();
            }
            candidates.append(&mut inter_choices);
        }
        #[cfg(test)]
        if FORCE_INTRABC.get() && candidates.iter().any(|choice| choice.intrabc.is_some()) {
            candidates.retain(|choice| choice.intrabc.is_some());
        }
        let candidates = self.mds0(&leaf, candidates)?;
        let scored = self.best_scored(&leaf, candidates, ALL, &start)?;
        let choice = self.refine_filter(&leaf, scored, &start)?;
        let choice = self.uneven_split(&leaf, choice, &start)?;
        let choice = if self.preset.lossless_inter_tx == 2 {
            self.lossless_tx_size(&leaf, choice, &start)?
        } else {
            choice
        };
        Ok((self.code_leaf(node, choice)?, choice))
    }
}

#[cfg(test)]
impl TrialCoder<'_, '_> {
    /// Records `choice` as the searched choice of `leaf`.
    pub(crate) fn remember_leaf(&mut self, leaf: LeafBlock, choice: LeafChoice) {
        let key = (leaf.row4(), leaf.col4(), leaf.block_size());
        self.leaves.entry(key).or_default().push((leaf, choice));
    }
}

#[path = "compound_search.rs"]
mod compound_search;
pub(crate) use compound_search::choose_opfl_refine_type;
#[cfg(test)]
pub(crate) use compound_search::{
    COMPOUND_DEDUP_REPLACED, SAME_REF_PARTNER_STATS, TYPED_DROPPED, TYPED_REFINED, TYPED_UNITS,
};
#[path = "estimate_search.rs"]
mod estimate_search;
#[path = "interintra_search.rs"]
mod interintra_search;
#[path = "tip_search.rs"]
mod tip_search;
#[cfg(test)]
pub(crate) use tip_search::TIP_NEWMV_ON_NEAR;
