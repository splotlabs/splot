// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Joint MVD precision (`FLEX_MVRES`), adaptive MVD (`AMVD`), multi-DRL
//! selection, and switchable interpolation filter search shared across mode
//! decision paths.

use splot_decode::codec_shared::prediction::inter::read_mv::MV_PRECISION_ONE_PEL;
use splot_recon::InterpolationFilter;

use crate::encoder_syntax::{
    CompoundModes, INTERP_FILTERS, IntraTileSyntax, LeafBlock, MotionVector, SingleMvs,
};
use crate::mode_decision::{TrialCoder, codable, leaf_rect};
use crate::motion_search::MotionSearch;
use crate::rd::coeff_rate::RateSink;
use crate::rd::{Bits, Lambda};
use crate::tile_writer::{
    CompoundType, InterMode, InterModes, InterPrediction, LeafChoice, Result, bracket_mv,
    snap_leaf_prediction, snap_mv,
};
use crate::trace::{ModeOutcome, SearchTrace};

/// Full-pel step in `1/8`-pel units.
const FULL_PEL: i32 = 8;

/// Four orthogonal unit steps tried when `MVD_SIGN_DERIVE` rejects a vector
/// whose parity cannot be derived (§ 5.20.7.13).
pub(crate) const SIGN_PARITY_STEPS: [(i32, i32); 4] = [(0, 1), (0, -1), (1, 0), (-1, 0)];

/// `3x3` local lattice offsets around the snapped coarse-precision vector.
const COARSE_3X3_OFFSETS: [(i32, i32); 9] = [
    (0, 0),
    (-1, 0),
    (1, 0),
    (0, -1),
    (0, 1),
    (-1, -1),
    (-1, 1),
    (1, -1),
    (1, 1),
];

/// Fast inter candidate tuple shared by `fast_md` paths: `(cost, dist, bits, choice)`.
pub(crate) type FastInterCandidate = (u64, u64, u32, LeafChoice);

/// Scored single-reference `NEWMV` candidate: `(cost, satd, modes)`.
pub(crate) type ScoredInterMvd = (u64, u64, InterModes);

/// Scored interpolation-filter candidate:
/// `(cost, satd, filter_bits, prediction, mode_bits_delta_q8)`.
pub(crate) type RankedFilter = (u64, u64, Bits, InterPrediction, i64);

/// Picks the `(drl, snapped_mv, mvd_plus_drl_sad)` minimizing exact rate across
/// `new_bases[..drl_cap]` that snap `found` to the same coded vector.
pub(crate) fn select_matching_drl(
    motion: &MotionSearch,
    mv_rate: Option<(
        &crate::encoder_syntax::MvRateLut,
        crate::encoder_syntax::MvRateContext,
    )>,
    found: MotionVector,
    new_bases: &[MotionVector],
    (step, drl_cap): (i32, usize),
) -> (usize, MotionVector, u64) {
    let base = new_bases.first().copied().unwrap_or_default();
    let snapped = crate::tile_writer::snap_mv(found, base, step);
    let drl_cost = |index: usize| {
        let bits = mv_rate.map_or_else(
            || Bits::whole(index as u32),
            |(lut, _)| lut.drl_bits(0, index, drl_cap),
        );
        motion.bits_cost(bits)
    };
    let drl0 = drl_cost(0);
    let mut drl = 0;
    let mut mvd_sad = motion.exact_rate_with(mv_rate, snapped, base) + drl0;
    for (index, &other) in new_bases.iter().enumerate().take(drl_cap).skip(1) {
        if crate::tile_writer::snap_mv(found, other, step) == snapped {
            let rate = motion.exact_rate_with(mv_rate, snapped, other) + drl_cost(index);
            if rate < mvd_sad {
                (mvd_sad, drl) = (rate, index);
            }
        }
    }
    (drl, snapped, mvd_sad.saturating_sub(drl0))
}

/// Ranks `mvs.new_bases[..drl_cap]` via `SAD + rate(0)` before ME and returns
/// `(primary_idx, secondary_idx)` where `secondary_idx` is a distant
/// (`||pred_k - pred_0||_1 > 8`) DRL origin within a `9/8` cost margin.
pub(crate) fn select_drl_bases(
    syntax: &IntraTileSyntax,
    motion: &MotionSearch,
    ref_frame: usize,
    rect: (usize, usize, usize, usize),
    mvs: &SingleMvs,
    drl_cap: usize,
) -> Result<(usize, Option<usize>)> {
    let count = mvs.new_bases.len().min(drl_cap);
    if count <= 1 {
        return Ok((0, None));
    }
    let mut scored = [(0usize, u64::MAX, MotionVector::default()); 8];
    let limit = count.min(scored.len());
    let mv_rate = syntax.mv_rate();
    let mut best = (0usize, u64::MAX, mvs.new_bases[0]);
    for (drl, &base) in mvs.new_bases.iter().take(limit).enumerate() {
        let sad = motion.mv_sad(syntax, ref_frame, rect, base)?;
        let bits = match mv_rate {
            Some((lut, ctx)) => {
                lut.drl_bits(0, drl, drl_cap) + lut.mvd_bits(base, base, ctx.frame_precision, ctx)
            }
            None => Bits::whole(drl as u32),
        };
        let cost = sad.saturating_add(motion.bits_cost(bits));
        scored[drl] = (drl, cost, base);
        if cost < best.1 {
            best = (drl, cost, base);
        }
    }
    let margin = best.1.saturating_mul(9) / 8;
    let mut secondary: Option<(usize, u64)> = None;
    for &(drl, cost, base) in &scored[..limit] {
        if drl == best.0 || cost > margin {
            continue;
        }
        let l1 = (base.row - best.2.row).abs() + (base.col - best.2.col).abs();
        if l1 > FULL_PEL && secondary.is_none_or(|(_, sc)| cost < sc) {
            secondary = Some((drl, cost));
        }
    }
    Ok((best.0, secondary.map(|(drl, _)| drl)))
}

/// Re-selects `(drl_idx, snapped_mv, rate_sad)` post-ME across `found_candidates`
/// and `mvs.new_bases[..drl_cap]` by minimizing `SAD + rate(mode + drl + mvd)`.
pub(crate) fn reselect_single_drl(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    rect: (usize, usize, usize, usize),
    (ref_frame, mvs): (usize, &SingleMvs),
    found_candidates: &[MotionVector],
    drl_cap: usize,
) -> Result<Option<(usize, MotionVector, u64)>> {
    let step = syntax.mv_step();
    let count = mvs.new_bases.len().min(drl_cap);
    let mut sad_cache: Vec<(MotionVector, u64)> = Vec::new();
    let mut best: Option<(u64, usize, MotionVector, u64)> = None;
    for &found in found_candidates {
        for (drl, &base) in mvs.new_bases.iter().take(count).enumerate() {
            let mv = snap_mv(found, base, step);
            let modes = InterModes {
                ref_frame,
                mode: InterMode::New,
                drl,
                mv,
                filter: InterpolationFilter::EightTap,
                precision: None,
                amvd: false,
                interintra: None,
                bawp: None,
            };
            let mut sink = RateSink::adapting();
            if codable(
                syntax
                    .price_single_modes(leaf, (modes, base), &mut sink)
                    .map_err(Into::into),
            )?
            .is_none()
            {
                continue;
            }
            let sad = if let Some(&(_, s)) = sad_cache.iter().find(|&&(m, _)| m == mv) {
                s
            } else {
                let s = motion.mv_sad(syntax, ref_frame, rect, mv)?;
                sad_cache.push((mv, s));
                s
            };
            let rate_sad = motion.bits_cost(sink.bits);
            let total = sad.saturating_add(rate_sad);
            if best.is_none_or(|(bc, ..)| total < bc) {
                best = Some((total, drl, mv, rate_sad));
            }
        }
    }
    Ok(best.map(|(_, drl, mv, rate_sad)| (drl, mv, rate_sad)))
}

/// Whether a legal AV2 `FLEX_MVRES` block precision `prec` should be tested
/// for MVD magnitude `mvd_l1` and frame `qindex`.
#[inline]
pub(crate) const fn retain_precision(prec: u8, mvd_l1: i32, qindex: u32) -> bool {
    prec >= MV_PRECISION_ONE_PEL || mvd_l1 >= 16 || (mvd_l1 >= 8 && qindex >= 120)
}

/// Local lattice around `found` for uniform coarse precision `step`.
fn uniform_lattice(
    found: MotionVector,
    base: MotionVector,
    step: i32,
    dense_3x3: bool,
) -> ([MotionVector; 9], usize) {
    if step <= FULL_PEL && dense_3x3 {
        let center = snap_mv(found, base, step);
        let mut pts = [MotionVector::default(); 9];
        for (slot, (dr, dc)) in pts.iter_mut().zip(COARSE_3X3_OFFSETS) {
            *slot = MotionVector {
                row: center.row + dr * step,
                col: center.col + dc * step,
            };
        }
        return (pts, pts.len());
    }
    let (bracketed, len) = bracket_mv(found, base, Some(step));
    let mut pts = [MotionVector::default(); 9];
    pts[..len].copy_from_slice(&bracketed[..len]);
    (pts, len)
}

/// `SATD + rate_scale * rate` of single-ref `NEWMV` `modes`, caching luma
/// SATD by vector; `None` when uncodable.
fn mvd_candidate_cost(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    rect: (usize, usize, usize, usize),
    rate_scale: u64,
    modes: InterModes,
    satds: &mut Vec<(MotionVector, u64)>,
) -> Result<Option<(u64, u64)>> {
    let mut sink = RateSink::adapting();
    let priced = syntax.price_inter_modes(leaf, InterPrediction::Single(modes), &mut sink);
    if codable(priced.map_err(Into::into))?.is_none() {
        return Ok(None);
    }
    let satd = if let Some(&(_, satd)) = satds.iter().find(|&&(mv, _)| mv == modes.mv) {
        satd
    } else {
        let satd =
            motion.prediction_satd(syntax, &[(modes.ref_frame, modes.mv)], modes.filter, rect)?;
        satds.push((modes.mv, satd));
        satd
    };
    Ok(Some((
        satd.saturating_add(rate_scale * motion.bits_cost(sink.bits)),
        satd,
    )))
}

/// Searches flexible MV precision (`{1/2, 1, 4}-pel` at `1/8-pel` frame or
/// `{1, 4, 8}-pel` at `1/4-pel` frame, with `MVD_SIGN_DERIVE` and
/// `lower_mv_precision` support) and `AMVD` (`AMVD_INDEX_TO_MVD`) for `modes`.
/// Returns `(best_exact, best_shifted_alt)`.
pub(crate) fn mvd_choice_scored(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    modes: InterModes,
    found: MotionVector,
    (global, near): (MotionVector, &[MotionVector]),
    dense_3x3: bool,
) -> Result<(ScoredInterMvd, Option<ScoredInterMvd>)> {
    let precisions = syntax.newmv_precisions(leaf)?;
    let amvd = syntax.adaptive_mvd();
    let rect = leaf_rect(leaf)?;
    let rate_scale = crate::kernels::satd_tile(rect.2, rect.3);
    let mut satds: Vec<(MotionVector, u64)> = Vec::new();
    let Some((base_cost, base_satd)) =
        mvd_candidate_cost(syntax, motion, leaf, rect, rate_scale, modes, &mut satds)?
    else {
        return Ok(((u64::MAX, u64::MAX, modes), None));
    };
    if precisions.is_empty() && !amvd {
        return Ok(((base_cost, base_satd, modes), None));
    }
    let mut best_exact = (base_cost, base_satd, modes);
    let mut best = (base_cost, base_satd, modes);
    let duplicate = |mv: MotionVector| mv != modes.mv && (mv == global || near.contains(&mv));
    let mut consider = |cost: u64, satd: u64, candidate: InterModes| {
        if candidate.mv == modes.mv && cost < best_exact.0 {
            best_exact = (cost, satd, candidate);
        }
        if cost < best.0 {
            best = (cost, satd, candidate);
        }
    };
    let qindex = syntax.qindex();
    let frame_base = codable(syntax.newmv_base(leaf, modes).map_err(Into::into))?;
    let mvd_l1 = frame_base.map_or(0, |b| (found.row - b.row).abs() + (found.col - b.col).abs());
    for precision in precisions {
        if !retain_precision(precision, mvd_l1, qindex) {
            continue;
        }
        let template = InterModes {
            precision: Some(precision),
            amvd: false,
            ..modes
        };
        let Some(base) = codable(syntax.newmv_base(leaf, template).map_err(Into::into))? else {
            continue;
        };
        let step = syntax.newmv_step(&template);
        let (points, len) = uniform_lattice(found, base, step, dense_3x3);
        let mut tried = Vec::with_capacity(len + SIGN_PARITY_STEPS.len());
        tried.extend_from_slice(&points[..len]);
        for &mv in &points[..len] {
            if duplicate(mv) {
                continue;
            }
            let candidate = InterModes { mv, ..template };
            if let Some((cost, satd)) = mvd_candidate_cost(
                syntax, motion, leaf, rect, rate_scale, candidate, &mut satds,
            )? {
                consider(cost, satd, candidate);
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
                if let Some((cost, satd)) = mvd_candidate_cost(
                    syntax, motion, leaf, rect, rate_scale, candidate, &mut satds,
                )? {
                    consider(cost, satd, candidate);
                }
            }
        }
    }
    if amvd {
        let template = InterModes {
            precision: None,
            amvd: true,
            ..modes
        };
        if let Some(base) = codable(syntax.newmv_base(leaf, template).map_err(Into::into))? {
            let (points, len) = bracket_mv(found, base, None);
            for &mv in &points[..len] {
                if duplicate(mv) {
                    continue;
                }
                let candidate = InterModes { mv, ..template };
                if let Some((cost, satd)) = mvd_candidate_cost(
                    syntax, motion, leaf, rect, rate_scale, candidate, &mut satds,
                )? {
                    consider(cost, satd, candidate);
                }
            }
        }
    }
    let alt = (best.2.mv != best_exact.2.mv).then_some(best);
    Ok((best_exact, alt))
}

/// Scores one compound `cand` with optional block `prec`.
fn score_compound_prec(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    dims: (usize, usize),
    cand: CompoundModes,
    prec: Option<u8>,
) -> Result<Option<(u64, u64)>> {
    let pred = InterPrediction::Compound(cand);
    let Some(satd) = codable(
        syntax
            .luma_prediction_satd_with_prec(leaf, pred, prec)
            .map_err(Into::into),
    )?
    else {
        return Ok(None);
    };
    let mut sink = RateSink::adapting();
    if codable(
        syntax
            .price_inter_modes_with_prec(leaf, pred, prec, &mut sink)
            .map_err(Into::into),
    )?
    .is_none()
    {
        return Ok(None);
    }
    syntax.price_interp_filter_with_prec(leaf, pred, prec, &mut sink)?;
    Ok(Some((
        satd.saturating_add(motion.satd_bits_cost(dims, sink.bits)),
        satd,
    )))
}

/// Searches coarse `FLEX_MVRES` precisions (`{1/2, 1, 4}-pel` / `{1, 4, 8}-pel`)
/// for a compound `NEWMV` candidate `trial`, respecting `RefMvIdx == 0`,
/// `lower_mv_precision`, `JointNew` `base_list`, and `NewNew` `nnz >= 4`.
/// Returns `(best_trial, best_prec, best_cost, best_satd)`.
pub(crate) fn choose_compound_precision(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    trial: CompoundModes,
) -> Result<(CompoundModes, Option<u8>, u64, u64)> {
    if !trial.mode.has_newmv() || trial.amvd || trial.local_warp || !syntax.per_block_mv_precision()
    {
        return Ok((trial, None, u64::MAX, u64::MAX));
    }
    let precisions = syntax.compound_newmv_precisions(leaf)?;
    if precisions.is_empty() {
        return Ok((trial, None, u64::MAX, u64::MAX));
    }
    let dims = leaf.dimensions()?;
    let Some((base_cost, base_satd)) =
        score_compound_prec(syntax, motion, leaf, dims, trial, None)?
    else {
        return Ok((trial, None, u64::MAX, u64::MAX));
    };
    let bases = codable(syntax.compound_bases(leaf, &trial).map_err(Into::into))?;
    let max_mvd_l1 = bases
        .map(|[b0, b1]| {
            let d0 = b0.map_or(0, |b| {
                (trial.mvs[0].row - b.row).abs() + (trial.mvs[0].col - b.col).abs()
            });
            let d1 = b1.map_or(0, |b| {
                (trial.mvs[1].row - b.row).abs() + (trial.mvs[1].col - b.col).abs()
            });
            d0.max(d1)
        })
        .unwrap_or(0);
    let qindex = syntax.qindex();
    let mut best = (base_cost, base_satd, trial, None);
    for prec in precisions {
        if !retain_precision(prec, max_mvd_l1, qindex) {
            continue;
        }
        let Some(InterPrediction::Compound(snapped)) = codable(snap_leaf_prediction(
            syntax,
            leaf,
            InterPrediction::Compound(trial),
            Some(prec),
        ))?
        else {
            continue;
        };
        if let Some((cost, satd)) =
            score_compound_prec(syntax, motion, leaf, dims, snapped, Some(prec))?
            && cost < best.0
        {
            best = (cost, satd, snapped, Some(prec));
        }
    }
    Ok((best.2, best.3, best.0, best.1))
}

/// `prediction` with `interp_filter = filter`.
pub(crate) fn with_filter(
    prediction: InterPrediction,
    filter: InterpolationFilter,
) -> InterPrediction {
    match prediction {
        InterPrediction::Single(modes) => InterPrediction::Single(InterModes { filter, ..modes }),
        InterPrediction::Compound(modes) => {
            InterPrediction::Compound(CompoundModes { filter, ..modes })
        }
        other @ (InterPrediction::SkipMode { .. } | InterPrediction::Warp(_)) => other,
    }
}

/// The luma SATD of `prediction` at `leaf` with its filter and optional
/// compound block precision. `None` for a prediction without a filter of its
/// own and for whole-sample vectors on unscaled references.
pub(crate) fn filter_satd(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    prediction: InterPrediction,
    compound_precision: Option<u8>,
) -> Result<Option<u64>> {
    let (refs, count, filter) = match prediction {
        InterPrediction::Single(modes) => ([modes.ref_frame, 0], 1, modes.filter),
        InterPrediction::Compound(modes) => ([modes.refs.0, modes.refs.1], 2, modes.filter),
        InterPrediction::SkipMode { .. } | InterPrediction::Warp(_) => return Ok(None),
    };
    let mvs = syntax.inter_mvs_with_prec(leaf, prediction, compound_precision)?;
    let lists = &[(refs[0], mvs[0]), (refs[1], mvs[1])][..count];
    if lists
        .iter()
        .all(|&(list, mv)| mv.row % FULL_PEL == 0 && mv.col % FULL_PEL == 0 && !motion.scaled(list))
    {
        return Ok(None);
    }
    let satd = motion.prediction_satd(syntax, lists, filter, leaf_rect(leaf)?)?;
    Ok(Some(satd))
}

/// Whether `prediction` has only whole-sample vectors on unscaled references.
fn whole_pel_unscaled(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    prediction: InterPrediction,
    compound_precision: Option<u8>,
) -> Result<bool> {
    let count = match prediction {
        InterPrediction::Single(_) => 1,
        InterPrediction::Compound(_) => 2,
        InterPrediction::SkipMode { .. } | InterPrediction::Warp(_) => return Ok(true),
    };
    let Some(mvs) = codable(
        syntax
            .inter_mvs_with_prec(leaf, prediction, compound_precision)
            .map_err(Into::into),
    )?
    else {
        return Ok(false);
    };
    let refs = match prediction {
        InterPrediction::Single(modes) => [modes.ref_frame, 0],
        InterPrediction::Compound(modes) => [modes.refs.0, modes.refs.1],
        InterPrediction::SkipMode { .. } | InterPrediction::Warp(_) => return Ok(true),
    };
    Ok(refs[..count].iter().zip(&mvs[..count]).all(|(&list, &mv)| {
        mv.row % FULL_PEL == 0 && mv.col % FULL_PEL == 0 && !motion.scaled(list)
    }))
}

/// Luma prediction SATD for filter evaluation: routes blended compound
/// modes (`CWP` / `Wedge` / `DiffWeighted`) and `BAWP`/`interintra` through
/// decoder prediction so `(w0*pred0(f) + w1*pred1(f))` is scored jointly.
fn filter_satd_blended(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    prediction: InterPrediction,
    compound_precision: Option<u8>,
) -> Result<Option<u64>> {
    let needs_decoder = match prediction {
        InterPrediction::Single(modes) => modes.bawp.is_some() || modes.interintra.is_some(),
        InterPrediction::Compound(modes) => {
            modes.blend != CompoundType::default() || modes.optflow || modes.refinemv
        }
        InterPrediction::SkipMode { .. } | InterPrediction::Warp(_) => return Ok(None),
    };
    if needs_decoder {
        return codable(
            syntax
                .luma_prediction_satd_with_prec(leaf, prediction, compound_precision)
                .map_err(Into::into),
        );
    }
    filter_satd(syntax, motion, leaf, prediction, compound_precision)
}

/// Ranks [`INTERP_FILTERS`] for `prediction` in SATD + filter rate (bypassing
/// whole-pel unscaled and forced-filter predictions, jointly evaluating dual-dir
/// compound blends, and applying `1/8-pel` cross micro-polish when a
/// non-`EightTap` filter wins or trails within `3%` on fractional `NEWMV`).
/// Returns `(top1, optional_top2)` with `(cost, satd, rate_bits, prediction)`.
pub(crate) fn rank_filters(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    prediction: InterPrediction,
    compound_precision: Option<u8>,
    eighttap_dist: Option<u64>,
) -> Result<Option<[RankedFilter; 2]>> {
    let mut rates = [Bits::default(); INTERP_FILTERS.len()];
    for (rate, filter) in rates.iter_mut().zip(INTERP_FILTERS) {
        let mut sink = RateSink::adapting();
        if !codable(
            syntax
                .price_interp_filter_with_prec(
                    leaf,
                    with_filter(prediction, filter),
                    compound_precision,
                    &mut sink,
                )
                .map_err(Into::into),
        )?
        .unwrap_or(false)
        {
            return Ok(None);
        }
        *rate = sink.bits;
    }
    if whole_pel_unscaled(syntax, motion, leaf, prediction, compound_precision)? {
        let best_idx = (0..INTERP_FILTERS.len())
            .min_by_key(|&i| rates[i].0)
            .unwrap_or(0);
        let picked = with_filter(prediction, INTERP_FILTERS[best_idx]);
        let satd = eighttap_dist.unwrap_or(0);
        let entry = (satd, satd, rates[best_idx], picked, 0);
        return Ok(Some([entry, entry]));
    }
    let dims = leaf.dimensions()?;
    let mut scored: [RankedFilter; INTERP_FILTERS.len()] = core::array::from_fn(|i| {
        let filter = INTERP_FILTERS[i];
        (u64::MAX, 0, rates[i], with_filter(prediction, filter), 0)
    });
    for i in 0..INTERP_FILTERS.len() {
        let filter = INTERP_FILTERS[i];
        let cand = scored[i].3;
        let satd = if filter == InterpolationFilter::EightTap
            && let Some(dist) = eighttap_dist
        {
            dist
        } else {
            filter_satd_blended(syntax, motion, leaf, cand, compound_precision)?
                .unwrap_or_else(|| eighttap_dist.unwrap_or(0))
        };
        let cost = satd.saturating_add(motion.satd_bits_cost(dims, rates[i]));
        scored[i] = (cost, satd, rates[i], cand, 0);
    }
    if let InterPrediction::Single(modes) = prediction
        && modes.mode == InterMode::New
        && !modes.amvd
        && modes.bawp.is_none()
        && modes.interintra.is_none()
        && (modes.mv.row | modes.mv.col) & (FULL_PEL - 1) != 0
    {
        let eight_cost = scored[0].0;
        let best_non_idx = if scored[2].0 < scored[1].0 { 2 } else { 1 };
        let non_eight_cost = scored[best_non_idx].0;
        if non_eight_cost != u64::MAX
            && u128::from(non_eight_cost) * 100 <= u128::from(eight_cost) * 103
            && let Some(base) = codable(syntax.newmv_base(leaf, modes).map_err(Into::into))?
        {
            let non_eight_filter = INTERP_FILTERS[best_non_idx];
            let step = syntax.newmv_step(&modes);
            let rect = leaf_rect(leaf)?;
            let polished_mv = motion.polish_subpel_filter(
                syntax,
                modes.ref_frame,
                rect,
                (modes.mv, base),
                non_eight_filter,
                step,
            )?;
            if polished_mv != modes.mv {
                let polished_modes = InterModes {
                    mv: polished_mv,
                    filter: non_eight_filter,
                    ..modes
                };
                let polished_pred = InterPrediction::Single(polished_modes);
                let mut old_mode_sink = RateSink::adapting();
                let mut new_mode_sink = RateSink::adapting();
                let mut filter_sink = RateSink::adapting();
                if codable(
                    syntax
                        .price_inter_modes(
                            leaf,
                            InterPrediction::Single(InterModes {
                                filter: non_eight_filter,
                                ..modes
                            }),
                            &mut old_mode_sink,
                        )
                        .map_err(Into::into),
                )?
                .is_some()
                    && codable(
                        syntax
                            .price_inter_modes(leaf, polished_pred, &mut new_mode_sink)
                            .map_err(Into::into),
                    )?
                    .is_some()
                    && syntax.price_interp_filter_with_prec(
                        leaf,
                        polished_pred,
                        None,
                        &mut filter_sink,
                    )?
                    && let Some(pol_satd) =
                        filter_satd_blended(syntax, motion, leaf, polished_pred, None)?
                {
                    let old_total = scored[best_non_idx].1.saturating_add(
                        motion.satd_bits_cost(dims, old_mode_sink.bits + scored[best_non_idx].2),
                    );
                    let new_total = pol_satd.saturating_add(
                        motion.satd_bits_cost(dims, new_mode_sink.bits + filter_sink.bits),
                    );
                    if new_total < old_total {
                        let new_cost = scored[best_non_idx]
                            .0
                            .saturating_sub(old_total.saturating_sub(new_total));
                        let mode_delta = new_mode_sink.bits.0 as i64 - old_mode_sink.bits.0 as i64;
                        scored[best_non_idx] = (
                            new_cost,
                            pol_satd,
                            filter_sink.bits,
                            polished_pred,
                            mode_delta,
                        );
                    }
                }
            }
        }
    }
    crate::sort_small_by_key(&mut scored, |&(cost, ..)| cost);
    Ok(Some([scored[0], scored[1]]))
}

/// Evaluates [`rank_filters`] for `fast_md` candidates and returns
/// `(winner, optional_runner_up)` scaled relative to `cost - dist`.
pub(crate) fn rank_filters_fast(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    (cost, dist, bits, choice): FastInterCandidate,
    rate_scale: u64,
    mut trace: Option<(&mut SearchTrace, Lambda)>,
) -> Result<Option<(FastInterCandidate, Option<FastInterCandidate>)>> {
    let Some(pred) = choice.inter_pred() else {
        return Ok(None);
    };
    let Some([first, second]) = rank_filters(
        syntax,
        motion,
        leaf,
        pred,
        choice.compound_precision,
        Some(dist),
    )?
    else {
        return Ok(None);
    };
    let least = first.2.0.min(second.2.0);
    let from = trace.as_ref().map_or(0, |(t, _)| t.len());
    let base_extra = cost.saturating_sub(dist);
    let make_cand = |(_, cand_satd, cand_rate, cand_pred, mode_delta): RankedFilter| {
        let filter_bits = i64::try_from(cand_rate.0.saturating_sub(least)).unwrap_or(i64::MAX);
        let rate_delta = filter_bits.saturating_add(mode_delta);
        let total = if rate_delta >= 0 {
            cand_satd
                .saturating_add(base_extra)
                .saturating_add(rate_scale * motion.bits_cost(Bits(rate_delta as u64)))
        } else {
            cand_satd
                .saturating_add(base_extra)
                .saturating_sub(rate_scale * motion.bits_cost(Bits(rate_delta.unsigned_abs())))
        };
        let cand_choice = LeafChoice {
            prediction: crate::tile_writer::LeafPrediction::Inter(cand_pred),
            ..choice
        };
        (total, cand_satd, bits, cand_choice)
    };
    let win = make_cand(first);
    let alt = (second.3 != first.3).then(|| make_cand(second));
    if let Some((trace, lambda)) = &mut trace {
        let scale = (*lambda, rate_scale * motion.sad_lambda_q8());
        crate::fast_md::trace_estimated(trace, leaf, scale, 0..1, win.3, (win.1, win.0 - win.1));
        if let Some(alt_cand) = alt {
            crate::fast_md::trace_estimated(
                trace,
                leaf,
                scale,
                0..1,
                alt_cand.3,
                (alt_cand.1, alt_cand.0 - alt_cand.1),
            );
        }
        trace.settle_unsettled(
            from,
            &[win.3.into()],
            (ModeOutcome::Selected, ModeOutcome::Rejected),
        );
    }
    Ok(Some((win, alt)))
}

/// Selects the lowest-cost [`INTERP_FILTERS`] entry in SATD + filter rate for
/// `fast_md` candidates; returns `None` when the prediction reads no filter or
/// skips filter selection.
pub(crate) fn pick_filter_fast(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    cand: FastInterCandidate,
    rate_scale: u64,
    trace: Option<(&mut SearchTrace, Lambda)>,
) -> Result<Option<FastInterCandidate>> {
    Ok(rank_filters_fast(syntax, motion, leaf, cand, rate_scale, trace)?.map(|(win, _)| win))
}

impl TrialCoder<'_, '_> {
    /// Delegates to [`mvd_choice_scored`] for full-trial `TrialCoder` `NEWMV`
    /// precision and AMVD bracketing.
    pub(crate) fn mvd_choice(
        &mut self,
        leaf: &LeafBlock,
        modes: InterModes,
        found: MotionVector,
        existing: (MotionVector, &[MotionVector]),
    ) -> Result<(InterModes, Option<InterModes>)> {
        let Some(motion) = self.motion else {
            return Ok((modes, None));
        };
        let ((_, _, exact), alt) =
            mvd_choice_scored(self.syntax, motion, leaf, modes, found, existing, true)?;
        Ok((exact, alt.map(|(.., m)| m)))
    }
}
