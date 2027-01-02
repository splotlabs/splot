// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Staged mode decision (`fast_md = 1`) shortlist generation.

use splot_recon::InterpolationFilter;

use super::compound::{analytic_jmvd_seed, eval_fast_interintra, refine_compound_mvs};
use super::intra::{
    IntraRates, PLAIN_INTRA_MODES, choose_intra_leaf, maybe_pick_screen_intra, score_intra_modes,
    try_intrabc_leaf, widen_intra_modes,
};
use super::intra_chroma::best_chroma_mode;
use super::refine;
use super::{BlockCosts, FastMdInputs, single_inter_modes, tip_satd, trace_estimated};
use crate::encoder_syntax::{
    Bawp, CompoundMode, CompoundModes, CompoundType, InterPrediction, IntraTileSyntax, LeafBlock,
    MotionVector, WarpModel,
};
use crate::intra_frame::SourceResidualCoder;
use crate::mode_decision::{TrialCoder, codable, luma_prediction_satd, warp_interintra_candidates};
use crate::motion_search::MotionSearch;
use crate::mvd_interp_search::{
    choose_compound_precision, mvd_choice_scored, rank_filters_fast, reselect_single_drl,
    select_drl_bases,
};
use crate::preset::FrameKind;
use crate::rd::coeff_rate::RateSink;
use crate::rd::{Bits, Lambda};
use crate::tile_writer::{InterMode, InterModes, LeafChoice, snap_leaf_prediction, snap_mv};
use crate::trace::{LeafCandidate, ModeOutcome, SearchTrace};

#[derive(Clone, Copy)]
pub(super) struct ScoredCandidate {
    pub(super) cost: u64,
    pub(super) satd: u64,
    pub(super) choice: LeafChoice,
}

type CompoundRefineCandidate = (u64, u64, CompoundModes, [MotionVector; 2]);

#[derive(Default)]
struct Slots {
    best_mvp: Option<ScoredCandidate>,
    second_mvp: Option<ScoredCandidate>,
    best_new: Option<ScoredCandidate>,
    second_new: Option<ScoredCandidate>,
    best_comp: Option<ScoredCandidate>,
    second_comp: Option<ScoredCandidate>,
    second_filter: Option<ScoredCandidate>,
    best_intra: Option<ScoredCandidate>,
}

impl Slots {
    fn update(slot: &mut Option<ScoredCandidate>, cand: ScoredCandidate) {
        if slot.is_none_or(|b| cand.cost < b.cost) {
            *slot = Some(cand);
        }
    }

    #[inline(never)]
    fn update_pair(
        first: &mut Option<ScoredCandidate>,
        second: &mut Option<ScoredCandidate>,
        cand: ScoredCandidate,
    ) {
        if first.is_none_or(|b| cand.cost < b.cost) {
            if let Some(prev) = *first
                && prev.choice != cand.choice
            {
                *second = Some(prev);
            }
            *first = Some(cand);
        } else if first.is_some_and(|b| b.choice != cand.choice)
            && second.is_none_or(|s| cand.cost < s.cost)
        {
            *second = Some(cand);
        }
    }

    fn best_inter(&self) -> Option<ScoredCandidate> {
        [self.best_mvp, self.best_new, self.best_comp]
            .into_iter()
            .flatten()
            .min_by_key(|c| c.cost)
    }

    /// Whether an intra candidate of `cost` enters the shortlist.
    fn admits_intra(&self, cost: u64, margin_pct: u64) -> bool {
        self.best_inter()
            .is_none_or(|inter| cost * 16 <= inter.cost * margin_pct)
    }

    /// Prices `pred` and offers it to the slots. Returns `u64::MAX` without
    /// pricing when the SATD alone cannot beat the last slot or `also`.
    #[inline(never)]
    fn push_inter(
        slot: &mut Option<ScoredCandidate>,
        second: Option<&mut Option<ScoredCandidate>>,
        (syntax, motion, leaf, rate_scale): (&mut IntraTileSyntax, &MotionSearch, &LeafBlock, u64),
        trace: Option<(&mut SearchTrace, Lambda)>,
        pred: InterPrediction,
        (satd, also): (u64, u64),
        fallback_bits: u32,
    ) -> crate::tile_writer::Result<u64> {
        let last = second.as_deref().unwrap_or(slot);
        if satd >= also && last.is_some_and(|last| satd >= last.cost) {
            return Ok(u64::MAX);
        }
        let bits = refine::price_inter_bits(syntax, leaf, pred, fallback_bits)?;
        let cost = satd.saturating_add(rate_scale * motion.bits_cost(bits));
        let choice = LeafChoice::inter(pred);
        if let Some((trace, lambda)) = trace {
            let scale = (lambda, rate_scale * motion.sad_lambda_q8());
            trace_estimated(trace, leaf, scale, 0..1, choice, (satd, cost - satd));
        }
        let cand = ScoredCandidate { cost, satd, choice };
        match second {
            Some(sec) => Self::update_pair(slot, sec, cand),
            None => Self::update(slot, cand),
        }
        Ok(cost)
    }

    #[inline(never)]
    fn build_shortlist(
        self,
        syntax: &mut IntraTileSyntax,
        leaf: &LeafBlock,
        intra_margin_pct: u64,
        (area, max_keep): (u64, usize),
        trace: Option<(&mut SearchTrace, usize)>,
    ) -> crate::tile_writer::Result<([LeafChoice; 4], usize)> {
        let mut primary = [None; 4];
        let mut primary_len = 0usize;
        for cand in [self.best_mvp, self.best_new, self.best_comp]
            .into_iter()
            .flatten()
        {
            primary[primary_len] = Some(cand);
            primary_len += 1;
        }
        if let Some(intra) = self.best_intra
            && self.admits_intra(intra.cost, intra_margin_pct)
        {
            primary[primary_len] = Some(intra);
            primary_len += 1;
        }
        for i in 1..primary_len {
            let mut j = i;
            while j > 0
                && primary[j - 1].map_or(u64::MAX, |x| x.cost)
                    > primary[j].map_or(u64::MAX, |x| x.cost)
            {
                primary.swap(j - 1, j);
                j -= 1;
            }
        }

        let mut secondary = [
            self.second_mvp,
            self.second_new,
            self.second_comp,
            self.second_filter,
        ];
        crate::sort_small_by_key(&mut secondary, |c| c.map_or(u64::MAX, |x| x.cost));

        let best = primary[0];
        let limit = if best.is_some_and(|b| b.satd <= (area >> 2)) {
            1
        } else {
            max_keep
        };
        let admitted_intra = self.best_intra.filter(|intra| {
            self.admits_intra(intra.cost, intra_margin_pct)
                && best.is_some_and(|b| intra.cost <= b.cost.saturating_add(b.cost >> 3))
        });
        let cost_cap = best.map_or(u64::MAX, |b| b.cost.saturating_mul(5) / 4);
        let mut out = [LeafChoice::DC; 4];
        let mut advanced = Vec::new();
        let mut kept = 0usize;
        for cand in primary[..primary_len]
            .iter()
            .chain(secondary.iter())
            .flatten()
        {
            if kept >= limit {
                break;
            }
            let keep_uncond = kept == 0
                || cand.choice.inter_pred().is_none()
                || matches!(
                    cand.choice.inter_pred(),
                    Some(InterPrediction::SkipMode { .. })
                );
            if !keep_uncond && cand.cost > cost_cap {
                continue;
            }
            let mut choice = cand.choice;
            if let Some(pred) = choice.inter_pred() {
                let Some(snapped) = codable(snap_leaf_prediction(
                    syntax,
                    leaf,
                    pred,
                    choice.compound_precision,
                ))?
                else {
                    continue;
                };
                choice.prediction = crate::tile_writer::LeafPrediction::Inter(snapped);
            }
            if out[..kept].contains(&choice) {
                continue;
            }
            if trace.is_some() {
                advanced.push(LeafCandidate::from(cand.choice));
            }
            out[kept] = choice;
            kept += 1;
        }
        if let Some(intra) = admitted_intra
            && limit >= 2
            && !out[..kept].contains(&intra.choice)
        {
            if kept < limit {
                out[kept] = intra.choice;
                if trace.is_some() {
                    advanced.push(LeafCandidate::from(intra.choice));
                }
                kept += 1;
            } else if out[limit - 1].inter_pred().is_some() {
                out[limit - 1] = intra.choice;
                if trace.is_some() {
                    let _ = advanced.pop();
                    advanced.push(LeafCandidate::from(intra.choice));
                }
            }
        }
        if let Some((trace, traced)) = trace {
            trace.settle_unsettled(
                traced,
                &advanced,
                (ModeOutcome::Advanced, ModeOutcome::Pruned),
            );
        }
        if kept == 0 {
            out[0] = LeafChoice::DC;
            kept = 1;
        }
        Ok((out, kept))
    }
}

#[inline]
fn single_shortlist(
    choice: LeafChoice,
    trace: Option<&mut SearchTrace>,
    traced: usize,
) -> ([LeafChoice; 4], usize) {
    if let Some(trace) = trace {
        trace.settle_unsettled(
            traced,
            &[choice.into()],
            (ModeOutcome::Advanced, ModeOutcome::Pruned),
        );
    }
    single_list(choice)
}

#[inline]
const fn single_list(choice: LeafChoice) -> ([LeafChoice; 4], usize) {
    ([choice, LeafChoice::DC, LeafChoice::DC, LeafChoice::DC], 1)
}

/// Builds a class-diverse shortlist (`1..=4` candidates) for `fast_md = 1`.
#[inline(never)]
pub(crate) fn choose_leaf_shortlist(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
) -> crate::tile_writer::Result<([LeafChoice; 4], usize)> {
    let (w, h) = leaf.dimensions()?;
    let rect = (leaf.col4() * 4, leaf.row4() * 4, w, h);
    let inter_ok = syntax.inter_frame()
        && syntax.inter_allowed(leaf)
        && (inputs.preset.large_inter || w.max(h) <= 64);

    if inter_ok && let Some(motion) = inputs.motion {
        return inter_shortlist(syntax, coder, lambda, inputs, leaf, rect, motion);
    }

    let choice = choose_intra_leaf(syntax, coder, lambda, inputs, leaf, None)?;
    if inputs.preset.lossless_dpcm && syntax.dpcm_allowed() {
        let mut cands = Vec::with_capacity(4);
        cands.push(choice);
        if !leaf.is_chroma_part() {
            super::intra::push_dpcm_candidates(syntax, leaf, choice, true, &mut cands)?;
        }
        if leaf.has_chroma() {
            super::intra::push_dpcm_candidates(syntax, leaf, choice, false, &mut cands)?;
        }
        let mut list = [choice; 4];
        let len = cands.len().min(4);
        for (slot, cand) in list.iter_mut().zip(cands.iter().take(len)) {
            *slot = *cand;
        }
        return Ok((list, len));
    }
    Ok(single_list(choice))
}

/// `modes` with a BAWP scale (`chroma = false` for Stage-A luma scoring) and
/// its luma SATD; `None` where `leaf` does not read `use_bawp` or the template
/// leaves the reference.
pub(super) fn bawp_satd(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    modes: InterModes,
    explicit_scale: Option<bool>,
) -> crate::tile_writer::Result<Option<(InterPrediction, u64)>> {
    if !codable(syntax.bawp_reads(leaf, modes).map_err(Into::into))?.unwrap_or(false) {
        return Ok(None);
    }
    let pred = InterPrediction::Single(InterModes {
        bawp: Some(Bawp {
            explicit_scale,
            chroma: false,
        }),
        ..modes
    });
    Ok(luma_prediction_satd(syntax, leaf, pred)?.map(|satd| (pred, satd)))
}

/// Ranks `scales` via Stage-A luma SATD (`chroma = false`) and confirms the top
/// scale on Stage-B unified `(luma, chroma)` SATD + rate against plain `modes`,
/// returning `(winner_prediction, winner_luma_satd)` only when BAWP wins.
#[inline(never)]
pub(super) fn best_fast_bawp(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    dims: (usize, usize),
    chroma_lambda_pct: u8,
    modes: InterModes,
    scales: &[Option<bool>],
) -> crate::tile_writer::Result<Option<(InterPrediction, u64)>> {
    if !codable(syntax.bawp_reads(leaf, modes).map_err(Into::into))?.unwrap_or(false) {
        return Ok(None);
    }
    let top_scale = match scales {
        [] => return Ok(None),
        [only] => *only,
        _ => {
            let mut best: Option<(u64, Option<bool>)> = None;
            for &explicit_scale in scales {
                if let Some((pred, satd)) = bawp_satd(syntax, leaf, modes, explicit_scale)? {
                    let mut sink = RateSink::adapting();
                    syntax.price_inter_modes(leaf, pred, &mut sink)?;
                    let cost = satd.saturating_add(motion.satd_bits_cost(dims, sink.bits));
                    if best.is_none_or(|(c, _)| cost < c) {
                        best = Some((cost, explicit_scale));
                    }
                }
            }
            let Some((_, scale)) = best else {
                return Ok(None);
            };
            scale
        }
    };
    if !leaf.has_chroma() {
        let bawp_pred = InterPrediction::Single(InterModes {
            bawp: Some(Bawp {
                explicit_scale: top_scale,
                chroma: false,
            }),
            ..modes
        });
        let Some(bawp_satd_y) = luma_prediction_satd(syntax, leaf, bawp_pred)? else {
            return Ok(None);
        };
        let Some(base_satd_y) = luma_prediction_satd(syntax, leaf, InterPrediction::Single(modes))?
        else {
            return Ok(None);
        };
        let (mut bs, mut ws) = (RateSink::adapting(), RateSink::adapting());
        syntax.price_inter_modes(leaf, InterPrediction::Single(modes), &mut bs)?;
        syntax.price_inter_modes(leaf, bawp_pred, &mut ws)?;
        let base_cost = base_satd_y.saturating_add(motion.satd_bits_cost(dims, bs.bits));
        let bawp_cost = bawp_satd_y.saturating_add(motion.satd_bits_cost(dims, ws.bits));
        return Ok((bawp_cost < base_cost).then_some((bawp_pred, bawp_satd_y)));
    }
    let Some((base_score, _)) = TrialCoder::score_inter_planes(
        syntax,
        motion,
        leaf,
        dims,
        chroma_lambda_pct,
        InterPrediction::Single(modes),
    )?
    else {
        return Ok(None);
    };
    let mut best: Option<(u64, InterPrediction, u64)> = None;
    for chroma in [true, false] {
        let pred = InterPrediction::Single(InterModes {
            bawp: Some(Bawp {
                explicit_scale: top_scale,
                chroma,
            }),
            ..modes
        });
        if let Some((score, satd_y)) =
            TrialCoder::score_inter_planes(syntax, motion, leaf, dims, chroma_lambda_pct, pred)?
            && score < base_score
            && best.is_none_or(|(bs, ..)| score < bs)
        {
            best = Some((score, pred, satd_y));
        }
    }
    Ok(best.map(|(_, pred, satd_y)| (pred, satd_y)))
}

#[allow(clippy::too_many_arguments, reason = "borrows the state in parts")]
#[inline(never)]
fn inter_shortlist(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    lambda: Lambda,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    rect: (usize, usize, usize, usize),
    motion: &MotionSearch,
) -> crate::tile_writer::Result<([LeafChoice; 4], usize)> {
    let fast_me = inputs.preset.fast_me.at(inputs.context);
    let estimate_res = inputs.preset.estimate_residual.at(inputs.context);
    let is_leaf = inputs.context.frame == FrameKind::Leaf;
    let screen_tools = inputs.preset.palette || inputs.preset.fsc || coder.intrabc.is_some();
    let (_, _, w, h) = rect;
    let eval_filter = InterpolationFilter::EightTap;
    let rate_scale = crate::kernels::satd_tile(w, h);
    let area = (w * h) as u64;
    let traced = coder.trace.as_ref().map_or(0, SearchTrace::len);
    let ref_count = syntax.reference_count();
    let bru_ref = syntax.bru_ref();
    let drl_cap = syntax.drl_count().min(if estimate_res { 3 } else { 4 });
    let mut slots = Slots::default();

    let mut costs = BlockCosts::new(motion, rect);
    if syntax.skip_mode_allowed(leaf)
        && let Some(refs) = syntax.skip_mode_refs(leaf)
    {
        let skip_cap = syntax.drl_count().min(if estimate_res { 2 } else { 3 });
        for drl in 0..skip_cap {
            let pred = InterPrediction::SkipMode { drl };
            let Some(mvs) = codable(syntax.inter_mvs(leaf, pred).map_err(Into::into))? else {
                continue;
            };
            let satd = costs.average_satd(syntax, [(refs.0, mvs[0]), (refs.1, mvs[1])])?;
            Slots::push_inter(
                &mut slots.best_mvp,
                Some(&mut slots.second_mvp),
                (syntax, motion, leaf, rate_scale),
                coder.trace.as_mut().map(|t| (t, lambda)),
                pred,
                (satd, 0),
                2 + drl as u32,
            )?;
            if satd == 0 {
                return Ok(single_shortlist(
                    LeafChoice::inter(pred),
                    coder.trace.as_mut(),
                    traced,
                ));
            }
        }
    }

    let max_refs = ref_count.min(3);
    let mut all_mvs_buf = Vec::with_capacity(max_refs);
    for rf in 0..max_refs {
        all_mvs_buf.push(if bru_ref == Some(rf) {
            crate::encoder_syntax::SingleMvs {
                global: MotionVector::default(),
                near: Vec::new(),
                new_bases: Vec::new(),
                stack: Vec::new(),
            }
        } else {
            syntax.single_mvs(leaf, rf)?
        });
    }
    let prune_margin = if inputs.preset.hme_ref_prune > 0 {
        inputs.preset.hme_ref_prune
    } else if fast_me >= 2 {
        4
    } else {
        6
    };
    let hme_mask = motion.hme_ref_mask(
        rect,
        &all_mvs_buf,
        bru_ref,
        syntax.ref_backward_mask(),
        prune_margin,
    );

    let mut searched_mvs: [Option<(MotionVector, u64)>; 4] = [None; 4];
    let push_new = |slots: &mut Slots, trace: Option<&mut SearchTrace>, (cost, satd, pred)| {
        let choice = LeafChoice::inter(pred);
        if let Some(trace) = trace {
            let scale = (lambda, rate_scale * motion.sad_lambda_q8());
            trace_estimated(trace, leaf, scale, 0..1, choice, (satd, cost - satd));
        }
        Slots::update_pair(
            &mut slots.best_new,
            &mut slots.second_new,
            ScoredCandidate { cost, satd, choice },
        );
    };
    let mut best_single_satd = u64::MAX;
    let mut best_sad0 = u64::MAX;
    let mut best_single: Option<(InterModes, u64)> = None;

    for (rf, mvs) in all_mvs_buf.iter().enumerate() {
        if bru_ref == Some(rf) {
            continue;
        }
        let allowed_new = (hme_mask >> rf) & 1 != 0;
        let near_limit = if rf == 0 { drl_cap } else { drl_cap.min(2) };
        let mut best_ref_sad = u64::MAX;

        for (drl, &mv) in mvs.near.iter().take(near_limit).enumerate() {
            if rf > 0 && drl > 0 && !allowed_new {
                continue;
            }
            let satd = costs.satd(syntax, (rf, mv))?;
            if drl == 0 {
                best_ref_sad = costs.sad(syntax, (rf, mv))?;
                if rf == 0 {
                    best_sad0 = best_ref_sad;
                }
            }
            let modes = single_inter_modes(rf, InterMode::Near, drl, MotionVector::default());
            let pred = InterPrediction::Single(modes);
            let cost = Slots::push_inter(
                &mut slots.best_mvp,
                Some(&mut slots.second_mvp),
                (syntax, motion, leaf, rate_scale),
                coder.trace.as_mut().map(|t| (t, lambda)),
                pred,
                (satd, best_single.map_or(u64::MAX, |(_, cost)| cost)),
                3 + drl as u32 + rf as u32,
            )?;
            best_single_satd = best_single_satd.min(satd);
            if best_single.is_none_or(|(_, bc)| cost < bc) {
                best_single = Some((modes, cost));
            }
            if satd == 0 && rf == 0 && drl == 0 {
                return Ok(single_shortlist(
                    LeafChoice::inter(pred),
                    coder.trace.as_mut(),
                    traced,
                ));
            }
        }

        if (rf == 0 || allowed_new) && !mvs.near.iter().take(near_limit).any(|&n| n == mvs.global) {
            let satd = costs.satd(syntax, (rf, mvs.global))?;
            let modes = single_inter_modes(rf, InterMode::Global, 0, MotionVector::default());
            let pred = InterPrediction::Single(modes);
            let cost = Slots::push_inter(
                &mut slots.best_mvp,
                Some(&mut slots.second_mvp),
                (syntax, motion, leaf, rate_scale),
                coder.trace.as_mut().map(|t| (t, lambda)),
                pred,
                (satd, best_single.map_or(u64::MAX, |(_, cost)| cost)),
                4 + rf as u32,
            )?;
            best_single_satd = best_single_satd.min(satd);
            if best_single.is_none_or(|(_, bc)| cost < bc) {
                best_single = Some((modes, cost));
            }
        }

        let is_future = (syntax.ref_backward_mask() >> rf) & 1 != 0;
        let sad_bad = best_sad0 != u64::MAX
            && best_ref_sad != u64::MAX
            && if rf >= 2 {
                best_ref_sad > best_sad0.saturating_mul(2).saturating_add(area)
            } else if rf == 1 && !is_future {
                best_ref_sad > best_sad0.saturating_mul(3).saturating_add(area)
            } else {
                best_ref_sad > best_sad0.saturating_mul(4).saturating_add(area)
            };
        if !allowed_new || (rf >= 1 && sad_bad) {
            continue;
        }

        let mut seeds = [MotionVector::default(); 8];
        let mut seed_len = 0usize;
        for &mv in mvs.near.iter().chain(&mvs.stack) {
            if !seeds[..seed_len].contains(&mv) && seed_len < seeds.len() {
                seeds[seed_len] = mv;
                seed_len += 1;
            }
        }
        let (primary_idx, secondary_idx) =
            select_drl_bases(syntax, motion, rf, rect, mvs, drl_cap)?;
        let search_base = mvs.new_bases.get(primary_idx).copied().unwrap_or_default();
        let found0 = motion.search(syntax, rf, rect, &seeds[..seed_len], search_base)?;
        let mut found_cands = [found0, MotionVector::default()];
        let mut found_len = 1usize;
        if !estimate_res
            && fast_me == 0
            && let Some(sec_idx) = secondary_idx
            && let Some(&sec_base) = mvs.new_bases.get(sec_idx)
        {
            let found1 = motion.search(syntax, rf, rect, &seeds[..seed_len], sec_base)?;
            if found1 != found0 {
                found_cands[1] = found1;
                found_len = 2;
            }
        }
        let mv_step = syntax.mv_step();
        if let Some((drl, snapped, rate_sad)) = reselect_single_drl(
            syntax,
            motion,
            leaf,
            rect,
            (rf, mvs),
            &found_cands[..found_len],
            drl_cap,
        )? {
            let raw_found = if found_len > 1
                && snap_mv(found_cands[0], mvs.new_bases[drl], mv_step) != snapped
            {
                found_cands[1]
            } else {
                found_cands[0]
            };
            let modes = single_inter_modes(rf, InterMode::New, drl, snapped);
            let ((coded_cost, coded_satd, coded_modes), alt) =
                if syntax.per_block_mv_precision() || syntax.adaptive_mvd() {
                    mvd_choice_scored(
                        syntax,
                        motion,
                        leaf,
                        modes,
                        raw_found,
                        (mvs.global, &mvs.near),
                        false,
                    )?
                } else {
                    let satd = costs.satd(syntax, (rf, snapped))?;
                    let cost = satd.saturating_add(rate_scale * rate_sad);
                    ((cost, satd, modes), None)
                };
            let mut win = (coded_cost, coded_satd, coded_modes);
            if let Some((alt_cost, alt_satd, alt_modes)) = alt
                && alt_cost < win.0
            {
                win = (alt_cost, alt_satd, alt_modes);
            }
            best_single_satd = best_single_satd.min(win.1);
            if rf < searched_mvs.len() {
                searched_mvs[rf] = Some((win.2.mv, win.1));
            }
            if best_single.is_none_or(|(_, bc)| win.0 < bc) {
                best_single = Some((win.2, win.0));
            }
            let is_dup = |mv: MotionVector| {
                mv == mvs.global || mvs.near.iter().take(near_limit).any(|&n| n == mv)
            };
            if coded_cost != u64::MAX && !is_dup(coded_modes.mv) {
                push_new(
                    &mut slots,
                    coder.trace.as_mut(),
                    (coded_cost, coded_satd, InterPrediction::Single(coded_modes)),
                );
            }
            if let Some((alt_cost, alt_satd, alt_modes)) = alt
                && !is_dup(alt_modes.mv)
            {
                push_new(
                    &mut slots,
                    coder.trace.as_mut(),
                    (alt_cost, alt_satd, InterPrediction::Single(alt_modes)),
                );
            }
        }
    }

    if inputs.preset.tip > 0 && syntax.tip_allowed(leaf)? {
        let tip = syntax.single_mvs(leaf, ref_count)?;
        for drl in 0..tip.near.len().min(drl_cap).min(3) {
            let modes =
                single_inter_modes(ref_count, InterMode::Near, drl, MotionVector::default());
            let pred = InterPrediction::Single(modes);
            if let Some(satd) = tip_satd(syntax, coder, (leaf, rect), (pred, tip.near[drl]))? {
                Slots::push_inter(
                    &mut slots.best_mvp,
                    Some(&mut slots.second_mvp),
                    (syntax, motion, leaf, rate_scale),
                    coder.trace.as_mut().map(|t| (t, lambda)),
                    pred,
                    (satd, 0),
                    4 + drl as u32,
                )?;
            }
        }
        if inputs.preset.tip_newmv
            && let Some((cost, satd, modes)) = crate::mode_decision::tip_newmv_search(
                syntax,
                coder,
                motion,
                leaf,
                (&tip, inputs.preset, drl_cap, true),
                (
                    slots.best_inter().map(|b| b.satd),
                    searched_mvs[0].map(|(mv, _)| mv),
                ),
            )?
        {
            push_new(
                &mut slots,
                coder.trace.as_mut(),
                (cost, satd, InterPrediction::Single(modes)),
            );
        }
    }

    let has_future = syntax.ref_backward_mask() != 0;
    let has_compound = inputs.preset.compound_candidates > 0
        && (is_leaf || has_future)
        && syntax.compound_allowed(leaf)
        && !motion.skips_compound(rect);
    if has_compound {
        let pairs = syntax.compound_pairs();
        let ref_sad_cap = slots
            .best_inter()
            .map_or(u64::MAX, |b| b.satd.saturating_mul(3) / 2 + area);
        let mut pairs_tried = 0usize;
        let max_pairs = if estimate_res {
            1
        } else {
            usize::from(inputs.preset.compound_refs).clamp(1, 2)
        };
        let mut refine_pool: [Option<CompoundRefineCandidate>; 2] = [None; 2];
        let mut best_newnew: Option<(u64, u64, CompoundModes)> = None;
        for (r0, r1) in pairs {
            if bru_ref == Some(r0) || bru_ref == Some(r1) {
                continue;
            }
            if r0 == r1 && (!inputs.preset.same_ref_modes || r0 != 0) {
                continue;
            }
            if pairs_tried >= max_pairs {
                break;
            }
            pairs_tried += 1;

            let base_comp = CompoundModes {
                refs: (r0, r1),
                mode: CompoundMode::NearNear,
                drl: [0, 0],
                mvs: [MotionVector::default(); 2],
                jmvd_scale_mode: 0,
                amvd: false,
                filter: eval_filter,
                optflow: false,
                refinemv: false,
                local_warp: false,
                blend: CompoundType::default(),
            };

            let refine_type = coder.opfl_refine_type;
            let mut score_comp = |syntax: &mut IntraTileSyntax,
                                  (costs, slots): (&mut BlockCosts<'_>, &mut Slots),
                                  comp: CompoundModes,
                                  mvs: [MotionVector; 2]|
             -> crate::tile_writer::Result<()> {
                let pred = InterPrediction::Compound(comp);
                let refine_all = refine::refine_all_active(syntax, leaf, comp, mvs, refine_type)?;
                let satd =
                    if refine_all && let Some(satd) = luma_prediction_satd(syntax, leaf, pred)? {
                        satd
                    } else {
                        costs.average_satd(syntax, [(r0, mvs[0]), (r1, mvs[1])])?
                    };
                let cost = Slots::push_inter(
                    &mut slots.best_comp,
                    Some(&mut slots.second_comp),
                    (syntax, motion, leaf, rate_scale),
                    coder.trace.as_mut().map(|t| (t, lambda)),
                    pred,
                    (satd, 0),
                    6,
                )?;
                if cost < u64::MAX
                    && comp.mode == CompoundMode::NewNew
                    && comp.refs.0 != comp.refs.1
                    && !comp.amvd
                    && satd > (area >> 1)
                    && best_newnew.is_none_or(|(c, ..)| cost < c)
                {
                    best_newnew = Some((cost, satd, CompoundModes { mvs, ..comp }));
                }
                if cost < u64::MAX
                    && satd > (area >> 2)
                    && matches!(
                        comp.mode,
                        CompoundMode::NewNear | CompoundMode::NearNew | CompoundMode::NewNew
                    )
                {
                    let entry = (cost, satd, comp, mvs);
                    if refine_pool[1].is_none_or(|(c, ..)| cost < c) {
                        refine_pool[1] = Some(entry);
                        if refine_pool[0].is_none_or(|(c, ..)| cost < c) {
                            refine_pool.swap(0, 1);
                        }
                    }
                }
                Ok(())
            };

            let mut tested = 0usize;
            let max_drl_sum = if estimate_res { 1 } else { 2 };
            for (drl, mvs) in syntax.near_near_mvs(leaf, (r0, r1))? {
                if drl[0] >= 2 || drl[1] >= 2 || drl[0] + drl[1] > max_drl_sum {
                    continue;
                }
                if tested >= 4 {
                    break;
                }
                let s0 = costs.sad(syntax, (r0, mvs[0]))?;
                let s1 = costs.sad(syntax, (r1, mvs[1]))?;
                if s0.min(s1) > ref_sad_cap {
                    continue;
                }
                tested += 1;
                score_comp(
                    syntax,
                    (&mut costs, &mut slots),
                    CompoundModes { drl, ..base_comp },
                    mvs,
                )?;
            }

            if (r0 == 0 && r1 == 1) || (r0 == r1) {
                let gg = CompoundModes {
                    mode: CompoundMode::GlobalGlobal,
                    ..base_comp
                };
                let mvs = syntax.inter_mvs(leaf, InterPrediction::Compound(gg));
                if let Some(mvs) = codable(mvs.map_err(Into::into))? {
                    score_comp(syntax, (&mut costs, &mut slots), gg, mvs)?;
                }
            }

            let mv0 = searched_mvs.get(r0).and_then(|x| *x).map(|(m, _)| m);
            let mv1 = searched_mvs.get(r1).and_then(|x| *x).map(|(m, _)| m);
            if r0 == r1 {
                if let Some(first) = mv0 {
                    for drl in 0..syntax.drl_count().min(2) {
                        let c = CompoundModes {
                            mode: CompoundMode::NearNew,
                            drl: [drl, 0],
                            mvs: [MotionVector::default(), first],
                            ..base_comp
                        };
                        let mvs = syntax.inter_mvs(leaf, InterPrediction::Compound(c));
                        if let Some(resolved) = codable(mvs.map_err(Into::into))? {
                            score_comp(syntax, (&mut costs, &mut slots), c, resolved)?;
                        }
                    }
                }
                continue;
            }
            for (ok, mode, mvs) in [
                (
                    mv0.is_some(),
                    CompoundMode::NewNear,
                    [mv0.unwrap_or_default(), MotionVector::default()],
                ),
                (
                    mv1.is_some(),
                    CompoundMode::NearNew,
                    [MotionVector::default(), mv1.unwrap_or_default()],
                ),
                (
                    mv0.is_some() && mv1.is_some(),
                    CompoundMode::NewNew,
                    [mv0.unwrap_or_default(), mv1.unwrap_or_default()],
                ),
            ] {
                if ok {
                    let c = CompoundModes {
                        mode,
                        mvs,
                        ..base_comp
                    };
                    let mvs = syntax.inter_mvs(leaf, InterPrediction::Compound(c));
                    if let Some(resolved) = codable(mvs.map_err(Into::into))? {
                        score_comp(syntax, (&mut costs, &mut slots), c, resolved)?;
                    }
                }
            }
            if let (Some(mv0), Some(mv1)) = (mv0, mv1) {
                let mut try_jmvd =
                    |syntax: &mut IntraTileSyntax,
                     (costs, slots): (&mut BlockCosts<'_>, &mut Slots),
                     scale: u8,
                     mvs: [MotionVector; 2]|
                     -> crate::tile_writer::Result<Option<[MotionVector; 2]>> {
                        let c = CompoundModes {
                            mode: CompoundMode::JointNew,
                            jmvd_scale_mode: scale,
                            mvs,
                            ..base_comp
                        };
                        let resolved = codable(
                            syntax
                                .inter_mvs(leaf, InterPrediction::Compound(c))
                                .map_err(Into::into),
                        )?;
                        if let Some(resolved) = resolved {
                            score_comp(syntax, (costs, slots), c, resolved)?;
                        }
                        Ok(resolved)
                    };
                if inputs.preset.jmvd_scales > 1
                    && let Some((coded_list, d1, d2)) = codable(
                        syntax
                            .compound_joint_projection((r0, r1))
                            .map_err(Into::into),
                    )?
                    && let Some(bases) = codable(
                        syntax
                            .compound_bases(
                                leaf,
                                &CompoundModes {
                                    mode: CompoundMode::JointNew,
                                    ..base_comp
                                },
                            )
                            .map_err(Into::into),
                    )?
                    && let Some(base_c) = bases[coded_list]
                {
                    let base_other = codable(
                        syntax
                            .inter_mvs(
                                leaf,
                                InterPrediction::Compound(CompoundModes {
                                    mode: CompoundMode::JointNew,
                                    mvs: [base_c; 2],
                                    ..base_comp
                                }),
                            )
                            .map_err(Into::into),
                    )?
                    .map_or([mv0, mv1][1 - coded_list], |r| r[1 - coded_list]);
                    let step = syntax.mv_step();
                    let raw = [mv0, mv1];
                    let (seed0, _) = analytic_jmvd_seed(
                        (d1, d2),
                        (0, false, step),
                        (raw[coded_list], base_c),
                        (raw[1 - coded_list], base_other),
                    );
                    let mut mvs0 = raw;
                    mvs0[coded_list] = seed0;
                    let resolved0 = try_jmvd(syntax, (&mut costs, &mut slots), 0, mvs0)?;
                    let mut best_nz: Option<(i64, u8, MotionVector)> = None;
                    for scale in 1..inputs
                        .preset
                        .jmvd_scales
                        .min(crate::encoder_syntax::JMVD_SCALE_MODES)
                    {
                        let (seed, res) = analytic_jmvd_seed(
                            (d1, d2),
                            (scale, false, step),
                            (raw[coded_list], base_c),
                            (raw[1 - coded_list], base_other),
                        );
                        if best_nz.is_none_or(|(best_res, ..)| res < best_res) {
                            best_nz = Some((res, scale, seed));
                        }
                    }
                    if let Some((_, scale, seed)) = best_nz {
                        let mut mvs_nz = raw;
                        mvs_nz[coded_list] = seed;
                        let c_nz = CompoundModes {
                            mode: CompoundMode::JointNew,
                            jmvd_scale_mode: scale,
                            mvs: mvs_nz,
                            ..base_comp
                        };
                        if let Some(res_nz) = codable(
                            syntax
                                .inter_mvs(leaf, InterPrediction::Compound(c_nz))
                                .map_err(Into::into),
                        )? && resolved0 != Some(res_nz)
                        {
                            score_comp(syntax, (&mut costs, &mut slots), c_nz, res_nz)?;
                        }
                    }
                } else {
                    try_jmvd(syntax, (&mut costs, &mut slots), 0, [mv0, mv1])?;
                }
            }
        }

        for (_, satd, comp, resolved) in refine_pool.into_iter().flatten() {
            if let Some((refined_mvs, refined_satd, _)) =
                refine_compound_mvs(syntax, motion, leaf, comp, resolved, satd)?
            {
                let refined = CompoundModes {
                    mvs: refined_mvs,
                    ..comp
                };
                Slots::push_inter(
                    &mut slots.best_comp,
                    Some(&mut slots.second_comp),
                    (syntax, motion, leaf, rate_scale),
                    coder.trace.as_mut().map(|t| (t, lambda)),
                    InterPrediction::Compound(refined),
                    (refined_satd, 0),
                    6,
                )?;
            }
        }

        if inputs.preset.compound_local_warp
            && let Some((plain_cost, avg_satd, nn)) = best_newnew
            && avg_satd > (area >> 1)
        {
            let local = CompoundModes {
                local_warp: true,
                filter: InterpolationFilter::EightTap,
                optflow: false,
                refinemv: false,
                blend: CompoundType::default(),
                ..nn
            };
            let pred = InterPrediction::Compound(local);
            if codable(syntax.inter_mvs(leaf, pred).map_err(Into::into))?.is_some()
                && let Some(local_satd) = luma_prediction_satd(syntax, leaf, pred)?
            {
                Slots::push_inter(
                    &mut slots.best_comp,
                    Some(&mut slots.second_comp),
                    (syntax, motion, leaf, rate_scale),
                    coder.trace.as_mut().map(|t| (t, lambda)),
                    pred,
                    (local_satd, plain_cost),
                    7,
                )?;
            }
        }

        if let Some(ScoredCandidate {
            satd: best_comp_satd,
            choice,
            ..
        }) = slots.best_comp
            && let Some(InterPrediction::Compound(best_comp)) = choice.inter_pred()
        {
            if (inputs.preset.opfl || inputs.preset.opfl_refine_choose || inputs.preset.refinemv)
                && let Some(comp_mvs) = codable(
                    syntax
                        .inter_mvs(leaf, InterPrediction::Compound(best_comp))
                        .map_err(Into::into),
                )?
            {
                refine::eval_compound_refinements(
                    syntax,
                    leaf,
                    best_comp,
                    (comp_mvs, best_comp_satd, coder.opfl_refine_type),
                    (
                        inputs.preset.opfl || inputs.preset.opfl_refine_choose,
                        inputs.preset.refinemv,
                    ),
                    |syntax, cand, satd| {
                        Slots::push_inter(
                            &mut slots.best_comp,
                            Some(&mut slots.second_comp),
                            (syntax, motion, leaf, rate_scale),
                            coder.trace.as_mut().map(|t| (t, lambda)),
                            InterPrediction::Compound(cand),
                            (satd, 0),
                            7,
                        )?;
                        Ok(())
                    },
                )?;
            }

            if inputs.preset.compound_types > 0
                && best_comp_satd > (area >> 1)
                && let Some(blend_cand) = refine::eval_compound_blend(
                    syntax,
                    motion,
                    leaf,
                    best_comp,
                    (best_comp_satd, coder.opfl_refine_type),
                    lambda,
                )?
            {
                let pred = InterPrediction::Compound(blend_cand);
                if let Some(satd) = luma_prediction_satd(syntax, leaf, pred)? {
                    Slots::push_inter(
                        &mut slots.best_comp,
                        Some(&mut slots.second_comp),
                        (syntax, motion, leaf, rate_scale),
                        coder.trace.as_mut().map(|t| (t, lambda)),
                        pred,
                        (satd, 0),
                        7,
                    )?;
                }
            }
        }
        if let Some(ScoredCandidate {
            cost: comp_cost,
            choice:
                LeafChoice {
                    prediction:
                        crate::tile_writer::LeafPrediction::Inter(InterPrediction::Compound(comp)),
                    ..
                },
            ..
        }) = slots.best_comp
            && !comp.amvd
            && !comp.local_warp
            && comp.mode.has_newmv()
            && comp.drl[0] == 0
            && syntax.per_block_mv_precision()
        {
            let (prec_comp, prec, prec_cost, prec_satd) =
                choose_compound_precision(syntax, motion, leaf, comp)?;
            if prec.is_some() && prec_cost < comp_cost {
                Slots::update_pair(
                    &mut slots.best_comp,
                    &mut slots.second_comp,
                    ScoredCandidate {
                        cost: prec_cost,
                        satd: prec_satd,
                        choice: LeafChoice::compound_with_prec(
                            InterPrediction::Compound(prec_comp),
                            prec,
                        ),
                    },
                );
            }
        }
    }

    if let Some(top_single) = [slots.best_new, slots.best_mvp]
        .into_iter()
        .flatten()
        .min_by_key(|c| c.cost)
        && let Some(InterPrediction::Single(single)) = top_single.choice.inter_pred()
    {
        for (pred, satd) in eval_fast_interintra(
            syntax,
            inputs,
            leaf,
            lambda,
            single,
            top_single.satd,
            coder.allow_screen_content_tools || coder.intrabc.is_some(),
        )?
        .into_iter()
        .flatten()
        {
            Slots::push_inter(
                &mut slots.best_new,
                Some(&mut slots.second_new),
                (syntax, motion, leaf, rate_scale),
                coder.trace.as_mut().map(|t| (t, lambda)),
                pred,
                (satd, 0),
                6,
            )?;
        }
    }

    if w.min(h) >= 8
        && best_single_satd > area / 2
        && let Some((modes, cost)) = best_single
    {
        if inputs.preset.warp > 0 {
            let rf = modes.ref_frame;
            let warp_mv = searched_mvs
                .get(rf)
                .and_then(|x| *x)
                .map_or(modes.mv, |(m, _)| m);
            let beat = slots.best_comp.map_or(cost, |comp| cost.min(comp.cost));
            let warps = crate::warp::search(
                syntax,
                motion,
                leaf,
                (rf, warp_mv, beat),
                inputs.preset.warp,
            )?;
            let mut ii_warps = 0usize;
            for warp in warps {
                push_new(&mut slots, coder.trace.as_mut(), warp);
                if inputs.preset.warp_interintra > 0
                    && ii_warps < 2
                    && let InterPrediction::Warp(wm) = warp.2
                    && wm.model == WarpModel::Candidate
                {
                    let cands = warp_interintra_candidates(
                        syntax,
                        leaf,
                        lambda,
                        inputs.preset.warp_interintra,
                        wm,
                    )?;
                    for pred in cands.into_iter().flatten() {
                        if let Some(satd) = luma_prediction_satd(syntax, leaf, pred)? {
                            Slots::push_inter(
                                &mut slots.best_new,
                                Some(&mut slots.second_new),
                                (syntax, motion, leaf, rate_scale),
                                coder.trace.as_mut().map(|t| (t, lambda)),
                                pred,
                                (satd, 0),
                                6,
                            )?;
                        }
                    }
                    ii_warps += 1;
                }
            }
        }
        if best_single_satd > area && syntax.allow_bawp() {
            let scales: &[Option<bool>] = if inputs.preset.bawp_search > 0 || fast_me == 0 {
                &[None, Some(true), Some(false)]
            } else {
                &[None]
            };
            if let Some((pred, satd)) = best_fast_bawp(
                syntax,
                motion,
                leaf,
                (w, h),
                inputs.preset.chroma_lambda_pct,
                modes,
                scales,
            )? {
                Slots::push_inter(
                    &mut slots.best_new,
                    Some(&mut slots.second_new),
                    (syntax, motion, leaf, rate_scale),
                    coder.trace.as_mut().map(|t| (t, lambda)),
                    pred,
                    (satd, 0),
                    6,
                )?;
            }
        }
    }

    let intra_margin_pct = 24 + u64::from(inputs.preset.intra_gate.at(inputs.context).min(16));
    let ibc_thresh = area.saturating_mul(2);
    if syntax.intra_allowed(leaf)
        && slots.best_inter().is_none_or(|b| b.satd > ibc_thresh)
        && let Some((ibc_choice, _, ibc_sse)) = try_intrabc_leaf(
            syntax,
            coder,
            inputs,
            leaf,
            slots.best_inter().map_or(u64::MAX, |b| b.satd),
        )?
    {
        let ibc_cost = ibc_sse.saturating_add(rate_scale * motion.bits_cost(Bits::whole(8)));
        if let Some(trace) = &mut coder.trace {
            let scale = (lambda, rate_scale * motion.sad_lambda_q8());
            let score = (ibc_sse, ibc_cost - ibc_sse);
            trace_estimated(trace, leaf, scale, 0..1, ibc_choice, score);
        }
        Slots::update(
            &mut slots.best_intra,
            ScoredCandidate {
                cost: ibc_cost,
                satd: ibc_sse,
                choice: ibc_choice,
            },
        );
    }

    let skip_intra = inputs
        .reference_intra
        .is_some_and(|cells| !cells.near(rect, inputs.preset.ref_intra_margin));
    let can_intra = !skip_intra && syntax.intra_allowed(leaf);
    let intra_satd_floor = area.saturating_mul(if estimate_res { 3 } else { 2 });
    let diag_pass =
        |syntax: &mut IntraTileSyntax, floor: u64| -> crate::tile_writer::Result<bool> {
            if estimate_res {
                return Ok(false);
            }
            let Some(block) = syntax.fast_intra_block(leaf)? else {
                return Ok(false);
            };
            let Some(dirs) = syntax.samples.rank_directions(&block)? else {
                return Ok(false);
            };
            let diag = dirs.plain[0];
            let satd = syntax.samples.fast_intra_costs(&block, &[diag], false)?[diag as usize];
            Ok(satd <= floor)
        };
    let need_intra = can_intra
        && (slots.best_inter().is_none_or(|b| b.satd > intra_satd_floor)
            || diag_pass(syntax, intra_satd_floor)?);
    if need_intra {
        let first = &PLAIN_INTRA_MODES[..5];
        let ibp = inputs.level < 3 && inputs.preset.intra_rate_rank;
        let rates = IntraRates::new_for(syntax, lambda, leaf, (false, false, inputs.preset.fsc))?;
        let trace = coder.trace.as_mut();
        let scores = score_intra_modes(syntax, trace, &rates, leaf, first, (0, ibp))?;
        let intra = widen_intra_modes(
            syntax,
            coder.trace.as_mut(),
            &rates,
            leaf,
            (first.len(), slots.best_inter().map(|b| b.satd), ibp),
            &scores,
        )?;
        let (mut intra_choice, mut intra_satd) = (intra.choice, intra.satd);
        if screen_tools
            && let Some(screen_satd) = maybe_pick_screen_intra(
                syntax,
                coder,
                lambda,
                inputs,
                leaf,
                intra_satd,
                &mut intra_choice,
            )?
        {
            intra_satd = screen_satd;
        }
        let intra_bits = if inputs.preset.intra_rate_rank {
            rates
                .bits(intra_choice.intra_modes())
                .unwrap_or(Bits::whole(6))
        } else {
            Bits::whole(6)
        };
        let intra_cost = intra_satd.saturating_add(rate_scale * motion.bits_cost(intra_bits));
        if leaf.has_chroma()
            && intra_choice.intra_modes().palette.is_none()
            && (coder.trace.is_some() || slots.admits_intra(intra_cost, intra_margin_pct))
            && let Some(m) = intra_choice.intra_modes_mut()
        {
            m.uv_mode = best_chroma_mode(syntax, coder, leaf, *m)?;
        }
        if let Some(trace) = &mut coder.trace {
            let scale = (lambda, rate_scale * motion.sad_lambda_q8());
            let score = (intra_satd, intra_cost - intra_satd);
            trace_estimated(trace, leaf, scale, 0..1, intra_choice, score);
        }
        Slots::update(
            &mut slots.best_intra,
            ScoredCandidate {
                cost: intra_cost,
                satd: intra_satd,
                choice: intra_choice,
            },
        );
    }

    if inputs.preset.interp_filter_search > 0
        && fast_me < 3
        && !(inputs.preset.palette || coder.allow_screen_content_tools || coder.intrabc.is_some())
    {
        let top_before = slots.best_inter().map(|b| b.choice);
        for slot in [
            &mut slots.best_mvp,
            &mut slots.best_new,
            &mut slots.best_comp,
        ] {
            let Some(cand) = *slot else {
                continue;
            };
            let is_top = top_before == Some(cand.choice);
            if let Some((win, alt)) = rank_filters_fast(
                syntax,
                motion,
                leaf,
                (cand.cost, cand.satd, 0, cand.choice),
                rate_scale,
                coder.trace.as_mut().map(|t| (t, lambda)),
            )? {
                *slot = Some(ScoredCandidate {
                    cost: win.0,
                    satd: win.1,
                    choice: win.3,
                });
                if is_top
                    && inputs.preset.interp_filter_search >= 2
                    && let Some(alt_cand) = alt
                {
                    slots.second_filter = Some(ScoredCandidate {
                        cost: alt_cand.0,
                        satd: alt_cand.1,
                        choice: alt_cand.3,
                    });
                }
            }
        }
    }

    let max_keep = if fast_me >= 2 {
        2
    } else if estimate_res {
        3
    } else {
        4
    };
    slots.build_shortlist(
        syntax,
        leaf,
        intra_margin_pct,
        (area, max_keep),
        coder.trace.as_mut().map(|t| (t, traced)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gop::{frame_tools, plan};
    use crate::headers::FrameFilterParams;
    use crate::intra_frame::IntraFrameCoder;
    use crate::padded_source::Source;
    use crate::preset::{PRESETS, PresetContext};

    /// A block that is the average of one reference as it is and of another one
    /// that moved: from up to a quarter of a sample away, the new vector of
    /// either list gets to the motion. There, and with no new vector, it stays.
    /// List 0 is the second frame, the closest one.
    #[test]
    fn the_new_vector_of_a_compound_compensates_the_other_list() {
        let mut config = crate::Config::new(64, 64);
        config.rate_control = crate::RateControlMode::ConstantQp { qp: 20 };
        let texture = |periods: (f64, f64), i: usize, width: usize, shift: (f64, f64)| {
            let (x, y) = ((i % width) as f64 + shift.0, (i / width) as f64 + shift.1);
            128.0 + 50.0 * (x / periods.0).sin() + 50.0 * (y / periods.1).sin()
        };
        let frame = |pts: u64, sample: &dyn Fn(usize, usize) -> f64| {
            let sizes = config.plane_sizes().unwrap();
            let planes = core::array::from_fn(|plane| {
                let (width, height) = (sizes[plane].width(), sizes[plane].height());
                (0..width * height)
                    .map(|i| sample(i, width).round() as u16)
                    .collect()
            });
            crate::SourceFrame::new(&config, pts, planes).unwrap()
        };
        let periods = [(3.0, 4.0), (4.5, 2.5)];
        let (row, params) = (&PRESETS[5], PresetContext::default());
        let mut coder = IntraFrameCoder::with_preset(&config, row).unwrap();
        for (pts, periods) in (0..).zip(periods) {
            let still = frame(pts, &|i, width| texture(periods, i, width, (0.0, 0.0)));
            let step = plan(pts, config.keyint);
            coder.encode_frame(&still, &step, 20).unwrap();
        }
        let references = &coder.state.references;
        let tools = frame_tools((row, params), &coder.tiles, 20);
        let core = plan(2, config.keyint)
            .header(
                &coder.sequence,
                references,
                20,
                &FrameFilterParams::default(),
                tools,
            )
            .unwrap();
        let mut syntax = IntraTileSyntax::new(&coder.sequence, &core, references, 0).unwrap();
        let root = syntax.superblock_root(0, 0);
        syntax.begin_superblock(root);
        let leaf = syntax.leaf(root).unwrap();
        let lambda = Lambda::from_qindex(20, config.bit_depth).unwrap();
        let motion = MotionVector { row: 11, col: -6 };
        let shift = (f64::from(motion.col) / 8.0, f64::from(motion.row) / 8.0);

        for (mode, moved) in [(CompoundMode::NewNear, 1), (CompoundMode::NearNew, 0)] {
            let source = frame(2, &|i, width| {
                let still = texture(periods[1 - moved], i, width, (0.0, 0.0));
                f64::midpoint(texture(periods[moved], i, width, shift), still)
            });
            let source = Source::for_tile(&source, config.chroma, &syntax);
            let search = MotionSearch::new(&syntax, &source, (row, params), lambda, Vec::new());
            let search = search.unwrap().unwrap();
            let mut costs = BlockCosts::new(&search, (0, 0, 64, 64));
            for (dr, dc) in (-2..=2).flat_map(|dr| (-2..=2).map(move |dc| (dr, dc))) {
                let list = 1 - moved;
                let mut comp = CompoundModes {
                    refs: (0, 1),
                    mode,
                    drl: [0, 0],
                    mvs: [MotionVector::default(); 2],
                    jmvd_scale_mode: 0,
                    amvd: false,
                    filter: InterpolationFilter::EightTap,
                    optflow: false,
                    refinemv: false,
                    local_warp: false,
                    blend: CompoundType::default(),
                };
                comp.mvs[list] = MotionVector {
                    row: motion.row + dr,
                    col: motion.col + dc,
                };
                let mut refine = |comp: CompoundModes| {
                    let mvs = syntax
                        .inter_mvs(&leaf, InterPrediction::Compound(comp))
                        .unwrap();
                    let satd = costs
                        .average_satd(&syntax, [(0, mvs[0]), (1, mvs[1])])
                        .unwrap();
                    refine_compound_mvs(&mut syntax, &search, &leaf, comp, mvs, satd)
                        .unwrap()
                        .map(|(refined_mvs, refined_satd, _)| {
                            (refined_mvs[list], refined_satd < satd)
                        })
                };
                let found = ((dr, dc) != (0, 0)).then_some((motion, true));
                assert_eq!(refine(comp), found, "{mode:?} {dr} {dc}");
                comp.mode = CompoundMode::NearNear;
                assert_eq!(refine(comp), None);
            }
        }

        let target = [
            MotionVector { row: 4, col: -2 },
            MotionVector { row: -3, col: 4 },
        ];
        let src_newnew = frame(2, &|i, width| {
            let p0 = texture(
                periods[0],
                i,
                width,
                (
                    f64::from(target[0].col) / 8.0,
                    f64::from(target[0].row) / 8.0,
                ),
            );
            let p1 = texture(
                periods[1],
                i,
                width,
                (
                    f64::from(target[1].col) / 8.0,
                    f64::from(target[1].row) / 8.0,
                ),
            );
            f64::midpoint(p0, p1)
        });
        let src_newnew = Source::for_tile(&src_newnew, config.chroma, &syntax);
        let search_nn = MotionSearch::new(&syntax, &src_newnew, (row, params), lambda, Vec::new())
            .unwrap()
            .unwrap();
        let mut costs_nn = BlockCosts::new(&search_nn, (0, 0, 64, 64));
        let init_mvs = [
            MotionVector { row: 2, col: -2 },
            MotionVector { row: -3, col: 2 },
        ];
        let comp_nn = CompoundModes {
            refs: (0, 1),
            mode: CompoundMode::NewNew,
            drl: [0, 0],
            mvs: init_mvs,
            jmvd_scale_mode: 0,
            amvd: false,
            filter: InterpolationFilter::EightTap,
            optflow: false,
            refinemv: false,
            local_warp: false,
            blend: CompoundType::default(),
        };
        let init_satd = costs_nn
            .average_satd(&syntax, [(0, init_mvs[0]), (1, init_mvs[1])])
            .unwrap();
        let (refined_mvs, refined_satd, _) =
            refine_compound_mvs(&mut syntax, &search_nn, &leaf, comp_nn, init_mvs, init_satd)
                .unwrap()
                .expect("expected alternating NewNew refinement");
        assert!(refined_satd < init_satd, "{refined_satd} < {init_satd}");
        assert_ne!(refined_mvs[0], init_mvs[0]);
        assert_ne!(refined_mvs[1], init_mvs[1]);
    }

    #[test]
    fn build_shortlist_rescues_admitted_intra_when_two_inter_candidates_outrank_it() {
        let mut config = crate::Config::new(64, 64);
        config.rate_control = crate::RateControlMode::ConstantQp { qp: 60 };
        let row = &PRESETS[6];
        let mut coder = IntraFrameCoder::with_preset(&config, row).unwrap();
        let sizes = config.plane_sizes().unwrap();
        for pts in 0..2u64 {
            let planes =
                core::array::from_fn(|p| vec![128u16; sizes[p].width() * sizes[p].height()]);
            let frame = crate::SourceFrame::new(&config, pts, planes).unwrap();
            coder
                .encode_frame(&frame, &plan(pts, config.keyint), 60)
                .unwrap();
        }
        let references = &coder.state.references;
        let tools = frame_tools((row, PresetContext::default()), &coder.tiles, 60);
        let core = plan(2, config.keyint)
            .header(
                &coder.sequence,
                references,
                60,
                &FrameFilterParams::default(),
                tools,
            )
            .unwrap();
        let mut syntax = IntraTileSyntax::new(&coder.sequence, &core, references, 0).unwrap();
        let root = syntax.superblock_root(0, 0);
        syntax.begin_superblock(root);
        let leaf = syntax.leaf(root).unwrap();
        let inter0 = LeafChoice::inter(InterPrediction::Single(single_inter_modes(
            0,
            InterMode::Near,
            0,
            MotionVector::default(),
        )));
        let inter1 = LeafChoice::inter(InterPrediction::Single(single_inter_modes(
            0,
            InterMode::New,
            0,
            MotionVector { row: 4, col: 0 },
        )));
        let intra = LeafChoice::DC;
        let make_slots = |cost, satd| Slots {
            best_mvp: Some(ScoredCandidate {
                cost,
                satd,
                choice: inter0,
            }),
            best_new: Some(ScoredCandidate {
                cost: 1040,
                satd: 940,
                choice: inter1,
            }),
            best_intra: Some(ScoredCandidate {
                cost: 1080,
                satd: 980,
                choice: intra,
            }),
            ..Slots::default()
        };
        let (list, len) = make_slots(1000, 900)
            .build_shortlist(&mut syntax, &leaf, 25, (1024, 2), None)
            .unwrap();
        assert_eq!(len, 2);
        assert!(matches!(
            list[0].inter_pred(),
            Some(InterPrediction::Single(m)) if m.mode == InterMode::Near
        ));
        assert_eq!(list[1], intra);

        let (one, one_len) = make_slots(300, 200)
            .build_shortlist(&mut syntax, &leaf, 25, (1024, 2), None)
            .unwrap();
        assert_eq!(one_len, 1);
        assert!(matches!(
            one[0].inter_pred(),
            Some(InterPrediction::Single(m)) if m.mode == InterMode::Near
        ));
    }
}
