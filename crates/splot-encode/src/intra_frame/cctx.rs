// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Cross-chroma transform (`CCTX`, § 5.20.7.27) pair coding and two-stage
//! 6-angle joint RD search.

use splot_recon::CCTX_MTX;

use crate::encoder_syntax::{IntraTileSyntax, TransformBlock, tx_log2};
use crate::fast_md::kernel_gain_bounds;
use crate::kernels::rdoq::{Coded, CoeffRates, raster_end};
use crate::kernels::{CctxPlaneProxy, kernels};
use crate::rd::coeff_rate::{CdfCoeffRates, RateSink, block_rate};
use crate::rd::{Bits, Lambda, RdCost, qindex_8bit, row_costs, symbol_cost_n};
use crate::tile_writer::coeffs::{eob, write_symbol};
use crate::tile_writer::{ResidualCoder, TileWriterError, TransformDecision};

#[cfg(test)]
use super::CCTX_LATER_ROTATIONS;
use super::{SourceResidualCoder, kernel};

type RotatedPair = (Vec<i32>, Vec<i32>, u8, [Option<Coded>; 2], u64);

impl SourceResidualCoder<'_> {
    #[must_use]
    pub(crate) fn chroma_lambda(&self) -> Lambda {
        let (sx, sy) = self.subsampling;
        self.lambda.for_chroma_at_q8(
            self.preset.chroma_lambda_pct,
            sx,
            sy,
            qindex_8bit(self.qindex, self.bit_depth),
        )
    }

    /// Both blocks coded plainly, or with the best Stage 0/1/2 CCTX rotation.
    pub(super) fn choose_chroma_pair(
        &mut self,
        syntax: &mut IntraTileSyntax,
        [u, v]: [&TransformBlock; 2],
    ) -> core::result::Result<[TransformDecision; 2], TileWriterError> {
        if self.candidate
            || !self.preset.cctx
            || (syntax.leaf_is_inter()
                && self.fast_zero_cache.is_enabled()
                && !self.fast_zero_cache.is_screen())
            || u.tx_type != v.tx_type
            || !syntax.cctx_coded(u, 2)
        {
            return Ok([self.code(syntax, u)?, self.code(syntax, v)?]);
        }
        if self.fast_zero_cache.is_enabled() && self.find_empty_pair(syntax, [u, v])? {
            self.coded = None;
            self.eob_u_nonzero = false;
            self.fast_zero_cache.set_last_eob(Some(0));
            return Ok([u, v].map(|tx| TransformDecision {
                tx_type: tx.tx_type,
                ist: tx.ist,
                cctx: 0,
                levels: Vec::new(),
            }));
        }
        let mut scratch = core::mem::take(&mut self.scratch);
        let mut pair = core::mem::take(&mut self.pair);
        let res = self.code_and_rotate_chroma_pair(syntax, [u, v], &mut scratch, &mut pair);
        (self.scratch, self.pair) = (scratch, pair);
        let (plain, plain_coded, rotated, energy, dq, least_energy) = res?;
        #[cfg(not(test))]
        let _ = least_energy;
        let mut best_cost: Option<u128> = None;
        let mut winner: Option<[TransformDecision; 2]> = None;
        for (u_levels, v_levels, cctx, rot_coded, rot_energy) in rotated {
            let coded = TransformBlock { cctx, ..*u };
            let current_best = match best_cost {
                Some(cost) => cost,
                None => *best_cost.insert(
                    self.pair_cost(
                        syntax,
                        [u, v],
                        [&plain[0].levels, &plain[1].levels],
                        (plain_coded, energy, dq, u128::MAX),
                        None,
                    )?
                    .unwrap_or(u128::MAX),
                ),
            };
            if let Some(cost) = self.pair_cost(
                syntax,
                [&coded, v],
                [&u_levels, &v_levels],
                (rot_coded, rot_energy, dq, current_best),
                Some(()),
            )? {
                best_cost = Some(cost);
                winner = Some([
                    TransformDecision {
                        cctx: coded.cctx,
                        levels: u_levels,
                        tx_type: plain[0].tx_type,
                        ist: plain[0].ist,
                    },
                    TransformDecision {
                        cctx: 0,
                        levels: v_levels,
                        tx_type: plain[1].tx_type,
                        ist: plain[1].ist,
                    },
                ]);
            }
        }
        #[cfg(test)]
        if !self.trial
            && winner
                .as_ref()
                .is_some_and(|[u, _]| u.cctx != 0 && Some(u.cctx) != least_energy)
        {
            CCTX_LATER_ROTATIONS.set(CCTX_LATER_ROTATIONS.get() + 1);
        }
        Ok(winner.unwrap_or(plain))
    }

    /// Codes plain `u` and `v` and their Stage 0/1/2 rotated CCTX candidates
    /// from one forward transform per plane.
    #[expect(
        clippy::type_complexity,
        reason = "returns plain, its coded stats, Stage 2 pairs, energy, dq, and least-energy angle"
    )]
    fn code_and_rotate_chroma_pair(
        &mut self,
        syntax: &mut IntraTileSyntax,
        [u, v]: [&TransformBlock; 2],
        [residual, plain_u, dequant]: &mut [Vec<i32>; 3],
        [u_coeffs, v_coeffs]: &mut [Vec<i32>; 2],
    ) -> core::result::Result<
        (
            [TransformDecision; 2],
            [Option<Coded>; 2],
            Vec<RotatedPair>,
            u64,
            u32,
            Option<u8>,
        ),
        TileWriterError,
    > {
        syntax.set_scalar_trial(self.candidate || self.trial || self.scalar);
        let (mut u_made, mut v_made) = (None, None);
        let (u_params, u_forward) =
            self.forward(u, syntax, false, [residual, u_coeffs], &mut u_made)?;
        let (v_params, v_forward) =
            self.forward(v, syntax, false, [residual, v_coeffs], &mut v_made)?;
        u_coeffs.truncate(u_forward.coeff_width() * u_forward.coeff_height());
        v_coeffs.truncate(v_forward.coeff_width() * v_forward.coeff_height());
        let [pu, pv] = [
            (u, u_params, u_forward, u_coeffs.as_slice()),
            (v, v_params, v_forward, v_coeffs.as_slice()),
        ]
        .map(
            |(tx, p, f, c)| -> core::result::Result<_, TileWriterError> {
                self.rates.0.invalidate();
                let mut levels = Vec::new();
                self.levels_into(syntax, tx, (p, f), c, dequant, &mut levels)?;
                Ok((
                    TransformDecision {
                        tx_type: tx.tx_type,
                        ist: tx.ist,
                        cctx: 0,
                        levels,
                    },
                    self.coded,
                ))
            },
        );
        let ((u_dec, u_pc), (v_dec, v_pc)) = (pu?, pv?);
        let (plain_coded, plain) = ([u_pc, v_pc], [u_dec, v_dec]);
        let dq = u_params.dq_denom;
        let backend = syntax.samples.backend();
        let active_len = raster_end(backend, u_coeffs).max(raster_end(backend, v_coeffs));
        if active_len == 0 || (!syntax.leaf_is_inter() && active_len <= 1) {
            return Ok((plain, plain_coded, Vec::new(), 0, dq, None));
        }
        let [uu, vv, uv] =
            kernels().cctx_stats(backend, &u_coeffs[..active_len], &v_coeffs[..active_len]);
        let energy_sum = (uu + vv).max(0) as u64;
        let least_energy = CCTX_MTX
            .iter()
            .enumerate()
            .min_by_key(|&(_, &[c, s])| {
                let (c, s) = (i128::from(c), i128::from(s));
                s * s * i128::from(uu) + c * c * i128::from(vv) - 2 * c * s * i128::from(uv)
            })
            .and_then(|(idx, _)| u8::try_from(idx + 1).ok());
        let (log2_w, log2_h) = tx_log2(u.tx_size)?;
        let lambda_chroma = self.chroma_lambda();
        let r_cctx = syntax.cctx_type_costs()?;
        let r_cctx_min = *r_cctx[1..].iter().min().unwrap_or(&0);
        let (_, max_gain, _) = kernel_gain_bounds(u.tx_type, log2_w, log2_h, syntax.uses_ddt());
        let gain_ub_q16 = (max_gain * 1.002 * 65_536.0).ceil().max(0.0) as u128;
        let dq_sq = u128::from(dq) * u128::from(dq);
        let plain_u_nz = !plain[0].levels.is_empty();
        let plain_v_nz = !plain[1].levels.is_empty();
        if !plain_u_nz && !plain_v_nz {
            let u_skip = syntax.txb_skip_cdf(u, false)?;
            let (u_skip_nz, u_skip0) = (
                symbol_cost_n::<2>(u_skip, 0).0,
                symbol_cost_n::<2>(u_skip, 1).0,
            );
            let v_skip_f = symbol_cost_n::<2>(syntax.txb_skip_cdf(v, false)?, 1).0;
            let v_skip_t = syntax.txb_skip_cdf(v, true)?;
            let v_min_t = symbol_cost_n::<2>(v_skip_t, 0)
                .0
                .min(symbol_cost_n::<2>(v_skip_t, 1).0);
            let eob_pt_min = row_costs(syntax.eob_pt_cdf(u.plane, u.tx_size)?)
                .map(|b| b.0)
                .min()
                .unwrap_or(0);
            let r_min = (u_skip_nz + eob_pt_min + u64::from(r_cctx_min) + v_min_t)
                .saturating_sub(u_skip0 + v_skip_f);
            if (((u128::from(energy_sum) * dq_sq * gain_ub_q16) >> 22) << 24)
                <= u128::from(lambda_chroma.sse_per_bit_q16()) * u128::from(r_min)
            {
                return Ok((plain, plain_coded, Vec::new(), energy_sum, dq, least_energy));
            }
        } else if plain_u_nz
            && !plain_v_nz
            && (((u128::from(vv.max(0) as u64) * dq_sq * gain_ub_q16) >> 22) << 24)
                <= u128::from(lambda_chroma.sse_per_bit_q16())
                    * u128::from(r_cctx_min.saturating_sub(r_cctx[0]))
        {
            return Ok((plain, plain_coded, Vec::new(), energy_sum, dq, least_energy));
        }

        let mut user_4x4 = ([0u8; 16], [0u8; 16]);
        let u_rdoq = self.rdoq_block(u, u_params, u_forward, &mut user_4x4.0)?;
        let v_rdoq = self.rdoq_block(v, v_params, v_forward, &mut user_4x4.1)?;
        let rounding_q8 = self.fast_zero_cache.rounding_q8(
            syntax.leaf_is_inter(),
            qindex_8bit(self.qindex, self.bit_depth),
        );
        let proxies = kernels()
            .cctx_proxy_metrics(
                backend,
                &u_coeffs[..active_len],
                &v_coeffs[..active_len],
                (
                    u_rdoq.dc_q2,
                    u_rdoq.ac_q2,
                    v_rdoq.dc_q2,
                    v_rdoq.ac_q2,
                    dq,
                    self.bit_depth,
                    rounding_q8,
                ),
                [
                    u_rdoq.qm.map(|qm| &qm[..active_len]),
                    v_rdoq.qm.map(|qm| &qm[..active_len]),
                ],
            )
            .map_err(kernel)?;
        let is_inter = syntax.leaf_is_inter();
        let est_eob = |p: &CctxPlaneProxy| {
            if p.nnz == 0 {
                0
            } else if p.nnz == 1 && !p.has_ac {
                1
            } else {
                (p.nnz as usize + usize::from(p.max_pos)).div_ceil(2).max(2)
            }
        };
        let eobs = proxies.map(|p| [est_eob(&p.planes[0]), est_eob(&p.planes[1])]);
        let mut u_eob_costs = [0u32; 7];
        {
            let mut u_rates = CdfCoeffRates::new(syntax, u, &mut self.rates.0);
            for (cost, &[u_end, _]) in u_eob_costs.iter_mut().zip(&eobs) {
                *cost = u_rates.eob(&u_rdoq, u_end);
            }
        }
        let mut v_eob_costs = [0u32; 7];
        if eobs[0][0] == 0 {
            let mut v_rates = CdfCoeffRates::new(syntax, v, &mut self.rates.0);
            v_eob_costs[0] = v_rates.eob(&v_rdoq, eobs[0][1]);
        }
        {
            let start = usize::from(eobs[0][0] == 0);
            let mut v_rates = CdfCoeffRates::new(syntax, v, &mut self.rates.0).with_eob_u(true);
            for (cost, &[_, v_end]) in v_eob_costs[start..].iter_mut().zip(&eobs[start..]) {
                *cost = v_rates.eob(&v_rdoq, v_end);
            }
        }
        let proxy_rate = |p: CctxPlaneProxy, eob_cost: u32| -> u64 {
            u64::from(eob_cost)
                + 640 * u64::from(p.nnz)
                + 320 * u64::from(p.gt1)
                + 512 * u64::from(p.gt3)
                + (u64::from(p.golomb_bits) << 8)
        };
        let score = |k: usize| -> u128 {
            let [pu, pv] = proxies[k].planes;
            let [u_end, _] = eobs[k];
            let r_type = if u_end > 0 && (is_inter || u_end != 1) {
                r_cctx[k]
            } else {
                0
            };
            let rate = Bits(
                u64::from(r_type) + proxy_rate(pu, u_eob_costs[k]) + proxy_rate(pv, v_eob_costs[k]),
            );
            let distortion = u64::try_from((u128::from(pu.err_sum + pv.err_sum) * dq_sq) >> 6)
                .unwrap_or(u64::MAX);
            RdCost { distortion, rate }.cost(lambda_chroma)
        };
        let bit_cost = u128::from(lambda_chroma.sse_per_bit_q16()) << 8;
        let (slack_bits, margin_bits) = match self.preset.cctx_candidates {
            6.. => (6u128, 9u128),
            4.. => (5, 8),
            3 => (3, 5),
            _ => (2, 3),
        };
        let max_proxy = score(0).saturating_add(slack_bits * bit_cost);
        let mut ranked = [(u128::MAX, 0usize); CCTX_MTX.len()];
        let mut valid = 0usize;
        for k in 1..=CCTX_MTX.len() {
            let u_end = eobs[k][0];
            if u_end == 0 || (!is_inter && u_end == 1) {
                continue;
            }
            let s = score(k);
            if s <= max_proxy {
                ranked[valid] = (s, k - 1);
                valid += 1;
            }
        }
        if valid == 0 {
            return Ok((plain, plain_coded, Vec::new(), energy_sum, dq, least_energy));
        }
        crate::sort_small(&mut ranked[..valid]);
        let keep = if self.cctx_mode_trial {
            1
        } else {
            usize::from(self.preset.cctx_candidates.max(1))
        };
        let cutoff = ranked[0].0.saturating_add(margin_bits * bit_cost);
        let count = ranked[..valid]
            .iter()
            .take(keep)
            .take_while(|&&(s, _)| s <= cutoff)
            .count();
        let plain_v = (count > 1).then(|| {
            plain_u.clear();
            plain_u.extend_from_slice(&u_coeffs[..active_len]);
            v_coeffs[..active_len].to_vec()
        });
        let mut out = Vec::with_capacity(count);
        for (tried, &(_, index)) in ranked[..count].iter().enumerate() {
            if let Some(plain_v) = plain_v.as_ref().filter(|_| tried > 0) {
                u_coeffs[..active_len].copy_from_slice(plain_u);
                v_coeffs[..active_len].copy_from_slice(plain_v);
            }
            kernels().cctx_rotate(
                backend,
                &mut u_coeffs[..active_len],
                &mut v_coeffs[..active_len],
                CCTX_MTX[index],
            );
            let cctx =
                u8::try_from(index + 1).map_err(|_| TileWriterError::Unsupported("CCTX type"))?;
            let coded = TransformBlock { cctx, ..*u };
            self.rates.0.invalidate();
            let mut u_levels = Vec::new();
            self.levels_into(
                syntax,
                &coded,
                (u_params, u_forward),
                u_coeffs,
                dequant,
                &mut u_levels,
            )?;
            let u_coded = self.coded;
            let u_eob = eob(backend, &coded, &u_levels)?;
            if (self.preset.rdoq && !self.fast_zero_cache.is_screen() && u_eob < 2)
                || !syntax.cctx_coded(&coded, u_eob)
            {
                continue;
            }
            let mut v_levels = Vec::new();
            self.levels_into(
                syntax,
                v,
                (v_params, v_forward),
                v_coeffs,
                dequant,
                &mut v_levels,
            )?;
            let v_coded = self.coded;
            let [ru, rv, _] =
                kernels().cctx_stats(backend, &u_coeffs[..active_len], &v_coeffs[..active_len]);
            out.push((
                u_levels,
                v_levels,
                cctx,
                [u_coded, v_coded],
                (ru + rv).max(0) as u64,
            ));
        }
        Ok((plain, plain_coded, out, energy_sum, dq, least_energy))
    }

    /// `D + lambda * R` of chroma blocks `u` and `v` coded as `levels`, with
    /// early rate and Parseval distortion pruning below `limit`.
    fn pair_cost(
        &mut self,
        syntax: &mut IntraTileSyntax,
        [u, v]: [&TransformBlock; 2],
        levels: [&[i32]; 2],
        (coded, energy, dq, limit): ([Option<Coded>; 2], u64, u32, u128),
        cctx: Option<()>,
    ) -> core::result::Result<Option<u128>, TileWriterError> {
        let backend = syntax.samples.backend();
        let u_eob = eob(backend, u, levels[0])?;
        let v_eob = eob(backend, v, levels[1])?;
        let lambda = self.chroma_lambda();
        let walked = |syntax: &mut IntraTileSyntax| -> core::result::Result<Bits, TileWriterError> {
            let mut sink = RateSink::frozen();
            Ok(
                block_rate(syntax, &mut sink, u, levels[0], false, Some(u_eob))?
                    + block_rate(syntax, &mut sink, v, levels[1], u_eob != 0, Some(v_eob))?,
            )
        };
        let rate = match coded {
            [Some((u_rate, _)), Some((v_rate, _))] => {
                let mut sink = RateSink::frozen();
                if u_eob > 0 && syntax.cctx_coded(u, u_eob) {
                    syntax.without_cdf_journal(|syntax| {
                        syntax.code_cctx_type(u, u_eob, |cdf, value| {
                            write_symbol(&mut sink, cdf, value)
                        })
                    })?;
                }
                let total = u_rate + v_rate + sink.bits;
                debug_assert_eq!(walked(syntax)?, total);
                total
            }
            _ => walked(syntax)?,
        };
        if limit < u128::MAX {
            let lb = match coded {
                [Some((_, u_err)), Some((_, v_err))] => {
                    let (log2_w, log2_h) = tx_log2(u.tx_size)?;
                    let (min_gain, max_gain, _) =
                        kernel_gain_bounds(u.tx_type, log2_w, log2_h, syntax.uses_ddt());
                    let err_sum = u128::try_from(
                        (i128::from(energy) + i128::from(u_err) + i128::from(v_err)).max(0),
                    )
                    .unwrap_or(u128::MAX);
                    let dq_sq = u128::from(dq) * u128::from(dq);
                    let gain_lb_q16 = (min_gain * 0.99 * 0.875 * 65_536.0).floor().max(0.0) as u128;
                    let gain_ub_q16 = (max_gain * 1.002 * 65_536.0).ceil().max(0.0) as u128;
                    let sse_lb =
                        u64::try_from((err_sum * dq_sq * gain_lb_q16) >> 22).unwrap_or(u64::MAX);
                    let sample_e = u64::try_from((u128::from(energy) * dq_sq * gain_ub_q16) >> 22)
                        .unwrap_or(u64::MAX);
                    let slack = sample_e / 128 + (1 << (log2_w + log2_h)) / 2 + 16;
                    sse_lb.saturating_sub(slack)
                }
                _ => 0,
            };
            if (RdCost {
                distortion: lb,
                rate,
            })
            .cost(lambda)
                >= limit
            {
                return Ok(None);
            }
        }
        let distortion = if let Some(()) = cctx {
            let [u_residual, v_residual] = syntax.cctx_residuals([u, v], levels)?;
            syntax.samples.residual_sse(u, &u_residual)?
                + syntax.samples.residual_sse(v, &v_residual)?
        } else {
            self.coded_sse(syntax, u, levels[0], u_eob)?
                + self.coded_sse(syntax, v, levels[1], v_eob)?
        };
        let cost = RdCost { distortion, rate }.cost(lambda);
        Ok((cost < limit).then_some(cost))
    }
}
