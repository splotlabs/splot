// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `TIP_FRAME_AS_OUTPUT` frames (§ 7.10.6): pre-screen, parameter search,
//! explicit TIP deblocking QP tuning, and RD early-accept.

use splot_core::headers::frame::{FrameHeaderCore, FrameSize, InterpolationFilter, TipGlobalMv};
use splot_recon::PlaneId;

use super::{CodedFrame, CodedState, IntraFrameCoder, reference_pairs};
use crate::encoder_syntax::SharedRecon;
use crate::error::{Error, Result, coding};
use crate::frame::by_depth;
use crate::gop::{GopFrame, TipFrameChoice};
use crate::headers::FrameFilmGrain;
use crate::kernels::sse_rows;
use crate::loop_filter::frame_sse;
use crate::padded_source::Source;
use crate::rate_control::max_qindex;
use crate::rd::{Bits, Lambda, RdCost, qindex_8bit};

/// Squared error of `recon` against `source` across `(luma, all_planes)`.
fn frame_error_parts(
    state: &CodedState,
    source: &Source,
    recon: &SharedRecon,
) -> Result<(u64, u64)> {
    let pair = source.as_ref().zip(recon.as_ref());
    let sse = by_depth!(pair.map_err(coding("frame error"))?, (source, recon) => {
        frame_sse(Some(state.references.backend), source.views(), recon)?
    });
    Ok((sse[0], sse.into_iter().sum()))
}

/// Squared error of `recon` against `source` in all planes.
pub(super) fn frame_error(state: &CodedState, source: &Source, recon: &SharedRecon) -> Result<u64> {
    Ok(frame_error_parts(state, source, recon)?.1)
}

/// Squared error of `recon` against `source` in luma only.
#[inline(never)]
fn luma_frame_error(state: &CodedState, source: &Source, recon: &SharedRecon) -> Result<u64> {
    let pair = source.as_ref().zip(recon.as_ref());
    by_depth!(pair.map_err(coding("TIP luma error"))?, (source, recon) => {
        let (Some(src), Some(rec)) = (source.views()[0], recon.plane(PlaneId::Y)) else {
            return Ok(0);
        };
        if src.visible_size() != rec.visible_size() {
            return Err(Error::ReconSizeMismatch);
        }
        let (w, h, stride) = (src.width(), src.height(), rec.stride_samples());
        Ok(sse_rows(
            Some(state.references.backend),
            (0..h).map(|row| {
                (
                    rec.samples().get(row * stride..row * stride + w).unwrap_or(&[]),
                    src.row(row).get(..w).unwrap_or(&[]),
                )
            }),
        ))
    })
}

/// `J` of a frame of `bytes` with the squared error `distortion`.
pub(super) fn frame_cost(distortion: u64, bytes: usize, lambda: Lambda) -> u128 {
    let rate = Bits((bytes as u64 * 8) << Bits::FRAC_BITS);
    RdCost { distortion, rate }.cost(lambda)
}

/// Inferred `base_q_idx` of a `TIP_FRAME_AS_OUTPUT` frame from its reference pair (§ 5.18.2).
fn inferred_tip_qindex(state: &CodedState, core: &FrameHeaderCore) -> Option<u32> {
    let slots = &core.inter.as_ref()?.ref_frame_idx;
    let pair = state
        .references
        .header_view()
        .tip_reference_pair(core.order_hint?, slots)?;
    let [pq, fq] = pair.map(|(slot, _)| {
        state
            .references
            .header_view()
            .slot_facts_or_default(slot as usize)
            .map(|facts| facts.base_q_idx)
    });
    Some((pq? + fq? + 1) >> 1)
}

/// The best `TIP_FRAME_AS_OUTPUT` form of a frame.
pub(super) struct TipOutput {
    pub(super) frame: CodedFrame,
    pub(super) error: u64,
    pub(super) cost: u128,
}

impl TipOutput {
    /// Whether `self` beats the estimated RD cost of coding a normal frame
    /// from the reference pair's source errors and `lambda`, removing the
    /// lower-bound gap so clean TIP frames early-accept immediately.
    pub(super) fn should_skip_normal(
        &self,
        state: &CodedState,
        core: &FrameHeaderCore,
        tip_output_pct: u8,
        luma_area: u64,
        lambda: Lambda,
    ) -> bool {
        if tip_output_pct < 100 {
            return false;
        }
        let references = || {
            let slots = &core.inter.as_ref()?.ref_frame_idx;
            let pair = state
                .references
                .header_view()
                .tip_reference_pair(core.order_hint?, slots)?;
            pair.into_iter().try_fold(0u64, |sum, (slot, _)| {
                let cache = state.references.ref_slot_cache(slot)?;
                Some(sum + cache.source_error.get()?)
            })
        };
        let Some(sum) = references() else {
            return false;
        };
        let ac_quant = ((u128::from(lambda.sse_per_bit_q16()) << 12)
            / u128::from(lambda.scale_q16.max(1)))
        .isqrt() as u64;
        let est_bytes = (luma_area * 16 / ac_quant.max(1)).max(24) as usize;
        let est_cost = frame_cost(2 * sum / 5, est_bytes, lambda);
        let pct = u128::from(tip_output_pct);
        self.cost * 100 <= est_cost * pct && u128::from(self.error) * 100 <= u128::from(sum) * 54
    }
}

type TrialResult = (
    u128,
    u64,
    (TipGlobalMv, Option<InterpolationFilter>, bool, bool),
    TipOutput,
);

impl IntraFrameCoder {
    /// Bidirectional open-loop `(mean_sad_per_sample, clamped_global_mv_seed)`
    /// for `plan` across its TIP reference pair.
    #[inline(never)]
    fn open_loop_tip_stats(
        &self,
        plan: &GopFrame,
        core: &FrameHeaderCore,
    ) -> Option<(u32, TipGlobalMv)> {
        let inter = core.inter.as_ref()?;
        let pair = self
            .state
            .references
            .header_view()
            .tip_reference_pair(core.order_hint?, &inter.ref_frame_idx)?;
        let displays = pair.map(|(slot, _)| {
            inter
                .ref_frame_idx
                .iter()
                .zip(reference_pairs(plan, &inter.order_hints))
                .find_map(|(&s, p)| (s == slot).then_some(p?.1))
        });
        let past_fm = self
            .window
            .open_loop
            .get(&(plan.display_index, displays[0]?))?;
        let future_fm = self
            .window
            .open_loop
            .get(&(plan.display_index, displays[1]?))?;
        let (_, past_sbs) = past_fm.blocks(3);
        let (_, future_sbs) = future_fm.blocks(3);
        if past_sbs.is_empty() || past_sbs.len() != future_sbs.len() {
            return None;
        }
        let (mut sad_sum, mut row_sum, mut col_sum, mut count) = (0u64, 0i64, 0i64, 0u64);
        for (p, f) in past_sbs.iter().zip(future_sbs) {
            if p.sad == u32::MAX || f.sad == u32::MAX {
                continue;
            }
            sad_sum += u64::from(p.sad) + u64::from(f.sad);
            row_sum += i64::from(p.mv[1]) + i64::from(f.mv[1]);
            col_sum += i64::from(p.mv[0]) + i64::from(f.mv[0]);
            count += 1;
        }
        if count == 0 {
            return None;
        }
        let count_i = count as i64;
        let mean_sad = (sad_sum / (2 * count * 4096)) as u32;
        let seed = TipGlobalMv::new(
            (row_sum * 4 / count_i).clamp(-15, 15) as i32,
            (col_sum * 4 / count_i).clamp(-15, 15) as i32,
        );
        Some((mean_sad, seed))
    }

    /// Stage 0 pre-screen rejecting `TIP_FRAME_AS_OUTPUT` on scene boundaries,
    /// high-intra frames, screen text transitions, or fine-QP high-residual frames.
    #[inline(never)]
    pub(super) fn allow_tip_output(
        &self,
        plan: &GopFrame,
        probe: &FrameHeaderCore,
        nominal: u32,
    ) -> bool {
        #[cfg(test)]
        if TIP_OUTPUT_FORCED.get().is_some() {
            return true;
        }
        if plan.starts_scene() || plan.switch.is_some() {
            return false;
        }
        let ol = self.open_loop_tip_stats(plan, probe);
        let hint = self.window.tip_hints.get(&plan.display_index).copied();
        let area = (u64::from(self.params.width) * u64::from(self.params.height)).max(1);
        let is_screen = probe
            .allow_screen_content_tools
            .unwrap_or(self.sequence.screen_content.seq_force_screen_content_tools != 0);
        if let Some((complexity, intra)) = hint {
            if is_screen
                && ((intra / area >= 12 && complexity * 100 > intra * 45)
                    || complexity * 100 > intra * 70)
            {
                return false;
            }
            if !is_screen && complexity * 100 > intra * 72 {
                return false;
            }
        }
        if self.preset.tip_output <= 100 && qindex_8bit(nominal, self.bit_depth) < 88 {
            match (ol, hint) {
                (Some((sad, _)), _) if sad >= 4 => return false,
                (None, Some((complexity, _))) if complexity / area >= 8 => return false,
                _ => {}
            }
        }
        true
    }

    /// The `TIP_FRAME_AS_OUTPUT` form of `plan` with the least cost, for the
    /// TIP choice and the references of its header `core`.
    #[inline(never)]
    pub(super) fn tip_output(
        &self,
        source: &Source,
        plan: &GopFrame,
        (tip, film_grain, frame_size): (TipFrameChoice, Option<FrameFilmGrain>, Option<FrameSize>),
        metadata: &[u8],
        (core, qindex, lambda): (&FrameHeaderCore, u32, Lambda),
    ) -> Result<TipOutput> {
        let ref_frame_idx = core
            .inter
            .as_ref()
            .map(|inter| &inter.ref_frame_idx[..])
            .ok_or(Error::Unsupported {
                what: "a TIP frame without references",
            })?;
        let trial = |options: (TipGlobalMv, Option<InterpolationFilter>, bool, bool),
                     q_cand: u32,
                     luma_only: bool|
         -> Result<TrialResult> {
            let (mv, filter, deblocking, hole_fill) = options;
            let choice = TipFrameChoice {
                weight: tip.weight,
                hole_fill,
            };
            let (hdr, temporal_unit) = plan.tip_output_unit(
                &self.sequence,
                &self.state.references,
                ref_frame_idx,
                (choice, film_grain, self.preset.plane_delta_q(), frame_size),
                (self.multi_frame_header, metadata, self.xlayer),
                (q_cand, mv, filter, deblocking),
            )?;
            let (recon_core, recon) = self
                .state
                .references
                .tip_output(&hdr)
                .map_err(coding("TIP output"))?;
            let recon = SharedRecon::new(recon);
            let (y_err, error) = if luma_only {
                let y = luma_frame_error(&self.state, source, &recon)?;
                (y, y)
            } else {
                frame_error_parts(&self.state, source, &recon)?
            };
            let out = TipOutput {
                error,
                cost: frame_cost(error, temporal_unit.len(), lambda),
                frame: CodedFrame {
                    temporal_unit,
                    recon,
                    frame_type: plan.frame_type,
                    display_index: plan.display_index,
                    reference: None,
                    settled: None,
                    tip_output: Some(Box::new(recon_core)),
                    bru_inactive: None,
                    bru_source: None,
                    warp: None,
                    intra_cells: None,
                    trace: None,
                    #[cfg(test)]
                    global_leaves: 0,
                },
            };
            Ok((out.cost, y_err, options, out))
        };
        let zero = TipGlobalMv::default();
        #[cfg(test)]
        if let Some((mv, filter, deblock)) = TIP_OUTPUT_FORCED.get() {
            return Ok(trial((mv, filter, deblock, tip.hole_fill), qindex, false)?.3);
        }
        let initial_hole_fill = !self.preset.tip_hole_fill_choose && tip.hole_fill;
        let mut best = trial((zero, None, false, initial_hole_fill), qindex, false)?;
        let keep = |best: &mut TrialResult, cand: TrialResult| {
            if cand.0 < best.0 {
                *best = cand;
            }
        };
        if self.preset.tip_hole_fill_choose {
            keep(&mut best, trial((zero, None, false, true), qindex, false)?);
        }
        let hole_fill = best.2.3;
        if self.preset.tip_output_search >= 1 {
            for filter in [
                InterpolationFilter::EighttapSmooth,
                InterpolationFilter::Eighttap,
            ] {
                keep(
                    &mut best,
                    trial((zero, Some(filter), false, hole_fill), qindex, false)?,
                );
            }
        }
        if self.preset.tip_output_search >= 2 {
            let filter = best.2.1;
            let mut visited = [zero; 32];
            let mut visited_len = 1usize;
            let mut best_mv = (
                frame_cost(best.1, best.3.frame.temporal_unit.len(), lambda),
                zero,
                None::<TipOutput>,
            );
            let mut try_mv = |best_mv: &mut (u128, TipGlobalMv, Option<TipOutput>),
                              mv: TipGlobalMv|
             -> Result<()> {
                if visited[..visited_len].contains(&mv) {
                    return Ok(());
                }
                if visited_len < visited.len() {
                    visited[visited_len] = mv;
                    visited_len += 1;
                }
                let cand = trial((mv, filter, false, hole_fill), qindex, true)?;
                if cand.0 < best_mv.0 {
                    *best_mv = (cand.0, mv, Some(cand.3));
                }
                Ok(())
            };
            if let Some((_, seed)) = self.open_loop_tip_stats(plan, core)
                && seed != zero
            {
                try_mv(&mut best_mv, seed)?;
            }
            for step in [4i32, 2, 1] {
                for _ in 0..4 {
                    let (start, cur) = (best_mv.0, best_mv.1);
                    for (dr, dc) in [(-step, 0), (step, 0), (0, -step), (0, step)] {
                        let mv = TipGlobalMv::new(
                            (cur.row + dr).clamp(-15, 15),
                            (cur.col + dc).clamp(-15, 15),
                        );
                        try_mv(&mut best_mv, mv)?;
                    }
                    if best_mv.0 >= start {
                        break;
                    }
                }
            }
            if let Some(mut winner) = best_mv.2 {
                let total_err = frame_error(&self.state, source, &winner.frame.recon)?;
                winner.error = total_err;
                winner.cost = frame_cost(total_err, winner.frame.temporal_unit.len(), lambda);
                keep(
                    &mut best,
                    (
                        winner.cost,
                        0,
                        (best_mv.1, filter, false, hole_fill),
                        winner,
                    ),
                );
            }
            if self.params.tools.df_sub_pu {
                let (mv, filter, _, hole_fill) = best.2;
                if !self.params.tools.tip_explicit_qp {
                    keep(
                        &mut best,
                        trial((mv, filter, true, hole_fill), qindex, false)?,
                    );
                } else {
                    let max_q = u32::from(max_qindex(self.bit_depth));
                    let q_inf = inferred_tip_qindex(&self.state, core).unwrap_or(qindex);
                    let mut tried = [0u32; 8];
                    let mut tried_len = 0usize;
                    let mut best_deb: Option<(u32, TrialResult)> = None;
                    let mut try_qp =
                        |best_deb: &mut Option<(u32, TrialResult)>, q_raw: u32| -> Result<()> {
                            let q_cand = q_raw.clamp(1, max_q);
                            if tried[..tried_len].contains(&q_cand) {
                                return Ok(());
                            }
                            if tried_len < tried.len() {
                                tried[tried_len] = q_cand;
                                tried_len += 1;
                            }
                            let cand = trial((mv, filter, true, hole_fill), q_cand, false)?;
                            if best_deb.as_ref().is_none_or(|b| cand.0 < b.1.0) {
                                *best_deb = Some((q_cand, cand));
                            }
                            Ok(())
                        };
                    for q_cand in [q_inf, q_inf.saturating_sub(16), q_inf + 16] {
                        try_qp(&mut best_deb, q_cand)?;
                    }
                    if let Some((q_win, _)) = best_deb {
                        for q_cand in [q_win.saturating_sub(8), q_win + 8] {
                            try_qp(&mut best_deb, q_cand)?;
                        }
                    }
                    if let Some((_, cand)) = best_deb {
                        keep(&mut best, cand);
                    }
                }
            }
        }
        Ok(best.3)
    }
}

#[cfg(test)]
thread_local! {
    /// The `(TipGlobalMv, TipInterpFilter, TIP deblocking)` every TIP output
    /// frame on this thread codes instead of the searched one.
    pub(crate) static TIP_OUTPUT_FORCED: core::cell::Cell<
        Option<(TipGlobalMv, Option<InterpolationFilter>, bool)>,
    > = const { core::cell::Cell::new(None) };
}
