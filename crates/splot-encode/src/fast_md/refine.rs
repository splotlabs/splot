// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared compound optical-flow (`OPFL`), vector-refinement (`DMVR`), and
//! rate-aware compound-type arbitration helpers for `compound_search` and
//! `fast_md` (`1..=3`).

use splot_recon::{BitDepth, InterpolationFilter};

use crate::encoder_syntax::{
    CompoundBound, CompoundMode, CompoundModes, CompoundQuery, CompoundTypes, InterPrediction,
    IntraTileSyntax, LeafBlock, MotionVector,
};
use crate::frame::ByDepth;
use crate::gop::REFINE_ALL;
use crate::mode_decision::{codable, luma_prediction_satd};
use crate::motion_search::MotionSearch;
use crate::rd::coeff_rate::RateSink;
use crate::rd::{Bits, Lambda};
use crate::tile_writer::Result;

/// Whether flipping `optflow: true` under `REFINE_SWITCHABLE` keeps the exact
/// reference vectors (§ 5.20.7.6 disables `second_drl` when `use_optflow` is
/// set on `NEAR_NEARMV` or `NEAR_NEWMV`, which preserves vectors only when
/// `drl[0] == drl[1]`).
#[inline]
pub(crate) fn second_drl_safe(trial: CompoundModes) -> bool {
    trial.drl[0] == trial.drl[1]
        || !matches!(trial.mode, CompoundMode::NearNear | CompoundMode::NearNew)
}

/// Structural pre-screen before evaluating optical-flow or DMVR refinements.
pub(crate) fn refinement_geometry_ok(
    leaf: &LeafBlock,
    trial: CompoundModes,
    mvs: [MotionVector; 2],
    need_rmv: bool,
) -> Result<bool> {
    let (w, h) = leaf.dimensions()?;
    Ok(w >= 8
        && h >= 8
        && (!need_rmv || w.max(h) >= 16)
        && trial.mode != CompoundMode::GlobalGlobal
        && !(trial.refs.0 == trial.refs.1 && mvs[0] == mvs[1]))
}

/// Whether `satd` is at or below the bit-depth-scaled near-zero floor
/// (`4` in 8-bit units), where optical flow / DMVR cannot pay syntax bits.
pub(crate) fn low_residual_compound(
    syntax: &IntraTileSyntax,
    satd: u64,
    _area: u64,
) -> Result<bool> {
    let bd = match syntax.reference_luma()? {
        ByDepth::Eight(l) => l.kernel().1,
        ByDepth::Ten(l) => l.kernel().1,
    };
    let shift = match bd {
        BitDepth::Eight => 0,
        BitDepth::Ten => 2,
    };
    Ok((satd >> shift) <= 4)
}

/// Whether `comp` is unconditionally OPFL-refined under `REFINE_ALL`.
pub(crate) fn refine_all_active(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    comp: CompoundModes,
    mvs: [MotionVector; 2],
    refine_type: u8,
) -> Result<bool> {
    Ok(refine_type == REFINE_ALL
        && refinement_geometry_ok(leaf, comp, mvs, false)?
        && codable(
            syntax
                .compound_refinement_detail(leaf, comp)
                .map_err(Into::into),
        )?
        .is_some_and(|(_, _, opfl, _)| opfl))
}

/// Prices inter mode syntax and (unconditionally on compound predictions) the
/// interpolation filter / compound tail symbols into exact Q8 `Bits`.
#[inline(never)]
pub(crate) fn price_inter_bits(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    pred: InterPrediction,
    fallback_bits: u32,
) -> Result<Bits> {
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

/// Evaluates eligible `use_optflow`, `(use_optflow, use_refinemv)`, and
/// `use_refinemv` refinements of `best_comp`, gating OPFL via geometry,
/// near-zero residual floor, and Bilinear delta pre-screening.
#[inline(never)]
pub(crate) fn eval_compound_refinements(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    best_comp: CompoundModes,
    (mvs, satd, _opfl_refine_type): ([MotionVector; 2], u64, u8),
    (enable_opfl, enable_rmv): (bool, bool),
    mut emit: impl FnMut(&mut IntraTileSyntax, CompoundModes, u64) -> Result<()>,
) -> Result<()> {
    let (w, h) = leaf.dimensions()?;
    let area = (w * h) as u64;
    if !refinement_geometry_ok(leaf, best_comp, mvs, false)?
        || low_residual_compound(syntax, satd, area)?
    {
        return Ok(());
    }
    let Some((reads_opfl, reads_rmv, _, _)) = codable(
        syntax
            .compound_refinement_detail(leaf, best_comp)
            .map_err(Into::into),
    )?
    else {
        return Ok(());
    };
    let opfl_cand = CompoundModes {
        optflow: true,
        filter: InterpolationFilter::EightTapSharp,
        ..best_comp
    };
    let opfl_mvs = if enable_opfl && reads_opfl {
        if second_drl_safe(best_comp) {
            Some(mvs)
        } else {
            codable(
                syntax
                    .inter_mvs(leaf, InterPrediction::Compound(opfl_cand))
                    .map_err(Into::into),
            )?
        }
    } else {
        None
    };
    if let Some(opfl_mvs) = opfl_mvs
        && syntax.opfl_bilinear_active(leaf, best_comp.refs, opfl_mvs, false)?
        && let Some(opfl_satd) =
            luma_prediction_satd(syntax, leaf, InterPrediction::Compound(opfl_cand))?
    {
        emit(syntax, opfl_cand, opfl_satd)?;
        if w.max(h) >= 16
            && enable_rmv
            && codable(
                syntax
                    .compound_refinements(leaf, opfl_cand)
                    .map_err(Into::into),
            )?
            .is_some_and(|(_, rmv, _)| rmv)
        {
            let both_cand = CompoundModes {
                refinemv: true,
                ..opfl_cand
            };
            if let Some(both_satd) =
                luma_prediction_satd(syntax, leaf, InterPrediction::Compound(both_cand))?
            {
                emit(syntax, both_cand, both_satd)?;
            }
        }
    }
    if w.max(h) >= 16 && enable_rmv && reads_rmv {
        let rmv_cand = CompoundModes {
            refinemv: true,
            filter: InterpolationFilter::EightTapSharp,
            ..best_comp
        };
        if let Some(rmv_satd) =
            luma_prediction_satd(syntax, leaf, InterPrediction::Compound(rmv_cand))?
        {
            emit(syntax, rmv_cand, rmv_satd)?;
        }
    }
    Ok(())
}

/// Evaluates `CWP` / `Wedge` / `DiffWtd` compound types against the true
/// `COMPOUND_AVERAGE` or refined (`REFINE_ALL` / inferred `use_refinemv`) bound
/// with rate-aware tail-bit arbitration and `EightTapSharp` when
/// `DecidedAgainstRefinemv` applies.
#[inline(never)]
pub(crate) fn eval_compound_blend(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    best_comp: CompoundModes,
    (satd, opfl_refine_type): (u64, u8),
    lambda: Lambda,
) -> Result<Option<CompoundModes>> {
    let (w, h) = leaf.dimensions()?;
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
    let (reads_rmv, use_opfl, use_rmv) = match codable(
        syntax
            .compound_refinement_detail(leaf, best_comp)
            .map_err(Into::into),
    )? {
        Some((_, rmv, opfl, inf_rmv)) => (rmv, opfl, inf_rmv),
        None => (false, false, false),
    };
    let inferred_rmv = use_rmv && !reads_rmv;
    let query_filter = if inferred_rmv {
        InterpolationFilter::EightTapSharp
    } else {
        best_comp.filter
    };
    let typed_base = CompoundModes {
        filter: query_filter,
        optflow: false,
        refinemv: false,
        ..best_comp
    };
    let refined_bound = (opfl_refine_type == REFINE_ALL && use_opfl) || inferred_rmv;
    let bound = if refined_bound
        && let Some(blocks) = codable(
            syntax
                .luma_prediction(leaf, InterPrediction::Compound(typed_base))
                .map_err(Into::into),
        )? {
        CompoundBound::Refined(syntax.samples.blocks_sse(&blocks)?)
    } else {
        CompoundBound::Average
    };
    let rect = (leaf.col4() * 4, leaf.row4() * 4, w, h);
    let allow_imp_msk =
        best_comp.mode != CompoundMode::GlobalGlobal && syntax.implicit_mask_enabled();
    let scaled = [
        motion.scaled(best_comp.refs.0),
        motion.scaled(best_comp.refs.1),
    ];
    let costs = syntax.compound_costs(&CompoundQuery {
        rect,
        lists: [(best_comp.refs.0, mvs[0]), (best_comp.refs.1, mvs[1])],
        filter: query_filter,
        types: CompoundTypes {
            wedge: types.wedge && satd > 2 * (w * h) as u64,
            ..types
        },
        bound,
        rate: Some((lambda, blend_bits)),
        allow_imp_msk,
        scaled,
    })?;
    Ok(costs
        .types
        .into_iter()
        .flatten()
        .min_by_key(|&(cost, _)| cost)
        .map(|(_, blend)| CompoundModes {
            blend,
            ..typed_base
        }))
}
