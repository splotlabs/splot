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
    pub(crate) freq_weight_alpha: u8,
    luma_lambda_q16: u64,
    chroma_lambda_q16: u64,
    last_eob: Option<usize>,
}

impl FastZeroCache {
    pub(crate) fn for_frame(preset: &PresetParams, lambda: Lambda, subsampling: (u8, u8)) -> Self {
        let mut cache = Self::default();
        cache.set_screen(preset.palette || preset.integer_mv);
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
        self.drop_sparse_inter_with(
            syntax,
            tx,
            coeffs,
            levels,
            (lossless, params.dc_quant, params.ac_quant, params.dq_denom),
            Some(params),
        );
        levels.is_empty()
    }

    /// Clears sparse deadzone inter blocks whose transform gain trails `lambda * rate`,
    /// and then sets the last `eob`. Exact TCQ and RDOQ blocks are not passed here.
    #[cfg(test)]
    pub(crate) fn drop_sparse_inter(
        &mut self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        coeffs: &[i32],
        levels: &mut Vec<i32>,
        quants: (bool, u32, u32, u32),
    ) {
        self.drop_sparse_inter_with(syntax, tx, coeffs, levels, quants, None);
    }

    fn drop_sparse_inter_with(
        &mut self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        coeffs: &[i32],
        levels: &mut Vec<i32>,
        (lossless, dc_quant, ac_quant, dq_denom): (bool, u32, u32, u32),
        params: Option<&splot_recon::DequantBlockParams>,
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
        if params.is_some_and(|p| p.qm.is_some()) {
            self.drop_sparse_inter_qm(
                syntax,
                tx,
                coeffs,
                levels,
                (dc_quant, ac_quant, dq_denom),
                params,
                lambda_q16,
            );
        } else {
            self.drop_sparse_inter_core::<false>(
                syntax,
                tx,
                coeffs,
                levels,
                (dc_quant, ac_quant, dq_denom),
                None,
                lambda_q16,
            );
        }
    }

    #[cold]
    #[inline(never)]
    #[expect(
        clippy::too_many_arguments,
        reason = "QM sparse drop helper stays out of the flat fast path"
    )]
    fn drop_sparse_inter_qm(
        &mut self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        coeffs: &[i32],
        levels: &mut Vec<i32>,
        quants: (u32, u32, u32),
        params: Option<&splot_recon::DequantBlockParams>,
        lambda_q16: u64,
    ) {
        self.drop_sparse_inter_core::<true>(syntax, tx, coeffs, levels, quants, params, lambda_q16);
    }

    #[inline]
    #[expect(
        clippy::too_many_arguments,
        reason = "specialized flat vs QM sparse inter drop core"
    )]
    fn drop_sparse_inter_core<const QM: bool>(
        &mut self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        coeffs: &[i32],
        levels: &mut Vec<i32>,
        (dc_quant, ac_quant, dq_denom): (u32, u32, u32),
        params: Option<&splot_recon::DequantBlockParams>,
        lambda_q16: u64,
    ) {
        let mut buf_4x4 = [0u8; 16];
        let weights = if QM {
            params.and_then(|p| {
                crate::user_qm::resolve_block_weights(p, &mut buf_4x4)
                    .ok()
                    .flatten()
            })
        } else {
            None
        };
        let shift = dq_denom.trailing_zeros();
        let dc_step = i64::from(((dc_quant + 4) >> 3) >> shift);
        let ac_step = i64::from(((ac_quant + 4) >> 3) >> shift);
        let step_at = |pos: usize, base_q: u32, flat: i64| -> i64 {
            match weights.and_then(|w| w.get(pos)) {
                Some(&m) => i64::from(
                    ((splot_recon::qm_weighted_quantizer(base_q, i32::from(m)) + 4) >> 3) >> shift,
                ),
                None => flat,
            }
        };
        let alpha = self.freq_weight_alpha;
        let weighted = QM && alpha > 0 && weights.is_some();
        let w_at = |pos: usize| -> u64 {
            match weights.and_then(|w| w.get(pos)) {
                Some(&m) => u64::from(crate::kernels::rdoq::freq_weight_q10(m, alpha)),
                None => 1024,
            }
        };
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
                let step = if QM && weights.is_some() {
                    step_at(pos, ac_quant, ac_step)
                } else {
                    ac_step
                };
                let gain = step * (2 * abs_c - step);
                let base_gain = (gain.max(0) as u64).saturating_mul(dq_sq);
                let gain_q16 = if weighted {
                    base_gain.saturating_mul(w_at(pos))
                } else {
                    base_gain << 10
                };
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
        let mut sum_gain_w = 0i64;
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
            let flat = if idx == 0 { dc_step } else { ac_step };
            let step = if QM && weights.is_some() {
                step_at(idx, if idx == 0 { dc_quant } else { ac_quant }, flat)
            } else {
                flat
            };
            let abs_c = i64::from(coeffs[idx]).abs();
            let gain = step * (2 * abs_c - step);
            if weighted {
                sum_gain_w += gain * (w_at(idx) as i64);
            } else {
                sum_gain_q0 += gain;
            }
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
        let sample_gain_q16 = if weighted {
            (sum_gain_w.max(0) as u64).saturating_mul(dq_sq)
        } else {
            ((sum_gain_q0.max(0) as u64).saturating_mul(dq_sq)) << 10
        };
        if sample_gain_q16 <= rate_sse_q16 {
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

#[cold]
#[inline(never)]
fn weighted_min_quantizer(
    syntax: &IntraTileSyntax,
    tx: &TransformBlock,
    base_min_q: u32,
) -> core::result::Result<u32, TileWriterError> {
    let m_min = i32::from(crate::user_qm::min_block_weight(syntax, tx)?.min(32));
    Ok(splot_recon::qm_weighted_quantizer(base_min_q, m_min))
}

#[inline]
fn min_weighted_quantizer(
    syntax: &IntraTileSyntax,
    tx: &TransformBlock,
    qindex: u32,
    bit_depth: splot_recon::BitDepth,
) -> core::result::Result<u32, TileWriterError> {
    let (plane, deltas) = (plane_id(tx.plane)?, syntax.quantizer_deltas());
    let min_q = dc_quantizer(plane, qindex, deltas, bit_depth)
        .min(ac_quantizer(plane, qindex, deltas, bit_depth));
    if syntax.quant_matrices().is_some() {
        weighted_min_quantizer(syntax, tx, min_q)
    } else {
        Ok(min_q)
    }
}

#[inline]
fn block_empty_energy_limit(
    cache: &FastZeroCache,
    syntax: &IntraTileSyntax,
    tx: &TransformBlock,
    (qindex, bit_depth, lambda): (u32, splot_recon::BitDepth, Lambda),
    (log2_w, log2_h, dq_denom, rounding): (u32, u32, u32, u32),
) -> core::result::Result<f32, TileWriterError> {
    let min_q = min_weighted_quantizer(syntax, tx, qindex, bit_depth)?;
    let scalar_limit = Quantizer::empty_energy(min_q, dq_denom, rounding);
    if tx.plane == 0 && syntax.uses_tcq(tx) {
        let area = 1usize << (log2_w + log2_h);
        let tcq_limit = cache.empty_energy_tcq(min_q, area, lambda.sse_per_bit_q16());
        Ok(scalar_limit.min(tcq_limit as f32))
    } else {
        Ok(scalar_limit)
    }
}

impl SourceResidualCoder<'_> {
    /// Sets `PrimaryBlock::empty` of the started `tx` by the energy of its
    /// residual. Screen intra RDOQ and lossless coding have other rules for a
    /// level.
    pub(crate) fn find_empty(
        &mut self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
    ) -> core::result::Result<(), TileWriterError> {
        let screen_rdoq = self.fast_zero_cache.is_screen()
            && !self.candidate
            && !self.trial
            && !syntax.leaf_is_inter();
        if screen_rdoq || self.lossless {
            return Ok(());
        }
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let rounding = self.fast_zero_cache.rounding_q8(
            syntax.leaf_is_inter(),
            crate::rd::qindex_8bit(self.qindex, self.bit_depth),
        );
        let dq_denom = Quantizer::dq_denom_without_tcq(log2_w, log2_h);
        let limit = block_empty_energy_limit(
            &self.fast_zero_cache,
            syntax,
            tx,
            (self.qindex, self.bit_depth, self.lambda),
            (log2_w, log2_h, dq_denom, rounding),
        )?;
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
        if screen_rdoq || self.lossless {
            return Ok(false);
        }
        let (log2_w, log2_h) = tx_log2(u.tx_size)?;
        let len = 1usize << (log2_w + log2_h);
        let dq_denom = Quantizer::dq_denom_without_tcq(log2_w, log2_h);
        let rounding = self.fast_zero_cache.rounding_q8(
            syntax.leaf_is_inter(),
            crate::rd::qindex_8bit(self.qindex, self.bit_depth),
        );
        let ctx = (self.qindex, self.bit_depth, self.lambda);
        let shape = (log2_w, log2_h, dq_denom, rounding);
        let limit = block_empty_energy_limit(&self.fast_zero_cache, syntax, u, ctx, shape)?.min(
            block_empty_energy_limit(&self.fast_zero_cache, syntax, v, ctx, shape)?,
        );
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder_syntax::{InterMode, InterModes, InterPrediction, MotionVector, TxType};
    use crate::headers::{InterFrameParams, KeyFrameTxParams, build_inter_frame_header};
    use splot_core::headers::frame::QmSetLevels;
    use splot_recon::BitDepth;

    #[test]
    fn find_empty_and_drop_sparse_tx_account_for_quantizer_matrices() {
        use splot_core::headers::quantizer_matrix::{
            FundamentalQmTransform, QuantizerMatrixLevel, QuantizerMatrixObu, UserDefinedQmPlane,
            UserDefinedQmTransform,
        };

        let mut cfg = crate::Config::new(64, 64);
        cfg.rate_control = crate::RateControlMode::ConstantQp { qp: 120 };
        let mut coder = crate::intra_frame::IntraFrameCoder::new(&cfg).unwrap();
        let src = crate::SourceFrame::new(
            &cfg,
            0,
            [vec![128; 64 * 64], vec![128; 32 * 32], vec![128; 32 * 32]],
        )
        .unwrap();
        let key = coder
            .encode_frame(&src, &crate::gop::plan(0, cfg.keyint), 120)
            .unwrap();
        let _ = key;

        let inter = build_inter_frame_header(
            &coder.sequence,
            coder.state.references.header_view(),
            &InterFrameParams {
                base_q_idx: 120,
                order_hint: 1,
                refresh_frame_flags: 1,
                show_frame: true,
                tx: KeyFrameTxParams {
                    qm_levels: Some(QmSetLevels {
                        qm_y: 8,
                        qm_u: 8,
                        qm_v: 8,
                    }),
                    ..KeyFrameTxParams::default()
                },
                ..InterFrameParams::default()
            },
        )
        .unwrap();
        let mut syntax =
            IntraTileSyntax::new(&coder.sequence, &inter.core, &coder.state.references, 0).unwrap();
        let root = syntax.superblock_root(0, 0);
        syntax.begin_superblock(root);
        let leaf = syntax.leaf(root).unwrap();
        let pred = InterPrediction::Single(InterModes {
            ref_frame: 0,
            mode: InterMode::Global,
            drl: 0,
            mv: MotionVector::default(),
            filter: splot_recon::InterpolationFilter::EightTap,
            precision: None,
            amvd: false,
            interintra: None,
            bawp: None,
        });
        let blocks = syntax.plan_inter_leaf(&leaf, pred).unwrap();
        let mut tx_block = blocks[0];
        tx_block.tx_size = 1;
        tx_block.tx_type = TxType::DctDct;

        let min_q_dct = min_weighted_quantizer(&syntax, &tx_block, 120, BitDepth::Eight).unwrap();
        tx_block.tx_type = TxType::Idtx;
        let min_q_idtx = min_weighted_quantizer(&syntax, &tx_block, 120, BitDepth::Eight).unwrap();
        assert!(min_q_dct <= min_q_idtx);
        assert!(crate::user_qm::min_block_weight(&syntax, &tx_block).unwrap() <= 32);

        tx_block.tx_type = TxType::DctDct;
        let low_obu = QuantizerMatrixObu::new(
            1 << 8,
            false,
            vec![QuantizerMatrixLevel::user_defined(
                8,
                FundamentalQmTransform::ALL
                    .into_iter()
                    .map(|t| {
                        let (w, h) = t.dimensions();
                        UserDefinedQmTransform::new(
                            t,
                            vec![UserDefinedQmPlane::new(
                                w,
                                h,
                                vec![16; usize::from(w) * usize::from(h)],
                            )],
                        )
                    })
                    .collect(),
            )],
        );
        let low_user = crate::encoder_syntax::EncoderUserQm::from_obu(&low_obu).unwrap();
        let low_start = coder
            .state
            .references
            .frame_start(&inter.core)
            .unwrap()
            .with_user_qm(low_user);
        let mut low_syntax = IntraTileSyntax::with_start(
            &coder.sequence,
            &inter.core,
            &coder.state.references,
            &low_start,
            0,
        )
        .unwrap();
        let low_root = low_syntax.superblock_root(0, 0);
        low_syntax.begin_superblock(low_root);
        let low_leaf = low_syntax.leaf(low_root).unwrap();
        let low_tx = TransformBlock {
            tx_size: 1,
            tx_type: TxType::DctDct,
            ..low_syntax.plan_inter_leaf(&low_leaf, pred).unwrap()[0]
        };

        let flat_inter = build_inter_frame_header(
            &coder.sequence,
            coder.state.references.header_view(),
            &InterFrameParams {
                base_q_idx: 120,
                order_hint: 1,
                refresh_frame_flags: 1,
                show_frame: true,
                ..InterFrameParams::default()
            },
        )
        .unwrap();
        let mut flat_syntax = IntraTileSyntax::new(
            &coder.sequence,
            &flat_inter.core,
            &coder.state.references,
            0,
        )
        .unwrap();
        let flat_root = flat_syntax.superblock_root(0, 0);
        flat_syntax.begin_superblock(flat_root);
        let flat_leaf = flat_syntax.leaf(flat_root).unwrap();
        let flat_blocks = flat_syntax.plan_inter_leaf(&flat_leaf, pred).unwrap();
        let flat_tx = TransformBlock {
            tx_size: 1,
            tx_type: TxType::DctDct,
            ..flat_blocks[0]
        };
        let min_q_low = min_weighted_quantizer(&low_syntax, &low_tx, 120, BitDepth::Eight).unwrap();
        let min_q_flat =
            min_weighted_quantizer(&flat_syntax, &flat_tx, 120, BitDepth::Eight).unwrap();
        assert!(min_q_low < min_q_flat);

        let lambda = Lambda::from_qindex(120, BitDepth::Eight).unwrap();
        let lim_qm = block_empty_energy_limit(
            &FastZeroCache::for_frame(&crate::preset::PRESETS[9], lambda, (1, 1)),
            &low_syntax,
            &low_tx,
            (120, BitDepth::Eight, lambda),
            (3, 3, 2, 128),
        )
        .unwrap();
        let lim_flat = block_empty_energy_limit(
            &FastZeroCache::for_frame(&crate::preset::PRESETS[9], lambda, (1, 1)),
            &flat_syntax,
            &flat_tx,
            (120, BitDepth::Eight, lambda),
            (3, 3, 2, 128),
        )
        .unwrap();
        assert!(lim_qm < lim_flat);

        let mut target = ((lim_qm + lim_flat) * 0.5).floor() as i64;
        let mut src_qm = SourceResidualCoder::new(
            (1, 1),
            120,
            BitDepth::Eight,
            &crate::preset::PRESETS[9],
            lambda,
        );
        let mut src_flat = SourceResidualCoder::new(
            (1, 1),
            120,
            BitDepth::Eight,
            &crate::preset::PRESETS[9],
            lambda,
        );
        let res_qm = &mut src_qm.block.get_or_insert_default().0.residual;
        res_qm.resize(64, 0);
        for dst in &mut res_qm[..64] {
            if target <= 0 {
                break;
            }
            let v = target.isqrt().clamp(1, 32767);
            *dst = v as i32;
            target -= v * v;
        }
        let res_flat = &mut src_flat.block.get_or_insert_default().0.residual;
        res_flat.resize(64, 0);
        res_flat[..64].copy_from_slice(&src_qm.block.as_ref().unwrap().0.residual[..64]);
        src_qm.find_empty(&low_syntax, &low_tx).unwrap();
        src_flat.find_empty(&flat_syntax, &flat_tx).unwrap();
        assert!(!src_qm.block.as_ref().unwrap().0.empty);
        assert!(src_flat.block.as_ref().unwrap().0.empty);

        let nat_cache = FastZeroCache::for_frame(&crate::preset::PRESETS[0], lambda, (1, 1));
        assert!(!nat_cache.is_screen());
        let scr_cache = FastZeroCache::for_frame(&crate::preset::SCREEN_PRESETS[0], lambda, (1, 1));
        assert!(scr_cache.is_screen());

        let lambda = Lambda::from_qindex(120, BitDepth::Eight).unwrap();
        let mut cache = FastZeroCache::for_frame(&crate::preset::PRESETS[9], lambda, (1, 1));
        cache.configure(true, false);
        cache.freq_weight_alpha = 100;

        let (params_qm, _) = crate::encoder_syntax::recon_params_for_segment(
            120,
            splot_recon::PlaneId::Y,
            (3, 3),
            (TxType::DctDct, false, false),
            (
                BitDepth::Eight,
                syntax.quant_matrices(),
                syntax.quantizer_deltas(),
            ),
            syntax.user_quant_matrices(),
            0,
        )
        .unwrap();
        assert!(params_qm.qm.is_some());

        let mut buf = [0u8; 16];
        let weights = crate::user_qm::resolve_block_weights(&params_qm, &mut buf)
            .unwrap()
            .unwrap();
        let strong_pos = weights
            .iter()
            .enumerate()
            .max_by_key(|&(_, w)| *w)
            .map(|(i, _)| i)
            .unwrap();
        assert!(weights[strong_pos] > 32);

        let step = ((splot_recon::qm_weighted_quantizer(
            params_qm.ac_quant,
            i32::from(weights[strong_pos]),
        ) + 4)
            >> 3)
            / params_qm.dq_denom;
        let mut coeffs = [0i32; 64];
        coeffs[strong_pos] = (step / 2 + 1) as i32;
        let mut levels = vec![0i32; 64];
        levels[strong_pos] = 1;
        let scan = coefficient_scan(&tx_block).unwrap();
        let eob = scan
            .iter()
            .position(|&p| usize::from(p) == strong_pos)
            .unwrap()
            + 1;
        cache.set_last_eob(Some(eob));
        cache.drop_sparse_tx(
            &syntax,
            &tx_block,
            (&coeffs, &mut levels),
            (false, &params_qm),
        );
        assert!(levels.is_empty());
    }
}
