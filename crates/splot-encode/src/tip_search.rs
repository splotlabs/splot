// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! TIP `NEWMV` search (§ 5.20.7.6 `tip_pred_mode`): scores TIP vectors using
//! cached [`TipSatds`] decoder predictions (§ 7.13.3) plus exact mode/MVD rate.

use crate::encoder_syntax::{AMVD_STEPS, SingleMvs};
use crate::fast_md::tip_satd;
use crate::intra_frame::SourceResidualCoder;

use super::*;

#[cfg(test)]
thread_local! {
    /// Leaves on this thread whose TIP `NEWMV` search ended on a `NEARMV`
    /// vector and so added no `NEWMV` candidate.
    pub(crate) static TIP_NEWMV_ON_NEAR: core::cell::Cell<usize> =
        const { core::cell::Cell::new(0) };
}

type TipCandidate = (u64, u64, InterModes);
type LeafGeom<'a> = (&'a LeafBlock, (usize, usize, usize, usize), (usize, usize));

const fn tip_modes(ref_frame: usize, mode: InterMode, drl: usize, mv: MotionVector) -> InterModes {
    InterModes {
        ref_frame,
        mode,
        drl,
        mv,
        filter: InterpolationFilter::EightTapSharp,
        precision: None,
        amvd: false,
        interintra: None,
        bawp: None,
    }
}

/// Scores `pred` at `mv` via [`tip_satd`] plus exact [`price_inter_modes`] rate.
#[inline(never)]
fn score_tip(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    motion: &MotionSearch,
    (leaf, rect, dims): LeafGeom<'_>,
    pred: InterPrediction,
    mv: MotionVector,
) -> Result<Option<(u64, u64)>> {
    let mut sink = RateSink::adapting();
    if codable(
        syntax
            .price_inter_modes(leaf, pred, &mut sink)
            .map_err(Into::into),
    )?
    .is_none()
    {
        return Ok(None);
    }
    let Some(satd) = tip_satd(syntax, coder, (leaf, rect), (pred, mv))? else {
        return Ok(None);
    };
    Ok(Some((
        satd.saturating_add(motion.satd_bits_cost(dims, sink.bits)),
        satd,
    )))
}

/// Shared TIP `NEWMV` search across [`TrialCoder`] and `fast_md/staged`.
#[inline(never)]
pub(crate) fn tip_newmv_search(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    (tip, preset, drl_cap, fast_mode): (&SingleMvs, &PresetParams, usize, bool),
    (best_inter_satd, seed_mv): (Option<u64>, Option<MotionVector>),
) -> Result<Option<TipCandidate>> {
    let rect = leaf_rect(leaf)?;
    let dims = leaf.dimensions()?;
    let ref_frame = syntax.reference_count();
    let tip_refinemv = !syntax.tip_16x16_units((rect.2, rect.3));
    let step_min = syntax.mv_step();

    let mut near_best: Option<(u64, u64, MotionVector)> = None;
    for (drl, &mv) in tip.near.iter().take(drl_cap).enumerate() {
        let pred = InterPrediction::Single(tip_modes(ref_frame, InterMode::Near, drl, mv));
        if let Some((cost, satd)) = score_tip(syntax, coder, motion, (leaf, rect, dims), pred, mv)?
            && near_best.is_none_or(|(bc, ..)| cost < bc)
        {
            near_best = Some((cost, satd, mv));
        }
    }
    let Some((_, near_satd, near_mv)) = near_best else {
        return Ok(None);
    };
    let area = (rect.2 * rect.3) as u64;
    if near_satd <= (area >> 1)
        || best_inter_satd.is_some_and(|b| near_satd > b.saturating_mul(3) / 2 + area)
    {
        return Ok(None);
    }

    let mut seen = [MotionVector::default(); 64];
    let mut seen_len = 0usize;
    let mut best: Option<TipCandidate> = None;
    let mut eval_new = |seen: &mut [MotionVector; 64],
                        seen_len: &mut usize,
                        best: &mut Option<TipCandidate>,
                        mv: MotionVector|
     -> Result<bool> {
        let raw = InterPrediction::Single(tip_modes(ref_frame, InterMode::New, 0, mv));
        let Some(InterPrediction::Single(coded)) = codable(snap_prediction(syntax, leaf, raw))?
        else {
            return Ok(false);
        };
        if seen[..*seen_len].contains(&coded.mv) {
            return Ok(false);
        }
        if *seen_len < seen.len() {
            seen[*seen_len] = coded.mv;
            *seen_len += 1;
        }
        let Some((cost, satd)) = score_tip(
            syntax,
            coder,
            motion,
            (leaf, rect, dims),
            InterPrediction::Single(coded),
            coded.mv,
        )?
        else {
            return Ok(false);
        };
        if best.is_none_or(|(c, ..)| cost < c) {
            let improved = best.is_some();
            *best = Some((cost, satd, coded));
            return Ok(improved);
        }
        Ok(false)
    };

    eval_new(&mut seen, &mut seen_len, &mut best, near_mv)?;
    if let Some(seed) = seed_mv
        && seed != near_mv
    {
        eval_new(&mut seen, &mut seen_len, &mut best, seed)?;
    }

    let steps: &[i32] = if tip_refinemv && fast_mode {
        &[8, 4]
    } else if tip_refinemv {
        &[16, 8, 4, 2]
    } else {
        &[16, 8, 4, 2, 1]
    };
    for &step in steps.iter().filter(|&&s| s >= step_min) {
        for _ in 0..2 {
            let Some((_, _, cur)) = best else { break };
            let center = cur.mv;
            let (mut moved, mut best_dir) = (false, (0i32, 0i32));
            for (dr, dc) in crate::motion_search::NEIGHBOURS
                .into_iter()
                .filter(|&(dr, dc)| dr == 0 || dc == 0)
            {
                let mv = MotionVector {
                    row: center.row + dr * step,
                    col: center.col + dc * step,
                };
                if eval_new(&mut seen, &mut seen_len, &mut best, mv)? {
                    moved = true;
                    best_dir = (dr, dc);
                }
            }
            if !tip_refinemv && moved {
                let diags = if best_dir.0 != 0 {
                    [(best_dir.0, -1), (best_dir.0, 1)]
                } else {
                    [(-1, best_dir.1), (1, best_dir.1)]
                };
                for (dr, dc) in diags {
                    let diag = MotionVector {
                        row: center.row + dr * step,
                        col: center.col + dc * step,
                    };
                    eval_new(&mut seen, &mut seen_len, &mut best, diag)?;
                }
            }
            if !moved {
                break;
            }
        }
    }

    let Some((_, _, found)) = best else {
        return Ok(None);
    };
    let mut best_drl: Option<TipCandidate> = None;
    for drl in 0..tip.new_bases.len().min(drl_cap) {
        let tmpl = InterPrediction::Single(InterModes { drl, ..found });
        let Some(InterPrediction::Single(snapped)) = codable(snap_prediction(syntax, leaf, tmpl))?
        else {
            continue;
        };
        if let Some((cost, satd)) = score_tip(
            syntax,
            coder,
            motion,
            (leaf, rect, dims),
            InterPrediction::Single(snapped),
            snapped.mv,
        )? && best_drl.is_none_or(|(bc, ..)| cost < bc)
        {
            best_drl = Some((cost, satd, snapped));
        }
    }
    let Some(mut won) = best_drl.filter(|(_, _, coded)| !tip.near.contains(&coded.mv)) else {
        #[cfg(test)]
        TIP_NEWMV_ON_NEAR.set(TIP_NEWMV_ON_NEAR.get() + 1);
        return Ok(None);
    };

    if syntax.per_block_mv_precision() {
        let precisions = syntax.newmv_precisions(leaf)?;
        let mvd_l1 = codable(syntax.newmv_base(leaf, won.2).map_err(Into::into))?.map_or(0, |b| {
            (won.2.mv.row - b.row).abs() + (won.2.mv.col - b.col).abs()
        });
        let qindex = syntax.qindex();
        let mut best_prec = won;
        for prec in precisions {
            if !crate::mvd_interp_search::retain_precision(prec, mvd_l1, qindex) {
                continue;
            }
            let tmpl = InterModes {
                precision: Some(prec),
                amvd: false,
                ..won.2
            };
            let Some(base) = codable(syntax.newmv_base(leaf, tmpl).map_err(Into::into))? else {
                continue;
            };
            let step = syntax.newmv_step(&tmpl);
            let (pts, len) = bracket_mv(won.2.mv, base, Some(step));
            for &mv in &pts[..len] {
                let cand = InterModes { mv, ..tmpl };
                if !tip.near.contains(&mv)
                    && let Some((cost, satd)) = score_tip(
                        syntax,
                        coder,
                        motion,
                        (leaf, rect, dims),
                        InterPrediction::Single(cand),
                        mv,
                    )?
                    && cost < best_prec.0
                {
                    best_prec = (cost, satd, cand);
                }
                for (dr, dc) in crate::mvd_interp_search::SIGN_PARITY_STEPS {
                    let alt = MotionVector {
                        row: mv.row + dr * step,
                        col: mv.col + dc * step,
                    };
                    if tip.near.contains(&alt) {
                        continue;
                    }
                    let cand = InterModes { mv: alt, ..tmpl };
                    if let Some((cost, satd)) = score_tip(
                        syntax,
                        coder,
                        motion,
                        (leaf, rect, dims),
                        InterPrediction::Single(cand),
                        alt,
                    )? && cost < best_prec.0
                    {
                        best_prec = (cost, satd, cand);
                    }
                }
            }
        }
        won = best_prec;
    }

    if !preset.tip_amvd || !syntax.adaptive_mvd() {
        return Ok(Some(won));
    }
    tip_amvd_choice(syntax, coder, motion, (leaf, rect, dims), tip, won).map(Some)
}

/// Adaptive-MVD search over `bracket_mv` and dominant-axis [`AMVD_STEPS`].
#[cold]
#[inline(never)]
fn tip_amvd_choice(
    syntax: &mut IntraTileSyntax,
    coder: &mut SourceResidualCoder<'_>,
    motion: &MotionSearch,
    (leaf, rect, dims): LeafGeom<'_>,
    tip: &SingleMvs,
    initial: TipCandidate,
) -> Result<TipCandidate> {
    let mut best = initial;
    let template = InterModes {
        precision: None,
        amvd: true,
        ..initial.2
    };
    let Some(base) = codable(syntax.newmv_base(leaf, template).map_err(Into::into))? else {
        return Ok(initial);
    };
    let mut tried = [MotionVector::default(); 16];
    let mut tried_len = 0usize;
    let mut try_pt = |best: &mut TipCandidate, mv: MotionVector| -> Result<()> {
        if tip.near.contains(&mv) || tried[..tried_len].contains(&mv) {
            return Ok(());
        }
        if tried_len < tried.len() {
            tried[tried_len] = mv;
            tried_len += 1;
        }
        let candidate = InterModes { mv, ..template };
        if let Some((cost, satd)) = score_tip(
            syntax,
            coder,
            motion,
            (leaf, rect, dims),
            InterPrediction::Single(candidate),
            mv,
        )? && cost < best.0
        {
            *best = (cost, satd, candidate);
        }
        Ok(())
    };
    let (points, len) = bracket_mv(initial.2.mv, base, None);
    for &mv in &points[..len] {
        try_pt(&mut best, mv)?;
    }
    let (dr, dc) = (initial.2.mv.row - base.row, initial.2.mv.col - base.col);
    let nearest_amvd = |d: i32| {
        if d == 0 {
            0
        } else {
            let s = AMVD_STEPS
                .iter()
                .copied()
                .min_by_key(|&step| (step - d.abs()).abs())
                .unwrap_or(2);
            d.signum() * s
        }
    };
    let (major_d, minor_amvd, row_major) = if dr.abs() >= dc.abs() {
        (dr, nearest_amvd(dc), true)
    } else {
        (dc, nearest_amvd(dr), false)
    };
    let pos = AMVD_STEPS.partition_point(|&s| s < major_d.abs());
    let sign = if major_d == 0 { 1 } else { major_d.signum() };
    for idx in [pos.saturating_sub(2), pos + 1] {
        if let Some(&step) = AMVD_STEPS.get(idx) {
            let major = sign * step;
            let mv = if row_major {
                MotionVector {
                    row: base.row + major,
                    col: base.col + minor_amvd,
                }
            } else {
                MotionVector {
                    row: base.row + minor_amvd,
                    col: base.col + major,
                }
            };
            try_pt(&mut best, mv)?;
        }
    }
    Ok(best)
}

impl TrialCoder<'_, '_> {
    /// Delegates TIP `NEWMV` search to shared [`tip_newmv_search`].
    pub(super) fn tip_newmv(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        tip: &SingleMvs,
    ) -> Result<Option<InterModes>> {
        let drl_cap = self.syntax.drl_count();
        Ok(tip_newmv_search(
            self.syntax,
            self.coder,
            motion,
            leaf,
            (tip, self.preset, drl_cap, false),
            (None, None),
        )?
        .map(|(_, _, modes)| modes))
    }
}
