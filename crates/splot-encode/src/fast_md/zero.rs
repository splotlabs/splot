// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fast deadzone rounding and sparse inter block removal (`fast_md >= 2`).

use splot_recon::{ac_quantizer, dc_quantizer};

use crate::encoder_syntax::{IntraTileSyntax, TransformBlock, coefficient_scan, tx_log2};
use crate::intra_frame::{SourceResidualCoder, plane_id};
use crate::kernels::{Quantizer, residual_energy_f32};
use crate::preset::{PresetContext, PresetParams};
use crate::rd::Lambda;
use crate::tile_writer::TileWriterError;
use crate::tile_writer::coeffs::known_eob;

/// The quantization state of the fast path (`fast_md >= 2`).
#[derive(Clone, Default)]
pub(crate) struct FastZeroCache {
    enabled: bool,
    screen: bool,
    non_ref: bool,
    luma_lambda_q16: u64,
    chroma_lambda_q16: u64,
    last_eob: Option<usize>,
}

impl FastZeroCache {
    pub(crate) fn for_frame(preset: &PresetParams, lambda: Lambda, subsampling: (u8, u8)) -> Self {
        let mut cache = Self::default();
        cache.set_screen(preset.palette || preset.fsc);
        cache.set_lambda(lambda, preset.chroma_lambda_pct, subsampling);
        cache
    }

    pub(crate) const fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) const fn configure(&mut self, enabled: bool, non_ref: bool) {
        self.enabled = enabled;
        self.non_ref = non_ref;
    }

    pub(crate) const fn set_screen(&mut self, screen: bool) {
        self.screen = screen;
    }

    pub(crate) fn set_lambda(
        &mut self,
        lambda: Lambda,
        chroma_lambda_pct: u8,
        (sub_x, sub_y): (u8, u8),
    ) {
        let chroma = lambda.for_chroma(chroma_lambda_pct, sub_x, sub_y);
        self.luma_lambda_q16 = lambda.sse_per_bit_q16();
        self.chroma_lambda_q16 = chroma.sse_per_bit_q16();
    }

    pub(crate) const fn prefers_dct_only(
        &self,
        lossless: bool,
        (preset, context): (&PresetParams, PresetContext),
    ) -> bool {
        self.enabled
            && !lossless
            && crate::tx_choice::tx_type_candidates(preset, context) <= 1
            && preset.inter_ist_trials == 0
    }

    pub(crate) const fn set_last_eob(&mut self, eob: Option<usize>) {
        self.last_eob = eob;
    }

    pub(crate) const fn take_last_eob(&mut self) -> Option<usize> {
        self.last_eob.take()
    }

    pub(crate) const fn is_screen(&self) -> bool {
        self.screen
    }

    /// Energy floor below which TCQ cannot produce any non-zero level, derived
    /// from the § 7.14.4 half-step threshold `qstep / (16 * dq_denom)` with
    /// integer-kernel slack and bounded by `rdmult`.
    pub(crate) fn empty_energy_tcq(&self, qstep: u32, area: usize, rdmult: u64) -> u64 {
        let dq_denom = 1u32 << (u32::from(area > 256) + u32::from(area > 1024));
        let half_step = f64::from(qstep) / (16.0 * f64::from(dq_denom));
        let coeff = (half_step * (31.0 / 32.0) - 1.0).max(0.0);
        let err = coeff * f64::from(dq_denom) / 8.0;
        let half_energy = (err * err) as u64;
        let rdmult = if rdmult == 0 {
            self.luma_lambda_q16
        } else {
            rdmult
        };
        if rdmult == 0 {
            return half_energy;
        }
        let rd_bound = rdmult.saturating_mul(3) >> 16;
        half_energy.min(rd_bound.max(half_energy / 2))
    }

    pub(crate) const fn rounding_q8(&self, inter: bool, qindex: u32) -> u32 {
        if !self.enabled {
            96
        } else if qindex < 96 || (inter && !self.screen && !self.non_ref) {
            84
        } else {
            80
        }
    }

    /// Calls [`Self::drop_sparse_inter`] from transform-block parameters and reports
    /// whether `levels` ended empty.
    pub(crate) fn drop_sparse_tx(
        &mut self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        (coeffs, levels): (&[i32], &mut Vec<i32>),
        (lossless, params): (bool, &splot_recon::DequantBlockParams),
    ) -> bool {
        self.drop_sparse_inter(
            syntax,
            tx,
            coeffs,
            levels,
            (lossless, params.dc_quant, params.ac_quant, params.dq_denom),
        );
        levels.is_empty()
    }

    /// Clears sparse deadzone inter blocks whose transform gain trails `lambda * rate`,
    /// and then sets the last `eob`. Exact TCQ and RDOQ blocks are not passed here.
    pub(crate) fn drop_sparse_inter(
        &mut self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        coeffs: &[i32],
        levels: &mut Vec<i32>,
        (lossless, dc_quant, ac_quant, dq_denom): (bool, u32, u32, u32),
    ) {
        if !self.is_enabled()
            || self.screen
            || levels.is_empty()
            || lossless
            || !syntax.leaf_is_inter()
            || tx.ist != crate::encoder_syntax::Ist::default()
            || tx.cctx != 0
            || syntax.parity_hiding(tx).is_some()
            || syntax.uses_fsc(tx)
            || dq_denom == 0
        {
            return;
        }
        let lambda_q16 = if tx.plane == 0 {
            self.luma_lambda_q16
        } else {
            self.chroma_lambda_q16
        };
        if lambda_q16 == 0 {
            return;
        }
        let shift = dq_denom.trailing_zeros();
        let dc_step = i64::from(((dc_quant + 4) >> 3) >> shift);
        let ac_step = i64::from(((ac_quant + 4) >> 3) >> shift);
        let Ok(scan) = coefficient_scan(tx) else {
            return;
        };
        let Ok(eob) = known_eob(syntax.samples.backend(), tx, levels, self.last_eob) else {
            return;
        };
        let tail_mult = if self.non_ref { 14 } else { 8 };
        let eff_rate_q16 = lambda_q16.saturating_mul(tail_mult);
        let dq_sq = u64::from(dq_denom).saturating_mul(u64::from(dq_denom));
        let (mut new_eob, tail) = (usize::from(levels[0] != 0), 1..eob);
        for c in tail.rev() {
            let pos = usize::from(scan[c]);
            let level = levels[pos];
            if level == 0 {
                continue;
            }
            if level.abs() == 1 {
                let abs_c = i64::from(coeffs[pos]).abs();
                let gain = ac_step * (2 * abs_c - ac_step);
                let gain_q16 = (gain.max(0) as u64).saturating_mul(dq_sq) << 10;
                if gain_q16 <= eff_rate_q16 {
                    levels[pos] = 0;
                    continue;
                }
            }
            new_eob = c + 1;
            break;
        }
        self.last_eob = Some(new_eob);
        if new_eob > 32 {
            return;
        }
        let mut last_nz = 0usize;
        let mut nnz = 0u64;
        let mut sum_gain_q0 = 0i64;
        for &pos_u16 in &scan[..new_eob] {
            let idx = usize::from(pos_u16);
            let l = levels[idx];
            if l == 0 {
                continue;
            }
            nnz += 1;
            last_nz = last_nz.max(idx);
            if l.abs() > 1 || nnz > 16 {
                return;
            }
            let step = if idx == 0 { dc_step } else { ac_step };
            let abs_c = i64::from(coeffs[idx]).abs();
            sum_gain_q0 += step * (2 * abs_c - step);
        }
        if nnz == 0 {
            levels.clear();
            self.last_eob = Some(0);
            return;
        }
        let pos_bits = if last_nz > 0 {
            u64::from(last_nz.ilog2())
        } else {
            0
        };
        let est_bits = 4 + 2 * nnz + pos_bits;
        let rate_sse_q16 = lambda_q16.saturating_mul(est_bits);
        let sample_gain_num = (sum_gain_q0.max(0) as u64).saturating_mul(dq_sq);
        if (sample_gain_num << 10) <= rate_sse_q16 {
            levels.clear();
            self.last_eob = Some(0);
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Whether [`SourceResidualCoder::find_empty`] finds blocks, and how many it
    /// found (tests only).
    pub(crate) static EMPTY_BLOCKS: core::cell::Cell<(bool, usize)> =
        const { core::cell::Cell::new((true, 0)) };
}

impl SourceResidualCoder<'_> {
    /// Sets `PrimaryBlock::empty` of the started `tx` by the energy of its
    /// residual. Screen intra RDOQ, lossless coding and quantizer matrices
    /// have other rules for a level.
    pub(crate) fn find_empty(
        &mut self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
    ) -> core::result::Result<(), TileWriterError> {
        let screen_rdoq = self.fast_zero_cache.is_screen()
            && !self.candidate
            && !self.trial
            && !syntax.leaf_is_inter();
        if screen_rdoq
            || self.lossless
            || syntax.quant_matrices().is_some()
            || syntax.user_quant_matrices().is_some()
        {
            return Ok(());
        }
        let (plane, deltas) = (plane_id(tx.plane)?, syntax.quantizer_deltas());
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let dc = dc_quantizer(plane, self.qindex, deltas, self.bit_depth);
        let ac = ac_quantizer(plane, self.qindex, deltas, self.bit_depth);
        let rounding = self.fast_zero_cache.rounding_q8(
            syntax.leaf_is_inter(),
            crate::rd::qindex_8bit(self.qindex, self.bit_depth),
        );
        let dq_denom = Quantizer::dq_denom_without_tcq(log2_w, log2_h);
        let scalar_limit = Quantizer::empty_energy(dc.min(ac), dq_denom, rounding);
        let limit = if syntax.uses_tcq(tx) {
            let area = 1usize << (log2_w + log2_h);
            let tcq_limit = self.fast_zero_cache.empty_energy_tcq(
                dc.min(ac),
                area,
                self.lambda.sse_per_bit_q16(),
            );
            scalar_limit.min(tcq_limit as f32)
        } else {
            scalar_limit
        };
        let (block, _) = &mut **self.block.get_or_insert_default();
        let residual = &block.residual[..1 << (log2_w + log2_h)];
        let energy = residual_energy_f32(syntax.samples.backend(), residual);
        block.empty = energy < limit;
        #[cfg(test)]
        EMPTY_BLOCKS.with(|cell| {
            let (on, found) = cell.get();
            block.empty &= on;
            cell.set((on, found + usize::from(block.empty)));
        });
        Ok(())
    }

    /// Whether both chroma planes of `[u, v]` have combined residual energy
    /// below any possible CCTX or plain non-zero level threshold.
    pub(crate) fn find_empty_pair(
        &mut self,
        syntax: &mut IntraTileSyntax,
        [u, v]: [&TransformBlock; 2],
    ) -> core::result::Result<bool, TileWriterError> {
        let screen_rdoq = self.fast_zero_cache.is_screen()
            && !self.candidate
            && !self.trial
            && !syntax.leaf_is_inter();
        if screen_rdoq
            || self.lossless
            || syntax.quant_matrices().is_some()
            || syntax.user_quant_matrices().is_some()
        {
            return Ok(false);
        }
        let deltas = syntax.quantizer_deltas();
        let (log2_w, log2_h) = tx_log2(u.tx_size)?;
        let len = 1usize << (log2_w + log2_h);
        let dq_denom = Quantizer::dq_denom_without_tcq(log2_w, log2_h);
        let rounding = self.fast_zero_cache.rounding_q8(
            syntax.leaf_is_inter(),
            crate::rd::qindex_8bit(self.qindex, self.bit_depth),
        );
        let u_q = dc_quantizer(plane_id(u.plane)?, self.qindex, deltas, self.bit_depth).min(
            ac_quantizer(plane_id(u.plane)?, self.qindex, deltas, self.bit_depth),
        );
        let v_q = dc_quantizer(plane_id(v.plane)?, self.qindex, deltas, self.bit_depth).min(
            ac_quantizer(plane_id(v.plane)?, self.qindex, deltas, self.bit_depth),
        );
        let limit = Quantizer::empty_energy(u_q, dq_denom, rounding)
            .min(Quantizer::empty_energy(v_q, dq_denom, rounding));
        let mut scratch = core::mem::take(&mut self.scratch);
        let res = (|| -> core::result::Result<f32, TileWriterError> {
            let mut sum = 0.0f32;
            for tx in [u, v] {
                syntax.samples.block_residual(tx, &mut scratch[0])?;
                sum += residual_energy_f32(syntax.samples.backend(), &scratch[0][..len]);
            }
            Ok(sum)
        })();
        self.scratch = scratch;
        let empty = res? * 1.02 < limit;
        #[cfg(test)]
        let empty = EMPTY_BLOCKS.with(|cell| {
            let (on, found) = cell.get();
            let active = empty & on;
            cell.set((on, found + usize::from(active) * 2));
            active
        });
        Ok(empty)
    }

    /// Exact leaf-level `skip_txfm = 1` vs `0` check for sparse fast-MD inter leaves.
    pub(crate) fn inter_leaf_skip_rd(
        &mut self,
        syntax: &mut IntraTileSyntax,
        leaf: &crate::encoder_syntax::LeafBlock,
        tx_partition: crate::encoder_syntax::TxPartition,
        blocks: &[TransformBlock],
        levels: &[Vec<i32>],
        eobs: &[usize],
    ) -> core::result::Result<bool, TileWriterError> {
        if !self.fast_zero_cache.is_enabled()
            || self.fast_zero_cache.is_screen()
            || self.lossless
            || self.trial
            || self.candidate
            || !syntax.leaf_is_inter()
        {
            return Ok(false);
        }
        let total_eob: usize = eobs.iter().sum();
        if total_eob == 0 || total_eob > 12 {
            return Ok(false);
        }
        let (mut d_y_zero, mut d_y_coded, mut d_uv_zero, mut d_uv_coded) = (0u64, 0u64, 0u64, 0u64);
        for ((tx, lvls), &eob) in blocks.iter().zip(levels).zip(eobs) {
            if tx.plane == 1
                && tx.cctx != 0
                && eob > 0
                && let Some(v_idx) = crate::tile_writer::chroma_partner(blocks, tx)
            {
                let v = &blocks[v_idx];
                d_uv_zero += syntax.samples.block_sse(tx)? + syntax.samples.block_sse(v)?;
                let [u_res, v_res] = syntax.cctx_residuals([tx, v], [lvls, &levels[v_idx]])?;
                d_uv_coded += syntax.samples.residual_sse(tx, &u_res)?
                    + syntax.samples.residual_sse(v, &v_res)?;
                continue;
            }
            if tx.plane == 2
                && blocks.iter().any(|u| {
                    u.plane == 1 && u.cctx != 0 && (u.x, u.y, u.tx_size) == (tx.x, tx.y, tx.tx_size)
                })
            {
                continue;
            }
            let zero_sse = syntax.samples.block_sse(tx)?;
            let coded_sse = if eob == 0 {
                zero_sse
            } else {
                self.coded_sse(syntax, tx, lvls, eob)?
            };
            if tx.plane == 0 {
                d_y_zero += zero_sse;
                d_y_coded += coded_sse;
            } else {
                d_uv_zero += zero_sse;
                d_uv_coded += coded_sse;
            }
        }
        let mut skip_sink = crate::rd::coeff_rate::RateSink::frozen();
        let mut coded_sink = crate::rd::coeff_rate::RateSink::frozen();
        let mut uv_sink = crate::rd::coeff_rate::RateSink::frozen();
        syntax.without_cdf_journal(|syntax| -> core::result::Result<(), TileWriterError> {
            syntax.write_skip_txfm(leaf, true, &mut skip_sink)?;

            syntax.write_skip_txfm(leaf, false, &mut coded_sink)?;
            syntax.code_luma_tx_partition(leaf, tx_partition, |cdf, value| {
                crate::tile_writer::coeffs::write_symbol(&mut coded_sink, cdf, value)
            })?;
            let mut eob_u = 0;
            for ((tx, lvls), &eob) in blocks.iter().zip(levels).zip(eobs) {
                let sink = if tx.plane == 0 {
                    &mut coded_sink
                } else {
                    &mut uv_sink
                };
                crate::tile_writer::coeffs::code_coeffs(
                    syntax,
                    sink,
                    tx,
                    lvls,
                    tx.plane == 2 && eob_u != 0,
                    Some(eob),
                    None,
                )?;
                if tx.plane == 1 {
                    eob_u = eob;
                }
            }
            Ok(())
        })?;
        let lambda_y = if self.fast_zero_cache.non_ref {
            self.lambda
        } else {
            self.lambda.with_scale_pct(57)
        };
        let (sx, sy) = self.subsampling;
        let lambda_uv = lambda_y.for_chroma(self.preset.chroma_lambda_pct, sx, sy);
        let j_skip = crate::rd::RdCost {
            distortion: d_y_zero,
            rate: skip_sink.bits,
        }
        .cost(lambda_y)
            + crate::rd::RdCost {
                distortion: d_uv_zero,
                rate: crate::rd::Bits(0),
            }
            .cost(lambda_uv);
        let j_coded = crate::rd::RdCost {
            distortion: d_y_coded,
            rate: coded_sink.bits,
        }
        .cost(lambda_y)
            + crate::rd::RdCost {
                distortion: d_uv_coded,
                rate: uv_sink.bits,
            }
            .cost(lambda_uv);
        Ok(j_skip <= j_coded)
    }
}
