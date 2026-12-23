// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Staged mode decision (`fast_md = 1`) shortlist generation.

use std::cell::RefCell;

use splot_recon::InterpolationFilter;

use super::intra::{
    INTER_INTRA_MODES, INTRA_MODES_L1, best_chroma_mode, choose_intra_leaf, intra_luma_satd,
    maybe_pick_screen_intra, score_intra_modes, try_intrabc_leaf,
};
use super::{FastMdInputs, single_inter_modes, tip_satd};
use crate::encoder_syntax::{
    Bawp, CompoundMode, CompoundModes, CompoundType, InterPrediction, IntraModes, IntraTileSyntax,
    LeafBlock, MotionVector,
};
use crate::intra_frame::SourceResidualCoder;
use crate::kernels::{BlockDims, kernels};
use crate::mode_decision::codable;
use crate::motion_search::MotionSearch;
use crate::preset::FrameKind;
use crate::rd::coeff_rate::RateSink;
use crate::rd::{Bits, Lambda};
#[cfg(feature = "search-observer")]
use crate::study::{Metric, Stage};
use crate::tile_writer::{InterMode, InterModes, LeafChoice, snap_mv, snap_prediction};

const WEDGE_TYPES: usize = 68;

#[inline]
const fn blend_cost(dd: i64, mde: i64, mmee: i64) -> i64 {
    4096 * dd - 128 * mde + mmee
}

#[inline]
const fn inverse_cost(dd: i64, (sde, see): (i64, i64), [mde, mee, mmee]: [i64; 3]) -> i64 {
    blend_cost(dd, 64 * sde - mde, 4096 * see - 128 * mee + mmee)
}

#[derive(Default)]
struct CompoundScratch {
    src: Vec<u16>,
    p0: Vec<u16>,
    p1: Vec<u16>,
    de: Vec<i32>,
    ee: Vec<i32>,
    mask: Vec<u8>,
}

thread_local! {
    static COMPOUND_SCRATCH: RefCell<CompoundScratch> = RefCell::default();
}

#[derive(Clone, Copy)]
pub(super) struct ScoredCandidate {
    pub(super) cost: u64,
    pub(super) satd: u64,
    pub(super) choice: LeafChoice,
}

#[derive(Default)]
struct Slots {
    best_mvp: Option<ScoredCandidate>,
    second_mvp: Option<ScoredCandidate>,
    best_new: Option<ScoredCandidate>,
    second_new: Option<ScoredCandidate>,
    best_comp: Option<ScoredCandidate>,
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

    /// Prices `pred` and offers it to `slot` and `second`; returns its raw
    /// and its scaled cost. A candidate whose SATD alone is no less than the
    /// last of these slots and than `also`, a cost that the caller compares
    /// with, cannot win: it is not priced and costs `u64::MAX`.
    #[inline(never)]
    fn push_inter(
        #[cfg(feature = "search-observer")] work: &crate::study::Worker,
        slot: &mut Option<ScoredCandidate>,
        second: Option<&mut Option<ScoredCandidate>>,
        (syntax, motion, leaf, rate_scale): (&mut IntraTileSyntax, &MotionSearch, &LeafBlock, u64),
        pred: InterPrediction,
        (satd, also): (u64, u64),
        fallback_bits: u32,
    ) -> crate::tile_writer::Result<(u64, u64)> {
        #[cfg(feature = "search-observer")]
        work.choice(Stage::Generated, LeafChoice::inter(pred));
        let last = second.as_deref().unwrap_or(slot);
        if satd >= also && last.is_some_and(|last| satd >= last.cost) {
            #[cfg(feature = "search-observer")]
            work.add(Metric::InterPriceSkipped, 1);
            return Ok((u64::MAX, u64::MAX));
        }
        let bits = price_inter_bits(syntax, leaf, pred, fallback_bits)?;
        let rate_cost = motion.bits_cost(bits);
        let raw_cost = satd.saturating_add(rate_cost);
        let cost = satd.saturating_add(rate_scale * rate_cost);
        let cand = ScoredCandidate {
            cost,
            satd,
            choice: LeafChoice::inter(pred),
        };
        match second {
            Some(sec) => Self::update_pair(slot, sec, cand),
            None => Self::update(slot, cand),
        }
        Ok((raw_cost, cost))
    }

    #[inline(never)]
    fn build_shortlist(
        self,
        #[cfg(feature = "search-observer")] work: &crate::study::Worker,
        syntax: &mut IntraTileSyntax,
        leaf: &LeafBlock,
        intra_margin_pct: u64,
        (area, max_keep): (u64, usize),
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
            && self
                .best_inter()
                .is_none_or(|inter| intra.cost * 16 <= inter.cost * intra_margin_pct)
        {
            primary[primary_len] = Some(intra);
            primary_len += 1;
        }
        #[cfg(feature = "search-observer")]
        if self.best_intra.is_some()
            && !primary[..primary_len]
                .iter()
                .flatten()
                .any(|c| c.choice.inter.is_none())
        {
            work.add(Metric::Margin, 1);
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

        let mut secondary = [self.second_mvp, self.second_new];
        if secondary[1].map_or(u64::MAX, |x| x.cost) < secondary[0].map_or(u64::MAX, |x| x.cost) {
            secondary.swap(0, 1);
        }

        let best = primary[0];
        let limit = if best.is_some_and(|b| b.satd <= (area >> 2)) {
            1
        } else {
            max_keep
        };
        let cost_cap = best.map_or(u64::MAX, |b| b.cost.saturating_mul(5) / 4);
        let mut out = [LeafChoice::DC; 4];
        let mut kept = 0usize;
        #[cfg(feature = "search-observer")]
        let mut remaining = primary_len + secondary.iter().flatten().count();
        for cand in primary[..primary_len]
            .iter()
            .chain(secondary.iter())
            .flatten()
        {
            if kept >= limit {
                #[cfg(feature = "search-observer")]
                if kept > 1 {
                    work.add(Metric::CapacityBlocks, 1);
                }
                #[cfg(feature = "search-observer")]
                work.add(
                    if limit == 1 {
                        Metric::SatdLimit
                    } else {
                        Metric::Capacity
                    },
                    remaining,
                );
                break;
            }
            #[cfg(feature = "search-observer")]
            {
                remaining -= 1;
            }
            let keep_uncond = kept == 0
                || cand.choice.inter.is_none()
                || matches!(cand.choice.inter, Some(InterPrediction::SkipMode { .. }));
            if !keep_uncond && cand.cost > cost_cap {
                #[cfg(feature = "search-observer")]
                work.add(Metric::CostCap, 1);
                continue;
            }
            let mut choice = cand.choice;
            if let Some(pred) = choice.inter {
                let Some(snapped) = codable(snap_prediction(syntax, leaf, pred))? else {
                    #[cfg(feature = "search-observer")]
                    work.add(Metric::SnapFailed, 1);
                    continue;
                };
                choice.inter = Some(snapped);
            }
            if out[..kept].contains(&choice) {
                #[cfg(feature = "search-observer")]
                work.add(Metric::Duplicate, 1);
                continue;
            }
            out[kept] = choice;
            kept += 1;
        }
        if kept == 0 {
            #[cfg(feature = "search-observer")]
            work.choice(Stage::Generated, LeafChoice::DC);
            out[0] = LeafChoice::DC;
            kept = 1;
        }
        #[cfg(feature = "search-observer")]
        if kept > 1 {
            work.add(Metric::Multiple, 1);
        }
        Ok((out, kept))
    }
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
    samples: &mut Vec<u16>,
) -> crate::tile_writer::Result<([LeafChoice; 4], usize)> {
    let (w, h) = leaf.dimensions()?;
    let rect = (leaf.col4() * 4, leaf.row4() * 4, w, h);
    let inter_ok = syntax.inter_frame()
        && syntax.inter_allowed(leaf)
        && (inputs.preset.large_inter || w.max(h) <= 64);

    #[cfg(feature = "search-observer")]
    coder.work.block(
        syntax,
        leaf,
        inputs.preset.palette,
        inter_ok && inputs.motion.is_some(),
    );
    if inter_ok && let Some(motion) = inputs.motion {
        #[cfg(feature = "search-observer")]
        coder.work.add(Metric::InterShortlist, 1);
        return inter_shortlist(syntax, coder, lambda, inputs, leaf, rect, motion, samples);
    }

    let (choice, _) = choose_intra_leaf(syntax, coder, lambda, inputs, leaf, samples)?;
    #[cfg(feature = "search-observer")]
    coder.work.choice(Stage::Generated, choice);
    Ok(single_list(choice))
}

#[inline(never)]
fn price_inter_bits(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    pred: InterPrediction,
    fallback_bits: u32,
) -> crate::tile_writer::Result<Bits> {
    let mut sink = RateSink::adapting();
    let priced = syntax.price_inter_modes(leaf, pred, &mut sink);
    Ok(match codable(priced.map_err(Into::into))? {
        Some(()) => sink.bits,
        None => Bits::whole(fallback_bits),
    })
}

#[inline(never)]
fn luma_pred_satd(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    leaf: &LeafBlock,
    pred: InterPrediction,
) -> crate::tile_writer::Result<Option<u64>> {
    let Some(blocks) = codable(syntax.luma_prediction(leaf, pred).map_err(Into::into))? else {
        return Ok(None);
    };
    let mut satd = 0u64;
    for (tx, pred_samples) in &blocks {
        satd += coder.source.satd(tx, pred_samples)?;
    }
    Ok(Some(satd))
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
    samples: &mut Vec<u16>,
) -> crate::tile_writer::Result<([LeafChoice; 4], usize)> {
    let fast_me = inputs.preset.fast_me.at(inputs.context);
    let estimate_res = inputs.preset.estimate_residual.at(inputs.context);
    let is_leaf = inputs.context.frame == FrameKind::Leaf;
    let screen_tools = inputs.preset.palette || inputs.preset.fsc || coder.intrabc.is_some();
    let (_, _, w, h) = rect;
    let eval_filter = InterpolationFilter::EightTap;
    let rate_scale: u64 = if w.min(h) >= 8 { 8 } else { 4 };
    let area = (w * h) as u64;
    let ref_count = syntax.reference_count();
    let bru_ref = syntax.bru_ref();
    let drl_cap = syntax.drl_count().min(if estimate_res { 3 } else { 4 });
    let mut slots = Slots::default();

    let eval_single_satd = |syntax: &IntraTileSyntax,
                            rf: usize,
                            mv: MotionVector|
     -> crate::tile_writer::Result<u64> {
        match motion.integer_satd(rf, rect, mv) {
            Some(satd) => Ok(satd),
            None => motion.prediction_satd(syntax, &[(rf, mv)], eval_filter, rect),
        }
    };

    if syntax.skip_mode_allowed(leaf)
        && let Some(refs) = syntax.skip_mode_refs(leaf)
    {
        let skip_cap = syntax.drl_count().min(if estimate_res { 2 } else { 3 });
        for drl in 0..skip_cap {
            let pred = InterPrediction::SkipMode { drl };
            let Some(mvs) = codable(syntax.inter_mvs(leaf, pred).map_err(Into::into))? else {
                continue;
            };
            let satd = motion.prediction_satd(
                syntax,
                &[(refs.0, mvs[0]), (refs.1, mvs[1])],
                eval_filter,
                rect,
            )?;
            Slots::push_inter(
                #[cfg(feature = "search-observer")]
                &coder.work,
                &mut slots.best_mvp,
                Some(&mut slots.second_mvp),
                (syntax, motion, leaf, rate_scale),
                pred,
                (satd, 0),
                2 + drl as u32,
            )?;
            if satd == 0 {
                #[cfg(feature = "search-observer")]
                coder.work.add(Metric::ZeroSatd, 1);
                return Ok(single_list(LeafChoice::inter(pred)));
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
    let mut best_single_satd = u64::MAX;
    let mut best_sad0 = u64::MAX;
    let mut best_single: Option<(usize, InterModes, u64, u64)> = None;

    for (rf, mvs) in all_mvs_buf.iter().enumerate() {
        if bru_ref == Some(rf) {
            continue;
        }
        let allowed_new = (hme_mask >> rf) & 1 != 0;
        let near_limit = if rf == 0 { drl_cap } else { drl_cap.min(2) };
        let mut best_ref_sad = u64::MAX;
        let mut seen = [(MotionVector::default(), u64::MAX); 8];
        let mut seen_len = 0usize;

        for (drl, &mv) in mvs.near.iter().take(near_limit).enumerate() {
            if rf > 0 && drl > 0 && !allowed_new {
                continue;
            }
            let satd = if let Some(&(_, s)) = seen[..seen_len].iter().find(|&&(m, _)| m == mv) {
                s
            } else {
                let s = eval_single_satd(syntax, rf, mv)?;
                if seen_len < seen.len() {
                    seen[seen_len] = (mv, s);
                    seen_len += 1;
                }
                s
            };
            if drl == 0 {
                best_ref_sad = motion.mv_sad(syntax, rf, rect, mv)?;
                if rf == 0 {
                    best_sad0 = best_ref_sad;
                }
            }
            let modes = single_inter_modes(rf, InterMode::Near, drl, MotionVector::default());
            let pred = InterPrediction::Single(modes);
            let (raw_cost, cost) = Slots::push_inter(
                #[cfg(feature = "search-observer")]
                &coder.work,
                &mut slots.best_mvp,
                Some(&mut slots.second_mvp),
                (syntax, motion, leaf, rate_scale),
                pred,
                (satd, best_single.map_or(u64::MAX, |(.., cost)| cost)),
                3 + drl as u32 + rf as u32,
            )?;
            best_single_satd = best_single_satd.min(satd);
            if best_single.is_none_or(|(.., bc)| cost < bc) {
                best_single = Some((rf, modes, raw_cost, cost));
            }
            if satd == 0 && rf == 0 && drl == 0 {
                #[cfg(feature = "search-observer")]
                coder.work.add(Metric::ZeroSatd, 1);
                return Ok(single_list(LeafChoice::inter(pred)));
            }
        }

        if (rf == 0 || allowed_new) && !mvs.near.iter().take(near_limit).any(|&n| n == mvs.global) {
            let satd = eval_single_satd(syntax, rf, mvs.global)?;
            let modes = single_inter_modes(rf, InterMode::Global, 0, MotionVector::default());
            let pred = InterPrediction::Single(modes);
            let (raw_cost, cost) = Slots::push_inter(
                #[cfg(feature = "search-observer")]
                &coder.work,
                &mut slots.best_mvp,
                Some(&mut slots.second_mvp),
                (syntax, motion, leaf, rate_scale),
                pred,
                (satd, best_single.map_or(u64::MAX, |(.., cost)| cost)),
                4 + rf as u32,
            )?;
            best_single_satd = best_single_satd.min(satd);
            if best_single.is_none_or(|(.., bc)| cost < bc) {
                best_single = Some((rf, modes, raw_cost, cost));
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
            #[cfg(feature = "search-observer")]
            coder.work.add(
                if allowed_new {
                    Metric::SadGate
                } else {
                    Metric::RefMask
                },
                1,
            );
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
        let search_base = mvs.new_bases.first().copied().unwrap_or_default();
        #[cfg(feature = "search-observer")]
        coder.work.add(Metric::MotionSearch, 1);
        let found = motion.search(syntax, rf, rect, &seeds[..seed_len], search_base)?;
        let mv_step = syntax.mv_step();

        let mut best_new_bits: Option<(Bits, usize, MotionVector)> = None;
        for (drl, &base) in mvs.new_bases.iter().take(2).enumerate() {
            let snapped = snap_mv(found, base, mv_step);
            let modes = single_inter_modes(rf, InterMode::New, drl, snapped);
            let mut sink = RateSink::adapting();
            let priced = syntax.price_single_modes(leaf, (modes, base), &mut sink);
            if codable(priced.map_err(Into::into))?.is_some()
                && best_new_bits.is_none_or(|(b, ..)| sink.bits < b)
            {
                best_new_bits = Some((sink.bits, drl, snapped));
            }
        }
        if let Some((bits, drl, snapped)) = best_new_bits {
            let modes = single_inter_modes(rf, InterMode::New, drl, snapped);
            let pred = InterPrediction::Single(modes);
            let satd = eval_single_satd(syntax, rf, snapped)?;
            let raw_cost = satd.saturating_add(motion.bits_cost(bits));
            let cost = satd.saturating_add(rate_scale * motion.bits_cost(bits));
            best_single_satd = best_single_satd.min(satd);
            if rf < searched_mvs.len() {
                searched_mvs[rf] = Some((snapped, satd));
            }
            if best_single.is_none_or(|(.., bc)| cost < bc) {
                best_single = Some((rf, modes, raw_cost, cost));
            }
            let dup =
                snapped == mvs.global || mvs.near.iter().take(near_limit).any(|&n| n == snapped);
            #[cfg(feature = "search-observer")]
            {
                coder.work.choice(Stage::Generated, LeafChoice::inter(pred));
                if dup {
                    coder.work.add(Metric::Duplicate, 1);
                }
            }
            if !dup {
                Slots::update_pair(
                    &mut slots.best_new,
                    &mut slots.second_new,
                    ScoredCandidate {
                        cost,
                        satd,
                        choice: LeafChoice::inter(pred),
                    },
                );
            }
        }
    }

    if inputs.preset.tip > 0 && syntax.tip_allowed(leaf)? {
        let tip = syntax.single_mvs(leaf, ref_count)?;
        for drl in 0..tip.near.len().min(drl_cap).min(2) {
            let modes =
                single_inter_modes(ref_count, InterMode::Near, drl, MotionVector::default());
            let pred = InterPrediction::Single(modes);
            if let Some(satd) = tip_satd(syntax, coder, (leaf, rect), (pred, tip.near[drl]))? {
                Slots::push_inter(
                    #[cfg(feature = "search-observer")]
                    &coder.work,
                    &mut slots.best_mvp,
                    Some(&mut slots.second_mvp),
                    (syntax, motion, leaf, rate_scale),
                    pred,
                    (satd, 0),
                    4 + drl as u32,
                )?;
            }
        }
    }

    if w.min(h) >= 8
        && best_single_satd > area
        && let Some((rf, modes, raw_cost, _)) = best_single
    {
        if inputs.preset.warp > 0 {
            let warp_mv = searched_mvs
                .get(rf)
                .and_then(|x| *x)
                .map_or(modes.mv, |(m, _)| m);
            let warps = crate::warp::search(
                syntax,
                motion,
                leaf,
                (rf, warp_mv, raw_cost),
                1,
                #[cfg(feature = "search-observer")]
                &coder.work,
            )?;
            if let Some(&(_, wpred)) = warps.first()
                && let Some(satd) = luma_pred_satd(syntax, coder, leaf, wpred)?
            {
                #[cfg(feature = "search-observer")]
                coder.work.add(Metric::WarpReturned, 1);
                Slots::push_inter(
                    #[cfg(feature = "search-observer")]
                    &coder.work,
                    &mut slots.best_new,
                    Some(&mut slots.second_new),
                    (syntax, motion, leaf, rate_scale),
                    wpred,
                    (satd, 0),
                    6,
                )?;
            }
        }
        if inputs.preset.bawp
            && codable(syntax.bawp_reads(leaf, modes).map_err(Into::into))?.unwrap_or(false)
        {
            let scales: &[Option<bool>] = if fast_me == 0 {
                &[None, Some(true), Some(false)]
            } else {
                &[None]
            };
            for &explicit_scale in scales {
                let cand_modes = InterModes {
                    bawp: Some(Bawp {
                        explicit_scale,
                        chroma: leaf.has_chroma(),
                    }),
                    ..modes
                };
                let fits = syntax.bawp_fits(leaf, cand_modes);
                if !codable(fits.map_err(Into::into))?.unwrap_or(false) {
                    continue;
                }
                let pred = InterPrediction::Single(cand_modes);
                if let Some(satd) = luma_pred_satd(syntax, coder, leaf, pred)? {
                    Slots::push_inter(
                        #[cfg(feature = "search-observer")]
                        &coder.work,
                        &mut slots.best_new,
                        Some(&mut slots.second_new),
                        (syntax, motion, leaf, rate_scale),
                        pred,
                        (satd, 0),
                        6,
                    )?;
                }
            }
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
        for (r0, r1) in pairs {
            if bru_ref == Some(r0) || bru_ref == Some(r1) {
                continue;
            }
            if r0 == r1 && !inputs.preset.same_ref_modes {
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

            let score_comp = |syntax: &mut IntraTileSyntax,
                              slots: &mut Slots,
                              comp: CompoundModes,
                              mvs: [MotionVector; 2]|
             -> crate::tile_writer::Result<()> {
                let pred = InterPrediction::Compound(comp);
                let satd = motion.prediction_satd(
                    syntax,
                    &[(r0, mvs[0]), (r1, mvs[1])],
                    eval_filter,
                    rect,
                )?;
                Slots::push_inter(
                    #[cfg(feature = "search-observer")]
                    &coder.work,
                    &mut slots.best_comp,
                    None,
                    (syntax, motion, leaf, rate_scale),
                    pred,
                    (satd, 0),
                    6,
                )?;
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
                let s0 = motion.mv_sad(syntax, r0, rect, mvs[0])?;
                let s1 = motion.mv_sad(syntax, r1, rect, mvs[1])?;
                if s0.min(s1) > ref_sad_cap {
                    continue;
                }
                tested += 1;
                score_comp(syntax, &mut slots, CompoundModes { drl, ..base_comp }, mvs)?;
            }

            if r0 == 0 && r1 == 1 {
                let gg = CompoundModes {
                    mode: CompoundMode::GlobalGlobal,
                    ..base_comp
                };
                let mvs = syntax.inter_mvs(leaf, InterPrediction::Compound(gg));
                if let Some(mvs) = codable(mvs.map_err(Into::into))? {
                    score_comp(syntax, &mut slots, gg, mvs)?;
                }
            }

            let mv0 = searched_mvs.get(r0).and_then(|x| *x).map(|(m, _)| m);
            let mv1 = searched_mvs.get(r1).and_then(|x| *x).map(|(m, _)| m);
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
                (
                    mv0.is_some() && mv1.is_some(),
                    CompoundMode::JointNew,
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
                        score_comp(syntax, &mut slots, c, resolved)?;
                    }
                }
            }
        }

        if let Some(ScoredCandidate {
            satd: best_comp_satd,
            choice:
                LeafChoice {
                    inter: Some(InterPrediction::Compound(best_comp)),
                    ..
                },
            ..
        }) = slots.best_comp
        {
            let try_comp = |syntax: &mut IntraTileSyntax,
                            coder: &SourceResidualCoder<'_>,
                            slots: &mut Slots,
                            cand: CompoundModes|
             -> crate::tile_writer::Result<()> {
                let pred = InterPrediction::Compound(cand);
                if let Some(satd) = luma_pred_satd(syntax, coder, leaf, pred)? {
                    Slots::push_inter(
                        #[cfg(feature = "search-observer")]
                        &coder.work,
                        &mut slots.best_comp,
                        None,
                        (syntax, motion, leaf, rate_scale),
                        pred,
                        (satd, 0),
                        7,
                    )?;
                }
                Ok(())
            };
            if (inputs.preset.opfl || inputs.preset.refinemv)
                && let Some((reads_opfl, reads_rmv, _)) = codable(
                    syntax
                        .compound_refinements(leaf, best_comp)
                        .map_err(Into::into),
                )?
            {
                for (ok, cand) in [
                    (
                        reads_opfl && inputs.preset.opfl,
                        CompoundModes {
                            optflow: true,
                            ..best_comp
                        },
                    ),
                    (
                        reads_rmv && inputs.preset.refinemv,
                        CompoundModes {
                            refinemv: true,
                            ..best_comp
                        },
                    ),
                ] {
                    if ok {
                        try_comp(syntax, coder, &mut slots, cand)?;
                    }
                }
            }

            if inputs.preset.compound_types > 0
                && best_comp_satd > (area >> 1)
                && let Some(blend) = eval_compound_blend(
                    syntax,
                    coder,
                    motion,
                    leaf,
                    rect,
                    best_comp,
                    fast_me == 0
                        && inputs.preset.compound_types >= 2
                        && best_comp_satd > area.saturating_mul(2),
                )?
            {
                try_comp(
                    syntax,
                    coder,
                    &mut slots,
                    CompoundModes {
                        blend,
                        optflow: false,
                        refinemv: false,
                        ..best_comp
                    },
                )?;
            }
        }
    }

    let ibc_thresh = area.saturating_mul(2);
    if syntax.intra_allowed(leaf)
        && slots.best_inter().is_none_or(|b| b.satd > ibc_thresh)
        && let Some((ibc_choice, _, ibc_sse)) = try_intrabc_leaf(
            syntax,
            coder,
            inputs,
            leaf,
            slots.best_inter().map_or(u64::MAX, |b| b.satd),
        )
    {
        let ibc_cost = ibc_sse.saturating_add(rate_scale * motion.bits_cost(Bits::whole(8)));
        #[cfg(feature = "search-observer")]
        coder.work.choice(Stage::Generated, ibc_choice);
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
    if can_intra && slots.best_inter().is_none_or(|b| b.satd > intra_satd_floor) {
        let (mut intra_choice, _, mut intra_satd) = score_intra_modes(
            syntax,
            coder,
            lambda,
            leaf,
            &INTER_INTRA_MODES,
            false,
            samples,
        )?;
        let best_inter_satd = slots.best_inter().map_or(u64::MAX, |b| b.satd);
        if fast_me == 0
            && !estimate_res
            && BlockDims::new(w, h).is_ok()
            && intra_satd * 4 <= best_inter_satd.saturating_mul(5)
        {
            let (full_choice, _, full_satd) =
                score_intra_modes(syntax, coder, lambda, leaf, &INTRA_MODES_L1, true, samples)?;
            if full_satd < intra_satd {
                intra_choice = full_choice;
                intra_satd = full_satd;
            }
        }
        if fast_me == 0 && intra_choice.modes.y_mode.is_directional() {
            let base_mode = intra_choice.modes;
            for delta in [-1i8, 1] {
                let cand = IntraModes {
                    angle_delta: delta,
                    ..base_mode
                };
                if let Some(s) = codable(intra_luma_satd(syntax, coder, leaf, cand, samples))?
                    && s < intra_satd
                {
                    intra_satd = s;
                    intra_choice.modes = cand;
                }
            }
        }
        if screen_tools
            && let Some(screen_satd) = maybe_pick_screen_intra(
                syntax,
                coder,
                inputs,
                leaf,
                samples,
                intra_satd,
                &mut intra_choice,
            )?
        {
            intra_satd = screen_satd;
        }
        if leaf.has_chroma() && intra_choice.modes.palette.is_none() {
            intra_choice.modes.uv_mode = best_chroma_mode(
                syntax,
                coder,
                leaf,
                intra_choice.modes,
                estimate_res,
                samples,
            )?;
        }
        let intra_cost = intra_satd.saturating_add(rate_scale * motion.bits_cost(Bits::whole(6)));
        #[cfg(feature = "search-observer")]
        coder.work.choice(Stage::Generated, intra_choice);
        Slots::update(
            &mut slots.best_intra,
            ScoredCandidate {
                cost: intra_cost,
                satd: intra_satd,
                choice: intra_choice,
            },
        );
    }

    let max_keep = if fast_me >= 2 {
        2
    } else if estimate_res {
        3
    } else {
        4
    };
    let intra_margin_pct = 24 + u64::from(inputs.preset.intra_gate.at(inputs.context).min(16));
    slots.build_shortlist(
        #[cfg(feature = "search-observer")]
        &coder.work,
        syntax,
        leaf,
        intra_margin_pct,
        (area, max_keep),
    )
}

#[inline(never)]
fn eval_compound_blend(
    syntax: &mut IntraTileSyntax,
    coder: &SourceResidualCoder<'_>,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    rect: (usize, usize, usize, usize),
    best_comp: CompoundModes,
    try_wedge: bool,
) -> crate::tile_writer::Result<Option<CompoundType>> {
    let (_, _, w, h) = rect;
    let types = syntax.compound_types(leaf, best_comp);
    let Some(types) = codable(types.map_err(Into::into))? else {
        return Ok(None);
    };
    if !(types.masked || types.wedge || types.cwp.iter().flatten().nth(1).is_some()) {
        return Ok(None);
    }
    let mvs = syntax.inter_mvs(leaf, InterPrediction::Compound(best_comp));
    let Some(mvs) = codable(mvs.map_err(Into::into))? else {
        return Ok(None);
    };
    let lists = [(best_comp.refs.0, mvs[0]), (best_comp.refs.1, mvs[1])];
    COMPOUND_SCRATCH.with_borrow_mut(|scratch| {
        let CompoundScratch {
            src,
            p0,
            p1,
            de,
            ee,
            mask,
        } = scratch;
        motion.compound_inputs(syntax, (lists, best_comp.filter), rect, [src, p0, p1])?;
        de.resize(src.len(), 0);
        ee.resize(src.len(), 0);
        let [dd, sde, see] =
            kernels().compound_terms(src, (p0, p1), &mut de[..src.len()], &mut ee[..src.len()]);
        let avg_cost = blend_cost(dd, 32 * sde, 1024 * see);
        let mut best_blend: Option<(i64, CompoundType)> = None;
        let mut keep_blend = |cost: i64, blend: CompoundType| {
            if cost < avg_cost && best_blend.is_none_or(|(b, _)| cost < b) {
                best_blend = Some((cost, blend));
            }
        };
        for (cwp, &weight) in (0u8..).zip(types.cwp.iter().flatten()).skip(1) {
            let m = 4 * i64::from(weight);
            keep_blend(
                blend_cost(dd, m * sde, m * m * see),
                CompoundType::Average { cwp },
            );
        }
        if try_wedge
            && types.wedge
            && w.is_power_of_two()
            && h.is_power_of_two()
            && (8..=64).contains(&w)
            && (8..=64).contains(&h)
        {
            for index in 0..WEDGE_TYPES {
                mask.clear();
                mask.extend(splot_recon::wedge_mask_rows(w, h, index, false)?.flatten());
                if mask.len() == src.len() {
                    let moments = kernels().mask_moments(mask, &de[..src.len()], &ee[..src.len()]);
                    keep_blend(
                        blend_cost(dd, moments[0], moments[2]),
                        CompoundType::Wedge {
                            index: index as u8,
                            sign: false,
                        },
                    );
                    keep_blend(
                        inverse_cost(dd, (sde, see), moments),
                        CompoundType::Wedge {
                            index: index as u8,
                            sign: true,
                        },
                    );
                }
            }
        }
        if types.masked {
            mask.resize(src.len(), 0);
            let shift = u32::from(coder.bit_depth.bits() - 8);
            kernels().diff_mask(p0, p1, shift, &mut mask[..src.len()]);
            let moments =
                kernels().mask_moments(&mask[..src.len()], &de[..src.len()], &ee[..src.len()]);
            keep_blend(
                blend_cost(dd, moments[0], moments[2]),
                CompoundType::DiffWeighted { inverse: false },
            );
            keep_blend(
                inverse_cost(dd, (sde, see), moments),
                CompoundType::DiffWeighted { inverse: true },
            );
        }
        Ok(best_blend.map(|(_, b)| b))
    })
}
