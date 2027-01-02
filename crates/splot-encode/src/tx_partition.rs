// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Residual-guided transform-partition ranking and sub-block early-exit trials.

use core::ops::Range;

use fearless_simd::{
    Simd, SimdBase as _, SimdInt as _, SimdIntWiden as _, SimdWiden as _, i32x4, i32x8, i64x2,
    i64x4, u64x2, u64x4,
};
use splot_core::tile::InlineVec;

use crate::encoder_syntax::{
    IntraTileSyntax, Ist, LeafBlock, SyntaxSnapshot, TransformBlock, TxPartition, TxType,
};
use crate::intra_frame::SourceResidualCoder;
use crate::mode_decision::TrialCoder;
use crate::rd::coeff_rate::RateSink;
use crate::rd::{Bits, Lambda, RdCost, symbol_cost};
use crate::tile_writer::{
    LeafChoice, ResidualCoder, Result, TileWriterError, TransformDecision, Walk,
};

/// Maximum sub-block rectangles in one [`TxPartition`].
const MAX_PART_REGIONS: usize = 5;

/// Single-pass cell moments and 64-pt high-frequency residual energy of a luma leaf.
#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
pub(crate) struct ResidualStats {
    cols: usize,
    rows: usize,
    w: usize,
    h: usize,
    cell_area: usize,
    sum: [i64; 16],
    sum_sq: [u64; 16],
    hf_64_x: u64,
    hf_64_y: u64,
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn acc_cell_i32x8<S: Simd>(
    v: i32x8<S>,
    prev: Option<i32x8<S>>,
    cell_sum: &mut i64x4<S>,
    cell_sq: &mut u64x4<S>,
    hf_y: &mut u64x4<S>,
) {
    let (s_lo, s_hi) = v.widen();
    *cell_sum = *cell_sum + s_lo + s_hi;
    let (sq_lo, sq_hi) = v.widening_mul(v);
    *cell_sq = *cell_sq + sq_lo.cast_unsigned() + sq_hi.cast_unsigned();
    if let Some(prev_v) = prev {
        let dy = prev_v - v;
        let (lo, hi) = dy.widening_mul(dy);
        *hf_y = *hf_y + (lo.cast_unsigned() >> 1) + (hi.cast_unsigned() >> 1);
    }
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn accumulate_stats_simd<S: Simd>(
    simd: S,
    residual: &[i32],
    stride: usize,
    (w, h): (usize, usize),
    (cols, rows, cw, ch, ch_shift): (usize, usize, usize, usize, u32),
) -> ([i64; 16], [u64; 16], u64, u64) {
    let mut sum = [0i64; 16];
    let mut sum_sq = [0u64; 16];
    let need_x = w == 64;
    let need_y = h == 64;
    if cw == 4 {
        let mut hf_y = u64x2::splat(simd, 0);
        for cr in 0..rows {
            let mut cell_sum = [i64x2::splat(simd, 0); 4];
            let mut cell_sq = [u64x2::splat(simd, 0); 4];
            let r0 = cr << ch_shift;
            for row_idx in r0..r0 + ch {
                let row = &residual[row_idx * stride..row_idx * stride + w];
                let do_y = need_y && (row_idx & 1) == 1;
                let prev_row = if do_y {
                    &residual[(row_idx - 1) * stride..(row_idx - 1) * stride + w]
                } else {
                    row
                };
                for (c, (chunk, pchunk)) in row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(prev_row.as_chunks::<4>().0)
                    .enumerate()
                {
                    let v = i32x4::load_array_ref(simd, chunk);
                    let (s_lo, s_hi) = v.widen();
                    cell_sum[c] = cell_sum[c] + s_lo + s_hi;
                    let (sq_lo, sq_hi) = simd.widening_mul_i32x4(v, v);
                    cell_sq[c] = cell_sq[c] + sq_lo.cast_unsigned() + sq_hi.cast_unsigned();
                    if do_y {
                        let dy = i32x4::load_array_ref(simd, pchunk) - v;
                        let (lo, hi) = simd.widening_mul_i32x4(dy, dy);
                        hf_y = hf_y + (lo.cast_unsigned() >> 1) + (hi.cast_unsigned() >> 1);
                    }
                }
            }
            for c in 0..cols {
                let cell = cr * cols + c;
                sum[cell] = cell_sum[c].reduce_sum();
                sum_sq[cell] = cell_sq[c].reduce_sum();
            }
        }
        return (sum, sum_sq, 0, hf_y.reduce_sum());
    }
    let mut hf_x = u64x4::splat(simd, 0);
    let mut hf_y = u64x4::splat(simd, 0);
    for cr in 0..rows {
        let mut cell_sum = [i64x4::splat(simd, 0); 4];
        let mut cell_sq = [u64x4::splat(simd, 0); 4];
        let r0 = cr << ch_shift;
        for row_idx in r0..r0 + ch {
            let row = &residual[row_idx * stride..row_idx * stride + w];
            let do_y = need_y && (row_idx & 1) == 1;
            let prev_row = if do_y {
                &residual[(row_idx - 1) * stride..(row_idx - 1) * stride + w]
            } else {
                row
            };
            for (c, (cell_row, prev_cell)) in row
                .chunks_exact(cw)
                .zip(prev_row.chunks_exact(cw))
                .enumerate()
            {
                if need_x {
                    let a = i32x8::from_slice(simd, &cell_row[..8]);
                    let b = i32x8::from_slice(simd, &cell_row[8..16]);
                    acc_cell_i32x8(
                        a,
                        do_y.then(|| i32x8::from_slice(simd, &prev_cell[..8])),
                        &mut cell_sum[c],
                        &mut cell_sq[c],
                        &mut hf_y,
                    );
                    acc_cell_i32x8(
                        b,
                        do_y.then(|| i32x8::from_slice(simd, &prev_cell[8..16])),
                        &mut cell_sum[c],
                        &mut cell_sq[c],
                        &mut hf_y,
                    );
                    let (evens, odds) = a.deinterleave(b);
                    let dx = evens - odds;
                    let (lo, hi) = dx.widening_mul(dx);
                    hf_x = hf_x + (lo.cast_unsigned() >> 1) + (hi.cast_unsigned() >> 1);
                } else {
                    for (chunk, pchunk) in cell_row
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .zip(prev_cell.as_chunks::<8>().0)
                    {
                        acc_cell_i32x8(
                            i32x8::load_array_ref(simd, chunk),
                            do_y.then(|| i32x8::load_array_ref(simd, pchunk)),
                            &mut cell_sum[c],
                            &mut cell_sq[c],
                            &mut hf_y,
                        );
                    }
                }
            }
        }
        for c in 0..cols {
            let cell = cr * cols + c;
            sum[cell] = cell_sum[c].reduce_sum();
            sum_sq[cell] = cell_sq[c].reduce_sum();
        }
    }
    (sum, sum_sq, hf_x.reduce_sum(), hf_y.reduce_sum())
}

impl ResidualStats {
    /// Computes cell sums, squared sums, and 64-pt high-frequency axis energy
    /// in one linear pass over `residual`.
    pub(crate) fn from_residual(residual: &[i32], stride: usize, w: usize, h: usize) -> Self {
        let cols = (w / 4).clamp(1, 4);
        let rows = (h / 4).clamp(1, 4);
        let cw = (w / cols).max(1);
        let ch = (h / rows).max(1);
        let cw_shift = cw.trailing_zeros();
        let ch_shift = ch.trailing_zeros();
        let (sum, sum_sq, hf_64_x, hf_64_y) = if cw >= 4
            && cw.is_power_of_two()
            && w == cols * cw
            && ch.is_power_of_two()
            && h == rows * ch
        {
            crate::kernels::encode_simd!(simd => {
                accumulate_stats_simd(simd, residual, stride, (w, h), (cols, rows, cw, ch, ch_shift))
            })
        } else {
            let mut sum = [0i64; 16];
            let mut sum_sq = [0u64; 16];
            let mut hf_64_x = 0u64;
            let mut hf_64_y = 0u64;
            for row_idx in 0..h {
                let row_off = row_idx * stride;
                let cell_row = (row_idx >> ch_shift) * cols;
                let row = &residual[row_off..row_off + w];
                for (col_idx, &sample) in row.iter().enumerate() {
                    let cell = cell_row + (col_idx >> cw_shift);
                    let val = i64::from(sample);
                    sum[cell] += val;
                    sum_sq[cell] += (val * val) as u64;
                    if w == 64 && (col_idx & 1) == 1 {
                        let diff = i64::from(row[col_idx - 1]) - val;
                        hf_64_x += (diff * diff) as u64 / 2;
                    }
                    if h == 64 && (row_idx & 1) == 1 {
                        let diff = i64::from(residual[(row_idx - 1) * stride + col_idx]) - val;
                        hf_64_y += (diff * diff) as u64 / 2;
                    }
                }
            }
            (sum, sum_sq, hf_64_x, hf_64_y)
        };
        Self {
            cols,
            rows,
            w,
            h,
            cell_area: cw * ch,
            sum,
            sum_sq,
            hf_64_x,
            hf_64_y,
        }
    }

    fn region_bits(&self, r_range: Range<usize>, c_range: Range<usize>, lambda_sse: f64) -> f64 {
        let mut region_sum = 0i64;
        let mut region_sq = 0u64;
        let mut cells = 0usize;
        for row in r_range {
            let base = row * self.cols;
            for col in c_range.clone() {
                let idx = base + col;
                region_sum += self.sum[idx];
                region_sq += self.sum_sq[idx];
                cells += 1;
            }
        }
        if cells == 0 {
            return 0.0;
        }
        let area = (cells * self.cell_area) as f64;
        let sum_f = region_sum as f64;
        let sse = (region_sq as f64 - (sum_f * sum_f) / area).max(0.0);
        let var = sse / area;
        0.5 * area * (1.0 + var / lambda_sse).ln() / core::f64::consts::LN_2
    }

    fn partition_regions(
        &self,
        part: TxPartition,
    ) -> InlineVec<(usize, usize, usize, usize), MAX_PART_REGIONS> {
        let mut regions = InlineVec::empty((0, 0, 0, 0));
        let (r_mid, c_mid) = ((self.rows / 2).max(1), (self.cols / 2).max(1));
        match part {
            TxPartition::Split if self.rows >= 2 && self.cols >= 2 => {
                for r0_r1 in [(0, r_mid), (r_mid, self.rows)] {
                    for c0_c1 in [(0, c_mid), (c_mid, self.cols)] {
                        let _ = regions.push((r0_r1.0, r0_r1.1, c0_c1.0, c0_c1.1));
                    }
                }
            }
            TxPartition::Horz if self.rows >= 2 => {
                let _ = regions.push((0, r_mid, 0, self.cols));
                let _ = regions.push((r_mid, self.rows, 0, self.cols));
            }
            TxPartition::Vert if self.cols >= 2 => {
                let _ = regions.push((0, self.rows, 0, c_mid));
                let _ = regions.push((0, self.rows, c_mid, self.cols));
            }
            TxPartition::Horz4 if self.rows == 4 => {
                for row in 0..4 {
                    let _ = regions.push((row, row + 1, 0, self.cols));
                }
            }
            TxPartition::Vert4 if self.cols == 4 => {
                for col in 0..4 {
                    let _ = regions.push((0, self.rows, col, col + 1));
                }
            }
            TxPartition::Horz5 if self.rows == 4 && self.cols >= 2 => {
                for rect in [
                    (0, 1, 0, c_mid),
                    (0, 1, c_mid, self.cols),
                    (1, 3, 0, self.cols),
                    (3, 4, 0, c_mid),
                    (3, 4, c_mid, self.cols),
                ] {
                    let _ = regions.push(rect);
                }
            }
            TxPartition::Vert5 if self.cols == 4 && self.rows >= 2 => {
                for rect in [
                    (0, r_mid, 0, 1),
                    (r_mid, self.rows, 0, 1),
                    (0, self.rows, 1, 3),
                    (0, r_mid, 3, 4),
                    (r_mid, self.rows, 3, 4),
                ] {
                    let _ = regions.push(rect);
                }
            }
            _ => {
                let _ = regions.push((0, self.rows, 0, self.cols));
            }
        }
        regions
    }

    /// Scores `part` in bit-equivalent units combining sub-region log-variance,
    /// partition signaling rate, sub-block overhead, and 64-pt zero-out energy.
    pub(crate) fn score_partition(&self, part: TxPartition, part_cost_q8: u32, rdmult: u64) -> f64 {
        let lambda_sse = ((rdmult as f64) / 65536.0).max(1.0);
        let regions = self.partition_regions(part);
        let mut bits = f64::from(part_cost_q8) / 256.0;
        let sub_count = regions.len();
        if sub_count > 1 {
            bits += 1.5 * ((sub_count - 1) as f64);
        }
        for &(r0, r1, c0, c1) in &*regions {
            bits += self.region_bits(r0..r1, c0..c1, lambda_sse);
        }
        let keeps_x = matches!(
            part,
            TxPartition::Split | TxPartition::Vert | TxPartition::Vert4 | TxPartition::Vert5
        );
        let keeps_y = matches!(
            part,
            TxPartition::Split | TxPartition::Horz | TxPartition::Horz4 | TxPartition::Horz5
        );
        if self.w == 64 && !keeps_x {
            bits += (self.hf_64_x as f64) / lambda_sse;
        }
        if self.h == 64 && !keeps_y {
            bits += (self.hf_64_y as f64) / lambda_sse;
        }
        bits
    }
}

/// Ranks legal [`TxPartition`] candidates for a residual block by Level-0
/// RD heterogeneity, directional asymmetry, and 64-pt zero-out retention.
pub(crate) fn rank_tx_partitions(
    (residual, stride, (w, h)): (&[i32], usize, (usize, usize)),
    allowed: &[TxPartition],
    part_costs: &[u32],
    rdmult: u64,
    max_keep: usize,
) -> InlineVec<TxPartition, 8> {
    let mut out = InlineVec::empty(TxPartition::None);
    if allowed.is_empty() || max_keep == 0 {
        return out;
    }
    if allowed.len() == 1 || residual.len() < h.saturating_sub(1) * stride + w {
        for &part in allowed.iter().take(max_keep) {
            let _ = out.push(part);
        }
        return out;
    }
    let stats = ResidualStats::from_residual(residual, stride, w, h);
    let mut scored: InlineVec<(f64, usize), 8> = InlineVec::empty((0.0, 0));
    for (idx, &part) in allowed.iter().enumerate() {
        let cost_q8 = part_costs.get(idx).copied().unwrap_or(0);
        let score = stats.score_partition(part, cost_q8, rdmult);
        let _ = scored.push((score, idx));
    }
    crate::sort_small_by(&mut scored, |a, b| a.0 < b.0);
    for &(_, idx) in scored.iter().take(max_keep) {
        let _ = out.push(allowed[idx]);
    }
    out
}

/// Frozen CDF signaling costs in Q8 bits for each partition in `allowed`.
pub(crate) fn luma_tx_partition_costs(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    allowed: &[TxPartition],
) -> Result<InlineVec<u32, 8>> {
    let mut costs = InlineVec::empty(0u32);
    syntax.without_cdf_journal(|syntax| -> Result<()> {
        for &part in allowed {
            let mut bits = 0u64;
            syntax.code_luma_tx_partition(leaf, part, |cdf, value| {
                bits += symbol_cost(cdf, value).0;
                Ok::<(), crate::encoder_syntax::EncoderSyntaxError>(())
            })?;
            let _ = costs.push(u32::try_from(bits).unwrap_or(u32::MAX));
        }
        Ok(())
    })?;
    Ok(costs)
}

fn predict_for_luma_residual(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    prediction: crate::encoder_syntax::InterPrediction,
    compound_precision: Option<u8>,
) -> Result<Vec<TransformBlock>> {
    let pure_single = matches!(
        prediction,
        crate::encoder_syntax::InterPrediction::Single(s)
            if s.ref_frame < syntax.reference_count()
                && s.interintra.is_none()
                && s.bawp.is_none()
    );
    if pure_single {
        Ok(syntax.luma_prediction_for_split(leaf, prediction)?)
    } else {
        Ok(syntax.luma_prediction_with_prec(leaf, prediction, compound_precision)?)
    }
}

/// Extracts the full-block luma residual of `choice` into `out` when one
/// primary transform covers the leaf.
pub(crate) fn choice_luma_residual(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    choice: LeafChoice,
    out: &mut Vec<i32>,
) -> Result<bool> {
    let blocks = if let Some(prediction) = choice.inter_pred() {
        let prediction = crate::tile_writer::snap_leaf_prediction(
            syntax,
            leaf,
            prediction,
            choice.compound_precision,
        )?;
        predict_for_luma_residual(syntax, leaf, prediction, choice.compound_precision)?
    } else if choice.intrabc_modes().is_none() {
        let modes = choice.intra_modes();
        if modes.palette.is_some() || modes.fsc {
            return Ok(false);
        }
        let blocks = syntax.plan_leaf(leaf, modes)?;
        if blocks
            .first()
            .is_some_and(|tx| tx.plane == 0 && tx.fills_block)
        {
            syntax.predict(0)?;
        }
        blocks
    } else {
        return Ok(false);
    };
    let Some(tx) = blocks.iter().find(|tx| tx.plane == 0 && tx.fills_block) else {
        return Ok(false);
    };
    syntax.samples.block_residual(tx, out)?;
    Ok(true)
}

/// Predicts `choice`'s full-block luma residual into `residual` and ranks
/// `allowed` using `part_costs` (computing them when `None`).
pub(crate) fn rank_choice_tx_partitions(
    syntax: &mut IntraTileSyntax,
    leaf: &LeafBlock,
    choice: LeafChoice,
    (allowed, part_costs): (&[TxPartition], Option<&[u32]>),
    (rdmult, max_keep): (u64, usize),
    residual: &mut Vec<i32>,
) -> Result<(InlineVec<TxPartition, 8>, InlineVec<u32, 8>)> {
    if !choice_luma_residual(syntax, leaf, choice, residual)? {
        return Ok((InlineVec::empty(TxPartition::None), InlineVec::empty(0u32)));
    }
    let owned = match part_costs {
        Some(_) => InlineVec::empty(0u32),
        None => luma_tx_partition_costs(syntax, leaf, allowed)?,
    };
    let (w, h) = leaf.dimensions()?;
    let ranked = rank_tx_partitions(
        (residual, w, (w, h)),
        allowed,
        part_costs.unwrap_or(&owned),
        rdmult,
        max_keep,
    );
    Ok((ranked, owned))
}

/// Number of luma sub-blocks emitted by `partition`.
pub(crate) const fn partition_subblock_count(partition: TxPartition) -> usize {
    match partition {
        TxPartition::None => 1,
        TxPartition::Horz | TxPartition::Vert => 2,
        TxPartition::Split | TxPartition::Horz4 | TxPartition::Vert4 => 4,
        TxPartition::Horz5 | TxPartition::Vert5 => 5,
    }
}

/// Wraps a [`SourceResidualCoder`] during a multi-sub-block [`TxPartition`]
/// trial so coding stops with [`TileWriterError::Beaten`] once accumulated
/// sub-block RD plus partition signaling cannot beat `best_rd`.
pub(crate) struct SubBlockCutoff<'a, 'b> {
    inner: &'a mut SourceResidualCoder<'b>,
    lambda: Lambda,
    best_rd: u128,
    part_min_rd: u128,
    total_luma: usize,
    luma_done: usize,
    acc_sub_rd: u128,
}

impl<'a, 'b> SubBlockCutoff<'a, 'b> {
    pub(crate) fn new(
        inner: &'a mut SourceResidualCoder<'b>,
        lambda: Lambda,
        best_rd: u128,
        part_cost_q8: u32,
        total_luma: usize,
    ) -> Self {
        let part_min_rd = u128::from(part_cost_q8) * u128::from(lambda.sse_per_bit_q16());
        Self {
            inner,
            lambda,
            best_rd,
            part_min_rd,
            total_luma,
            luma_done: 0,
            acc_sub_rd: 0,
        }
    }
}

impl ResidualCoder for SubBlockCutoff<'_, '_> {
    fn start_leaf(&mut self, leaf: &LeafBlock) -> Result<()> {
        self.inner.start_leaf(leaf)
    }

    fn needs_prediction(&self) -> bool {
        self.inner.needs_prediction()
    }

    fn prefers_dct_only(&self) -> bool {
        self.inner.prefers_dct_only()
    }

    fn take_last_eob(&mut self) -> Option<usize> {
        self.inner.take_last_eob()
    }

    fn code(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
    ) -> Result<TransformDecision> {
        self.inner.code(syntax, tx)
    }

    fn code_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        out: &mut Vec<i32>,
    ) -> Result<(TxType, Ist, u8)> {
        self.inner.code_into(syntax, tx, out)
    }

    fn code_luma(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        tx_types: &[TxType],
    ) -> Result<TransformDecision> {
        self.inner.code_luma(syntax, tx, tx_types)
    }

    fn code_luma_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        tx_types: &[TxType],
        out: &mut Vec<i32>,
    ) -> Result<(TxType, Ist, u8)> {
        let (tx_type, ist, cctx) = self.inner.code_luma_into(syntax, tx, tx_types, out)?;
        self.luma_done += 1;
        if self.best_rd < u128::MAX && self.luma_done < self.total_luma {
            let sub_rd = if out.is_empty() {
                let sse = syntax.samples.block_sse(tx)?;
                RdCost {
                    distortion: sse,
                    rate: Bits(0),
                }
                .cost(self.lambda)
            } else {
                let coded_tx = TransformBlock {
                    tx_type,
                    ist,
                    ..*tx
                };
                self.inner.coded = None;
                self.inner
                    .luma_cost(syntax, &coded_tx, (out, None), (u128::MAX, None))?
                    .unwrap_or(0)
            };
            self.acc_sub_rd = self.acc_sub_rd.saturating_add(sub_rd);
            let slack = u128::from(self.luma_done as u64 * (4 << 8))
                * u128::from(self.lambda.sse_per_bit_q16());
            if self.acc_sub_rd.saturating_sub(slack) + self.part_min_rd >= self.best_rd {
                return Err(TileWriterError::Beaten);
            }
        }
        Ok((tx_type, ist, cctx))
    }

    fn code_chroma_pair(
        &mut self,
        syntax: &mut IntraTileSyntax,
        pair: [&TransformBlock; 2],
    ) -> Result<[TransformDecision; 2]> {
        self.inner.code_chroma_pair(syntax, pair)
    }

    fn check_inter_leaf_skip(
        &mut self,
        syntax: &mut IntraTileSyntax,
        leaf: &LeafBlock,
        tx_partition: TxPartition,
        blocks: (&[TransformBlock], &[Vec<i32>], &[usize]),
    ) -> Result<bool> {
        self.inner
            .check_inter_leaf_skip(syntax, leaf, tx_partition, blocks)
    }

    fn reconstructed(&mut self, syntax: &mut IntraTileSyntax, tx: &TransformBlock) -> Result<()> {
        self.inner.reconstructed(syntax, tx)
    }

    fn palette_map(
        &mut self,
        syntax: &mut IntraTileSyntax,
        leaf: &LeafBlock,
        palette: &crate::encoder_syntax::Palette,
    ) -> Result<&[u8]> {
        self.inner.palette_map(syntax, leaf, palette)
    }
}

impl TrialCoder<'_, '_> {
    /// Codes `choice` over `planes` from `start` with sub-block early exit
    /// against `best_rd` when `total_luma > 1` and tracing is off.
    pub(crate) fn coded_trial_with_cutoff(
        &mut self,
        leaf: &LeafBlock,
        choice: LeafChoice,
        planes: Range<usize>,
        start: &SyntaxSnapshot,
        (best_rd, part_cost_q8, total_luma): (u128, u32, usize),
    ) -> Result<Option<u128>> {
        if self.estimate || total_luma <= 1 || self.coder.trace.is_some() || best_rd == u128::MAX {
            return Ok(Some(self.trial_cost(leaf, choice, planes, start)?));
        }
        self.syntax.restore(start)?;
        let candidate = self.preset.full_trials.at(self.coder.context) == 0;
        self.coder.candidate = candidate;
        self.coder.trial = candidate || !self.preset.tcq_type_trellis;
        let mut sink = RateSink::adapting();
        let res = {
            let mut cutoff =
                SubBlockCutoff::new(self.coder, self.lambda, best_rd, part_cost_q8, total_luma);
            let mut walk = Walk::trial(self.syntax, &mut sink);
            walk.write_leaf(leaf, choice, &mut cutoff, planes.clone())
                .map(|blocks| (blocks, walk.coded))
        };
        (self.coder.candidate, self.coder.trial) = (false, false);
        self.syntax.set_scalar_trial(false);
        let (blocks, coded) = match res {
            Ok(pair) => pair,
            Err(TileWriterError::Beaten) => return Ok(None),
            Err(error) => return Err(error),
        };
        self.coded = coded;
        let mut distortion = 0u64;
        for tx in blocks.iter().filter(|tx| planes.contains(&tx.plane)) {
            distortion += self.syntax.samples.block_sse(tx)?;
        }
        let rd = RdCost {
            distortion,
            rate: sink.bits,
        };
        let (pct, (sx, sy)) = (self.preset.chroma_lambda_pct, self.coder.subsampling);
        let lambda = if planes.start > 0 {
            self.lambda.for_chroma(pct, sx, sy)
        } else {
            self.lambda
        };
        Ok(Some(rd.cost(lambda)))
    }

    /// Residual-guided luma transform partition refinement for an inter leaf
    /// when `preset.inter_tx_split > 0` and legal partitions include splits.
    pub(crate) fn uneven_split(
        &mut self,
        leaf: &LeafBlock,
        choice: LeafChoice,
        start: &SyntaxSnapshot,
    ) -> Result<LeafChoice> {
        let (w, h) = leaf.dimensions()?;
        let Some(prediction) = choice.inter_pred().filter(|_| {
            self.preset.inter_tx_split > 0
                && w.max(h) >= 8
                && choice.tx_partition == TxPartition::None
        }) else {
            return Ok(choice);
        };
        let partitions = self.syntax.luma_tx_partitions(leaf)?;
        if partitions.len() < 2 {
            return Ok(choice);
        }
        let prediction = crate::tile_writer::snap_leaf_prediction(
            self.syntax,
            leaf,
            prediction,
            choice.compound_precision,
        )?;
        let blocks =
            predict_for_luma_residual(self.syntax, leaf, prediction, choice.compound_precision)?;
        let Some(tx) = blocks.iter().find(|tx| tx.plane == 0 && tx.fills_block) else {
            self.syntax.restore(start)?;
            return Ok(choice);
        };
        if w.min(h) >= 8 && w.max(h) < 64 {
            let quadrants = self.syntax.samples.quadrant_sse(tx)?;
            let total: u64 = quadrants.iter().sum();
            let max = quadrants.iter().copied().max().unwrap_or(0);
            if max * 64 <= total * u64::from(self.preset.inter_tx_split) {
                self.syntax.restore(start)?;
                return Ok(choice);
            }
        }
        let part_costs = luma_tx_partition_costs(self.syntax, leaf, &partitions)?;
        let residual = &mut self.coder.scratch[0];
        self.syntax.samples.block_residual(tx, residual)?;
        let ranked = rank_tx_partitions(
            (residual, w, (w, h)),
            &partitions,
            &part_costs,
            self.lambda.sse_per_bit_q16(),
            3,
        );
        if !ranked.iter().any(|&p| p != TxPartition::None) {
            self.syntax.restore(start)?;
            return Ok(choice);
        }
        let mut best_rd = self.trial_cost(leaf, choice, 0..3, start)?;
        let mut best_choice = choice;
        for &tx_partition in &*ranked {
            if tx_partition == TxPartition::None {
                continue;
            }
            let p_idx = partitions
                .iter()
                .position(|&p| p == tx_partition)
                .unwrap_or(0);
            let p_cost = part_costs.get(p_idx).copied().unwrap_or(0);
            let total_luma = partition_subblock_count(tx_partition);
            let cand = LeafChoice {
                tx_partition,
                ..choice
            };
            if let Some(cost) = self.coded_trial_with_cutoff(
                leaf,
                cand,
                0..3,
                start,
                (best_rd, p_cost, total_luma),
            )? && cost < best_rd
            {
                best_rd = cost;
                best_choice = cand;
            }
        }
        self.syntax.restore(start)?;
        Ok(best_choice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oracle_residual_stats(residual: &[i32], stride: usize, w: usize, h: usize) -> ResidualStats {
        let cols = (w / 4).clamp(1, 4);
        let rows = (h / 4).clamp(1, 4);
        let cw = (w / cols).max(1);
        let ch = (h / rows).max(1);
        let (cw_shift, ch_shift) = (cw.trailing_zeros(), ch.trailing_zeros());
        let mut sum = [0i64; 16];
        let mut sum_sq = [0u64; 16];
        for r in 0..h {
            for c in 0..w {
                let idx = (r >> ch_shift) * cols + (c >> cw_shift);
                let v = i64::from(residual[r * stride + c]);
                sum[idx] += v;
                sum_sq[idx] += v.unsigned_abs() * v.unsigned_abs();
            }
        }
        let hf_64_x = if w == 64 {
            (0..h)
                .flat_map(|r| {
                    (0..32).map(move |pair| {
                        let d = i64::from(residual[r * stride + pair * 2])
                            - i64::from(residual[r * stride + pair * 2 + 1]);
                        (d.unsigned_abs() * d.unsigned_abs()) >> 1
                    })
                })
                .sum()
        } else {
            0
        };
        let hf_64_y = if h == 64 {
            (0..32)
                .flat_map(|pair| {
                    (0..w).map(move |c| {
                        let d = i64::from(residual[(pair * 2) * stride + c])
                            - i64::from(residual[(pair * 2 + 1) * stride + c]);
                        (d.unsigned_abs() * d.unsigned_abs()) >> 1
                    })
                })
                .sum()
        } else {
            0
        };
        ResidualStats {
            cols,
            rows,
            w,
            h,
            cell_area: cw * ch,
            sum,
            sum_sq,
            hf_64_x,
            hf_64_y,
        }
    }

    fn verify_case(residual: &[i32], stride: usize, w: usize, h: usize) {
        assert_eq!(
            ResidualStats::from_residual(residual, stride, w, h),
            oracle_residual_stats(residual, stride, w, h),
            "mismatch for {w}x{h} stride={stride}"
        );
    }

    #[test]
    fn from_residual_simd_matches_scalar_oracle() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next_sample = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            ((seed >> 33) % 2047) as i32 - 1023
        };
        let shapes: Vec<(usize, usize)> = [4, 8, 16, 32, 64]
            .into_iter()
            .flat_map(|w| [4, 8, 16, 32, 64].into_iter().map(move |h| (w, h)))
            .chain([(2, 4), (4, 2), (6, 6), (12, 8), (12, 12)])
            .collect();
        for (w, h) in shapes {
            for stride in [w, w + 7] {
                let len = h * stride;
                let patterns: [Vec<i32>; 5] = [
                    vec![0; len],
                    vec![-1023; len],
                    vec![1023; len],
                    (0..len)
                        .map(|i| {
                            if (i / stride + i % stride) & 1 == 0 {
                                1023
                            } else {
                                -1023
                            }
                        })
                        .collect(),
                    (0..len).map(|i| i32::from(i & 1 == 0)).collect(),
                ];
                for buf in &patterns {
                    verify_case(buf, stride, w, h);
                }
                let rand_buf: Vec<i32> = (0..len).map(|_| next_sample()).collect();
                verify_case(&rand_buf, stride, w, h);
            }
        }
    }
}
