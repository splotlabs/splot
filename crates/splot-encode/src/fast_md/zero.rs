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

const TX_SIZES: usize = splot_core::tables::conversion::TX_WIDTH_LOG2.len();

/// Cached per-(qindex, segment, ddt, rounding) zero-skip thresholds (`fast_md >= 2`).
#[derive(Default)]
pub(crate) struct FastZeroCache {
    enabled: bool,
    screen: bool,
    non_ref: bool,
    key: Option<(u32, u32, u8, bool)>,
    thresh: [[u32; TX_SIZES]; 3],
    pending_rect: (usize, usize, usize, usize),
    pending_luma_satd: Option<u64>,
    luma_sse_thresh: u64,
    chroma_sse_thresh: u64,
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
        self.key = None;
    }

    pub(crate) const fn set_screen(&mut self, screen: bool) {
        self.screen = screen;
        self.key = None;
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
        if !self.enabled {
            96
        } else if qindex < 96 || (inter && !self.screen && !self.non_ref) {
            84
        } else {
            80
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

    /// Caches the scaled SAD limit for DCT. A residual that passes either SSE
    /// limit must also satisfy SAD² ≤ area × max(SSE limits).
    pub(crate) fn check_strided(
        &mut self,
        syntax: &IntraTileSyntax,
        (source, stride): (&[u16], usize),
        (prediction, pred_stride): (&[u16], usize),
        tx: &TransformBlock,
        (qindex, bit_depth, rounding_q8): (u32, BitDepth, u32),
    ) -> bool {
        if !self.enabled || qindex == 0 {
            return false;
        }
        if syntax.uses_tcq(tx) || syntax.parity_hiding(tx).is_some() {
            return false;
        }
        let Ok((log2_w, log2_h)) = tx_log2(tx.tx_size) else {
            return false;
        };
        let Some(&plane_id) = [
            splot_recon::PlaneId::Y,
            splot_recon::PlaneId::U,
            splot_recon::PlaneId::V,
        ]
        .get(tx.plane) else {
            return false;
        };
        let dct = tx.tx_type == crate::encoder_syntax::TxType::DctDct;
        let segment = syntax.leaf_segment_id();
        let ddt = syntax.uses_ddt();
        let key = (qindex, rounding_q8, segment, ddt);
        if dct && self.key != Some(key) {
            self.key = Some(key);
            self.thresh = [[u32::MAX; TX_SIZES]; 3];
        }
        let slot = &mut self.thresh[tx.plane][tx.tx_size];
        let luma = tx.plane == 0;
        let threshold = if dct && *slot != u32::MAX {
            *slot
        } else {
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
                segment,
            ) else {
                return false;
            };
            let step = |q: u32| ((q + 4) >> 3) >> params.dq_denom.trailing_zeros();
            let ac = step(params.ac_quant);
            let recon = if luma {
                ac
            } else {
                ac.min(step(params.dc_quant))
            };
            let zero = ((256 - rounding_q8) * recon).div_ceil(256);
            let scale = zero << ((log2_w.min(5) + log2_h.min(5)) / 2);
            let shift = match (luma, dct, self.screen) {
                (true, true, true) => 4,
                (true, ..) => 1,
                (false, true, false) => 2,
                (false, ..) => 3,
            };
            let threshold = scale >> shift;
            if dct {
                *slot = threshold;
            }
            threshold
        };
        let (w, h) = (1usize << log2_w, 1usize << log2_h);
        let Ok(dims) = BlockDims::new(w, h) else {
            return false;
        };
        let limit = u64::from(threshold);
        if dct
            && luma
            && self.pending_rect == (tx.x, tx.y, w, h)
            && self
                .pending_luma_satd
                .take()
                .is_some_and(|cost| cost == 0 || !self.screen && cost <= limit)
        {
            return true;
        }
        let sad = u64::from(kernels().sad(source, stride, prediction, pred_stride, dims));
        if sad <= limit {
            return true;
        }
        if !dct || self.screen {
            return false;
        }
        let mut max_sse = if luma {
            self.luma_sse_thresh
        } else {
            self.chroma_sse_thresh
        };
        if qindex >= 96 && sad <= 2 * limit {
            max_sse = max_sse.max(6 * limit);
        }
        sad * sad <= max_sse.saturating_mul((w * h) as u64)
            && kernels().sse(source, stride, prediction, pred_stride, dims) <= max_sse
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
