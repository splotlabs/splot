// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Deblocking parameter search (§ 5.18.5.2, § 7.17) over exact single-plane
//! visible SSE.

use splot_core::headers::frame::FrameType;
use splot_decode::codec_shared::filters::deblock::{DeblockFactsCache, DeblockPassScratch};

use super::samples::SinglePlaneScratch;
use super::{PLANES, Search, Stage, map_tiles};
#[cfg(test)]
use super::{record_trial, record_worker_trial};
use crate::error::Result;
use crate::headers::FrameFilterParams;
use crate::preset::PresetParams;
use crate::rd::{Bits, Lambda, RdCost};

type DeblockJob = (usize, Option<i32>, Option<i32>);

impl Search<'_> {
    /// Runs `jobs` (`(plane, pass0_delta, pass1_delta)`) in parallel over
    /// `self.pool` using isolated per-worker scratch, returning `(pass0_sse,
    /// final_sse)` per job.
    fn run_deblock_jobs(
        &self,
        facts: &DeblockFactsCache,
        jobs: Vec<DeblockJob>,
        cached_pass0: Option<&SinglePlaneScratch>,
    ) -> Result<Vec<(u64, u64)>> {
        map_tiles(self.pool, jobs, |(plane, pass0, pass1)| {
            #[cfg(test)]
            {
                record_worker_trial(self.trial_counts.as_ref(), |c| &c.deblock);
                record_trial(self.trial_counts.as_ref(), |c| &c.deblock_total);
            }
            self.cancel.check()?;
            let mut scratch = DeblockPassScratch::default();
            let mut buf = self.frames.new_plane_scratch();
            match (pass0, pass1) {
                (Some(dv), Some(dh)) => {
                    if let Some(yv) = cached_pass0 {
                        let (sse, _) = self.frames.deblock_plane_sse(
                            self.first_pass,
                            facts,
                            &mut scratch,
                            &mut buf,
                            plane,
                            1,
                            Some(yv),
                            dh,
                            false,
                        )?;
                        Ok((0, sse))
                    } else {
                        let (v_sse, yv) = self.frames.deblock_plane_sse(
                            self.first_pass,
                            facts,
                            &mut scratch,
                            &mut buf,
                            plane,
                            0,
                            None,
                            dv,
                            true,
                        )?;
                        let (vh_sse, _) = self.frames.deblock_plane_sse(
                            self.first_pass,
                            facts,
                            &mut scratch,
                            &mut buf,
                            plane,
                            1,
                            yv.as_ref(),
                            dh,
                            false,
                        )?;
                        Ok((v_sse, vh_sse))
                    }
                }
                (Some(dv), None) => {
                    let (v_sse, _) = self.frames.deblock_plane_sse(
                        self.first_pass,
                        facts,
                        &mut scratch,
                        &mut buf,
                        plane,
                        0,
                        None,
                        dv,
                        false,
                    )?;
                    Ok((v_sse, v_sse))
                }
                (None, Some(dh)) => {
                    let (h_sse, _) = self.frames.deblock_plane_sse(
                        self.first_pass,
                        facts,
                        &mut scratch,
                        &mut buf,
                        plane,
                        1,
                        None,
                        dh,
                        false,
                    )?;
                    Ok((0, h_sse))
                }
                (None, None) => Ok((0, 0)),
            }
        })
    }

    /// Searches per-plane `apply_deblocking_filter`, `df_delta_q`, optional H/V
    /// luma split, and RD-priced `allow_df_sub_pu` using exact single-plane
    /// visible SSE.
    #[inline(never)]
    pub(super) fn deblocking(&mut self, preset: &PresetParams) -> Result<FrameFilterParams> {
        let chroma = self.has_chroma();
        let on = FrameFilterParams {
            deblocking: [true, true, chroma, chroma],
            ..FrameFilterParams::default()
        };
        let has_sub_pu = self.seq.inter.enable_df_sub_pu
            && self.first_pass.frame_type == Some(FrameType::Inter)
            && self.recorder.has_sub_pu_edges();
        if preset.loop_filter_search == 0 || self.fast_level >= 3 {
            return Ok(FrameFilterParams {
                deblocking_sub_pu: has_sub_pu,
                ..on
            });
        }
        let bits = u32::from(self.seq.filter.df_par_bits_minus_2) + 2;
        let levels = [0, 3, 5, usize::MAX][usize::from(preset.loop_filter_search).min(3)];
        let bracketed = bits >= 4 && levels > 8;
        let initial_ladder: Vec<i32> = if bracketed {
            coarse_deblock_ladder(bits)
        } else {
            deblock_ladder(bits).take(levels).collect()
        };
        let off_vec = self.frames.sse(Stage::Recon, &PLANES);
        let off: [u64; 3] = core::array::from_fn(|plane| off_vec[plane]);
        let fmt = self.info.pixel_format();
        let chroma_lambda = self.lambda.for_chroma(
            preset.chroma_lambda_pct,
            fmt.subsampling_x(),
            fmt.subsampling_y(),
        );
        let facts = self.frames.prepare_deblock(self.first_pass, false)?;

        let plane_count = if chroma { 3 } else { 1 };
        let mut jobs = Vec::with_capacity(plane_count * initial_ladder.len());
        for plane in 0..plane_count {
            for &d in &initial_ladder {
                jobs.push((plane, Some(d), Some(d)));
            }
        }
        let results = self.run_deblock_jobs(&facts, jobs, None)?;
        let mut y_v_sse = Vec::with_capacity(initial_ladder.len() + 4);
        let mut ladder_deltas = initial_ladder.clone();
        let mut ladder_sse: Vec<[u64; 3]> = vec![[0; 3]; initial_ladder.len()];
        for (idx, &(v_sse, vh_sse)) in results.iter().enumerate() {
            let plane = idx / initial_ladder.len();
            let d_idx = idx % initial_ladder.len();
            if plane == 0 {
                y_v_sse.push((initial_ladder[d_idx], v_sse));
            }
            ladder_sse[d_idx][plane] = vh_sse;
        }

        if bracketed {
            let best_plane_delta = |plane: usize| -> i32 {
                let l = if plane == 0 {
                    self.lambda
                } else {
                    chroma_lambda
                };
                ladder_deltas
                    .iter()
                    .zip(&ladder_sse)
                    .min_by_key(|&(&d, sse)| {
                        let cost = if preset.deblock_rd {
                            RdCost {
                                distortion: sse[plane],
                                rate: Bits::whole(if d == 0 { 0 } else { bits }),
                            }
                            .cost(l)
                        } else {
                            u128::from(sse[plane])
                        };
                        (cost, d.abs(), d < 0)
                    })
                    .map_or(0, |(&d, _)| d)
            };
            let mut refine_deltas = Vec::new();
            for plane in 0..plane_count {
                for d in refine_deblock_deltas(best_plane_delta(plane), bits, &ladder_deltas) {
                    if !refine_deltas.contains(&d) {
                        refine_deltas.push(d);
                    }
                }
            }
            if !refine_deltas.is_empty() {
                let mut ref_jobs = Vec::with_capacity(plane_count * refine_deltas.len());
                for plane in 0..plane_count {
                    for &d in &refine_deltas {
                        ref_jobs.push((plane, Some(d), Some(d)));
                    }
                }
                let ref_res = self.run_deblock_jobs(&facts, ref_jobs, None)?;
                let base_idx = ladder_deltas.len();
                ladder_deltas.extend(&refine_deltas);
                ladder_sse.resize(ladder_deltas.len(), [0; 3]);
                for (idx, &(v_sse, vh_sse)) in ref_res.iter().enumerate() {
                    let plane = idx / refine_deltas.len();
                    let d_idx = base_idx + (idx % refine_deltas.len());
                    if plane == 0 {
                        y_v_sse.push((refine_deltas[idx % refine_deltas.len()], v_sse));
                    }
                    ladder_sse[d_idx][plane] = vh_sse;
                }
                let mut order: Vec<usize> = (0..ladder_deltas.len()).collect();
                crate::sort_small_by_key(&mut order, |&i| {
                    (ladder_deltas[i].abs(), ladder_deltas[i] < 0)
                });
                ladder_deltas = order.iter().map(|&i| ladder_deltas[i]).collect();
                ladder_sse = order.iter().map(|&i| ladder_sse[i]).collect();
            }
        }

        let ladder_vecs: Vec<Vec<u64>> = ladder_sse.iter().map(|s| s.to_vec()).collect();
        let (u_if_on, v_if_on) = if preset.deblock_rd {
            (
                pick_chroma_rd(
                    &off,
                    &ladder_deltas,
                    &ladder_vecs,
                    1,
                    chroma,
                    bits,
                    chroma_lambda,
                ),
                pick_chroma_rd(
                    &off,
                    &ladder_deltas,
                    &ladder_vecs,
                    2,
                    chroma,
                    bits,
                    chroma_lambda,
                ),
            )
        } else {
            (
                pick_chroma_sse(&off, &ladder_deltas, &ladder_vecs, 1, chroma),
                pick_chroma_sse(&off, &ladder_deltas, &ladder_vecs, 2, chroma),
            )
        };

        let (mut planes, mut plane_sse) = if preset.deblock_rd {
            choose_deblock_planes_rd(
                &off,
                &ladder_deltas,
                &ladder_vecs,
                (chroma, bits),
                (self.lambda, chroma_lambda),
            )
        } else {
            let mut best: [(u64, Option<i32>); 3] =
                core::array::from_fn(|plane| (off[plane], None));
            for (&delta, sse) in ladder_deltas.iter().zip(&ladder_sse) {
                for (best, &s) in best.iter_mut().zip(sse) {
                    if s < best.0 {
                        *best = (s, Some(delta));
                    }
                }
            }
            let [luma, u, v] = best.map(|(_, delta)| delta);
            let planes = [luma, luma, luma.and(u), luma.and(v)];
            let plane_sse = if luma.is_some() {
                best.map(|(sse, _)| sse)
            } else {
                off
            };
            (planes, plane_sse)
        };

        let score_planes =
            |luma_sse: u64, trial: [Option<i32>; 4]| -> ([Option<i32>; 4], [u64; 3], u128) {
                let luma_on = trial[0].is_some() || trial[1].is_some();
                let resolved = if luma_on {
                    [trial[0], trial[1], u_if_on.0, v_if_on.0]
                } else {
                    [None; 4]
                };
                let sse = if luma_on {
                    [luma_sse, u_if_on.1, v_if_on.1]
                } else {
                    off
                };
                let cost = frame_deblock_cost(
                    preset.deblock_rd,
                    sse,
                    resolved,
                    (chroma, bits),
                    (self.lambda, chroma_lambda),
                );
                (resolved, sse, cost)
            };

        if preset.deblock_luma_split && self.fast_level < 2 {
            let mut best_cost = frame_deblock_cost(
                preset.deblock_rd,
                plane_sse,
                planes,
                (chroma, bits),
                (self.lambda, chroma_lambda),
            );
            let dh_fixed = planes[1];
            if dh_fixed.is_none() {
                if bracketed {
                    let best_v = y_v_sse
                        .iter()
                        .min_by_key(|&&(d, s)| {
                            let c = score_planes(s, [Some(d), None, None, None]).2;
                            (c, d.abs(), d < 0)
                        })
                        .map(|&(d, _)| d);
                    if let Some(bv) = best_v {
                        let tested: Vec<i32> = y_v_sse.iter().map(|&(d, _)| d).collect();
                        let ref_d = refine_deblock_deltas(bv, bits, &tested);
                        if !ref_d.is_empty() {
                            let jobs = ref_d.iter().map(|&d| (0, Some(d), None)).collect();
                            let res = self.run_deblock_jobs(&facts, jobs, None)?;
                            for (&d, &(v_sse, _)) in ref_d.iter().zip(&res) {
                                y_v_sse.push((d, v_sse));
                            }
                        }
                    }
                }
                crate::sort_small_by_key(&mut y_v_sse, |&(d, _)| (d.abs(), d < 0));
                for &(dv, v_sse) in &y_v_sse {
                    let (cand, sse, cost) = score_planes(v_sse, [Some(dv), None, None, None]);
                    if cost < best_cost {
                        (planes, plane_sse, best_cost) = (cand, sse, cost);
                    }
                }
            } else {
                let mut v_cands: Vec<Option<i32>> = core::iter::once(None)
                    .chain(ladder_deltas.iter().copied().map(Some))
                    .filter(|&d| d != planes[0])
                    .collect();
                let jobs: Vec<DeblockJob> = v_cands.iter().map(|&d| (0, d, dh_fixed)).collect();
                let res = self.run_deblock_jobs(&facts, jobs, None)?;
                let mut evals: Vec<(Option<i32>, u64)> = v_cands
                    .drain(..)
                    .zip(res.into_iter().map(|r| r.1))
                    .collect();
                if bracketed
                    && let Some(Some(bv)) = evals
                        .iter()
                        .filter_map(|&(d, s)| {
                            d.map(|dv| (dv, score_planes(s, [Some(dv), dh_fixed, None, None]).2))
                        })
                        .min_by_key(|&(d, c)| (c, d.abs(), d < 0))
                        .map(|(d, _)| Some(d))
                {
                    let tested: Vec<i32> = evals.iter().filter_map(|&(d, _)| d).collect();
                    let ref_d = refine_deblock_deltas(bv, bits, &tested);
                    if !ref_d.is_empty() {
                        let jobs = ref_d.iter().map(|&d| (0, Some(d), dh_fixed)).collect();
                        let res = self.run_deblock_jobs(&facts, jobs, None)?;
                        for (&d, &(_, s)) in ref_d.iter().zip(&res) {
                            evals.push((Some(d), s));
                        }
                    }
                }
                for (dv, s) in evals {
                    let (cand, sse, cost) = score_planes(s, [dv, dh_fixed, None, None]);
                    if cost < best_cost {
                        (planes, plane_sse, best_cost) = (cand, sse, cost);
                    }
                }
            }

            let dv_fixed = planes[0];
            if let Some(dv) = dv_fixed {
                let mut local_scratch = DeblockPassScratch::default();
                let mut local_buf = self.frames.new_plane_scratch();
                let (yv_only_sse, cached_yv) = self.frames.deblock_plane_sse(
                    self.first_pass,
                    &facts,
                    &mut local_scratch,
                    &mut local_buf,
                    0,
                    0,
                    None,
                    dv,
                    true,
                )?;
                let (cand, sse, cost) = score_planes(yv_only_sse, [Some(dv), None, None, None]);
                if cost < best_cost {
                    (planes, plane_sse, best_cost) = (cand, sse, cost);
                }
                let h_cands: Vec<i32> = ladder_deltas
                    .iter()
                    .copied()
                    .filter(|&d| Some(d) != planes[1])
                    .collect();
                let jobs: Vec<DeblockJob> =
                    h_cands.iter().map(|&d| (0, Some(dv), Some(d))).collect();
                let res = self.run_deblock_jobs(&facts, jobs, cached_yv.as_ref())?;
                let mut evals: Vec<(i32, u64)> = h_cands
                    .into_iter()
                    .zip(res.into_iter().map(|r| r.1))
                    .collect();
                if bracketed
                    && let Some(bh) = evals
                        .iter()
                        .min_by_key(|&&(d, s)| {
                            (
                                score_planes(s, [Some(dv), Some(d), None, None]).2,
                                d.abs(),
                                d < 0,
                            )
                        })
                        .map(|&(d, _)| d)
                {
                    let tested: Vec<i32> = evals.iter().map(|&(d, _)| d).collect();
                    let ref_d = refine_deblock_deltas(bh, bits, &tested);
                    if !ref_d.is_empty() {
                        let jobs = ref_d.iter().map(|&d| (0, Some(dv), Some(d))).collect();
                        let res = self.run_deblock_jobs(&facts, jobs, cached_yv.as_ref())?;
                        for (&d, &(_, s)) in ref_d.iter().zip(&res) {
                            evals.push((d, s));
                        }
                    }
                }
                crate::sort_small_by_key(&mut evals, |&(d, _)| (d.abs(), d < 0));
                for (dh, s) in evals {
                    let (cand, sse, cost) = score_planes(s, [Some(dv), Some(dh), None, None]);
                    if cost < best_cost {
                        (planes, plane_sse, best_cost) = (cand, sse, cost);
                    }
                }
            } else {
                let h_cands: Vec<i32> = ladder_deltas
                    .iter()
                    .copied()
                    .filter(|&d| Some(d) != planes[1])
                    .collect();
                let jobs: Vec<DeblockJob> = h_cands.iter().map(|&d| (0, None, Some(d))).collect();
                let res = self.run_deblock_jobs(&facts, jobs, None)?;
                let mut evals: Vec<(i32, u64)> = h_cands
                    .into_iter()
                    .zip(res.into_iter().map(|r| r.1))
                    .collect();
                if bracketed
                    && let Some(bh) = evals
                        .iter()
                        .min_by_key(|&&(d, s)| {
                            (
                                score_planes(s, [None, Some(d), None, None]).2,
                                d.abs(),
                                d < 0,
                            )
                        })
                        .map(|&(d, _)| d)
                {
                    let tested: Vec<i32> = evals.iter().map(|&(d, _)| d).collect();
                    let ref_d = refine_deblock_deltas(bh, bits, &tested);
                    if !ref_d.is_empty() {
                        let jobs = ref_d.iter().map(|&d| (0, None, Some(d))).collect();
                        let res = self.run_deblock_jobs(&facts, jobs, None)?;
                        for (&d, &(_, s)) in ref_d.iter().zip(&res) {
                            evals.push((d, s));
                        }
                    }
                }
                crate::sort_small_by_key(&mut evals, |&(d, _)| (d.abs(), d < 0));
                for (dh, s) in evals {
                    let (cand, sse, cost) = score_planes(s, [None, Some(dh), None, None]);
                    if cost < best_cost {
                        (planes, plane_sse, best_cost) = (cand, sse, cost);
                    }
                }
            }
        }

        let mut params = params_of(planes);
        if has_sub_pu && params.deblocking != [false; 4] {
            let facts_sub = self.frames.prepare_deblock(self.first_pass, true)?;
            let half = 1i32 << (bits - 1);
            let clamp_shifts = |d: i32| -> Vec<i32> {
                let mut v = Vec::with_capacity(3);
                for s in [0, 1, -1] {
                    let c = (d + s).clamp(-half, half - 1);
                    if !v.contains(&c) {
                        v.push(c);
                    }
                }
                v
            };
            let mut sub_planes = planes;
            let mut sub_sse = plane_sse;
            if !preset.deblock_luma_split && planes[0].is_some() && planes[0] == planes[1] {
                if let Some(d0) = planes[0] {
                    let cands = clamp_shifts(d0);
                    let jobs = cands.iter().map(|&d| (0, Some(d), Some(d))).collect();
                    let res = self.run_deblock_jobs(&facts_sub, jobs, None)?;
                    if let Some((best_d, best_s)) = cands
                        .into_iter()
                        .zip(res.into_iter().map(|r| r.1))
                        .min_by_key(|&(d, s)| {
                            let p = [Some(d), Some(d), planes[2], planes[3]];
                            let c = if preset.deblock_rd {
                                RdCost {
                                    distortion: s,
                                    rate: Bits::whole(deblocking_header_bits(p, chroma, bits)),
                                }
                                .cost(self.lambda)
                            } else {
                                u128::from(s)
                            };
                            (c, d.abs(), d < 0)
                        })
                    {
                        sub_planes[0] = Some(best_d);
                        sub_planes[1] = Some(best_d);
                        sub_sse[0] = best_s;
                    }
                }
            } else {
                if let Some(d0) = planes[0] {
                    let cands = clamp_shifts(d0);
                    let jobs = cands.iter().map(|&d| (0, Some(d), planes[1])).collect();
                    let res = self.run_deblock_jobs(&facts_sub, jobs, None)?;
                    if let Some((best_d, best_s)) = cands
                        .into_iter()
                        .zip(res.into_iter().map(|r| r.1))
                        .min_by_key(|&(d, s)| {
                            let p = [Some(d), planes[1], planes[2], planes[3]];
                            let c = if preset.deblock_rd {
                                RdCost {
                                    distortion: s,
                                    rate: Bits::whole(deblocking_header_bits(p, chroma, bits)),
                                }
                                .cost(self.lambda)
                            } else {
                                u128::from(s)
                            };
                            (c, d.abs(), d < 0)
                        })
                    {
                        sub_planes[0] = Some(best_d);
                        sub_sse[0] = best_s;
                    }
                }
                if let Some(d1) = planes[1] {
                    let cands = clamp_shifts(d1);
                    let cached_yv = if let Some(dv) = sub_planes[0] {
                        let mut scratch = DeblockPassScratch::default();
                        let mut buf = self.frames.new_plane_scratch();
                        self.frames
                            .deblock_plane_sse(
                                self.first_pass,
                                &facts_sub,
                                &mut scratch,
                                &mut buf,
                                0,
                                0,
                                None,
                                dv,
                                true,
                            )?
                            .1
                    } else {
                        None
                    };
                    let jobs = cands.iter().map(|&d| (0, sub_planes[0], Some(d))).collect();
                    let res = self.run_deblock_jobs(&facts_sub, jobs, cached_yv.as_ref())?;
                    if let Some((best_d, best_s)) = cands
                        .into_iter()
                        .zip(res.into_iter().map(|r| r.1))
                        .min_by_key(|&(d, s)| {
                            let p = [sub_planes[0], Some(d), planes[2], planes[3]];
                            let c = if preset.deblock_rd {
                                RdCost {
                                    distortion: s,
                                    rate: Bits::whole(deblocking_header_bits(p, chroma, bits)),
                                }
                                .cost(self.lambda)
                            } else {
                                u128::from(s)
                            };
                            (c, d.abs(), d < 0)
                        })
                    {
                        sub_planes[1] = Some(best_d);
                        sub_sse[0] = best_s;
                    }
                }
            }
            for p in 1..plane_count {
                if let Some(dc) = planes[p + 1] {
                    let cands = clamp_shifts(dc);
                    let jobs = cands.iter().map(|&d| (p, Some(d), Some(d))).collect();
                    let res = self.run_deblock_jobs(&facts_sub, jobs, None)?;
                    if let Some((best_d, best_s)) = cands
                        .into_iter()
                        .zip(res.into_iter().map(|r| r.1))
                        .min_by_key(|&(d, s)| {
                            let c = if preset.deblock_rd {
                                RdCost {
                                    distortion: s,
                                    rate: Bits::whole(if d == 0 { 0 } else { bits }),
                                }
                                .weighted(chroma_lambda, self.lambda)
                                .cost(self.lambda)
                            } else {
                                u128::from(s)
                            };
                            (c, d.abs(), d < 0)
                        })
                    {
                        sub_planes[p + 1] = Some(best_d);
                        sub_sse[p] = best_s;
                    }
                }
            }
            let off_cost = frame_deblock_cost(
                preset.deblock_rd,
                plane_sse,
                planes,
                (chroma, bits),
                (self.lambda, chroma_lambda),
            );
            let sub_cost = frame_deblock_cost(
                preset.deblock_rd,
                sub_sse,
                sub_planes,
                (chroma, bits),
                (self.lambda, chroma_lambda),
            );
            let wins = if preset.deblock_rd {
                let one_bit = RdCost {
                    distortion: 0,
                    rate: Bits::whole(1),
                }
                .cost(self.lambda);
                sub_cost.saturating_add(one_bit) < off_cost
            } else {
                sub_cost < off_cost
            };
            if wins {
                params = FrameFilterParams {
                    deblocking_sub_pu: true,
                    ..params_of(sub_planes)
                };
            }
        }
        Ok(params)
    }
}

fn params_of(planes: [Option<i32>; 4]) -> FrameFilterParams {
    FrameFilterParams {
        deblocking: planes.map(|delta| delta.is_some()),
        deblocking_delta_q: planes.map(|delta| delta.unwrap_or(0)),
        ..FrameFilterParams::default()
    }
}

fn frame_deblock_cost(
    deblock_rd: bool,
    sse: [u64; 3],
    planes: [Option<i32>; 4],
    (has_chroma, bits): (bool, u32),
    (luma_lambda, chroma_lambda): (Lambda, Lambda),
) -> u128 {
    if !deblock_rd {
        return u128::from(sse[0].saturating_add(sse[1]).saturating_add(sse[2]));
    }
    let u_w = if has_chroma {
        RdCost {
            distortion: sse[1],
            rate: Bits(0),
        }
        .weighted(chroma_lambda, luma_lambda)
        .distortion
    } else {
        0
    };
    let v_w = if has_chroma {
        RdCost {
            distortion: sse[2],
            rate: Bits(0),
        }
        .weighted(chroma_lambda, luma_lambda)
        .distortion
    } else {
        0
    };
    RdCost {
        distortion: sse[0].saturating_add(u_w).saturating_add(v_w),
        rate: Bits::whole(deblocking_header_bits(planes, has_chroma, bits)),
    }
    .cost(luma_lambda)
}

fn pick_chroma_rd(
    off: &[u64; 3],
    ladder: &[i32],
    ladder_sse: &[Vec<u64>],
    plane: usize,
    has_chroma: bool,
    bits: u32,
    chroma_lambda: Lambda,
) -> (Option<i32>, u64) {
    if !has_chroma {
        return (None, off[plane]);
    }
    let rd = |distortion: u64, hbits: u32| {
        RdCost {
            distortion,
            rate: Bits::whole(hbits),
        }
        .cost(chroma_lambda)
    };
    let mut best = (rd(off[plane], 0), None, off[plane]);
    for (&d, sse) in ladder.iter().zip(ladder_sse) {
        let cost = rd(sse[plane], 1 + if d == 0 { 0 } else { bits });
        if cost < best.0 {
            best = (cost, Some(d), sse[plane]);
        }
    }
    (best.1, best.2)
}

fn pick_chroma_sse(
    off: &[u64; 3],
    ladder: &[i32],
    ladder_sse: &[Vec<u64>],
    plane: usize,
    has_chroma: bool,
) -> (Option<i32>, u64) {
    if !has_chroma {
        return (None, off[plane]);
    }
    let mut best = (None, off[plane]);
    for (&d, sse) in ladder.iter().zip(ladder_sse) {
        if sse[plane] < best.1 {
            best = (Some(d), sse[plane]);
        }
    }
    best
}

fn coarse_deblock_ladder(bits: u32) -> Vec<i32> {
    let half = 1i32 << (bits - 1);
    let mut out = Vec::with_capacity(11);
    for &d in &[0, 1, -1, 2, -2, 4, -4, 8, -8, 12, -12] {
        if (-half..half).contains(&d) && (bits >= 5 || d.abs() <= 8) {
            out.push(d);
        }
    }
    out
}

fn refine_deblock_deltas(best: i32, bits: u32, tested: &[i32]) -> Vec<i32> {
    let half = 1i32 << (bits - 1);
    let offsets: &[i32] = if best.abs() >= 4 {
        &[1, -1, 2, -2]
    } else {
        &[1, -1]
    };
    offsets
        .iter()
        .map(|&s| best + s)
        .filter(|d| (-half..half).contains(d) && !tested.contains(d))
        .collect()
}

/// `DfDeltaQ` values of `f(bits)` (§ 5.18.5.2) in the order the search tries
/// them: `0`, then by |offset|, the positive one first.
pub(super) fn deblock_ladder(bits: u32) -> impl Iterator<Item = i32> {
    let half = 1i32 << (bits - 1);
    core::iter::once(0)
        .chain((1..=half).flat_map(|k| [k, -k]))
        .filter(move |delta| (-half..half).contains(delta))
}

/// Exact § 5.18.5.2 header bits of `planes` (`[luma_v, luma_h, u, v]`),
/// excluding the frame-constant `allow_df_sub_pu` flag.
pub(super) fn deblocking_header_bits(planes: [Option<i32>; 4], has_chroma: bool, bits: u32) -> u32 {
    let luma_on = planes[0].is_some() || planes[1].is_some();
    let mut total = 2 + if has_chroma && luma_on { 2 } else { 0 };
    let d0 = planes[0].unwrap_or(0);
    for (i, plane) in planes.into_iter().enumerate() {
        if let Some(d) = plane {
            let inferred = if i == 1 { d0 } else { 0 };
            total += 1 + if d != inferred { bits } else { 0 };
        }
    }
    total
}

/// Selects `[luma_v, luma_h, u, v]` minimizing chroma-weighted 3-plane SSE plus
/// exact § 5.18.5.2 header bits at `(luma_lambda, chroma_lambda)`.
#[inline(never)]
pub(super) fn choose_deblock_planes_rd(
    off: &[u64; 3],
    ladder: &[i32],
    ladder_sse: &[Vec<u64>],
    (has_chroma, bits): (bool, u32),
    (luma_lambda, chroma_lambda): (Lambda, Lambda),
) -> ([Option<i32>; 4], [u64; 3]) {
    let rd_luma = |distortion: u64, hbits: u32| {
        RdCost {
            distortion,
            rate: Bits::whole(hbits),
        }
        .cost(luma_lambda)
    };
    let Some((luma_delta, luma_sse)) = ladder
        .iter()
        .zip(ladder_sse)
        .min_by_key(|&(&d, sse)| rd_luma(sse[0], if d == 0 { 0 } else { bits }))
        .map(|(&d, sse)| (d, sse[0]))
    else {
        return ([None; 4], *off);
    };
    let (u_opt, u_sse) =
        pick_chroma_rd(off, ladder, ladder_sse, 1, has_chroma, bits, chroma_lambda);
    let (v_opt, v_sse) =
        pick_chroma_rd(off, ladder, ladder_sse, 2, has_chroma, bits, chroma_lambda);
    let on_planes = [Some(luma_delta), Some(luma_delta), u_opt, v_opt];
    let on_sse = [luma_sse, u_sse, v_sse];
    let off_cost = frame_deblock_cost(
        true,
        *off,
        [None; 4],
        (has_chroma, bits),
        (luma_lambda, chroma_lambda),
    );
    let on_cost = frame_deblock_cost(
        true,
        on_sse,
        on_planes,
        (has_chroma, bits),
        (luma_lambda, chroma_lambda),
    );
    if on_cost < off_cost {
        (on_planes, on_sse)
    } else {
        ([None; 4], *off)
    }
}
