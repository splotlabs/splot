// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Warp search of single-reference inter leaves and the frame-level warp
//! gate.
//!
//! Every candidate model is the decoder's own (§ 7.12 warp stack, § 7.13.3
//! derivations) through the facade; no model is fitted here. The search
//! scores the `WARPMV` candidates, the local, extended and zero-delta models
//! at the leaf's translational vector. When one of them is clearly cheaper than
//! the translation, it moves each `DELTAWARP` parameter by one step, and the
//! vector of the best `WARP_NEWMV` model by up to two steps, where that lowers
//! the luma SATD plus exact rate. The best models that beat the translational
//! cost enter the leaf's RD trials.
//!
//! The gate of `warp = 3` keeps, per temporal layer, a decaying count of warp
//! leaves and inter leaves of the frames that coded warp, and turns warp off
//! for a layer whose frames rarely pick it; such a layer probes again every
//! [`WARP_PROBE_FRAMES`] frames.

use crate::encoder_syntax::{
    EncoderSyntaxError, IntraTileSyntax, LeafBlock, MotionVector, WARP_CANDIDATES,
    WARP_DELTA_HIGH_MAX, WARP_DELTA_LOW_MAX, WarpModel, WarpModes,
};
use crate::global_motion_search::solve_linear;
use crate::kernels::encode_simd;
use crate::motion_search::MotionSearch;
use crate::rd::{Bits, coeff_rate::RateSink};
use crate::tile_writer::{InterPrediction, Result, snap_mv};
use fearless_simd::{
    Select as _, Simd, SimdBase as _, SimdCombine as _, SimdInt as _, SimdIntWiden as _,
    SimdWiden as _, i32x8, i64x4, u16x8,
};
use splot_core::simd::SimdBackend;
use splot_recon::WarpShear;

/// The warp leaves per thousand inter leaves below which a layer stops coding
/// warp.
const WARP_MIN_PERMILLE: usize = 10;
/// The inter leaves a layer needs before the gate trusts its ratio.
const WARP_MIN_INTER: usize = 64;
/// A gated-off layer codes warp again after this many frames.
pub(crate) const WARP_PROBE_FRAMES: u8 = 4;
/// [`MotionSearch::warp_bits`] of `warp = 2` in a frame that neither turns nor
/// zooms: a block that a translation predicts well gains less than the search
/// costs.
pub(crate) const STEADY_BITS: u64 = 2;
/// The most that the cheapest unrefined model may cost, in percent of the
/// translation, for a refinement: one that starts above it seldom wins.
const REFINE_MAX_PERCENT: u64 = 96;
/// Temporal layers the gate tracks; deeper layers share the last entry.
pub(crate) const WARP_LAYERS: usize = 4;

/// The warp predictions of `leaf` from list reference `ref_frame` whose luma
/// SATD plus rate beats `beat`, the least cost of the leaf's other predictions,
/// each with its cost and SATD, cheapest first. They start at `found`, the leaf's
/// translational vector, and are at most one, or two from level 3; level 4 adds
/// multi-step and high-precision `DELTAWARP` (§ 5.20.7.7).
pub(crate) fn search(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    (ref_frame, found, beat): (usize, MotionVector, u64),
    level: u8,
) -> Result<Vec<(u64, u64, InterPrediction)>> {
    let (width, height) = leaf.dimensions()?;
    let area = (width * height) as u64;
    let Some(options) = syntax.warp_options(leaf, ref_frame)? else {
        return Ok(Vec::new());
    };
    if options.local || options.extend {
        if beat <= area / 2 {
            return Ok(Vec::new());
        }
    } else if beat < motion.bits_cost(Bits((area * motion.warp_bits) << Bits::FRAC_BITS)) {
        return Ok(Vec::new());
    }
    let keep = if level >= 3 { 2 } else { 1 };
    let drl_limit = if level >= 2 {
        syntax.drl_count().min(2)
    } else {
        1
    };
    let mut scorer = Scorer {
        syntax,
        motion,
        leaf,
        dims: (width, height),
        found,
        scored: Vec::new(),
        cand_bases: [None; WARP_CANDIDATES],
        drl_bases: [None; 8],
        predictions: Vec::new(),
    };
    let base = WarpModes {
        ref_frame,
        model: WarpModel::Candidate,
        warp_idx: 0,
        drl: 0,
        mv: None,
        precision: None,
        interintra: None,
    };
    for warp_idx in 0..WARP_CANDIDATES {
        scorer.score(WarpModes { warp_idx, ..base }, beat)?;
    }
    for warp_idx in 0..2 {
        scorer.score(
            WarpModes {
                warp_idx,
                mv: Some(found),
                ..base
            },
            beat,
        )?;
    }
    if options.newmv {
        let zero = WarpModel::Delta {
            high_precision: false,
            values: [0; 4],
        };
        if options.extend {
            for drl in 0..drl_limit {
                scorer.score(
                    WarpModes {
                        model: WarpModel::Extend,
                        drl,
                        mv: Some(found),
                        ..base
                    },
                    beat,
                )?;
            }
        }
        let seeds = [
            Some((zero, 0)),
            options.six_param.then_some((zero, 1)),
            options.local.then_some((WarpModel::Local, 0)),
        ];
        for (model, warp_idx) in seeds.into_iter().flatten() {
            for drl in 0..drl_limit {
                scorer.score(
                    WarpModes {
                        model,
                        warp_idx,
                        drl,
                        mv: Some(found),
                        ..base
                    },
                    beat,
                )?;
            }
        }
        let bar = beat.saturating_mul(REFINE_MAX_PERCENT) / 100;
        let near_bar = beat.saturating_add(beat / 12);
        if level >= 2
            && (scorer.scored.iter().any(|&(c, ..)| c <= bar)
                || (level >= 3 && scorer.scored.iter().any(|&(c, ..)| c <= near_bar)))
        {
            scorer.analytical_delta_seeds(ref_frame, options.six_param, level >= 3, beat)?;
        }
        if scorer.scored.iter().any(|&(cost, ..)| cost <= bar) {
            let mv_before = scorer.best_newmv().and_then(|(_, m)| m.mv);
            scorer.refine_delta_all(options.six_param, false, level >= 4)?;
            let vec_moved = scorer.refine_vector()?;
            let mv_after = scorer.best_newmv().and_then(|(_, m)| m.mv);
            if level >= 2 && vec_moved && mv_after != mv_before {
                scorer.refine_delta_all(options.six_param, false, false)?;
                if level >= 3 {
                    scorer.refine_vector()?;
                }
            }
            if level >= 3 {
                let hp_improved = scorer.refine_delta_high_prec(options.six_param, level >= 4)?;
                if level >= 4 && hp_improved {
                    scorer.refine_vector()?;
                }
            }
        }
        scorer.refine_precision(level >= 3)?;
    }
    let mut scored = scorer.scored;
    crate::sort_small_by_key(&mut scored, |&(cost, ..)| cost);
    let mut out: Vec<(u64, u64, InterPrediction)> = Vec::new();
    for (cost, satd, modes) in scored.into_iter().filter(|&(cost, ..)| cost < beat) {
        let prediction = InterPrediction::Warp(modes);
        if out.len() < keep && out.iter().all(|&(.., seen)| seen != prediction) {
            out.push((cost, satd, prediction));
        }
    }
    Ok(out)
}

/// The vector and the model of a warp candidate, `None` for a translation.
type ResolvedWarp = (MotionVector, Option<[i32; 6]>);

/// The warp candidates of one leaf with their costs and SATDs.
struct Scorer<'a, 'b> {
    syntax: &'a mut IntraTileSyntax,
    motion: &'b MotionSearch,
    leaf: &'b LeafBlock,
    dims: (usize, usize),
    found: MotionVector,
    scored: Vec<(u64, u64, WarpModes)>,
    /// The difference base of each `WARPMV` candidate.
    cand_bases: [Option<MotionVector>; WARP_CANDIDATES],
    /// The difference base of each `WARP_NEWMV` `DRL` index.
    drl_bases: [Option<MotionVector>; 8],
    /// The luma SATD of each predicted [`ResolvedWarp`].
    predictions: Vec<(ResolvedWarp, u64)>,
}

impl Scorer<'_, '_> {
    fn base_for(
        &mut self,
        modes: WarpModes,
    ) -> core::result::Result<MotionVector, EncoderSyntaxError> {
        let candidate = modes.model == WarpModel::Candidate;
        let slot = if candidate {
            self.cand_bases.get_mut(modes.warp_idx)
        } else {
            self.drl_bases.get_mut(modes.drl)
        };
        if modes.precision.is_none()
            && let Some(Some(cached)) = slot.as_deref()
        {
            return Ok(*cached);
        }
        let base = self.syntax.warp_base(self.leaf, modes)?;
        if modes.precision.is_none()
            && let Some(cell) = slot
        {
            *cell = Some(base);
        }
        Ok(base)
    }

    fn best_newmv(&self) -> Option<(u64, WarpModes)> {
        self.scored
            .iter()
            .filter(|&&(cost, _, modes)| cost < u64::MAX && modes.model != WarpModel::Candidate)
            .min_by_key(|&&(cost, ..)| cost)
            .map(|&(cost, _, modes)| (cost, modes))
    }

    /// Scores `modes`, its vector snapped to its lattice, by luma SATD plus
    /// the rate of its mode, difference and warp syntax, or `u64::MAX` when the
    /// SATD alone reaches `bar`; `None` where the leaf cannot code it.
    fn score(&mut self, mut modes: WarpModes, bar: u64) -> Result<Option<u64>> {
        match self.try_score(&mut modes, bar) {
            Ok((cost, satd)) => {
                self.scored.push((cost, satd, modes));
                Ok(Some(cost))
            }
            Err(EncoderSyntaxError::Unsupported(_)) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn try_score(
        &mut self,
        modes: &mut WarpModes,
        bar: u64,
    ) -> core::result::Result<(u64, u64), EncoderSyntaxError> {
        let base = match modes.mv {
            Some(target) => {
                let base = self.base_for(*modes)?;
                modes.mv = Some(snap_mv(target, base, self.syntax.warp_step(modes)));
                base
            }
            None => MotionVector::default(),
        };
        let (motion, warp) = self.syntax.warp_trial(self.leaf, (*modes, base))?;
        let model = warp.model();
        if model.1.is_some_and(|p| WarpShear::new(p).is_none()) {
            return Ok((u64::MAX, u64::MAX));
        }
        let seen = self.predictions.iter().find(|(seen, _)| *seen == model);
        let satd = if let Some(&(_, satd)) = seen {
            satd
        } else {
            let satd = self.syntax.warp_satd(self.leaf, &warp)?;
            self.predictions.push((model, satd));
            satd
        };
        if satd >= bar {
            return Ok((u64::MAX, satd));
        }
        let mut sink = RateSink::adapting();
        self.syntax.price_warp(self.leaf, motion, &mut sink)?;
        let rate = self.motion.satd_bits_cost(self.dims, sink.bits);
        Ok((satd + rate, satd))
    }

    /// Moves the vector of the cheapest `WARP_NEWMV` candidate by one
    /// difference step to the neighbour that lowers its cost, twice.
    fn refine_vector(&mut self) -> Result<bool> {
        let Some((mut best, mut modes)) = self.best_newmv() else {
            return Ok(false);
        };
        let mut moved_any = false;
        let step = self.syntax.warp_step(&modes);
        for _ in 0..2 {
            let Some(center) = modes.mv else {
                return Ok(moved_any);
            };
            let mut improved = None;
            for (dr, dc) in [
                (-1, 0),
                (1, 0),
                (0, -1),
                (0, 1),
                (-1, -1),
                (-1, 1),
                (1, -1),
                (1, 1),
            ] {
                let candidate = WarpModes {
                    mv: Some(MotionVector {
                        row: center.row + dr * step,
                        col: center.col + dc * step,
                    }),
                    ..modes
                };
                if self.scored.iter().any(|&(.., seen)| seen == candidate) {
                    continue;
                }
                if let Some(cost) = self.score(candidate, best)?
                    && cost < best
                {
                    (best, improved) = (cost, Some(candidate));
                }
            }
            match improved {
                Some(candidate) => {
                    modes = candidate;
                    moved_any = true;
                }
                None => return Ok(moved_any),
            }
        }
        Ok(moved_any)
    }

    /// Analytical 2-DOF (`RefWarpIdx == 0` / `!six_param`) and 4-DOF
    /// (`RefWarpIdx == 1 && six_param`) Gauss-Newton `DELTAWARP` seeds
    /// linearized around each `base_stack` zero-delta prediction.
    fn analytical_delta_seeds(
        &mut self,
        ref_frame: usize,
        six_param: bool,
        allow_hp: bool,
        beat: u64,
    ) -> Result<()> {
        let (mut src, mut err, mut tmp) = (Vec::new(), Vec::new(), Vec::new());
        let indices = [Some(0usize), six_param.then_some(1)];
        for warp_idx in indices.into_iter().flatten() {
            let best_for_idx = self
                .scored
                .iter()
                .filter(|&&(cost, _, m)| {
                    cost < u64::MAX
                        && m.warp_idx == warp_idx
                        && matches!(m.model, WarpModel::Delta { .. })
                })
                .min_by_key(|&&(cost, ..)| cost);
            let drl = best_for_idx.map_or(0, |&(.., m)| m.drl);
            let mut probe = WarpModes {
                ref_frame,
                model: WarpModel::Delta {
                    high_precision: false,
                    values: [0; 4],
                },
                warp_idx,
                drl,
                mv: Some(self.found),
                precision: None,
                interintra: None,
            };
            let Ok(base) = self.base_for(probe) else {
                continue;
            };
            probe.mv = Some(snap_mv(self.found, base, self.syntax.warp_step(&probe)));
            let ok = self
                .syntax
                .warp_luma_error(self.leaf, probe, base, &mut src, &mut err, &mut tmp);
            let Some((satd, bd_bits)) = (match ok {
                Ok(v) => v,
                Err(EncoderSyntaxError::Samples(_) | EncoderSyntaxError::Unsupported(_)) => None,
                Err(e) => return Err(e.into()),
            }) else {
                continue;
            };
            if satd == 0 || src.len() != self.dims.0 * self.dims.1 {
                continue;
            }
            let count = if six_param && warp_idx == 1 { 4 } else { 2 };
            let bd_shift = 2 * u32::from(bd_bits.saturating_sub(8));
            let Some(p) = fit_delta_gn(
                Some(self.syntax.samples.backend()),
                self.dims,
                &src,
                &err,
                count,
                f64::from(1u32 << bd_shift),
            ) else {
                continue;
            };
            let project = |scale: f64, limit: i32| {
                let mut vals = [0i32; 4];
                for k in 0..count {
                    vals[k] = (p[k] * scale).round().clamp(-limit as f64, limit as f64) as i32;
                }
                vals
            };
            let low = project(32.0, WARP_DELTA_LOW_MAX);
            if low != [0; 4] {
                let cand = WarpModes {
                    model: WarpModel::Delta {
                        high_precision: false,
                        values: low,
                    },
                    ..probe
                };
                if !self.scored.iter().any(|&(.., seen)| seen == cand) {
                    self.score(cand, beat)?;
                }
            }
            if allow_hp {
                let hp = project(64.0, WARP_DELTA_HIGH_MAX);
                if hp != [0; 4]
                    && hp
                        .iter()
                        .any(|&v| v & 1 != 0 || v.abs() > WARP_DELTA_LOW_MAX * 2)
                {
                    let cand = WarpModes {
                        model: WarpModel::Delta {
                            high_precision: true,
                            values: hp,
                        },
                        ..probe
                    };
                    if !self.scored.iter().any(|&(.., seen)| seen == cand) {
                        self.score(cand, beat)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Refines the top candidate of each valid `RefWarpIdx` (`0` = 2-DOF,
    /// `1 && six_param` = 4-DOF) across `steps` without dropping `idx = 1`
    /// prior to refinement.
    fn refine_delta_all(
        &mut self,
        six_param: bool,
        high_precision: bool,
        multi_step: bool,
    ) -> Result<()> {
        let indices = [Some(0usize), six_param.then_some(1)];
        let steps: &[i32] = if multi_step { &[2, 1] } else { &[1] };
        for warp_idx in indices.into_iter().flatten() {
            let Some(&(mut best, _, mut modes)) = self
                .scored
                .iter()
                .filter(|&&(cost, _, m)| {
                    cost < u64::MAX
                        && m.warp_idx == warp_idx
                        && matches!(m.model, WarpModel::Delta { high_precision: hp, .. } if hp == high_precision)
                })
                .min_by_key(|&&(cost, ..)| cost)
            else {
                continue;
            };
            let count = if six_param && warp_idx == 1 { 4 } else { 2 };
            for &step in steps {
                if multi_step {
                    while self.refine_delta_axes(
                        &mut best,
                        &mut modes,
                        count,
                        high_precision,
                        step,
                    )? {}
                } else {
                    self.refine_delta_axes(&mut best, &mut modes, count, high_precision, step)?;
                }
            }
        }
        Ok(())
    }

    /// Refines `high_precision = true` (`§ 5.20.7.7`): 1 bounded pass on the
    /// single best `Delta` model when `!full`, or 2 passes on both `idx = 0`
    /// and `1` when `full`.
    fn refine_delta_high_prec(&mut self, six_param: bool, full: bool) -> Result<bool> {
        let indices: [Option<usize>; 2] = if full {
            [Some(0), six_param.then_some(1)]
        } else {
            let top = self
                .scored
                .iter()
                .filter(|&&(cost, _, m)| {
                    cost < u64::MAX && matches!(m.model, WarpModel::Delta { .. })
                })
                .min_by_key(|&&(cost, ..)| cost)
                .map(|&(.., m)| m.warp_idx);
            [top, None]
        };
        let mut improved_any = false;
        let passes = if full { 2 } else { 1 };
        for warp_idx in indices.into_iter().flatten() {
            let Some(&(mut best, _, modes)) = self
                .scored
                .iter()
                .filter(|&&(cost, _, m)| {
                    cost < u64::MAX
                        && m.warp_idx == warp_idx
                        && matches!(m.model, WarpModel::Delta { .. })
                })
                .min_by_key(|&&(cost, ..)| cost)
            else {
                continue;
            };
            let WarpModel::Delta {
                high_precision,
                values,
            } = modes.model
            else {
                continue;
            };
            let count = if six_param && warp_idx == 1 { 4 } else { 2 };
            let mut hp_modes = WarpModes {
                model: WarpModel::Delta {
                    high_precision: true,
                    values: if high_precision {
                        values
                    } else {
                        values.map(|v| (v * 2).clamp(-WARP_DELTA_HIGH_MAX, WARP_DELTA_HIGH_MAX))
                    },
                },
                ..modes
            };
            for _ in 0..passes {
                let moved = self.refine_delta_axes(&mut best, &mut hp_modes, count, true, 1)?;
                improved_any |= moved;
                if !moved {
                    break;
                }
            }
        }
        Ok(improved_any)
    }

    /// Tests `±step` on each coded axis `0..count` at `high_precision`,
    /// returning whether any axis lowered `*best`.
    fn refine_delta_axes(
        &mut self,
        best: &mut u64,
        modes: &mut WarpModes,
        count: usize,
        high_precision: bool,
        step: i32,
    ) -> Result<bool> {
        let limit = if high_precision {
            WARP_DELTA_HIGH_MAX
        } else {
            WARP_DELTA_LOW_MAX
        };
        let mut moved_any = false;
        for axis in 0..count {
            let WarpModel::Delta { values, .. } = modes.model else {
                return Ok(moved_any);
            };
            let mut improved = None;
            for dir in [-1, 1] {
                let mut moved = values;
                moved[axis] += dir * step;
                if moved[axis].abs() > limit {
                    continue;
                }
                let candidate = WarpModes {
                    model: WarpModel::Delta {
                        high_precision,
                        values: moved,
                    },
                    ..*modes
                };
                if self.scored.iter().any(|&(.., seen)| seen == candidate) {
                    continue;
                }
                if let Some(cost) = self.score(candidate, *best)?
                    && cost < *best
                {
                    (*best, improved) = (cost, Some(candidate));
                }
            }
            if let Some(candidate) = improved {
                *modes = candidate;
                moved_any = true;
            }
        }
        Ok(moved_any)
    }

    /// Evaluates coarser `FLEX_MVRES` block precisions for the winning
    /// `WARP_NEWMV` model when `enable_flex_mvres` is active.
    fn refine_precision(&mut self, check_aligned: bool) -> Result<()> {
        if !self.syntax.per_block_mv_precision() {
            return Ok(());
        }
        let Some((mut best, best_modes)) = self.best_newmv().filter(|(_, m)| m.mv.is_some()) else {
            return Ok(());
        };
        let precisions = self
            .syntax
            .warp_newmv_precisions(self.leaf, best_modes.ref_frame)?;
        if precisions.is_empty() {
            return Ok(());
        }
        let mv_target = best_modes.mv.unwrap_or(self.found);
        let base = self.base_for(best_modes).ok();
        let mvd_l1 = base.map_or(0, |b| {
            (mv_target.row - b.row).abs() + (mv_target.col - b.col).abs()
        });
        let qindex = self.syntax.qindex();
        for prec in precisions {
            let cand = WarpModes {
                precision: Some(prec),
                mv: Some(mv_target),
                ..best_modes
            };
            let aligned = check_aligned
                && base.is_some_and(|b| {
                    snap_mv(mv_target, b, self.syntax.warp_step(&cand)) == mv_target
                });
            if !aligned && !crate::mvd_interp_search::retain_precision(prec, mvd_l1, qindex) {
                continue;
            }
            if self.scored.iter().any(|&(.., seen)| seen == cand) {
                continue;
            }
            if let Some(cost) = self.score(cand, best)?
                && cost < best
            {
                best = cost;
            }
        }
        Ok(())
    }
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn add_wide_mul<S: Simd>(acc: &mut i64x4<S>, a: i32x8<S>, b: i32x8<S>) {
    let (lo, hi) = a.widening_mul(b);
    *acc += lo + hi;
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn load_u16_as_i32x8<S: Simd>(simd: S, slice: &[u16]) -> i32x8<S> {
    let (lo, hi) = u16x8::from_slice(simd, slice).widen();
    lo.combine(hi).cast_signed()
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn load_pred8<S: Simd>(simd: S, src: &[u16], err: &[i32], base: usize) -> i32x8<S> {
    load_u16_as_i32x8(simd, &src[base..base + 8]) - i32x8::from_slice(simd, &err[base..base + 8])
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn load_step1<S: Simd>(
    simd: S,
    src: &[u16],
    err: &[i32],
    (row_up, row, row_dn): (usize, usize, usize),
    x: usize,
) -> (i32x8<S>, i32x8<S>, i32x8<S>) {
    let ix2 = load_pred8(simd, src, err, row + x + 1) - load_pred8(simd, src, err, row + x - 1);
    let iy2 = load_pred8(simd, src, err, row_dn + x) - load_pred8(simd, src, err, row_up + x);
    let r = i32x8::from_slice(simd, &err[row + x..row + x + 8]);
    (ix2, iy2, r)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn load_step2<S: Simd>(
    simd: S,
    src: &[u16],
    err: &[i32],
    (row_up, row, row_dn): (usize, usize, usize),
    x: usize,
) -> (i32x8<S>, i32x8<S>, i32x8<S>) {
    let e0 = i32x8::from_slice(simd, &err[row + x - 1..row + x + 7]);
    let e1 = i32x8::from_slice(simd, &err[row + x + 7..row + x + 15]);
    let p0 = load_u16_as_i32x8(simd, &src[row + x - 1..row + x + 7]) - e0;
    let p1 = load_u16_as_i32x8(simd, &src[row + x + 7..row + x + 15]) - e1;
    let (even_l, _) = p0.deinterleave(p1);
    let p_end = i32::from(src[row + x + 15]) - err[row + x + 15];
    let even_r = simd.slide_i32x8::<1>(even_l, i32x8::splat(simd, p_end));
    let ix2 = even_r - even_l;
    let (_, odd_up) = load_pred8(simd, src, err, row_up + x - 1).deinterleave(load_pred8(
        simd,
        src,
        err,
        row_up + x + 7,
    ));
    let (_, odd_dn) = load_pred8(simd, src, err, row_dn + x - 1).deinterleave(load_pred8(
        simd,
        src,
        err,
        row_dn + x + 7,
    ));
    let iy2 = odd_dn - odd_up;
    let (_, r) = e0.deinterleave(e1);
    (ix2, iy2, r)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn visit_grad_rows<S: Simd>(
    simd: S,
    (w, h): (usize, usize),
    src: &[u16],
    err: &[i32],
    step: usize,
    mut push: impl FnMut(i32x8<S>, i32x8<S>, i32x8<S>, i32x8<S>, i32x8<S>),
) {
    let (cx, cy) = ((w / 2) as i32 - 1, (h / 2) as i32 - 1);
    let zero = i32x8::splat(simd, 0);
    let idx8 = i32x8::load_array(simd, [0, 1, 2, 3, 4, 5, 6, 7]);
    let col_offs = if step == 1 {
        idx8
    } else {
        i32x8::load_array(simd, [0, 2, 4, 6, 8, 10, 12, 14])
    };
    let wide_enough = if step == 1 { w >= 10 } else { w >= 17 };
    for y in (1..h - 1).step_by(step) {
        let dy = i32x8::splat(simd, y as i32 - cy);
        let rows = ((y - 1) * w, y * w, (y + 1) * w);
        if !wide_enough {
            let (mut ix2_a, mut iy2_a, mut r_a) = ([0i32; 8], [0i32; 8], [0i32; 8]);
            let pred_at = |i: usize| i32::from(src[i]) - err[i];
            for (lane, col) in (1..w - 1).step_by(step).enumerate() {
                ix2_a[lane] = pred_at(rows.1 + col + 1) - pred_at(rows.1 + col - 1);
                iy2_a[lane] = pred_at(rows.2 + col) - pred_at(rows.0 + col);
                r_a[lane] = err[rows.1 + col];
            }
            let dx = i32x8::splat(simd, 1 - cx) + col_offs;
            push(
                i32x8::load_array(simd, ix2_a),
                i32x8::load_array(simd, iy2_a),
                i32x8::load_array(simd, r_a),
                dx,
                dy,
            );
            continue;
        }
        let mut x = 1usize;
        if step == 1 {
            while x + 8 < w {
                let (ix2, iy2, r) = load_step1(simd, src, err, rows, x);
                let dx = i32x8::splat(simd, x as i32 - cx) + col_offs;
                push(ix2, iy2, r, dx, dy);
                x += 8;
            }
            if x < w - 1 {
                let rem = (w - 1) - x;
                let start_x = w - 9;
                let keep = idx8.simd_ge(i32x8::splat(simd, (8 - rem) as i32));
                let (ix2, iy2, r) = load_step1(simd, src, err, rows, start_x);
                let dx = i32x8::splat(simd, start_x as i32 - cx) + col_offs;
                push(
                    keep.select(ix2, zero),
                    keep.select(iy2, zero),
                    keep.select(r, zero),
                    dx,
                    dy,
                );
            }
        } else {
            while x + 15 < w {
                let (ix2, iy2, r) = load_step2(simd, src, err, rows, x);
                let dx = i32x8::splat(simd, x as i32 - cx) + col_offs;
                push(ix2, iy2, r, dx, dy);
                x += 16;
            }
            if x < w - 1 {
                let rem = (w - 1 - x).div_ceil(2);
                let start_x = x + (rem - 1) * 2 - 14;
                let keep = idx8.simd_ge(i32x8::splat(simd, (8 - rem) as i32));
                let (ix2, iy2, r) = load_step2(simd, src, err, rows, start_x);
                let dx = i32x8::splat(simd, start_x as i32 - cx) + col_offs;
                push(
                    keep.select(ix2, zero),
                    keep.select(iy2, zero),
                    keep.select(r, zero),
                    dx,
                    dy,
                );
            }
        }
    }
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn gn_normal_eqs<S: Simd>(
    simd: S,
    dims: (usize, usize),
    src: &[u16],
    err: &[i32],
    dof: usize,
    step: usize,
) -> ([[i64; 4]; 4], [i64; 4]) {
    let z = i64x4::splat(simd, 0);
    if dof == 2 {
        let (mut h00, mut h01, mut h11) = (z, z, z);
        let (mut r0, mut r1) = (z, z);
        visit_grad_rows(simd, dims, src, err, step, |ix2, iy2, r, dx, dy| {
            let j0 = ix2 * dx + iy2 * dy;
            let j1 = ix2 * dy - iy2 * dx;
            add_wide_mul(&mut h00, j0, j0);
            add_wide_mul(&mut h01, j0, j1);
            add_wide_mul(&mut h11, j1, j1);
            add_wide_mul(&mut r0, j0, r);
            add_wide_mul(&mut r1, j1, r);
        });
        let s01 = h01.reduce_sum();
        let h = [
            [h00.reduce_sum(), s01, 0, 0],
            [s01, h11.reduce_sum(), 0, 0],
            [0; 4],
            [0; 4],
        ];
        (h, [r0.reduce_sum(), r1.reduce_sum(), 0, 0])
    } else {
        let (mut h00, mut h01, mut h02, mut h03) = (z, z, z, z);
        let (mut h11, mut h13, mut h22, mut h23, mut h33) = (z, z, z, z, z);
        let (mut r0, mut r1, mut r2, mut r3) = (z, z, z, z);
        visit_grad_rows(simd, dims, src, err, step, |ix2, iy2, r, dx, dy| {
            let (j0, j1, j2, j3) = (ix2 * dx, ix2 * dy, iy2 * dx, iy2 * dy);
            add_wide_mul(&mut h00, j0, j0);
            add_wide_mul(&mut h01, j0, j1);
            add_wide_mul(&mut h02, j0, j2);
            add_wide_mul(&mut h03, j0, j3);
            add_wide_mul(&mut h11, j1, j1);
            add_wide_mul(&mut h13, j1, j3);
            add_wide_mul(&mut h22, j2, j2);
            add_wide_mul(&mut h23, j2, j3);
            add_wide_mul(&mut h33, j3, j3);
            add_wide_mul(&mut r0, j0, r);
            add_wide_mul(&mut r1, j1, r);
            add_wide_mul(&mut r2, j2, r);
            add_wide_mul(&mut r3, j3, r);
        });
        let (s01, s02, s03) = (h01.reduce_sum(), h02.reduce_sum(), h03.reduce_sum());
        let (s13, s23) = (h13.reduce_sum(), h23.reduce_sum());
        let h = [
            [h00.reduce_sum(), s01, s02, s03],
            [s01, h11.reduce_sum(), s03, s13],
            [s02, s03, h22.reduce_sum(), s23],
            [s03, s13, s23, h33.reduce_sum()],
        ];
        (
            h,
            [
                r0.reduce_sum(),
                r1.reduce_sum(),
                r2.reduce_sum(),
                r3.reduce_sum(),
            ],
        )
    }
}

/// Solves `(J^T J + λI) Δp = J^T (src - pred)` for 2-DOF (`ROTZOOM`) or 4-DOF
/// (`6-param`) linear increments in normalized fixed-point `1/65536` units.
#[inline(never)]
fn fit_delta_gn(
    backend: Option<SimdBackend>,
    (w, h): (usize, usize),
    src: &[u16],
    err: &[i32],
    dof: usize,
    bd_scale: f64,
) -> Option<[f64; 4]> {
    if w < 4 || h < 4 || src.len() < w * h || err.len() < w * h {
        return None;
    }
    let step = if w * h > 1024 { 2 } else { 1 };
    let used = (w - 2).div_ceil(step) * (h - 2).div_ceil(step);
    if used < 16 {
        return None;
    }
    let (h_int, r_int) =
        encode_simd!(backend, simd => gn_normal_eqs(simd, (w, h), src, err, dof, step));
    let (mut hessian, mut rhs) = ([[0.0f64; 6]; 6], [0.0f64; 6]);
    for row in 0..dof {
        rhs[row] = (r_int[row] as f64) * 0.5;
        for col in 0..dof {
            hessian[row][col] = (h_int[row][col] as f64) * 0.25;
        }
    }
    let diag_mean: f64 = (0..dof).map(|i| hessian[i][i]).sum::<f64>() / dof as f64;
    let lambda = diag_mean * 0.02 + 16.0 * bd_scale * f64::from((w * h) as u32);
    for (i, row) in hessian.iter_mut().enumerate().take(dof) {
        row[i] += lambda;
    }
    let dp = solve_linear(&mut hessian, &mut rhs, dof)?;
    Some([dp[0], dp[1], dp[2], dp[3]])
}

/// How one frame used warp: its temporal layer, whether it coded warp, and
/// its warp leaves and inter leaves.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct WarpUse {
    pub(crate) layer: u8,
    pub(crate) enabled: bool,
    pub(crate) leaves: (usize, usize),
}

/// The frame-level warp gate: per layer, the decayed warp and inter leaf
/// counts of the frames that coded warp and the frames since one did.
#[derive(Clone, Debug, Default)]
pub(crate) struct WarpGate {
    layers: [(usize, usize, u8); WARP_LAYERS],
}

impl WarpGate {
    /// The index of the counts of `layer`.
    pub(crate) fn index(layer: u8) -> usize {
        usize::from(layer).min(WARP_LAYERS - 1)
    }

    /// Whether a frame of `layer` codes warp.
    pub(crate) fn allows(&self, layer: u8) -> bool {
        let (warp, inter, skipped) = self.layers[Self::index(layer)];
        inter < WARP_MIN_INTER
            || warp * 1000 >= inter * WARP_MIN_PERMILLE
            || skipped >= WARP_PROBE_FRAMES
    }

    /// Adds the frame `used`.
    pub(crate) fn record(&mut self, used: WarpUse) {
        let (warp, inter, skipped) = &mut self.layers[Self::index(used.layer)];
        if used.enabled {
            *warp = *warp / 2 + used.leaves.0;
            *inter = *inter / 2 + used.leaves.1;
            *skipped = 0;
        } else {
            *skipped = skipped.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, RateControlMode};
    use crate::frame::SourceFrame;
    use crate::test_support::{
        assert_same_samples, avm_decode, decode, encode_units, required_avm_decoder,
    };
    use splot_recon::{BitDepth, PixelFormat};

    /// A layer keeps warp while it wins, stops when it does not, and probes
    /// again after [`WARP_PROBE_FRAMES`] frames without warp.
    #[test]
    fn the_gate_follows_the_warp_win_ratio() {
        let mut gate = WarpGate::default();
        assert!(gate.allows(1));
        let frame = |enabled, leaves| WarpUse {
            layer: 1,
            enabled,
            leaves,
        };
        gate.record(frame(true, (20, 200)));
        assert!(gate.allows(1) && gate.allows(0));
        gate.record(frame(true, (0, 400)));
        gate.record(frame(true, (0, 400)));
        assert!(!gate.allows(1));
        assert!(gate.allows(2), "layers keep their own counts");
        for _ in 1..WARP_PROBE_FRAMES {
            gate.record(frame(false, (0, 0)));
            assert!(!gate.allows(1));
        }
        gate.record(frame(false, (0, 0)));
        assert!(gate.allows(1), "probe");
        gate.record(frame(true, (0, 400)));
        assert!(!gate.allows(1));
    }

    /// A smooth texture zooming by `3/64` and turning by `1/64` radian per
    /// frame (`±1` and `±3` units of `1 << WARP_DELTA_STEP_BITS = 1024/65536`),
    /// evaluated in 1/64-pel fixed point so half-step `DELTAWARP` (§ 5.20.7.7)
    /// matches subpixel-accurately.
    fn gentle_zoom_frame(config: &Config, index: u32) -> SourceFrame {
        let max = i64::from(config.bit_depth.max_sample());
        let sizes = config.plane_sizes().unwrap();
        let (scale, turn) = (64 - 3 * i64::from(index), i64::from(index));
        let planes = core::array::from_fn(|plane| {
            let size = sizes[plane];
            let (sx, sy) = match plane {
                0 => (0, 0),
                _ => (config.chroma.subsampling_x(), config.chroma.subsampling_y()),
            };
            let (cx, cy) = (size.width() as i64 / 2, size.height() as i64 / 2);
            (0..size.height() as i64)
                .flat_map(|y| (0..size.width() as i64).map(move |x| (x, y)))
                .map(|(x, y)| {
                    let (dx, dy) = ((x - cx) << sx, (y - cy) << sy);
                    let u = dx * scale - dy * turn + 4096 * 64;
                    let v = dy * scale + dx * turn + 4096 * 64;
                    let wave = |t: i64, period: i64| (t.rem_euclid(period) - period / 2).abs();
                    let value = (wave(u, 12 * 64) * 3
                        + wave(v, 14 * 64) * 4
                        + wave(u + v, 18 * 64) * 2
                        + plane as i64 * 64)
                        * max
                        / (64 * 72);
                    value.clamp(0, max) as u16
                })
                .collect()
        });
        SourceFrame::new(config, u64::from(index), planes).unwrap()
    }

    fn encode_warp_hp(bit_depth: BitDepth, chroma: PixelFormat, threads: usize) -> Vec<u8> {
        let mut cfg = Config::new(64, 64);
        cfg.bit_depth = bit_depth;
        cfg.chroma = chroma;
        cfg.preset = crate::Preset::new(6).unwrap();
        cfg.rate_control = RateControlMode::ConstantQp { qp: 100 };
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        cfg.preset_overrides = vec![
            ("warp".to_owned(), "4".to_owned()),
            ("global_motion".to_owned(), "0".to_owned()),
            ("mini_gop_size".to_owned(), "4".to_owned()),
            ("lookahead_frames".to_owned(), "4".to_owned()),
        ];
        encode_units(&cfg, (0..5).map(|i| gentle_zoom_frame(&cfg, i)))
            .into_iter()
            .flatten()
            .collect()
    }

    /// `warp = 4` finds high-precision `DELTAWARP` models (`warp_delta_precision = 1`,
    /// § 5.20.7.7) that `warp = 3` never emits, validates cleanly, and matches
    /// across thread counts.
    #[test]
    fn high_precision_delta_warp_search_discovers_and_decodes() {
        let one = encode_warp_hp(BitDepth::Eight, PixelFormat::Yuv420, 1);
        let two = encode_warp_hp(BitDepth::Eight, PixelFormat::Yuv420, 2);
        assert_eq!(one, two, "warp=4 must be thread-deterministic");
        let decoded = decode(&one);
        assert_eq!(decoded.len(), 5 * (64 * 64 + 2 * 32 * 32));
        let ten = encode_warp_hp(BitDepth::Ten, PixelFormat::Yuv420, 1);
        assert_eq!(decode(&ten).len(), 5 * 2 * (64 * 64 + 2 * 32 * 32));

        let mut cfg = Config::new(64, 64);
        cfg.preset = crate::Preset::new(6).unwrap();
        cfg.rate_control = RateControlMode::ConstantQp { qp: 80 };
        let preset = crate::PresetParams {
            warp: 3,
            global_motion: 0,
            max_block_log2: 6,
            ..*crate::test_support::tool_row(6)
        };
        let mut coder = crate::intra_frame::IntraFrameCoder::with_preset(&cfg, &preset).unwrap();
        let frame0 = gentle_zoom_frame(&cfg, 0);
        let key = crate::gop::plan(0, cfg.keyint);
        let mut coded = coder.code_planned(&frame0, &key, 80).unwrap();
        coder.commit(&mut coded).unwrap();
        let plan = crate::gop::plan(1, cfg.keyint);
        let core = plan
            .header(
                &coder.sequence,
                &coder.state.references,
                80,
                &crate::headers::FrameFilterParams::default(),
                crate::gop::frame_tools(
                    (&preset, crate::preset::PresetContext::default()),
                    &coder.tiles,
                    80,
                ),
            )
            .unwrap();
        let mut writer = crate::tile_writer::KeyFrameTileWriter::new(
            &coder.sequence,
            &core,
            &coder.state.references,
            0,
        )
        .unwrap();
        let source = gentle_zoom_frame(&cfg, 1);
        let padded = crate::padded_source::Source::for_tile(&source, cfg.chroma, writer.syntax());
        writer.syntax_mut().samples.set_source(&padded).unwrap();
        let lambda = crate::rd::Lambda::from_qindex(80, cfg.bit_depth).unwrap();
        let motion = MotionSearch::new(
            writer.syntax(),
            &padded,
            (&preset, crate::preset::PresetContext::default()),
            lambda,
            Vec::new(),
        )
        .unwrap()
        .unwrap();
        let mut saw_low_only = true;
        let mut saw_hp_3 = false;
        let mut saw_hp = false;
        let mut strictly_cheaper = false;
        let mut low_seen = Vec::new();
        let mut hp_seen = Vec::new();
        writer
            .search_superblock(|syntax, root| {
                let leaf = syntax.leaf(root)?;
                let mut at = |level| {
                    let found = (0, MotionVector::default(), u64::MAX);
                    search(syntax, &motion, &leaf, found, level)
                };
                let (low, mid, hp) = (at(2)?, at(3)?, at(4)?);
                low_seen.extend_from_slice(&low);
                hp_seen.extend_from_slice(&hp);
                saw_low_only &= low.iter().all(|&(.., p)| {
                    !matches!(
                        p,
                        InterPrediction::Warp(WarpModes {
                            model: WarpModel::Delta {
                                high_precision: true,
                                ..
                            },
                            ..
                        })
                    )
                });
                let has_hp = |list: &[(u64, u64, InterPrediction)]| {
                    list.iter().any(|&(.., p)| {
                        matches!(
                            p,
                            InterPrediction::Warp(WarpModes {
                                model: WarpModel::Delta {
                                    high_precision: true,
                                    ..
                                },
                                ..
                            })
                        )
                    })
                };
                saw_hp_3 |= has_hp(&mid);
                saw_hp |= has_hp(&hp);
                if let (Some(&(low_cost, ..)), Some(&(hp_cost, ..))) = (low.first(), hp.first()) {
                    strictly_cheaper |= hp_cost < low_cost;
                }
                Ok(crate::tile_writer::PartitionTree::Leaf(
                    crate::tile_writer::LeafChoice::DC,
                ))
            })
            .unwrap();
        assert!(saw_low_only, "warp=2 must never emit high-precision deltas");
        assert!(
            saw_hp_3,
            "warp=3 should discover bounded high-precision DELTAWARP"
        );
        assert!(
            saw_hp,
            "warp=4 should discover a high-precision DELTAWARP model; low={low_seen:?} hp={hp_seen:?}"
        );
        assert!(
            strictly_cheaper,
            "warp=4 should strictly beat warp=2 on half-step zoom/turn; low={low_seen:?} hp={hp_seen:?}"
        );
    }

    /// AVM decodes `warp = 4` high-precision `DELTAWARP` streams like splot.
    #[test]
    #[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
    fn avm_decodes_high_precision_delta_warp_like_splot() {
        let avmdec = required_avm_decoder();
        for (bit_depth, chroma) in [
            (BitDepth::Eight, PixelFormat::Yuv420),
            (BitDepth::Ten, PixelFormat::Yuv420),
        ] {
            let units = encode_warp_hp(bit_depth, chroma, 1);
            let avm = avm_decode(
                &avmdec,
                std::slice::from_ref(&units),
                (64, 64),
                bit_depth,
                &format!("warp-hp-{bit_depth:?}"),
            );
            assert_same_samples(&avm, &decode(&units), &format!("warp-hp-{bit_depth:?}"));
        }
    }

    fn fit_delta_gn_scalar_oracle(
        (w, h): (usize, usize),
        src: &[u16],
        err: &[i32],
        dof: usize,
        bd_scale: f64,
    ) -> Option<[f64; 4]> {
        if w < 4 || h < 4 || src.len() < w * h || err.len() < w * h {
            return None;
        }
        let (cx, cy) = ((w / 2) as f64 - 1.0, (h / 2) as f64 - 1.0);
        let step = if w * h > 1024 { 2 } else { 1 };
        let (mut hessian, mut rhs, mut used) = ([[0.0f64; 6]; 6], [0.0f64; 6], 0usize);
        let pred = |x: usize, y: usize| -> f64 {
            let idx = y * w + x;
            f64::from(src[idx]) - f64::from(err[idx])
        };
        for y in (1..h - 1).step_by(step) {
            let dy = y as f64 - cy;
            for x in (1..w - 1).step_by(step) {
                let dx = x as f64 - cx;
                let ix = 0.5 * (pred(x + 1, y) - pred(x - 1, y));
                let iy = 0.5 * (pred(x, y + 1) - pred(x, y - 1));
                let jac = if dof == 2 {
                    [ix * dx + iy * dy, ix * dy - iy * dx, 0.0, 0.0]
                } else {
                    [ix * dx, ix * dy, iy * dx, iy * dy]
                };
                let r = f64::from(err[y * w + x]);
                for row in 0..dof {
                    rhs[row] += jac[row] * r;
                    for col in 0..dof {
                        hessian[row][col] += jac[row] * jac[col];
                    }
                }
                used += 1;
            }
        }
        if used < 16 {
            return None;
        }
        let diag_mean: f64 = (0..dof).map(|i| hessian[i][i]).sum::<f64>() / dof as f64;
        let lambda = diag_mean * 0.02 + 16.0 * bd_scale * f64::from((w * h) as u32);
        for (i, row) in hessian.iter_mut().enumerate().take(dof) {
            row[i] += lambda;
        }
        let dp = solve_linear(&mut hessian, &mut rhs, dof)?;
        Some([dp[0], dp[1], dp[2], dp[3]])
    }

    fn synth_gn_inputs(n: usize, max: u16, pattern: u8) -> (Vec<u16>, Vec<i32>) {
        let mut src = Vec::with_capacity(n);
        let mut err = Vec::with_capacity(n);
        let lim = i32::from(max);
        for i in 0..n {
            let (s, p) = match pattern {
                0 => (0u16, 0i32),
                1 => (max, lim),
                2 => {
                    let odd = (i ^ (i >> 3)) & 1 != 0;
                    (if odd { max } else { 0 }, if odd { 0 } else { lim })
                }
                _ => {
                    let h1 = (i.wrapping_mul(2_654_435_761) >> 16) as u16;
                    let h2 = (i.wrapping_mul(2_246_822_519) >> 16) as u16;
                    (h1 % (max + 1), i32::from(h2 % (max + 1)))
                }
            };
            src.push(s);
            err.push(i32::from(s) - p);
        }
        (src, err)
    }

    fn assert_gn_bit_exact(
        dims: (usize, usize),
        src: &[u16],
        err: &[i32],
        dof: usize,
        bd_scale: f64,
    ) {
        let expected = fit_delta_gn_scalar_oracle(dims, src, err, dof, bd_scale);
        for backend in [None, Some(crate::test_simd_backend())] {
            let actual = fit_delta_gn(backend, dims, src, err, dof, bd_scale);
            assert_eq!(
                actual.map(|v| v.map(f64::to_bits)),
                expected.map(|v| v.map(f64::to_bits)),
                "dims={dims:?} dof={dof} bd_scale={bd_scale} be={backend:?}"
            );
        }
    }

    #[test]
    fn fit_delta_gn_simd_is_bit_exact_to_scalar_oracle() {
        let cases: &[(usize, usize)] = &[
            (4, 4),
            (5, 5),
            (6, 6),
            (8, 8),
            (10, 8),
            (14, 10),
            (16, 8),
            (16, 16),
            (20, 12),
            (30, 14),
            (32, 16),
            (32, 32),
            (8, 256),
            (16, 128),
            (17, 128),
            (19, 128),
            (64, 32),
            (64, 64),
            (65, 32),
            (67, 32),
            (128, 64),
            (128, 128),
        ];
        for &(max, bd_scale) in &[(255u16, 1.0f64), (1023u16, 16.0f64)] {
            for pattern in 0..4u8 {
                for &dims in cases {
                    let (src, err) = synth_gn_inputs(dims.0 * dims.1, max, pattern);
                    for dof in [2usize, 4] {
                        assert_gn_bit_exact(dims, &src, &err, dof, bd_scale);
                    }
                }
            }
        }
        let (src, mut err) = synth_gn_inputs(16 * 16, 1023, 3);
        for (i, e) in err.iter_mut().enumerate() {
            *e = if i & 1 == 0 { 50_000 } else { -50_000 };
        }
        for dof in [2usize, 4] {
            let expected = fit_delta_gn_scalar_oracle((16, 16), &src, &err, dof, 16.0).unwrap();
            let actual = fit_delta_gn(
                Some(crate::test_simd_backend()),
                (16, 16),
                &src,
                &err,
                dof,
                16.0,
            )
            .unwrap();
            for k in 0..4 {
                assert!(
                    (actual[k] - expected[k]).abs() <= 1e-12 * expected[k].abs().max(1.0),
                    "huge err mismatch k={k}: actual={} expected={}",
                    actual[k],
                    expected[k]
                );
            }
        }
    }
}
