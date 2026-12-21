// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fast zero-residual gating (`fast_md >= 2`).

use splot_recon::BitDepth;

use crate::encoder_syntax::{IntraTileSyntax, TransformBlock, tx_log2};
use crate::intra_frame::SourceResidualCoder;
use crate::kernels::{BlockDims, kernels};
use crate::preset::PresetParams;
use crate::rd::Lambda;
use crate::tile_writer::TileWriterError;

/// Cached per-(qindex, segment, ddt, rounding) zero-skip thresholds (`fast_md >= 2`).
pub(crate) struct FastZeroCache {
    enabled: bool,
    screen: bool,
    non_ref: bool,
    qindex: u32,
    segment: u8,
    ddt: bool,
    rounding_q8: u32,
    valid: bool,
    thresh: [u64; 75],
    pending_rect: (usize, usize, usize, usize),
    pending_luma_satd: Option<u64>,
    luma_sse_thresh: u64,
    chroma_sse_thresh: u64,
    luma_lambda_q16: u64,
    chroma_lambda_q16: u64,
    last_eob: Option<usize>,
}

impl Default for FastZeroCache {
    fn default() -> Self {
        Self {
            enabled: false,
            screen: false,
            non_ref: false,
            qindex: 0,
            segment: 0,
            ddt: false,
            rounding_q8: 0,
            valid: false,
            thresh: [u64::MAX; 75],
            pending_rect: (0, 0, 0, 0),
            pending_luma_satd: None,
            luma_sse_thresh: 0,
            chroma_sse_thresh: 0,
            luma_lambda_q16: 0,
            chroma_lambda_q16: 0,
            last_eob: None,
        }
    }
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
        self.valid = false;
    }

    pub(crate) const fn set_screen(&mut self, screen: bool) {
        self.screen = screen;
        self.valid = false;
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
        self.luma_sse_thresh = (self.luma_lambda_q16.saturating_mul(5)) >> 16;
        self.chroma_sse_thresh = (self.chroma_lambda_q16.saturating_mul(4)) >> 16;
    }

    pub(crate) const fn prefers_dct_only(&self, lossless: bool, preset: &PresetParams) -> bool {
        self.enabled
            && !lossless
            && crate::tx_choice::tx_type_candidates(preset) <= 1
            && !preset.inter_ist
    }

    pub(crate) const fn set_pending_luma_satd(
        &mut self,
        rect: (usize, usize, usize, usize),
        satd: Option<u64>,
    ) {
        self.pending_rect = rect;
        self.pending_luma_satd = satd;
    }

    pub(crate) const fn clear_pending(&mut self) {
        self.pending_luma_satd = None;
    }

    pub(crate) const fn clear_last_eob(&mut self) {
        self.last_eob = None;
    }

    pub(crate) const fn set_last_eob(&mut self, eob: Option<usize>) {
        self.last_eob = eob;
    }

    pub(crate) const fn take_last_eob(&mut self) -> Option<usize> {
        let eob = self.last_eob;
        self.last_eob = None;
        eob
    }

    pub(crate) const fn is_screen(&self) -> bool {
        self.screen
    }

    pub(crate) const fn rounding_q8(&self, inter: bool, qindex: u32) -> u32 {
        if self.enabled {
            if self.non_ref && inter && !self.screen {
                if qindex < 96 { 64 } else { 60 }
            } else if qindex < 96 {
                84
            } else if self.screen {
                80
            } else if inter {
                68
            } else {
                80
            }
        } else {
            96
        }
    }

    pub(crate) fn skip_tx_block(
        &mut self,
        syntax: &IntraTileSyntax,
        source: &crate::intra_frame::PaddedSource,
        prediction: Option<&[u16]>,
        tx: &TransformBlock,
        (qindex, bit_depth): (u32, BitDepth),
    ) -> core::result::Result<bool, TileWriterError> {
        let pred = match prediction {
            Some(p) => Some((p, 1usize << tx_log2(tx.tx_size)?.0)),
            None => syntax.workspace_strided(tx),
        };
        let q = (
            qindex,
            bit_depth,
            self.rounding_q8(syntax.leaf_is_inter(), qindex),
        );
        Ok(pred.is_some_and(|pred| self.check_strided(syntax, source.at(tx), pred, tx, q)))
    }

    pub(crate) fn check_strided(
        &mut self,
        syntax: &IntraTileSyntax,
        (source, stride): (&[u16], usize),
        (prediction, pred_stride): (&[u16], usize),
        tx: &TransformBlock,
        (qindex, bit_depth, rounding_q8): (u32, BitDepth, u32),
    ) -> bool {
        if !self.enabled || qindex == 0 || (!self.non_ref && (self.screen || qindex < 112)) {
            return false;
        }
        if tx.tx_type != crate::encoder_syntax::TxType::DctDct {
            return fast_zero_decision_strided(
                syntax,
                (source, stride),
                (prediction, pred_stride),
                tx,
                (qindex, bit_depth, rounding_q8),
            );
        }
        if syntax.uses_tcq(tx) || syntax.parity_hiding(tx).is_some() {
            return false;
        }
        let Ok((log2_w, log2_h)) = tx_log2(tx.tx_size) else {
            return false;
        };
        if tx.plane >= 3 || !(2..=6).contains(&log2_w) || !(2..=6).contains(&log2_h) {
            return false;
        }
        let segment = syntax.leaf_segment_id();
        let ddt = syntax.uses_ddt();
        if !self.valid
            || self.qindex != qindex
            || self.segment != segment
            || self.ddt != ddt
            || self.rounding_q8 != rounding_q8
        {
            self.qindex = qindex;
            self.segment = segment;
            self.ddt = ddt;
            self.rounding_q8 = rounding_q8;
            self.valid = true;
            self.thresh.fill(u64::MAX);
        }
        let slot = tx.plane * 25 + (log2_w as usize - 2) * 5 + (log2_h as usize - 2);
        let mut zero_thresh = self.thresh[slot];
        if zero_thresh == u64::MAX {
            let plane_id = [
                splot_recon::PlaneId::Y,
                splot_recon::PlaneId::U,
                splot_recon::PlaneId::V,
            ][tx.plane];
            let Ok((params, _)) = crate::encoder_syntax::recon_params_for_segment(
                qindex,
                plane_id,
                (log2_w, log2_h),
                (tx.tx_type, false, ddt),
                (
                    bit_depth,
                    syntax.quant_matrices(),
                    syntax.quantizer_deltas(),
                ),
                syntax.user_quant_matrices(),
                syntax.leaf_segment_id(),
            ) else {
                return false;
            };
            let recon1_dc = ((params.dc_quant + 4) >> 3) >> params.dq_denom.trailing_zeros();
            let recon1_ac = ((params.ac_quant + 4) >> 3) >> params.dq_denom.trailing_zeros();
            let recon1 = if tx.plane > 0 {
                recon1_dc.min(recon1_ac)
            } else {
                recon1_ac
            };
            zero_thresh = u64::from(((256 - rounding_q8) * recon1).div_ceil(256));
            self.thresh[slot] = zero_thresh;
        }
        let (w, h) = (1usize << log2_w, 1usize << log2_h);
        let Ok(dims) = BlockDims::new(w, h) else {
            return false;
        };
        let half_sum = (log2_w.min(5) + log2_h.min(5)) / 2;
        let area = (w * h) as u64;
        if tx.plane > 0 {
            let sad = u64::from(kernels().sad(source, stride, prediction, pred_stride, dims));
            if self.screen {
                return sad == 0;
            }
            if sad <= ((zero_thresh << half_sum) >> if self.non_ref { 2 } else { 3 }) {
                return true;
            }
            if !self.non_ref {
                return false;
            }
            if qindex >= 96 && sad <= ((zero_thresh << half_sum) >> 1) {
                let max_sse = ((zero_thresh << half_sum) >> 1).saturating_mul(3);
                if kernels().sse(source, stride, prediction, pred_stride, dims) <= max_sse {
                    return true;
                }
            }
            let sse_thresh = self.chroma_sse_thresh;
            return sse_thresh > 0
                && sad.saturating_mul(sad) <= sse_thresh.saturating_mul(area)
                && kernels().sse(source, stride, prediction, pred_stride, dims) <= sse_thresh;
        }
        let luma_thresh = if self.non_ref {
            zero_thresh << half_sum.saturating_sub(1)
        } else {
            zero_thresh << half_sum.saturating_sub(2)
        };
        if let Some(satd) = self.pending_luma_satd
            && self.pending_rect == (tx.x, tx.y, w, h)
        {
            self.pending_luma_satd = None;
            if (!self.screen && satd <= luma_thresh) || satd == 0 {
                return true;
            }
        }
        let sad = u64::from(kernels().sad(source, stride, prediction, pred_stride, dims));
        if self.screen {
            return sad == 0
                || (qindex >= 120 && sad <= (zero_thresh << half_sum.saturating_sub(1)));
        }
        if sad <= luma_thresh {
            return true;
        }
        if qindex >= 96 {
            let luma_thresh_2x = luma_thresh << 1;
            if sad <= luma_thresh_2x {
                let max_sse = luma_thresh_2x.saturating_mul(3);
                if kernels().sse(source, stride, prediction, pred_stride, dims) <= max_sse {
                    return true;
                }
            } else if qindex >= 144 && log2_w + log2_h >= 9 && sad <= (zero_thresh << half_sum) {
                let max_sse = zero_thresh.saturating_mul(zero_thresh) << 3;
                if kernels().sse(source, stride, prediction, pred_stride, dims) <= max_sse {
                    return true;
                }
            }
        }
        let sse_thresh = self.luma_sse_thresh;
        sse_thresh > 0
            && sad.saturating_mul(sad) <= sse_thresh.saturating_mul(area)
            && kernels().sse(source, stride, prediction, pred_stride, dims) <= sse_thresh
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

/// Early-zero check before forward transform using deadzone-scaled SAD.
fn fast_zero_decision_strided(
    syntax: &IntraTileSyntax,
    (source, stride): (&[u16], usize),
    (prediction, pred_stride): (&[u16], usize),
    tx: &TransformBlock,
    (qindex, bit_depth, rounding_q8): (u32, BitDepth, u32),
) -> bool {
    if syntax.uses_tcq(tx) || syntax.parity_hiding(tx).is_some() {
        return false;
    }
    let Ok((log2_w, log2_h)) = tx_log2(tx.tx_size) else {
        return false;
    };
    let Some(plane_id) = [
        splot_recon::PlaneId::Y,
        splot_recon::PlaneId::U,
        splot_recon::PlaneId::V,
    ]
    .get(tx.plane)
    .copied() else {
        return false;
    };
    let Ok((params, _)) = crate::encoder_syntax::recon_params_for_segment(
        qindex,
        plane_id,
        (log2_w, log2_h),
        (tx.tx_type, false, syntax.uses_ddt()),
        (
            bit_depth,
            syntax.quant_matrices(),
            syntax.quantizer_deltas(),
        ),
        syntax.user_quant_matrices(),
        syntax.leaf_segment_id(),
    ) else {
        return false;
    };
    let (w, h) = (1usize << log2_w, 1usize << log2_h);
    let Ok(dims) = BlockDims::new(w, h) else {
        return false;
    };
    let recon1_dc = ((params.dc_quant + 4) >> 3) >> params.dq_denom.trailing_zeros();
    let recon1_ac = ((params.ac_quant + 4) >> 3) >> params.dq_denom.trailing_zeros();
    let recon1 = if tx.plane > 0 {
        recon1_dc.min(recon1_ac)
    } else {
        recon1_ac
    };
    let zero_thresh = u64::from(((256 - rounding_q8) * recon1).div_ceil(256));
    let half_sum = (log2_w.min(5) + log2_h.min(5)) / 2;
    let sad = u64::from(kernels().sad(source, stride, prediction, pred_stride, dims));
    if tx.plane > 0 {
        sad <= ((zero_thresh << half_sum) >> 3)
    } else {
        sad <= (zero_thresh << half_sum.saturating_sub(1))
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
