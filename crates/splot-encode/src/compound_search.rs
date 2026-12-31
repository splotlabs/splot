// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compound type search (§ 5.20.7.16, § 5.20.7.6 `cwp_idx`): the facade
//! scores the types of a compound survivor in closed form
//! ([`IntraTileSyntax::compound_costs`]), and the best of each family that
//! beats `COMPOUND_AVERAGE` goes to the exact trial of the caller.

use crate::encoder_syntax::{
    CompoundBound, CompoundQuery, EncoderReferences, JMVD_SCALE_MODES, tile_count,
};
use splot_core::headers::frame::{FrameHeaderCore, FrameType};
use splot_core::headers::sequence::SequenceHeader;
use splot_recon::{BitDepth, PixelFormat};

use super::*;
use crate::error::coding;
use crate::frame::SourceFrame;
use crate::gop::{REFINE_ALL, REFINE_NONE, REFINE_SWITCHABLE};
use crate::padded_source::Source;
use crate::preset::PresetContext;
use crate::tile_writer::KeyFrameTileWriter;

#[cfg(test)]
thread_local! {
    /// While `Some`, collects the closed-form average cost and the cost of
    /// the decoder's plain average prediction of each unrefined candidate.
    pub(crate) static TYPED_UNITS: core::cell::RefCell<Option<Vec<(i64, i64)>>> =
        const { core::cell::RefCell::new(None) };
    /// Refined candidates on this thread whose average reference is the
    /// decoder's refined prediction.
    pub(crate) static TYPED_REFINED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Compound types that beat the closed-form average but not the refined
    /// prediction, so the search drops them, on this thread.
    pub(crate) static TYPED_DROPPED: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    /// Same-reference `NEW_NEWMV` partner probes on this thread: `[accepted,
    /// rejected_before_rate_gate, rejected_by_rate_margin]`.
    pub(crate) static SAME_REF_PARTNER_STATS: core::cell::Cell<[usize; 3]> =
        const { core::cell::Cell::new([0; 3]) };
    /// Rate-aware compound deduplication replacements on this thread:
    /// `[total_replacements, joint_new_replaced_new_new]`.
    pub(crate) static COMPOUND_DEDUP_REPLACED: core::cell::Cell<[usize; 2]> =
        const { core::cell::Cell::new([0; 2]) };
}

impl TrialCoder<'_, '_> {
    /// The compound types of the candidate `trial` that beat its
    /// `COMPOUND_AVERAGE` in closed form: the best `cwp_idx` weight, the best
    /// wedge with its sign and the better difference-weighted mask, each
    /// without optical flow or vector refinement, with `4096` times their
    /// squared error; and that of the average. With `opfl_refine_all` the
    /// average of a candidate the decoder refines (`REFINE_ALL`, § 5.18.3.2)
    /// is its refined prediction, so a type must beat that. Under
    /// `REFINE_SWITCHABLE` with `optflow_typed_rank`, `optflow_sse` is the
    /// error of the winning `use_optflow = 1` prediction, so a type must beat
    /// the better of it and the plain average.
    pub(super) fn typed_variants(
        &mut self,
        leaf: &LeafBlock,
        trial: CompoundModes,
        optflow_sse: Option<u64>,
    ) -> Result<(i64, splot_core::tile::InlineVec<(i64, CompoundModes), 3>)> {
        let base = CompoundModes {
            optflow: false,
            refinemv: false,
            blend: CompoundType::default(),
            ..trial
        };
        let empty = || splot_core::tile::InlineVec::empty((0, base));
        let none = || Ok((0, empty()));
        if self.preset.compound_types == 0 {
            return none();
        }
        let Some(types) = codable(self.syntax.compound_types(leaf, base).map_err(Into::into))?
        else {
            return none();
        };
        if !types.masked && types.cwp.is_none() {
            return none();
        }
        let prediction = InterPrediction::Compound(base);
        let Some(mvs) = codable(self.syntax.inter_mvs(leaf, prediction).map_err(Into::into))?
        else {
            return none();
        };
        let refined_sse = if self.coder.opfl_refine_type == REFINE_ALL {
            self.refined_sse(leaf, trial)?
        } else {
            None
        };
        let Some(blend_bits) = codable(
            self.syntax
                .compound_blend_costs(leaf, base)
                .map_err(Into::into),
        )?
        else {
            return none();
        };
        let scaled = self.motion.map_or([false; 2], |motion| {
            [motion.scaled(base.refs.0), motion.scaled(base.refs.1)]
        });
        let query = CompoundQuery {
            rect: leaf_rect(leaf)?,
            lists: [(base.refs.0, mvs[0]), (base.refs.1, mvs[1])],
            filter: base.filter,
            types,
            bound: match (refined_sse, optflow_sse) {
                (Some(sse), _) => CompoundBound::Refined(sse),
                (None, Some(sse)) => CompoundBound::Either(sse),
                (None, None) => CompoundBound::Average,
            },
            rate: Some((self.lambda, blend_bits)),
            allow_imp_msk: base.mode != CompoundMode::GlobalGlobal
                && self.syntax.implicit_mask_enabled(),
            scaled,
        };
        let costs = self.syntax.compound_costs(&query)?;
        #[cfg(test)]
        self.count_typed(leaf, base, &query, costs.bound)?;
        let mut out = empty();
        for (cost, blend) in costs.types.into_iter().flatten() {
            out.push((cost, CompoundModes { blend, ..base }))
                .ok_or(TileWriterError::Shape(
                    "more compound type families than variant slots",
                ))?;
        }
        Ok((costs.bound, out))
    }

    /// Counts `query`, whose types must beat `bound`, for the tests.
    #[cfg(test)]
    fn count_typed(
        &mut self,
        leaf: &LeafBlock,
        base: CompoundModes,
        query: &CompoundQuery,
        bound: i64,
    ) -> Result<()> {
        if !matches!(query.bound, CompoundBound::Average) {
            let query = CompoundQuery {
                bound: CompoundBound::Average,
                ..*query
            };
            let plain = self.syntax.compound_costs(&query)?.types;
            let plain = plain.into_iter().flatten();
            let dropped = plain.filter(|&(cost, _)| cost >= bound).count();
            TYPED_REFINED.set(TYPED_REFINED.get() + 1);
            TYPED_DROPPED.set(TYPED_DROPPED.get() + dropped);
        } else if TYPED_UNITS.with_borrow(Option::is_some)
            && let Some(sse) = prediction_sse(self.syntax, leaf, base)?
        {
            let query = CompoundQuery {
                bound: CompoundBound::Refined(sse),
                ..*query
            };
            let decoded = self.syntax.compound_costs(&query)?.bound;
            TYPED_UNITS.with_borrow_mut(|units| {
                units.get_or_insert_default().push((bound, decoded));
            });
        }
        Ok(())
    }

    /// The luma squared error of the decoder's prediction of `trial` when the
    /// decoder refines it with optical flow (`REFINE_ALL`), `None` otherwise.
    fn refined_sse(&mut self, leaf: &LeafBlock, trial: CompoundModes) -> Result<Option<u64>> {
        let refinements = self.syntax.compound_refinements(leaf, trial);
        if !codable(refinements.map_err(Into::into))?.is_some_and(|(.., refined)| refined) {
            return Ok(None);
        }
        prediction_sse(self.syntax, leaf, trial)
    }

    /// For `trial` on a `REFINE_SWITCHABLE` leaf that reads `use_optflow`, the
    /// shortlist cost (luma SATD plus mode rate) and the luma squared error of
    /// the decoder's prediction with `use_optflow = 1`; `None` otherwise or
    /// when not codable.
    pub(super) fn switchable_optflow(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        trial: CompoundModes,
    ) -> Result<Option<(u64, u64)>> {
        let refinements = self.syntax.compound_refinements(leaf, trial);
        if !codable(refinements.map_err(Into::into))?
            .is_some_and(|(reads_optflow, ..)| reads_optflow)
        {
            return Ok(None);
        }
        let prediction = InterPrediction::Compound(CompoundModes {
            optflow: true,
            ..trial
        });
        let blocks = self.syntax.luma_prediction(leaf, prediction);
        let Some(blocks) = codable(blocks.map_err(Into::into))? else {
            return Ok(None);
        };
        let satd = self.syntax.samples.blocks_satd(&blocks)?;
        let sse = self.syntax.samples.blocks_sse(&blocks)?;
        let mut sink = RateSink::adapting();
        self.syntax.price_inter_modes(leaf, prediction, &mut sink)?;
        Ok(Some((
            satd + motion.satd_bits_cost(leaf.dimensions()?, sink.bits),
            sse,
        )))
    }

    fn same_ref_best_single(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        rect: (usize, usize, usize, usize),
        ref_frame: usize,
        first: MotionVector,
    ) -> Result<Option<(u64, u64)>> {
        let mut best_single: Option<(u64, u64)> = None;
        let mut cached_satd: Option<(MotionVector, u64)> = None;
        for drl in 0..self.syntax.drl_count() {
            let single = InterPrediction::Single(InterModes {
                ref_frame,
                mode: InterMode::New,
                drl,
                mv: first,
                filter: InterpolationFilter::EightTap,
                precision: None,
                amvd: false,
                interintra: None,
                bawp: None,
            });
            let Some(snapped_single) = codable(snap_prediction(self.syntax, leaf, single))? else {
                continue;
            };
            let single_mv = match snapped_single {
                InterPrediction::Single(modes) => modes.mv,
                _ => first,
            };
            let satd = if let Some((mv, s)) = cached_satd
                && mv == single_mv
            {
                s
            } else {
                let Some(satd) = codable(motion.prediction_satd(
                    self.syntax,
                    &[(ref_frame, single_mv)],
                    InterpolationFilter::EightTap,
                    rect,
                ))?
                else {
                    continue;
                };
                cached_satd = Some((single_mv, satd));
                satd
            };
            let mut single_sink = RateSink::adapting();
            if codable(
                self.syntax
                    .price_inter_modes(leaf, snapped_single, &mut single_sink)
                    .map_err(Into::into),
            )?
            .is_none()
            {
                continue;
            }
            let cost =
                satd.saturating_add(motion.satd_bits_cost((rect.2, rect.3), single_sink.bits));
            if best_single.is_none_or(|(best_cost, _)| cost < best_cost) {
                best_single = Some((cost, satd));
            }
        }
        Ok(best_single)
    }

    /// The list-1 vector of a same-reference `NEW_NEWMV` whose list 0 is
    /// `first`: searches around `first` via rate-aware `one_sided_steps` over
    /// `[FULL_PEL, FULL_PEL / 2, FULL_PEL / 4]` (`>= mv_step`, `partner != first`),
    /// pre-gating when single-ref SATD `<= area >> 2` and validating exact
    /// `compound_cost < single_cost`.
    pub(super) fn same_ref_partner(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        ref_frame: usize,
        first: MotionVector,
        best_single: Option<(u64, u64)>,
    ) -> Result<Option<MotionVector>> {
        let rect = leaf_rect(leaf)?;
        let area = (rect.2 * rect.3) as u64;
        let Some((single_cost, single_satd)) = (match best_single {
            Some(best) => Some(best),
            None => self.same_ref_best_single(leaf, motion, rect, ref_frame, first)?,
        }) else {
            return Ok(None);
        };
        if single_satd <= (area >> 2) {
            #[cfg(test)]
            SAME_REF_PARTNER_STATS.set({
                let [accepted, pre_rej, rate_rej] = SAME_REF_PARTNER_STATS.get();
                [accepted, pre_rej + 1, rate_rej]
            });
            return Ok(None);
        }
        let mv_step = self.syntax.mv_step();
        let steps: &[i32] = match mv_step {
            1 | 2 => &[FULL_PEL, FULL_PEL / 2, FULL_PEL / 4],
            4 => &[FULL_PEL, FULL_PEL / 2],
            _ => &[FULL_PEL],
        };
        let probe_modes = probe_compound_modes((ref_frame, ref_frame), [first; 2]);
        let base1 = codable(
            self.syntax
                .compound_bases(leaf, &probe_modes)
                .map_err(Into::into),
        )?
        .and_then(|bases| bases[1])
        .unwrap_or(first);
        let mv_rate = self.syntax.mv_rate().map(|(lut, mut ctx)| {
            ctx.is_compound = true;
            ctx.motion_simple = true;
            (lut, ctx)
        });
        let rate_scale = crate::kernels::satd_tile(rect.2, rect.3);
        let mut best_satd_partner: Option<(u64, MotionVector)> = None;
        let mut best = (u64::MAX, first);
        crate::motion_search::one_sided_steps(steps, &mut best, |best, partner| {
            if partner == first {
                return Ok(u64::MAX);
            }
            let lists = [(ref_frame, first), (ref_frame, partner)];
            let Some(satd) = codable(motion.prediction_satd(
                self.syntax,
                &lists,
                InterpolationFilter::EightTap,
                rect,
            ))?
            else {
                return Ok(u64::MAX);
            };
            if satd < single_satd && best_satd_partner.is_none_or(|(best_satd, _)| satd < best_satd)
            {
                best_satd_partner = Some((satd, partner));
            }
            let cost = satd.saturating_add(
                rate_scale.saturating_mul(motion.exact_rate_with(mv_rate, partner, base1)),
            );
            if cost < best.0 {
                *best = (cost, partner);
            }
            Ok(cost)
        })?;
        let Some((best_satd, _)) = best_satd_partner else {
            #[cfg(test)]
            SAME_REF_PARTNER_STATS.set({
                let [accepted, pre_rej, rate_rej] = SAME_REF_PARTNER_STATS.get();
                [accepted, pre_rej + 1, rate_rej]
            });
            return Ok(None);
        };
        let (partner, fallback_satd) = if best.1 != first && best.0 < u64::MAX {
            (best.1, None)
        } else {
            (
                best_satd_partner.unwrap_or((best_satd, first)).1,
                Some(best_satd),
            )
        };
        let compound = InterPrediction::Compound(probe_compound_modes(
            (ref_frame, ref_frame),
            [first, partner],
        ));
        let Some(snapped_compound) = codable(snap_prediction(self.syntax, leaf, compound))? else {
            return Ok(None);
        };
        let Some(mvs) = codable(
            self.syntax
                .inter_mvs(leaf, snapped_compound)
                .map_err(Into::into),
        )?
        else {
            return Ok(None);
        };
        if mvs[0] == mvs[1] {
            #[cfg(test)]
            SAME_REF_PARTNER_STATS.set({
                let [accepted, pre_rej, rate_rej] = SAME_REF_PARTNER_STATS.get();
                [accepted, pre_rej + 1, rate_rej]
            });
            return Ok(None);
        }
        let pair_satd = if mvs == [first, partner]
            && let Some(satd) = fallback_satd
        {
            satd
        } else {
            let Some(satd) = codable(motion.prediction_satd(
                self.syntax,
                &[(ref_frame, mvs[0]), (ref_frame, mvs[1])],
                InterpolationFilter::EightTap,
                rect,
            ))?
            else {
                return Ok(None);
            };
            satd
        };
        let mut compound_sink = RateSink::adapting();
        if codable(
            self.syntax
                .price_inter_modes(leaf, snapped_compound, &mut compound_sink)
                .map_err(Into::into),
        )?
        .is_none()
        {
            return Ok(None);
        }
        let compound_cost =
            pair_satd.saturating_add(motion.satd_bits_cost((rect.2, rect.3), compound_sink.bits));
        let accepted = compound_cost < single_cost;
        #[cfg(test)]
        SAME_REF_PARTNER_STATS.set({
            let [acc, pre_rej, rate_rej] = SAME_REF_PARTNER_STATS.get();
            [
                acc + usize::from(accepted),
                pre_rej,
                rate_rej + usize::from(!accepted),
            ]
        });
        Ok(accepted.then_some(mvs[1]))
    }

    /// Evaluates one `JOINT_NEWMV` trial by snapping its coded list, deriving
    /// both motion vectors, pricing its mode and difference syntax, and adding
    /// its two-vector average SATD; returns `None` if uncodable or if the
    /// derived pair matches `skip_mvs`.
    fn eval_joint_new(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        rect: (usize, usize, usize, usize),
        trial: CompoundModes,
        skip_mvs: Option<[MotionVector; 2]>,
    ) -> Result<Option<(u64, [MotionVector; 2], CompoundModes)>> {
        let Some(InterPrediction::Compound(snapped)) = codable(snap_prediction(
            self.syntax,
            leaf,
            InterPrediction::Compound(trial),
        ))?
        else {
            return Ok(None);
        };
        let prediction = InterPrediction::Compound(snapped);
        let Some(mvs) = codable(self.syntax.inter_mvs(leaf, prediction).map_err(Into::into))?
        else {
            return Ok(None);
        };
        if skip_mvs == Some(mvs) {
            return Ok(None);
        }
        let filter =
            if snapped.optflow || snapped.refinemv || self.coder.opfl_refine_type == REFINE_ALL {
                InterpolationFilter::EightTapSharp
            } else {
                InterpolationFilter::EightTap
            };
        let Some(satd) = codable(motion.prediction_satd(
            self.syntax,
            &[(snapped.refs.0, mvs[0]), (snapped.refs.1, mvs[1])],
            filter,
            rect,
        ))?
        else {
            return Ok(None);
        };
        let mut sink = RateSink::adapting();
        if codable(
            self.syntax
                .price_inter_modes(leaf, prediction, &mut sink)
                .map_err(Into::into),
        )?
        .is_none()
        {
            return Ok(None);
        }
        Ok(Some((
            satd.saturating_add(motion.satd_bits_cost((rect.2, rect.3), sink.bits)),
            mvs,
            snapped,
        )))
    }

    /// Appends `JOINT_NEWMV` trials for `refs` across `0..self.preset.jmvd_scales`,
    /// pre-screening analytic L2 least-squares seeds for each scale (deduplicating
    /// identical resolved vector pairs), refining `scale 0` and the top non-zero
    /// scale via `one_sided_steps([4, 2, 1])`, and retaining both when CWP slack
    /// allows `scale 0 + CWP` to compete cleanly.
    pub(super) fn push_refined_joint_new(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        refs: (usize, usize),
        mvs: [MotionVector; 2],
        trials: &mut Vec<CompoundModes>,
    ) -> Result<()> {
        let base_trial = CompoundModes {
            mode: CompoundMode::JointNew,
            ..probe_compound_modes(refs, mvs)
        };
        let Some(bases) = codable(
            self.syntax
                .compound_bases(leaf, &base_trial)
                .map_err(Into::into),
        )?
        else {
            return Ok(());
        };
        let Some((coded_list, first_dist, second_dist)) = codable(
            self.syntax
                .compound_joint_projection(refs)
                .map_err(Into::into),
        )?
        else {
            return Ok(());
        };
        let Some(base_coded) = bases[coded_list] else {
            return Ok(());
        };
        let zero_trial = CompoundModes {
            jmvd_scale_mode: 0,
            mvs: [base_coded; 2],
            ..base_trial
        };
        let base_other = codable(
            self.syntax
                .inter_mvs(leaf, InterPrediction::Compound(zero_trial))
                .map_err(Into::into),
        )?
        .map_or(mvs[1 - coded_list], |resolved| resolved[1 - coded_list]);
        let rect = leaf_rect(leaf)?;
        let step = self.syntax.mv_step();
        let steps: &[i32] = match step {
            1 => &[4, 2, 1],
            2 => &[4, 2],
            4 => &[4],
            _ => &[],
        };
        let mut seen_mvs: Vec<[MotionVector; 2]> = Vec::new();
        let mut scale0: Option<(u64, [MotionVector; 2], CompoundModes)> = None;
        let mut top_nz: Option<(u64, [MotionVector; 2], CompoundModes)> = None;
        for jmvd_scale_mode in 0..self.preset.jmvd_scales.min(JMVD_SCALE_MODES) {
            let (seed_c, _) = crate::fast_md::analytic_jmvd_seed(
                (first_dist, second_dist),
                (jmvd_scale_mode, false, step),
                (mvs[coded_list], base_coded),
                (mvs[1 - coded_list], base_other),
            );
            let mut initial = CompoundModes {
                jmvd_scale_mode,
                ..base_trial
            };
            initial.mvs[coded_list] = seed_c;
            let Some((cost, cand_mvs, cand_trial)) =
                self.eval_joint_new(leaf, motion, rect, initial, None)?
            else {
                continue;
            };
            if seen_mvs.contains(&cand_mvs) {
                continue;
            }
            seen_mvs.push(cand_mvs);
            if jmvd_scale_mode == 0 {
                scale0 = Some((cost, cand_mvs, cand_trial));
            } else if top_nz.is_none_or(|(best_cost, ..)| cost < best_cost) {
                top_nz = Some((cost, cand_mvs, cand_trial));
            }
        }
        let refine_scale = |this: &mut Self,
                            mut cand: (u64, [MotionVector; 2], CompoundModes),
                            forbid: Option<[MotionVector; 2]>|
         -> Result<(u64, [MotionVector; 2], CompoundModes)> {
            if !steps.is_empty() {
                let mut best = (cand.0, cand.1[coded_list]);
                crate::motion_search::one_sided_steps(steps, &mut best, |best, mv| {
                    let mut probe = cand.2;
                    probe.mvs[coded_list] = mv;
                    let Some((cost, probe_mvs, probe_trial)) =
                        this.eval_joint_new(leaf, motion, rect, probe, Some(cand.1))?
                    else {
                        return Ok(u64::MAX);
                    };
                    if forbid == Some(probe_mvs) {
                        return Ok(u64::MAX);
                    }
                    if cost < best.0 {
                        *best = (cost, probe_mvs[coded_list]);
                        cand = (cost, probe_mvs, probe_trial);
                    }
                    Ok(cost)
                })?;
            }
            Ok(cand)
        };
        let scale0 = scale0.map(|c| refine_scale(self, c, None)).transpose()?;
        let mvs0 = scale0.map(|(_, m, _)| m);
        let top_nz = top_nz.map(|c| refine_scale(self, c, mvs0)).transpose()?;
        let cwp_slack = if self.preset.compound_types >= 2
            && codable(
                self.syntax
                    .compound_types(leaf, base_trial)
                    .map_err(Into::into),
            )?
            .is_some_and(|t| t.cwp.is_some())
        {
            motion.satd_bits_cost((rect.2, rect.3), Bits::whole(4))
        } else {
            0
        };
        if let Some((cost0, mvs0, trial0)) = scale0 {
            trials.push(trial0);
            if let Some((cost_nz, mvs_nz, trial_nz)) = top_nz
                && mvs_nz != mvs0
                && cost_nz < cost0.saturating_add(cwp_slack)
            {
                trials.push(trial_nz);
            }
        } else if let Some((_, _, trial_nz)) = top_nz {
            trials.push(trial_nz);
        }
        Ok(())
    }

    /// Inserts `trial` with derived vectors `mvs` into `ranked` using exact
    /// mode and difference rate: on a matching `(mvs, refs)` entry, replaces
    /// the stored mode when `trial` costs strictly fewer bits; otherwise adds
    /// it ranked by luma SATD plus mode rate.
    pub(super) fn rank_compound_rate_aware(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        trial: CompoundModes,
        mvs: [MotionVector; 2],
        ranked: &mut Vec<(u64, [MotionVector; 2], CompoundModes)>,
        ranked_rates: &mut Vec<(u64, Bits)>,
    ) -> Result<()> {
        let mut sink = RateSink::adapting();
        if codable(
            self.syntax
                .price_inter_modes(leaf, InterPrediction::Compound(trial), &mut sink)
                .map_err(Into::into),
        )?
        .is_none()
        {
            return Ok(());
        }
        let bits = sink.bits;
        let rate_cost = motion.satd_bits_cost(leaf.dimensions()?, bits);
        if let Some(pos) = ranked
            .iter()
            .position(|(_, seen, other)| *seen == mvs && other.refs == trial.refs)
        {
            if self.preset.compound_local_warp
                && ranked[pos].2.mode == CompoundMode::NewNew
                && trial.mode != CompoundMode::NewNew
            {
                return Ok(());
            }
            let use_luma = self.coder.opfl_refine_type == crate::gop::REFINE_ALL
                || (self.preset.implicit_mask
                    && !self.is_interior_unscaled_compound(leaf, motion, trial, mvs)?);
            let (satd, replace) = if use_luma {
                let Some(satd) = self.compound_candidate_satd(leaf, motion, trial, mvs)? else {
                    return Ok(());
                };
                let new_cost = satd.saturating_add(rate_cost);
                (
                    satd,
                    new_cost < ranked[pos].0
                        || (new_cost == ranked[pos].0 && bits < ranked_rates[pos].1),
                )
            } else {
                (ranked_rates[pos].0, bits < ranked_rates[pos].1)
            };
            if replace {
                #[cfg(test)]
                COMPOUND_DEDUP_REPLACED.set({
                    let [total, joint] = COMPOUND_DEDUP_REPLACED.get();
                    let replaced_newnew = ranked[pos].2.mode == CompoundMode::NewNew
                        && trial.mode == CompoundMode::JointNew;
                    [total + 1, joint + usize::from(replaced_newnew)]
                });
                ranked_rates[pos] = (satd, bits);
                ranked[pos] = (satd.saturating_add(rate_cost), mvs, trial);
            }
            return Ok(());
        }
        let Some(satd) = self.compound_candidate_satd(leaf, motion, trial, mvs)? else {
            return Ok(());
        };
        ranked_rates.push((satd, bits));
        ranked.push((satd.saturating_add(rate_cost), mvs, trial));
        Ok(())
    }
}

/// The compound shortlist prices the syntax of this many times as many of
/// its lowest-SATD candidates as it keeps.
const PRICED_COMPOUND_SHARE: usize = 2;
/// A `use_refinemv` variant wins only below this percentage of the cost of
/// the best other variant.
const REFINEMV_MARGIN_PCT: u64 = 97;

/// The shortlist cost `cost` of a compound candidate scaled by the ratio of
/// the blend RD score `best` of its best compound type to that of its average,
/// `average`.
fn scaled_cost(cost: u64, best: i64, average: i64) -> u64 {
    match (u128::try_from(best), u128::try_from(average)) {
        (Ok(best), Ok(average)) if average > 0 => {
            u64::try_from(u128::from(cost) * best / average).unwrap_or(cost)
        }
        _ => cost,
    }
}

impl<'a> TrialCoder<'a, '_> {
    /// Whether `trial` with `mvs` is an unrefined, unscaled translational
    /// average block whose both reference prediction windows lie completely
    /// inside `storage_luma_size()`, guaranteeing uniform `(32, 32)` luma
    /// implicit-mask weights.
    fn is_interior_unscaled_compound(
        &self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        trial: CompoundModes,
        mvs: [MotionVector; 2],
    ) -> Result<bool> {
        if trial.blend != CompoundType::default()
            || trial.optflow
            || trial.refinemv
            || trial.local_warp
            || trial.mode == CompoundMode::GlobalGlobal
            || motion.scaled(trial.refs.0)
            || motion.scaled(trial.refs.1)
        {
            return Ok(false);
        }
        let (left, top, w, h) = leaf_rect(leaf)?;
        let (fw, fh) = self.syntax.storage_luma_size();
        Ok(mvs.into_iter().all(|mv| {
            let x = ((left as i32) * 8 + mv.col) >> 3;
            let y = ((top as i32) * 8 + mv.row) >> 3;
            x >= 0 && y >= 0 && x + w as i32 <= fw as i32 && y + h as i32 <= fh as i32
        }))
    }

    /// Luma SATD of compound candidate `trial` with derived vectors `mvs`
    /// (the decoder's prediction with boundary `preset.implicit_mask` or
    /// `REFINE_ALL` optical flow; fast `prediction_satd` average otherwise).
    pub(super) fn compound_candidate_satd(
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
        if (self.preset.implicit_mask
            && !self.is_interior_unscaled_compound(leaf, motion, trial, mvs)?)
            || refined
        {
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

    /// The motion search of the compounds of `leaf`, `None` where it tries none.
    pub(super) fn compound_motion(&self, leaf: &LeafBlock) -> Result<Option<&'a MotionSearch>> {
        let Some(motion) = self.motion.filter(|_| self.syntax.compound_allowed(leaf)) else {
            return Ok(None);
        };
        let skips = self.preset.compound_candidates == 0
            || (self.preset.compound_skip_sad > 0 && motion.skips_compound(leaf_rect(leaf)?));
        Ok((!skips).then_some(motion))
    }

    /// The `preset.compound_candidates` compound predictions of `leaf` with
    /// the lowest luma SATD (or rate-aware SATD + rate) plus exact syntax rate,
    /// `AMVD` and `FLEX_MVRES` searches, and optional `local_warp` /
    /// `optflow` / `refinemv` / compound-type refinement.
    pub(super) fn compound_candidates(
        &mut self,
        leaf: &LeafBlock,
        searched: &[Option<MotionVector>],
        allowed: u16,
    ) -> Result<Vec<LeafChoice>> {
        let Some(motion) = self.compound_motion(leaf)? else {
            return Ok(Vec::new());
        };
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
                let rect = leaf_rect(leaf)?;
                let area = (rect.2 * rect.3) as u64;
                let best_single = self.same_ref_best_single(leaf, motion, rect, refs.0, first)?;
                let refine_near = best_single.is_some_and(|(_, satd)| satd > (area >> 2));
                let near_list = if refine_near {
                    Some(self.syntax.single_mvs(leaf, refs.0)?)
                } else {
                    None
                };
                let mv_step = self.syntax.mv_step();
                let near_steps: &[i32] = match mv_step {
                    1 | 2 | 4 => &[FULL_PEL, FULL_PEL / 2],
                    _ => &[FULL_PEL],
                };
                let rate_scale = crate::kernels::satd_tile(rect.2, rect.3);
                for drl in 0..self.syntax.drl_count() {
                    let base_nn = modes(CompoundMode::NearNew, [drl, 0], [first; 2]);
                    trials.push(base_nn);
                    if drl < 2
                        && let Some(ref single) = near_list
                        && let Some(&near_mv) = single.near.get(drl)
                        && near_mv != first
                    {
                        let base1 = codable(
                            self.syntax
                                .compound_bases(leaf, &base_nn)
                                .map_err(Into::into),
                        )?
                        .and_then(|b| b[1])
                        .unwrap_or(first);
                        let init_satd = codable(motion.prediction_satd(
                            self.syntax,
                            &[(refs.0, near_mv), (refs.1, first)],
                            InterpolationFilter::EightTap,
                            rect,
                        ))?;
                        if let Some(s0) = init_satd {
                            let mvd_rate = |syntax: &IntraTileSyntax, mv: MotionVector| {
                                let mv_rate = syntax.mv_rate().map(|(lut, mut ctx)| {
                                    ctx.is_compound = true;
                                    ctx.motion_simple = true;
                                    (lut, ctx)
                                });
                                rate_scale
                                    .saturating_mul(motion.exact_rate_with(mv_rate, mv, base1))
                            };
                            let mut best = (s0.saturating_add(mvd_rate(self.syntax, first)), first);
                            crate::motion_search::one_sided_steps(
                                near_steps,
                                &mut best,
                                |best, partner| {
                                    let Some(satd) = codable(motion.prediction_satd(
                                        self.syntax,
                                        &[(refs.0, near_mv), (refs.1, partner)],
                                        InterpolationFilter::EightTap,
                                        rect,
                                    ))?
                                    else {
                                        return Ok(u64::MAX);
                                    };
                                    let cost = satd.saturating_add(mvd_rate(self.syntax, partner));
                                    if cost < best.0 {
                                        *best = (cost, partner);
                                    }
                                    Ok(cost)
                                },
                            )?;
                            if best.1 != first {
                                trials.push(modes(
                                    CompoundMode::NearNew,
                                    [drl, 0],
                                    [first, best.1],
                                ));
                            }
                        }
                    }
                }
                if let Some(partner) =
                    self.same_ref_partner(leaf, motion, refs.0, first, best_single)?
                {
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
        crate::sort_small_by_key(&mut ranked, |&(cost, ..)| cost);
        let dims = leaf.dimensions()?;
        let mut refined_slots = 0usize;
        for idx in 0..ranked.len() {
            if refined_slots >= 3 {
                break;
            }
            let trial = ranked[idx].2;
            if trial.amvd
                || !matches!(
                    trial.mode,
                    CompoundMode::NewNear | CompoundMode::NearNew | CompoundMode::NewNew
                )
            {
                continue;
            }
            refined_slots += 1;
            let mvs = ranked[idx].1;
            let Some(cur_satd) = self.compound_candidate_satd(leaf, motion, trial, mvs)? else {
                continue;
            };
            if let Some((refined_mvs, refined_satd, _)) = crate::fast_md::refine_compound_mvs(
                self.syntax,
                motion,
                leaf,
                trial,
                mvs,
                cur_satd,
            )? {
                let dup = ranked.iter().enumerate().any(|(j, (_, seen, other))| {
                    j != idx
                        && *seen == refined_mvs
                        && other.refs == trial.refs
                        && other.amvd == trial.amvd
                });
                if !dup {
                    let updated = CompoundModes {
                        mvs: refined_mvs,
                        ..trial
                    };
                    let pred = InterPrediction::Compound(updated);
                    if let Some(resolved) =
                        codable(self.syntax.inter_mvs(leaf, pred).map_err(Into::into))?
                    {
                        let cand_satd = self
                            .compound_candidate_satd(leaf, motion, updated, resolved)?
                            .unwrap_or(refined_satd);
                        let cost = if rate_aware {
                            let mut sink = RateSink::adapting();
                            self.syntax.price_inter_modes(leaf, pred, &mut sink)?;
                            cand_satd + motion.satd_bits_cost(dims, sink.bits)
                        } else {
                            cand_satd
                        };
                        if cost < ranked[idx].0 {
                            ranked[idx] = (cost, resolved, updated);
                        }
                    }
                }
            }
        }
        crate::sort_small_by_key(&mut ranked, |&(cost, ..)| cost);
        ranked.truncate(keep * PRICED_COMPOUND_SHARE);
        let mut priced = Vec::with_capacity(ranked.len());
        for (mut cost, _, trial) in ranked {
            if !rate_aware {
                let mut sink = RateSink::adapting();
                self.syntax
                    .price_inter_modes(leaf, InterPrediction::Compound(trial), &mut sink)?;
                cost += motion.satd_bits_cost(dims, sink.bits);
            }
            let optflow_sse = if self.preset.optflow_typed_rank
                && self.coder.opfl_refine_type == crate::gop::REFINE_SWITCHABLE
            {
                match self.switchable_optflow(leaf, motion, trial)? {
                    Some((optflow_cost, sse)) if optflow_cost < cost => {
                        cost = optflow_cost;
                        Some(sse)
                    }
                    _ => None,
                }
            } else {
                None
            };
            let (average, typed) = self.typed_variants(leaf, trial, optflow_sse)?;
            if let Some(best) = typed.iter().map(|&(sse, _)| sse).min() {
                cost = scaled_cost(cost, best, average);
            }
            priced.push((cost, trial, typed));
        }
        crate::sort_small_by_key(&mut priced, |&(cost, ..)| cost);
        priced.truncate(keep);
        let mut out = Vec::with_capacity(priced.len());
        let rect = leaf_rect(leaf)?;
        let area = (dims.0 * dims.1) as u64;
        let mut tried_local_warp = false;
        for (_, trial, typed) in priced {
            if self.preset.compound_local_warp
                && !tried_local_warp
                && trial.mode == CompoundMode::NewNew
            {
                tried_local_warp = true;
                let local = InterPrediction::Compound(CompoundModes {
                    local_warp: true,
                    filter: InterpolationFilter::EightTap,
                    optflow: false,
                    refinemv: false,
                    blend: CompoundType::default(),
                    ..trial
                });
                if codable(self.syntax.inter_mvs(leaf, local).map_err(Into::into))?.is_some()
                    && let Some(avg_satd) = codable(motion.prediction_satd(
                        self.syntax,
                        &[(trial.refs.0, trial.mvs[0]), (trial.refs.1, trial.mvs[1])],
                        InterpolationFilter::EightTap,
                        rect,
                    ))?
                    && avg_satd > (area >> 1)
                    && let Some(local_satd) = luma_prediction_satd(self.syntax, leaf, local)?
                {
                    let mut local_sink = RateSink::adapting();
                    self.syntax
                        .price_inter_modes(leaf, local, &mut local_sink)?;
                    let local_cost = local_satd + motion.satd_bits_cost(dims, local_sink.bits);
                    let plain = InterPrediction::Compound(CompoundModes {
                        blend: CompoundType::default(),
                        ..trial
                    });
                    let mut plain_sink = RateSink::adapting();
                    self.syntax
                        .price_inter_modes(leaf, plain, &mut plain_sink)?;
                    let plain_cost = avg_satd + motion.satd_bits_cost(dims, plain_sink.bits);
                    if local_cost < plain_cost {
                        out.push(LeafChoice::inter(local));
                    }
                }
            }
            let (first, second) = self.refined(leaf, motion, trial, &typed)?;
            #[cfg(test)]
            let forced_only = self.preset.compound_types == FORCED_COMPOUND_TYPES;
            #[cfg(not(test))]
            let forced_only = false;
            if forced_only {
                #[cfg(test)]
                let forced = self.forced_type(leaf, first)?;
                #[cfg(not(test))]
                let forced = first;
                let (trial, prec) = if !forced.amvd
                    && !forced.local_warp
                    && forced.mode.has_newmv()
                    && self.syntax.per_block_mv_precision()
                    && forced.drl[0] == 0
                {
                    let (t, p, ..) = crate::mvd_interp_search::choose_compound_precision(
                        self.syntax,
                        motion,
                        leaf,
                        forced,
                    )?;
                    (t, p)
                } else {
                    (forced, None)
                };
                out.push(LeafChoice::compound_with_prec(
                    InterPrediction::Compound(trial),
                    prec,
                ));
            } else {
                for cand in [Some(first), second].into_iter().flatten() {
                    let (trial, prec) = if !cand.amvd
                        && !cand.local_warp
                        && cand.mode.has_newmv()
                        && self.syntax.per_block_mv_precision()
                        && cand.drl[0] == 0
                    {
                        let (t, p, ..) = crate::mvd_interp_search::choose_compound_precision(
                            self.syntax,
                            motion,
                            leaf,
                            cand,
                        )?;
                        (t, p)
                    } else {
                        (cand, None)
                    };
                    let choice =
                        LeafChoice::compound_with_prec(InterPrediction::Compound(trial), prec);
                    if !out.contains(&choice) {
                        out.push(choice);
                    }
                }
            }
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

    /// Up to two survivors for `trial`: the SATD+rate winner across its
    /// unmasked/refinement and [`Self::typed_variants`] options, plus the best
    /// runner-up from the complementary family (masked vs unmasked/refinement)
    /// when within `1.04x` of the winner's SATD+rate cost.
    fn refined(
        &mut self,
        leaf: &LeafBlock,
        motion: &MotionSearch,
        trial: CompoundModes,
        typed: &[(i64, CompoundModes)],
    ) -> Result<(CompoundModes, Option<CompoundModes>)> {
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
            return Ok((trial, None));
        }
        let dims = leaf.dimensions()?;
        let mut best_unmasked: Option<(u64, CompoundModes, u64, Bits)> = None;
        let mut best_masked: Option<(u64, CompoundModes, u64, Bits)> = None;
        for &variant in &variants[..len] {
            let prediction = InterPrediction::Compound(variant);
            let Some(satd) = luma_prediction_satd(self.syntax, leaf, prediction)? else {
                continue;
            };
            let mut sink = RateSink::adapting();
            self.syntax.price_inter_modes(leaf, prediction, &mut sink)?;
            self.syntax
                .price_interp_filter(leaf, prediction, &mut sink)?;
            let cost = satd + motion.satd_bits_cost(dims, sink.bits);
            let cost = if variant.refinemv {
                cost.saturating_mul(100) / REFINEMV_MARGIN_PCT
            } else {
                cost
            };
            let slot = if matches!(variant.blend, CompoundType::Average { .. }) {
                &mut best_unmasked
            } else {
                &mut best_masked
            };
            if slot.is_none_or(|(best_cost, ..)| cost < best_cost) {
                *slot = Some((cost, variant, satd, sink.bits));
            }
        }
        let (first, second) = match (best_unmasked, best_masked) {
            (Some(u), Some(m)) => {
                let (win, alt) = if m.0 < u.0 { (m, u) } else { (u, m) };
                let second = (alt.0 <= win.0.saturating_mul(104) / 100).then_some(alt);
                (Some(win), second)
            }
            (Some(u), None) => (Some(u), None),
            (None, Some(m)) => (Some(m), None),
            (None, None) => (None, None),
        };
        if let Some((_, v, satd, bits)) = first {
            self.scored
                .push((InterPrediction::Compound(v), None, satd, bits));
        }
        if let Some((_, v, satd, bits)) = second {
            self.scored
                .push((InterPrediction::Compound(v), None, satd, bits));
        }
        Ok((
            first.map_or(trial, |(_, v, ..)| v),
            second.map(|(_, v, ..)| v),
        ))
    }
}

/// Default `NEW_NEWMV` compound modes for probing optical-flow refinement.
fn probe_compound_modes(refs: (usize, usize), mvs: [MotionVector; 2]) -> CompoundModes {
    CompoundModes {
        refs,
        mode: CompoundMode::NewNew,
        drl: [0, 0],
        mvs,
        jmvd_scale_mode: 0,
        amvd: false,
        filter: InterpolationFilter::EightTap,
        optflow: false,
        refinemv: false,
        local_warp: false,
        blend: CompoundType::default(),
    }
}

/// Up to the two closest compound reference pairs that read `use_optflow` on `leaf`.
#[cold]
#[inline(never)]
fn opfl_pairs(syntax: &mut IntraTileSyntax, leaf: &LeafBlock) -> Result<Vec<(usize, usize)>> {
    let mut pairs = Vec::new();
    for pair in syntax.compound_pairs() {
        let trial = probe_compound_modes(pair, [MotionVector::default(); 2]);
        if codable(syntax.compound_refinements(leaf, trial).map_err(Into::into))?
            .is_some_and(|(reads_optflow, ..)| reads_optflow)
        {
            pairs.push(pair);
            if pairs.len() == 2 {
                break;
            }
        }
    }
    Ok(pairs)
}

/// Per-tile § 8.2.6 binary CDF rate estimator (`n = 2`) starting at `2048 / 4096`.
#[derive(Clone, Copy)]
struct OpflSwitchRate {
    p0: u32,
    count: u32,
}

impl Default for OpflSwitchRate {
    fn default() -> Self {
        Self { p0: 2048, count: 0 }
    }
}

impl OpflSwitchRate {
    #[cold]
    #[inline(never)]
    fn record(&mut self, use_optflow: bool) -> Bits {
        let interval = if use_optflow { 4096 - self.p0 } else { self.p0 }.clamp(1, 4095);
        let bits_q8 = (12 << Bits::FRAC_BITS) - crate::rd::log2_q8(interval);
        let rate = 4 + u32::from(self.count > 15) + u32::from(self.count > 31);
        if use_optflow {
            self.p0 -= self.p0 >> rate;
        } else {
            self.p0 += (4096 - self.p0) >> rate;
        }
        self.count = (self.count + 1).min(32);
        Bits(u64::from(bits_q8))
    }
}

/// Collects in-frame `probe4`-sized nodes of `node` on the deterministic sampling grid.
#[cold]
#[inline(never)]
fn collect_probe_nodes(
    syntax: &IntraTileSyntax,
    node: PartitionNode,
    (mi_rows, mi_cols, probe4, step4): (usize, usize, usize, usize),
    out: &mut Vec<PartitionNode>,
) -> Result<()> {
    let (row4, col4) = (node.row4(), node.col4());
    let (w, h) = node.dimensions()?;
    let (w4, h4) = (w / 4, h / 4);
    if row4 >= mi_rows || col4 >= mi_cols {
        return Ok(());
    }
    if w4 <= probe4 && h4 <= probe4 {
        let on_grid = if step4 > probe4 {
            row4 % step4 == 0 && col4 % step4 == 0
        } else {
            (row4 / probe4 + col4 / probe4) % 2 == 0
        };
        if row4 + probe4 <= mi_rows && col4 + probe4 <= mi_cols && on_grid {
            out.push(node);
        }
        return Ok(());
    }
    let partition = if w4 > 16 && w4 == h4 {
        Partition::Split
    } else if h4 >= w4 {
        Partition::Horz
    } else {
        Partition::Vert
    };
    for child in syntax.children(node, partition)? {
        let (cw, ch) = child.dimensions()?;
        let (cw4, ch4) = (cw / 4, ch / 4);
        if step4 > probe4
            && ((cw4 < step4 && child.col4() % step4 != 0)
                || (ch4 < step4 && child.row4() % step4 != 0))
        {
            continue;
        }
        collect_probe_nodes(syntax, child, (mi_rows, mi_cols, probe4, step4), out)?;
    }
    Ok(())
}

/// Luma SSE of the decoder prediction for compound `modes` at `leaf`, `None` if uncodable.
fn prediction_sse(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    modes: CompoundModes,
) -> Result<Option<u64>> {
    let Some(blocks) = codable(
        syntax
            .luma_prediction(leaf, InterPrediction::Compound(modes))
            .map_err(Into::into),
    )?
    else {
        return Ok(None);
    };
    Ok(Some(syntax.samples.blocks_sse(&blocks)?))
}

/// Chooses `opfl_refine_type` (§ 5.18.3.2) for an eligible inter frame with a
/// frame-level probe heuristic: samples bidirectional `NEW_NEWMV` blocks over
/// up to the two closest `use_optflow`-eligible reference pairs with and
/// without optical flow against `source`, and compares `RdCost` across
/// `REFINE_NONE`, `REFINE_SWITCHABLE` (priced by § 8.2.6 per-tile adaptive
/// binary CDF bits), and `REFINE_ALL`.
#[cold]
#[inline(never)]
pub(crate) fn choose_opfl_refine_type(
    sequence: &SequenceHeader,
    core: &FrameHeaderCore,
    references: &EncoderReferences,
    source: &SourceFrame,
    (chroma, bit_depth, qindex): (PixelFormat, BitDepth, u32),
    (preset, context, cancel): (&PresetParams, PresetContext, &crate::cancel::CancelToken),
) -> crate::Result<u8> {
    if core.frame_type == Some(FrameType::Switch)
        || core.inter.is_none()
        || preset.compound_candidates == 0
    {
        return Ok(REFINE_NONE);
    }
    let initial = references
        .frame_start(core)
        .map_err(coding("initial CDFs"))?;
    let lambda = Lambda::from_qindex(qindex, bit_depth)
        .map_err(coding("lambda"))?
        .with_scale_pct(u16::from(preset.lambda_pct));
    let mut padded = None;
    let mut motion = None;
    let mut none_sse = 0u64;
    let mut all_sse = 0u64;
    let mut switch_sse = 0u64;
    let mut switch_bits = Bits(0);
    let mut probed = 0u32;
    let mut eligible_pairs: Option<Vec<(usize, usize)>> = None;
    let mut nodes = Vec::new();
    let mut seeds0 = Vec::new();
    let mut seeds1 = Vec::new();
    for tile in 0..tile_count(core) {
        cancel.check()?;
        let mut tile_rate = OpflSwitchRate::default();
        let mut writer = KeyFrameTileWriter::with_start(sequence, core, references, &initial, tile)
            .map_err(coding("tile setup"))?;
        let (mi_rows, mi_cols) = writer.syntax().mi_dimensions();
        let padded =
            padded.get_or_insert_with(|| Source::for_tile(source, chroma, writer.syntax()));
        let samples = &mut writer.syntax_mut().samples;
        samples.set_source(padded).map_err(coding("tile source"))?;
        if motion.is_none() {
            motion = MotionSearch::new_cached(
                writer.syntax(),
                padded,
                (preset, context),
                lambda,
                Vec::new(),
                Some(references),
            )
            .map_err(coding("motion search"))?;
        }
        let Some(motion_search) = motion.as_ref() else {
            return Ok(REFINE_NONE);
        };
        let probe4 = if mi_rows >= 4 && mi_cols >= 4 { 4 } else { 2 };
        let step4 = if mi_rows.max(mi_cols) >= 64 {
            16
        } else {
            probe4
        };
        writer
            .probe_superblocks(|syntax, root| {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                nodes.clear();
                collect_probe_nodes(syntax, root, (mi_rows, mi_cols, probe4, step4), &mut nodes)?;
                for &node in &nodes {
                    if cancel.is_cancelled() {
                        return Ok(());
                    }
                    let leaf = syntax.leaf(node)?;
                    if !syntax.compound_allowed(&leaf) {
                        continue;
                    }
                    let pairs = if let Some(pairs) = eligible_pairs.as_deref() {
                        pairs
                    } else {
                        let found = opfl_pairs(syntax, &leaf)?;
                        if found.is_empty() {
                            continue;
                        }
                        eligible_pairs.insert(found).as_slice()
                    };
                    let rect = leaf_rect(&leaf)?;
                    let mut best_plain_sse: Option<u64> = None;
                    let mut best_opfl_sse: Option<u64> = None;
                    for &pair in pairs {
                        let near = syntax.near_near_mvs(&leaf, pair)?;
                        seeds0.clear();
                        seeds1.clear();
                        for &(_, mvs) in &near {
                            seeds0.push(mvs[0]);
                            seeds1.push(mvs[1]);
                        }
                        let pred0 = seeds0.first().copied().unwrap_or_default();
                        let pred1 = seeds1.first().copied().unwrap_or_default();
                        let mv0 = motion_search.search(syntax, pair.0, rect, &seeds0, pred0)?;
                        let mv1 = motion_search.search(syntax, pair.1, rect, &seeds1, pred1)?;
                        let base = probe_compound_modes(pair, [mv0, mv1]);
                        let Some(InterPrediction::Compound(plain)) = codable(snap_prediction(
                            syntax,
                            &leaf,
                            InterPrediction::Compound(base),
                        ))?
                        else {
                            continue;
                        };
                        if !codable(
                            syntax
                                .compound_refinements(&leaf, plain)
                                .map_err(Into::into),
                        )?
                        .is_some_and(|(reads_optflow, ..)| reads_optflow)
                        {
                            continue;
                        }
                        let refined = CompoundModes {
                            optflow: true,
                            filter: InterpolationFilter::EightTapSharp,
                            mvs: [
                                motion_search.polish_subpel_filter(
                                    syntax,
                                    pair.0,
                                    rect,
                                    (plain.mvs[0], pred0),
                                    InterpolationFilter::EightTapSharp,
                                    syntax.mv_step(),
                                )?,
                                motion_search.polish_subpel_filter(
                                    syntax,
                                    pair.1,
                                    rect,
                                    (plain.mvs[1], pred1),
                                    InterpolationFilter::EightTapSharp,
                                    syntax.mv_step(),
                                )?,
                            ],
                            ..plain
                        };
                        if let (Some(plain_sse), Some(opfl_sse)) = (
                            prediction_sse(syntax, &leaf, plain)?,
                            prediction_sse(syntax, &leaf, refined)?,
                        ) {
                            best_plain_sse =
                                Some(best_plain_sse.map_or(plain_sse, |b| b.min(plain_sse)));
                            best_opfl_sse =
                                Some(best_opfl_sse.map_or(opfl_sse, |b| b.min(opfl_sse)));
                        }
                    }
                    if let (Some(plain_sse), Some(opfl_sse)) = (best_plain_sse, best_opfl_sse) {
                        none_sse = none_sse.saturating_add(plain_sse);
                        all_sse = all_sse.saturating_add(opfl_sse);
                        switch_sse = switch_sse.saturating_add(plain_sse.min(opfl_sse));
                        switch_bits += tile_rate.record(opfl_sse < plain_sse);
                        probed += 1;
                    }
                }
                Ok(())
            })
            .map_err(coding("OPFL refine choice"))?;
        cancel.check()?;
    }
    if probed == 0 {
        return Ok(REFINE_NONE);
    }
    let none_cost = RdCost {
        distortion: none_sse,
        rate: Bits::whole(2),
    }
    .cost(lambda);
    let all_cost = RdCost {
        distortion: all_sse,
        rate: Bits::whole(2),
    }
    .cost(lambda);
    let switch_cost = RdCost {
        distortion: switch_sse,
        rate: Bits::whole(1) + switch_bits,
    }
    .cost(lambda);
    if none_cost <= all_cost && none_cost <= switch_cost {
        Ok(REFINE_NONE)
    } else if all_cost <= switch_cost {
        Ok(REFINE_ALL)
    } else {
        Ok(REFINE_SWITCHABLE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opfl_switch_rate_adapts_under_skew_and_charges_small_samples() {
        let sum = |decisions: &[bool]| {
            let mut rate = OpflSwitchRate::default();
            decisions
                .iter()
                .fold(Bits(0), |acc, &d| acc + rate.record(d))
        };
        let four_mixed = sum(&[true, true, true, false]).0;
        assert!(
            four_mixed >= 4 * 256,
            "unadapted 4-block surprise should cost >= 4 bits, got {four_mixed}"
        );
        let alt64 = sum(&(0..64).map(|i| i % 2 == 0).collect::<Vec<_>>()).0;
        let skew64 = sum(&(0..64).map(|i| i % 16 != 0).collect::<Vec<_>>()).0;
        assert!(
            skew64 * 2 < alt64,
            "adapted 15/16 skew ({skew64}) should cost < half of alternating ({alt64})"
        );
    }
}
