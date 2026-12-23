// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fast deadzone rounding and sparse inter block removal (`fast_md >= 2`).

use crate::encoder_syntax::{IntraTileSyntax, TransformBlock, tx_log2};
use crate::intra_frame::SourceResidualCoder;
use crate::kernels::{BlockDims, kernels};
use crate::preset::{PresetContext, PresetParams};
use crate::rd::Lambda;
use crate::tile_writer::TileWriterError;

/// The quantization state of the fast path (`fast_md >= 2`).
#[derive(Default)]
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
            && !preset.inter_ist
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

    /// Clears sparse inter blocks whose transform gain trails `lambda * rate`.
    pub(crate) fn drop_sparse_inter(
        &mut self,
        syntax: &IntraTileSyntax,
        tx: &TransformBlock,
        coeffs: &[i32],
        levels: &mut Vec<i32>,
        (lossless, tcq_on, dc_quant, ac_quant, dq_denom): (bool, bool, u32, u32, u32),
    ) {
        self.last_eob = None;
        if !self.is_enabled()
            || self.screen
            || levels.is_empty()
            || lossless
            || tcq_on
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
        let (w, h) = (
            tx_log2(tx.tx_size).map_or(0, |(lw, _)| 1usize << lw.min(5)),
            tx_log2(tx.tx_size).map_or(0, |(_, lh)| 1usize << lh.min(5)),
        );
        let Ok(scan) = crate::encoder_syntax::type_scan(w, h, tx.tx_type) else {
            return;
        };
        let mut eob = 0usize;
        if levels.first().copied().unwrap_or(0) != 0 && levels[1..].iter().all(|&l| l == 0) {
            eob = 1;
        } else {
            for (c, &pos_u16) in scan.iter().enumerate().rev() {
                if levels[usize::from(pos_u16)] != 0 {
                    eob = c + 1;
                    break;
                }
            }
        }
        if eob == 0 {
            levels.clear();
            self.last_eob = Some(0);
            return;
        }
        let tail_mult = if self.non_ref { 14 } else { 8 };
        let tail_floor = 1;
        let dq_sq = u64::from(dq_denom).saturating_mul(u64::from(dq_denom));
        let mut c = eob;
        let mut new_eob = eob;
        while c > 1 && c > tail_floor {
            c -= 1;
            let pos = usize::from(scan[c]);
            let l = levels[pos];
            if l == 0 {
                continue;
            }
            if l.abs() > 1 {
                new_eob = c + 1;
                break;
            }
            let step = ac_step;
            let abs_c = i64::from(coeffs[pos]).abs();
            let gain_q0 = step * (2 * abs_c - step);
            let gain_q16 = (gain_q0.max(0) as u64).saturating_mul(dq_sq) << 10;
            let eff_rate_q16 = lambda_q16.saturating_mul(tail_mult);
            if gain_q16 <= eff_rate_q16 {
                levels[pos] = 0;
                new_eob = c;
            } else {
                new_eob = c + 1;
                break;
            }
        }
        while new_eob > 0 && levels[usize::from(scan[new_eob - 1])] == 0 {
            new_eob -= 1;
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

impl SourceResidualCoder<'_> {
    pub(crate) fn source_residual(
        &self,
        tx: &TransformBlock,
        prediction: &[u16],
        residual: &mut Vec<i32>,
    ) -> core::result::Result<(u32, u32), TileWriterError> {
        let (log2_w, _) = tx_log2(tx.tx_size)?;
        self.source_residual_strided(tx, (prediction, 1usize << log2_w), residual)
    }

    pub(crate) fn source_residual_strided(
        &self,
        tx: &TransformBlock,
        (prediction, pred_stride): (&[u16], usize),
        residual: &mut Vec<i32>,
    ) -> core::result::Result<(u32, u32), TileWriterError> {
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let (w, h) = (1usize << log2_w, 1usize << log2_h);
        let (source, stride) = self.source.at(tx);
        let dims = BlockDims::new(w, h).map_err(crate::intra_frame::kernel)?;
        if residual.len() < w * h {
            residual.resize(w * h, 0);
        }
        kernels().residual(
            source,
            stride,
            prediction,
            pred_stride,
            dims,
            &mut residual[..w * h],
        );
        Ok((log2_w, log2_h))
    }
}
