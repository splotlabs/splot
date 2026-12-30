// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `TIP_FRAME_AS_OUTPUT` frames (§ 7.10.6): the interpolation of two
//! references, without blocks, in place of a shown frame that no other frame
//! references.

use splot_core::headers::frame::{FrameHeaderCore, FrameSize, InterpolationFilter, TipGlobalMv};

use super::{CodedFrame, CodedState, IntraFrameCoder};
use crate::encoder_syntax::SharedRecon;
use crate::error::{Error, Result, coding};
use crate::frame::by_depth;
use crate::gop::{GopFrame, TipFrameChoice};
use crate::headers::FrameFilmGrain;
use crate::loop_filter::frame_sse;
use crate::padded_source::Source;
use crate::rd::{Bits, Lambda, RdCost};

/// The squared error of `recon` against `source` in all planes.
pub(super) fn frame_error(state: &CodedState, source: &Source, recon: &SharedRecon) -> Result<u64> {
    let pair = source.as_ref().zip(recon.as_ref());
    let sse = by_depth!(pair.map_err(coding("frame error"))?, (source, recon) => {
        frame_sse(Some(state.references.backend), source.views(), recon)?
    });
    Ok(sse.into_iter().sum())
}

/// `J` of a frame of `bytes` with the squared error `distortion`.
pub(super) fn frame_cost(distortion: u64, bytes: usize, lambda: Lambda) -> u128 {
    let rate = Bits((bytes as u64 * 8) << Bits::FRAC_BITS);
    RdCost { distortion, rate }.cost(lambda)
}

/// The best `TIP_FRAME_AS_OUTPUT` form of a frame.
pub(super) struct TipOutput {
    pub(super) frame: CodedFrame,
    /// [`frame_error`] of the frame.
    error: u64,
    /// [`frame_cost`] of the frame.
    pub(super) cost: u128,
}

impl TipOutput {
    /// Whether the frame is as good as the two references of `core` that it
    /// averages: 0.8 to 1.08 times their mean error, each against its own
    /// source. The bits of a normal frame then buy less than they cost, so the
    /// choice needs no normal frame. Far below the references the source is
    /// easier than theirs, and a normal frame can still be better.
    pub(super) fn keeps_quality(&self, state: &CodedState, core: &FrameHeaderCore) -> bool {
        let references = || {
            let slots = &core.inter.as_ref()?.ref_frame_idx;
            let pair = state
                .references
                .header_view()
                .tip_reference_pair(core.order_hint?, slots)?;
            pair.into_iter().try_fold(0, |sum, (slot, _)| {
                let cache = state.references.ref_slot_cache(slot)?;
                Some(sum + cache.source_error.get()?)
            })
        };
        references()
            .is_some_and(|sum: u64| 10 * self.error >= 4 * sum && 100 * self.error <= 54 * sum)
    }
}

impl IntraFrameCoder {
    /// The `TIP_FRAME_AS_OUTPUT` form of `plan` with the least cost, for the
    /// TIP choice and the references of its header `core`.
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
        let trial = |options: (TipGlobalMv, Option<InterpolationFilter>, bool, bool)| {
            let (mv, filter, deblocking, hole_fill) = options;
            let choice = TipFrameChoice {
                weight: tip.weight,
                hole_fill,
            };
            let (core, temporal_unit) = plan.tip_output_unit(
                &self.sequence,
                &self.state.references,
                ref_frame_idx,
                (
                    choice,
                    film_grain,
                    self.preset.frame_delta_q(self.bit_depth, 0),
                    frame_size,
                ),
                (self.multi_frame_header, metadata, self.xlayer),
                (qindex, mv, filter, deblocking),
            )?;
            let (core, recon) = self
                .state
                .references
                .tip_output(&core)
                .map_err(coding("TIP output"))?;
            let recon = SharedRecon::new(recon);
            let error = frame_error(&self.state, source, &recon)?;
            let tip = TipOutput {
                error,
                cost: frame_cost(error, temporal_unit.len(), lambda),
                frame: CodedFrame {
                    temporal_unit,
                    recon,
                    frame_type: plan.frame_type,
                    display_index: plan.display_index,
                    reference: None,
                    settled: None,
                    tip_output: Some(core),
                    bru_inactive: None,
                    bru_source: None,
                    warp: None,
                    intra_cells: None,
                    trace: None,
                    #[cfg(test)]
                    global_leaves: 0,
                },
            };
            Ok::<_, Error>((tip.cost, options, tip))
        };
        let zero = TipGlobalMv::default();
        #[cfg(test)]
        if let Some((mv, filter, deblock)) = TIP_OUTPUT_FORCED.get() {
            return Ok(trial((mv, filter, deblock, tip.hole_fill))?.2);
        }
        let initial_hole_fill = !self.preset.tip_hole_fill_choose && tip.hole_fill;
        let mut best = trial((zero, None, false, initial_hole_fill))?;
        let keep = |best: &mut (u128, _, _), candidate: (u128, _, _)| {
            if candidate.0 < best.0 {
                *best = candidate;
            }
        };
        if self.preset.tip_hole_fill_choose {
            keep(&mut best, trial((zero, None, false, true))?);
        }
        let hole_fill = best.1.3;
        if self.preset.tip_output_search >= 1 {
            for filter in [
                InterpolationFilter::Eighttap,
                InterpolationFilter::EighttapSmooth,
            ] {
                keep(&mut best, trial((zero, Some(filter), false, hole_fill))?);
            }
        }
        if self.preset.tip_output_search >= 2 {
            let filter = best.1.1;
            let mut axis = |mv: fn(i32) -> TipGlobalMv| -> Result<i32> {
                let mut pick = (best.0, 0);
                for step in [-2, -1, 1, 2] {
                    let candidate = trial((mv(step), filter, false, hole_fill))?;
                    if candidate.0 < pick.0 {
                        pick = (candidate.0, step);
                    }
                    keep(&mut best, candidate);
                }
                Ok(pick.1)
            };
            let row = axis(|step| TipGlobalMv::new(step, 0))?;
            let col = axis(|step| TipGlobalMv::new(0, step))?;
            if row != 0 && col != 0 {
                keep(
                    &mut best,
                    trial((TipGlobalMv::new(row, col), filter, false, hole_fill))?,
                );
            }
            if self.params.tools.df_sub_pu {
                let (mv, filter, _, hole_fill) = best.1;
                keep(&mut best, trial((mv, filter, true, hole_fill))?);
            }
        }
        Ok(best.2)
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
