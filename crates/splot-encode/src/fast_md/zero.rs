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

    pub(crate) const fn rounding_q8(&self, inter: bool, qindex: u32) -> u32 {
        if !self.enabled {
            96
        } else if qindex < 96 || (inter && !self.screen && !self.non_ref) {
            84
        } else {
            80
        }
    }

    /// Clears sparse inter blocks whose transform gain trails `lambda * rate`,
    /// and then sets the last `eob`. TCQ levels have the coefficient error
    /// `tcq_error` less the energy: they stay or go as a whole, because each
    /// level sets the quantizer of the levels before it in the scan.
    pub(crate) fn drop_sparse_inter(
        &mut self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        coeffs: &[i32],
        levels: &mut Vec<i32>,
        (lossless, tcq_error, dc_quant, ac_quant, dq_denom): (bool, Option<i64>, u32, u32, u32),
    ) {
        if !self.is_enabled()
            || self.screen
            || levels.is_empty()
            || lossless
            || !syntax.leaf_is_inter()
            || tx.ist != crate::encoder_syntax::Ist::default()
            || syntax.parity_hiding(tx).is_some()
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
        let (mut new_eob, tail) = match tcq_error {
            Some(_) => (eob, 1..1),
            None => (usize::from(levels[0] != 0), 1..eob),
        };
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
        let gain = tcq_error.map_or(sum_gain_q0, |error| -error);
        let sample_gain_num = (gain.max(0) as u64).saturating_mul(dq_sq);
        if (sample_gain_num << 10) <= rate_sse_q16 {
            #[cfg(test)]
            if tcq_error.is_some() {
                SPARSE_TCQ.set(SPARSE_TCQ.get() + 1);
            }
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
    /// The TCQ blocks that [`FastZeroCache::drop_sparse_inter`] cleared (tests only).
    pub(crate) static SPARSE_TCQ: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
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
        let limit = Quantizer::empty_energy(dc.min(ac), dq_denom, rounding);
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
}
