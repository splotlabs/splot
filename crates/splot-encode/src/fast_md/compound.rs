// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared rate-aware compound prediction and blend scoring for fast mode
//! decision (`fast_md = 1..=3`).

use super::{
    BlockCosts, FastMdInputs, FastRankedList, FastScoreState, rank_trial, trace_estimated,
};
use crate::encoder_syntax::{
    CompoundBound, CompoundMode, CompoundModes, CompoundQuery, CompoundType, CompoundTypes,
    InterIntra, InterPrediction, IntraTileSyntax, LeafBlock, MotionVector,
};
use crate::intra_frame::SourceResidualCoder;
use crate::mode_decision::{codable, luma_prediction_satd};
use crate::motion_search::{MotionSearch, one_sided_steps};
use crate::mvd_interp_search::FastInterCandidate;
use crate::rd::coeff_rate::RateSink;
use crate::rd::{Bits, Lambda};
use crate::tile_writer::{InterModes, LeafChoice};

/// Exact mode+MVD Q8 bit cost for `pred` at `leaf`, falling back to
/// `fallback_bits` if the block syntax rejects it.
pub(super) fn price_inter_bits(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    pred: InterPrediction,
    fallback_bits: u32,
) -> crate::tile_writer::Result<Bits> {
    let mut sink = RateSink::adapting();
    let priced = syntax
        .price_inter_modes(leaf, pred, &mut sink)
        .and_then(|()| {
            if matches!(pred, InterPrediction::Compound(_)) {
                syntax.price_interp_filter(leaf, pred, &mut sink)?;
            }
            Ok(())
        });
    Ok(match codable(priced.map_err(Into::into))? {
        Some(()) => sink.bits,
        None => Bits::whole(fallback_bits),
    })
}

fn compound_mvd_satd_cost(
    syntax: &IntraTileSyntax,
    motion: &MotionSearch,
    (w, h): (usize, usize),
    comp: CompoundModes,
    list: usize,
    (mv, base): (MotionVector, MotionVector),
) -> u64 {
    let mv_rate = syntax.mv_rate().map(|(lut, mut ctx)| {
        ctx.is_compound = true;
        ctx.motion_simple = !comp.local_warp;
        ctx.ref_mv_idx = comp.drl[list] as u8;
        (lut, ctx)
    });
    let rate = motion.exact_rate_with(mv_rate, mv, base);
    crate::kernels::satd_tile(w, h).saturating_mul(rate)
}

/// Refines the coded `NEWMV` vector(s) of a `NearNew`, `NewNear`, or `NewNew`
/// candidate around `mvs` using rate-aware `one_sided_steps` over `[4, 2, 1]`
/// (`>= step`). For `NewNew`, refines the higher-single-ref-SATD list first,
/// then runs an alternating pass on its partner when it moved and
/// `satd > area >> 1`. Returns `(mvs, satd, cost)` when improved.
#[inline(never)]
pub(crate) fn refine_compound_mvs(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    comp: CompoundModes,
    mvs: [MotionVector; 2],
    initial_satd: u64,
) -> crate::tile_writer::Result<Option<([MotionVector; 2], u64, u64)>> {
    if comp.amvd {
        return Ok(None);
    }
    let (w, h) = leaf.dimensions()?;
    let area = (w * h) as u64;
    if initial_satd <= (area >> 2) {
        return Ok(None);
    }
    let steps: &[i32] = match syntax.mv_step() {
        1 => &[4, 2, 1],
        2 => &[4, 2],
        4 => &[4],
        _ => return Ok(None),
    };
    let Some(bases) = codable(syntax.compound_bases(leaf, &comp).map_err(Into::into))? else {
        return Ok(None);
    };
    let rect = (leaf.col4() * 4, leaf.row4() * 4, w, h);
    let filter = if comp.optflow || comp.refinemv {
        splot_recon::InterpolationFilter::EightTapSharp
    } else {
        splot_recon::InterpolationFilter::EightTap
    };
    let first_list = match comp.mode {
        CompoundMode::NewNear => 0,
        CompoundMode::NearNew => 1,
        CompoundMode::NewNew => {
            let s0 =
                codable(motion.prediction_satd(syntax, &[(comp.refs.0, mvs[0])], filter, rect))?
                    .unwrap_or(u64::MAX);
            let s1 =
                codable(motion.prediction_satd(syntax, &[(comp.refs.1, mvs[1])], filter, rect))?
                    .unwrap_or(u64::MAX);
            usize::from(s1 > s0)
        }
        _ => return Ok(None),
    };
    let mut cur_mvs = mvs;
    let mut cur_satd = initial_satd;
    let refine_list = |list: usize,
                       satd: u64,
                       cur: &mut [MotionVector; 2]|
     -> crate::tile_writer::Result<(bool, u64)> {
        let Some(base) = bases[list] else {
            return Ok((false, satd));
        };
        let init_mv = cur[list];
        let mut best_satd = satd;
        let mut best = (
            satd.saturating_add(compound_mvd_satd_cost(
                syntax,
                motion,
                (w, h),
                comp,
                list,
                (init_mv, base),
            )),
            init_mv,
        );
        let fixed = *cur;
        one_sided_steps(steps, &mut best, |best, mv| {
            let mut probe = fixed;
            probe[list] = mv;
            let Some(probe_satd) = codable(motion.prediction_satd(
                syntax,
                &[(comp.refs.0, probe[0]), (comp.refs.1, probe[1])],
                filter,
                rect,
            ))?
            else {
                return Ok(u64::MAX);
            };
            let cost = probe_satd.saturating_add(compound_mvd_satd_cost(
                syntax,
                motion,
                (w, h),
                comp,
                list,
                (mv, base),
            ));
            if cost < best.0 {
                *best = (cost, mv);
                best_satd = probe_satd;
            }
            Ok(cost)
        })?;
        cur[list] = best.1;
        Ok((best.1 != init_mv, best_satd))
    };
    let (moved, next_satd) = refine_list(first_list, cur_satd, &mut cur_mvs)?;
    cur_satd = next_satd;
    if comp.mode == CompoundMode::NewNew && moved && cur_satd > (area >> 1) {
        let (_, partner_satd) = refine_list(1 - first_list, cur_satd, &mut cur_mvs)?;
        cur_satd = partner_satd;
    }
    if cur_mvs == mvs {
        return Ok(None);
    }
    let total_rate = [0, 1]
        .into_iter()
        .filter_map(|l| {
            bases[l]
                .map(|b| compound_mvd_satd_cost(syntax, motion, (w, h), comp, l, (cur_mvs[l], b)))
        })
        .fold(0u64, u64::saturating_add);
    Ok(Some((
        cur_mvs,
        cur_satd,
        cur_satd.saturating_add(total_rate),
    )))
}

fn jmvd_alpha_q8(first_dist: i8, second_dist: i8, jmvd_scale_mode: u8, use_amvd: bool) -> [i64; 2] {
    if first_dist == 0 {
        return [0, 0];
    }
    let [r_scale, c_scale]: [(i64, i64); 2] = if use_amvd {
        match jmvd_scale_mode {
            1 => [(2, 1), (2, 1)],
            2 => [(1, 2), (1, 2)],
            _ => [(1, 1), (1, 1)],
        }
    } else {
        match jmvd_scale_mode {
            1 => [(2, 1), (1, 1)],
            2 => [(1, 1), (2, 1)],
            3 => [(1, 2), (1, 1)],
            4 => [(1, 1), (1, 2)],
            _ => [(1, 1), (1, 1)],
        }
    };
    let d1 = i64::from(first_dist);
    let d2 = i64::from(second_dist);
    [r_scale, c_scale].map(|(num, den)| (d2 * num * 256) / (d1 * den))
}

fn l2_seed_component(dc_star: i32, du_star: i32, alpha_q8: i64, step: i32) -> i32 {
    let num = (i64::from(dc_star) << 16) + alpha_q8 * (i64::from(du_star) << 8);
    let den = (1i64 << 16) + alpha_q8 * alpha_q8;
    let step = i64::from(step.max(1));
    let step_den = den * step;
    let k = if num >= 0 {
        (num + step_den / 2) / step_den
    } else {
        (num - step_den / 2) / step_den
    };
    (k * step).clamp(-16_384, 16_384) as i32
}

/// Analytic L2-optimal coded-list seed for `JOINT_NEWMV` scale
/// `jmvd_scale_mode`, plus its Q16 componentwise projection residual.
pub(crate) fn analytic_jmvd_seed(
    (first_dist, second_dist): (i8, i8),
    (jmvd_scale_mode, use_amvd, step): (u8, bool, i32),
    (mv_coded, base_coded): (MotionVector, MotionVector),
    (mv_other, base_other): (MotionVector, MotionVector),
) -> (MotionVector, i64) {
    let dc_row = mv_coded.row - base_coded.row;
    let dc_col = mv_coded.col - base_coded.col;
    let du_row = mv_other.row - base_other.row;
    let du_col = mv_other.col - base_other.col;
    let [ar, ac] = jmvd_alpha_q8(first_dist, second_dist, jmvd_scale_mode, use_amvd);
    let dr = l2_seed_component(dc_row, du_row, ar, step);
    let dc = l2_seed_component(dc_col, du_col, ac, step);
    let seed = MotionVector {
        row: base_coded.row.saturating_add(dr),
        col: base_coded.col.saturating_add(dc),
    };
    let err = |d: i32, ds: i32, du: i32, alpha: i64| {
        let e1 = i64::from(d - ds) << 8;
        let e2 = alpha * i64::from(d) - (i64::from(du) << 8);
        e1.saturating_mul(e1).saturating_add(e2.saturating_mul(e2))
    };
    let residual = err(dr, dc_row, du_row, ar).saturating_add(err(dc, dc_col, du_col, ac));
    (seed, residual)
}

/// The rate-aware compound blend type that minimizes `J_blend` for `best_comp`,
/// or `None` if `COMPOUND_AVERAGE` is optimal or no typed blend is codable.
#[inline(never)]
pub(super) fn eval_compound_blend_rd(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    best_comp: CompoundModes,
    (lambda, satd): (Lambda, u64),
) -> crate::tile_writer::Result<Option<CompoundType>> {
    let (w, h) = leaf.dimensions()?;
    let rect = (leaf.col4() * 4, leaf.row4() * 4, w, h);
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
    let Some(blend_bits) = codable(
        syntax
            .compound_blend_costs(leaf, best_comp)
            .map_err(Into::into),
    )?
    else {
        return Ok(None);
    };
    let allow_imp_msk =
        best_comp.mode != CompoundMode::GlobalGlobal && syntax.implicit_mask_enabled();
    let scaled = [
        motion.scaled(best_comp.refs.0),
        motion.scaled(best_comp.refs.1),
    ];
    let costs = syntax.compound_costs(&CompoundQuery {
        rect,
        lists: [(best_comp.refs.0, mvs[0]), (best_comp.refs.1, mvs[1])],
        filter: best_comp.filter,
        types: CompoundTypes {
            wedge: types.wedge && satd > 2 * (w * h) as u64,
            ..types
        },
        bound: CompoundBound::Average,
        rate: Some((lambda, blend_bits)),
        allow_imp_msk,
        scaled,
    })?;
    let best = costs.types.into_iter().flatten();
    Ok(best.min_by_key(|&(cost, _)| cost).map(|(_, blend)| blend))
}

/// Evaluates closed-form `interintra` (`SmoothMask` + optional `WedgeMask`)
/// on the top single-reference survivor when `single_satd > area >> 1`,
/// returning up to two `(prediction, satd)` candidates.
#[inline(never)]
pub(super) fn eval_fast_interintra(
    syntax: &mut IntraTileSyntax,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    lambda: Lambda,
    single: InterModes,
    single_satd: u64,
) -> crate::tile_writer::Result<[Option<(InterPrediction, u64)>; 2]> {
    if !inputs.preset.interintra
        || inputs.preset.palette
        || inputs.preset.fsc
        || single.bawp.is_some()
        || single.ref_frame >= syntax.reference_count()
    {
        return Ok([None, None]);
    }
    let (w, h) = leaf.dimensions()?;
    let area = (w * h) as u64;
    if single_satd <= (area >> 1) || !syntax.interintra_reads(leaf)?.0 {
        return Ok([None, None]);
    }
    let (avail_up, avail_left) = syntax.interintra_availability(leaf);
    if !avail_up && !avail_left {
        return Ok([None, None]);
    }
    let clean = InterModes {
        bawp: None,
        interintra: None,
        ..single
    };
    let costs = syntax.interintra_costs(
        leaf,
        InterPrediction::Single(clean),
        lambda,
        inputs.preset.interintra_search > 0,
        false,
    )?;
    let wrap = |mode, wedge| {
        InterPrediction::Single(InterModes {
            interintra: Some(InterIntra { mode, wedge }),
            ..clean
        })
    };
    let mut out = [None, None];
    for (slot, cand) in [
        costs.best_smooth.map(|(_, m)| wrap(m, None)),
        costs.best_wedge.map(|(_, m, i)| wrap(m, Some(i))),
    ]
    .into_iter()
    .enumerate()
    {
        if let Some(pred) = cand
            && let Some(satd) = luma_prediction_satd(syntax, leaf, pred)?
        {
            out[slot] = Some((pred, satd));
        }
    }
    Ok(out)
}

/// Evaluates direct fast-mode compound candidates across legal `compound_pairs`
/// (skipping `bru_ref`), optical flow, and rate-aware `eval_compound_blend_rd`.
#[expect(
    clippy::too_many_arguments,
    reason = "borrows the search state in parts"
)]
#[inline(never)]
pub(super) fn score_fast_compound(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    motion: &MotionSearch,
    inputs: &FastMdInputs<'_>,
    leaf: &LeafBlock,
    costs: &mut BlockCosts<'_>,
    searched: [Option<(MotionVector, u64)>; 2],
    (lambda, rate_scale): (Lambda, u64),
    (best, ranked, ranks): (&mut Option<FastInterCandidate>, &mut FastRankedList, bool),
) -> crate::tile_writer::Result<()> {
    let bru_ref = syntax.bru_ref();
    let pairs = syntax.compound_pairs();
    let max_pairs = if inputs.preset.fast_me.at(inputs.context) >= 2 {
        1
    } else {
        usize::from(inputs.preset.compound_refs).clamp(1, 2)
    };
    let searches = inputs.preset.compound_candidates > 1;
    let drl_pairs = [([0, 0], 4), ([0, 1], 5), ([1, 0], 5), ([1, 1], 6)];
    let mut best_comp: Option<(u64, u64, u32, u64, CompoundModes)> = None;
    let mut pairs_tried = 0usize;

    let record = |(best, ranked): FastScoreState<'_>,
                  trace: Option<&mut crate::trace::SearchTrace>,
                  dist: u64,
                  bits: Bits,
                  whole: u32,
                  vectors: u64,
                  choice: LeafChoice| {
        let rate_sad = rate_scale * (motion.bits_cost(bits) + vectors);
        let cost = dist.saturating_add(rate_sad);
        if let Some(trace) = trace {
            let scale = (lambda, rate_scale * motion.sad_lambda_q8());
            trace_estimated(trace, leaf, scale, 0..1, choice, (dist, rate_sad));
        }
        if best.is_none_or(|(b_cost, ..)| cost < b_cost) {
            *best = Some((cost, dist, whole, choice));
        }
        if ranks {
            rank_trial(ranked, (cost, dist, choice));
        }
        cost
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
            filter: splot_recon::InterpolationFilter::EightTap,
            optflow: false,
            refinemv: false,
            local_warp: false,
            blend: CompoundType::default(),
        };

        let first_list = syntax.single_mvs(leaf, r0)?;
        let second_list = syntax.single_mvs(leaf, r1)?;
        for (drl, bits) in drl_pairs.into_iter().take(3 + usize::from(searches)) {
            if let (Some(&first), Some(&second)) =
                (first_list.near.get(drl[0]), second_list.near.get(drl[1]))
            {
                let comp = CompoundModes { drl, ..base_comp };
                let dist = costs.average_satd(syntax, [(r0, first), (r1, second)])?;
                let cost = record(
                    (best, ranked),
                    coder.trace.as_mut(),
                    dist,
                    Bits::whole(bits),
                    bits,
                    0,
                    LeafChoice::inter(InterPrediction::Compound(comp)),
                );
                if best_comp.is_none_or(|(least, ..)| cost < least) {
                    best_comp = Some((cost, dist, bits, 0, comp));
                }
            }
        }
        if r0 == 0 && r1 == 1 {
            let global = CompoundModes {
                mode: CompoundMode::GlobalGlobal,
                ..base_comp
            };
            let dist =
                costs.average_satd(syntax, [(r0, first_list.global), (r1, second_list.global)])?;
            let cost = record(
                (best, ranked),
                coder.trace.as_mut(),
                dist,
                Bits::whole(4),
                4,
                0,
                LeafChoice::inter(InterPrediction::Compound(global)),
            );
            if best_comp.is_none_or(|(least, ..)| cost < least) {
                best_comp = Some((cost, dist, 4, 0, global));
            }
        }
        if searches && r0 < searched.len() && r1 < searched.len() {
            let first = searched[r0];
            let second = searched[r1];
            let near = MotionVector::default();
            let both = first.zip(second);
            for (mode, mvs, vectors) in [
                first.map(|(mv, rate)| (CompoundMode::NewNear, [mv, near], rate)),
                second.map(|(mv, rate)| (CompoundMode::NearNew, [near, mv], rate)),
                both.map(|((a, r), (b, s))| (CompoundMode::NewNew, [a, b], r + s)),
                both.map(|((a, r), (b, s))| (CompoundMode::JointNew, [a, b], r.min(s))),
            ]
            .into_iter()
            .flatten()
            {
                let comp = CompoundModes {
                    mode,
                    mvs,
                    ..base_comp
                };
                let pred = InterPrediction::Compound(comp);
                if let Some(mvs) = codable(syntax.inter_mvs(leaf, pred).map_err(Into::into))? {
                    let dist = costs.average_satd(syntax, [(r0, mvs[0]), (r1, mvs[1])])?;
                    let cost = record(
                        (best, ranked),
                        coder.trace.as_mut(),
                        dist,
                        Bits::whole(6),
                        6,
                        vectors,
                        LeafChoice::inter(pred),
                    );
                    if best_comp.is_none_or(|(least, ..)| cost < least) {
                        best_comp = Some((cost, dist, 6, vectors, comp));
                    }
                }
            }
        }
    }

    if coder.opfl_refine_type == crate::gop::REFINE_SWITCHABLE
        && let Some((_, dist, bits, vectors, comp)) = best_comp
        && best.is_some_and(|(_, d, ..)| dist <= d.saturating_mul(5) / 4)
    {
        let pred = InterPrediction::Compound(CompoundModes {
            optflow: true,
            ..comp
        });
        if let Some(satd) = luma_prediction_satd(syntax, leaf, pred)? {
            let choice = LeafChoice::inter(pred);
            record(
                (best, ranked),
                coder.trace.as_mut(),
                satd,
                Bits::whole(bits + 1),
                bits + 1,
                vectors,
                choice,
            );
        }
    }
    if inputs.preset.compound_types > 0
        && let Some((_, dist, bits, vectors, comp)) = best_comp
        && best.is_some_and(|(_, d, ..)| dist <= d.saturating_mul(3) / 2)
        && let Some(blend) = eval_compound_blend_rd(syntax, motion, leaf, comp, (lambda, dist))?
    {
        let pred = InterPrediction::Compound(CompoundModes { blend, ..comp });
        if let Some(satd) = luma_prediction_satd(syntax, leaf, pred)? {
            let priced = price_inter_bits(syntax, leaf, pred, bits + 2)?;
            let whole = (priced.0 >> 8).min(u64::from(u32::MAX)) as u32;
            let choice = LeafChoice::inter(pred);
            record(
                (best, ranked),
                coder.trace.as_mut(),
                satd,
                priced,
                whole,
                vectors,
                choice,
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analytic_jmvd_seed_projects_distances_scales_and_zero_dist() {
        let base_c = MotionVector { row: 4, col: -8 };
        let base_u = MotionVector { row: -12, col: 16 };
        let distances = [(-2i8, 2i8), (1, 3), (-4, -1)];
        let scales = [
            (false, 0u8),
            (false, 1),
            (false, 2),
            (false, 3),
            (false, 4),
            (true, 0),
            (true, 1),
            (true, 2),
        ];
        for &(d1, d2) in &distances {
            for &(use_amvd, scale) in &scales {
                for &step in &[1i32, 2, 4, 8] {
                    let [ar, ac] = jmvd_alpha_q8(d1, d2, scale, use_amvd);
                    let dc = MotionVector {
                        row: 2 * step,
                        col: -3 * step,
                    };
                    let mv_c = MotionVector {
                        row: base_c.row + dc.row,
                        col: base_c.col + dc.col,
                    };
                    let mv_u_exact = MotionVector {
                        row: base_u.row + ((ar * i64::from(dc.row)) >> 8) as i32,
                        col: base_u.col + ((ac * i64::from(dc.col)) >> 8) as i32,
                    };
                    let (exact_seed, exact_res) = analytic_jmvd_seed(
                        (d1, d2),
                        (scale, use_amvd, step),
                        (mv_c, base_c),
                        (mv_u_exact, base_u),
                    );
                    assert_eq!(exact_seed, mv_c, "exact ({d1},{d2}) s={scale} step={step}");
                    assert!(
                        exact_res <= 2 * (1i64 << 16),
                        "exact residual too large: {exact_res}"
                    );

                    let mv_u_off = MotionVector {
                        row: mv_u_exact.row + 12,
                        col: mv_u_exact.col - 16,
                    };
                    let (ls_seed, ls_res) = analytic_jmvd_seed(
                        (d1, d2),
                        (scale, use_amvd, step),
                        (mv_c, base_c),
                        (mv_u_off, base_u),
                    );
                    let dr = ls_seed.row - base_c.row;
                    let dc_out = ls_seed.col - base_c.col;
                    assert_eq!(dr.rem_euclid(step), 0);
                    assert_eq!(dc_out.rem_euclid(step), 0);
                    let best_brute = (-16..=16)
                        .flat_map(|kr| (-16..=16).map(move |kc| (kr * step, kc * step)))
                        .map(|(tr, tc)| {
                            let e = |d: i32, ds: i32, du: i32, alpha: i64| {
                                let e1 = i64::from(d - ds) << 8;
                                let e2 = alpha * i64::from(d) - (i64::from(du) << 8);
                                e1.saturating_mul(e1).saturating_add(e2.saturating_mul(e2))
                            };
                            e(tr, dc.row, mv_u_off.row - base_u.row, ar).saturating_add(e(
                                tc,
                                dc.col,
                                mv_u_off.col - base_u.col,
                                ac,
                            ))
                        })
                        .min()
                        .unwrap();
                    assert_eq!(
                        ls_res, best_brute,
                        "LS optimality ({d1},{d2}) amvd={use_amvd} s={scale} step={step}"
                    );
                }
            }
        }
        let mv_zero = MotionVector { row: 16, col: 16 };
        let (zero_seed, _) =
            analytic_jmvd_seed((0, 2), (0, false, 1), (mv_zero, base_c), (base_u, base_u));
        assert_eq!(zero_seed, mv_zero);
    }
}
