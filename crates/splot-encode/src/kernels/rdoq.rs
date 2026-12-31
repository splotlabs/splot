// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Rate-distortion optimized quantization of one transform block of any
//! class, for the § 5.20.7.27 `coeffs()` syntax without TCQ, and the parity
//! fix-up of a block that hides a level parity.
//!
//! The round-to-nearest levels `L` are the candidates. In reverse scan, each
//! coefficient keeps the cheapest of `{L, L - 1, 0}` by
//! `J = D * 2^16 + lambda_q8 * R`: `D` is the squared error between the
//! coefficient and the exact § 7.14.4 reconstruction, in the scale of the
//! forward transform output, and `R` is in 1/256 bit. Contexts see the levels
//! already chosen at later scan positions, in the order the writer codes them.
//! The same pass compares ending at the current coefficient with keeping
//! the best later EOB. Ties keep the later EOB. At `lambda_q8 == 0`, this
//! gives round-to-nearest quantization.
//!
//! The initial round-to-nearest quantization pass runs on
//! [`EncoderKernels::quantize`] so [`super::SimdKernels`] vectorizes it, while
//! the reverse-scan decisions compute `L - 1` reconstructions via
//! [`Quantizer::dequant_at`].
//!
//! [`hide_parity`] fixes a mismatch after quantization by moving one level
//! by one. Minimize the distortion change plus the weighted rate change of
//! that level's symbols in the writer's contexts.

mod eob;
pub(super) mod fsc;

pub(crate) use eob::{coded_len, ranks_2d, raster_end, scan_end, short_end};
pub(crate) use fsc::{FscCosts, rdoq_fsc};

use crate::encoder_syntax::{
    CoeffLevels, MAX_GOLOMB_PREFIX_BITS, MAX_QUANT_MAGNITUDE, ParityHiding, TxType, type_scan,
};
use splot_core::coefficient::{COEFF_BASE_RANGE, LF_NUM_BASE_LEVELS, NUM_BASE_LEVELS};
use splot_core::simd::SimdBackend;
use splot_recon::{BitDepth, TransformClass, dequant_coefficient, qm_weighted_quantizer};

use crate::rd::Bits;
use crate::rd::coeff_rate::EobPolicy;

use super::{EncoderKernels, KernelBuffer, KernelError, Quantizer};

/// One bit in the rate unit (1/256 bit).
pub(crate) const BIT: u32 = 256;
/// Base-level symbol costs per coefficient: the low-frequency `0..=LF_NUM_BASE_LEVELS + 1`.
pub(crate) const BASE_SYMBOLS: usize = LF_NUM_BASE_LEVELS as usize + 2;
/// `coeff_br` symbol costs per coefficient.
pub(crate) const BR_SYMBOLS: usize = COEFF_BASE_RANGE as usize + 1;

/// The quantizer and the adjusted shape of one transform block.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RdoqBlock<'a> {
    /// § 7.14.2 DC quantizer step.
    pub(crate) dc_q2: u32,
    /// § 7.14.2 AC quantizer step.
    pub(crate) ac_q2: u32,
    /// § 7.14.4 `dqDenom`.
    pub(crate) dq_denom: u32,
    /// The active bit depth.
    pub(crate) bit_depth: BitDepth,
    /// `log2` of the adjusted width, `2..=5`.
    pub(crate) log2_width: u32,
    /// `log2` of the adjusted height, `2..=5`.
    pub(crate) log2_height: u32,
    /// Plane index (`0` luma).
    pub(crate) plane: usize,
    /// The coded type: its class picks the scan and the contexts.
    pub(crate) tx_type: TxType,
    /// The § 7.14.4 quantizer-matrix weight of each raster coefficient.
    pub(crate) qm: Option<&'a [u8]>,
}

impl RdoqBlock<'_> {
    /// The § 7.14.4 `q2` of raster coefficient `pos`.
    pub(crate) fn q2(&self, pos: usize) -> u32 {
        let q = if pos == 0 { self.dc_q2 } else { self.ac_q2 };
        match self.qm.and_then(|weights| weights.get(pos)) {
            Some(&m) => qm_weighted_quantizer(q, i32::from(m)),
            None => q,
        }
    }

    /// The [`Quantizer`] of this block with deadzone `rounding_q8`.
    ///
    /// # Errors
    /// Returns the [`Quantizer::new`] and [`Quantizer::with_weights`] errors.
    pub(crate) fn quantizer(&self, rounding_q8: u32) -> Result<Quantizer, KernelError> {
        Quantizer::new(
            self.dc_q2,
            self.ac_q2,
            self.dq_denom,
            self.bit_depth,
            rounding_q8,
        )?
        .with_weights(self.qm)
    }
}

/// The context of one coefficient level, as the writer derives it.
pub(crate) struct LevelContext<'a> {
    /// The levels of the later scan positions, as the writer's grid holds them.
    pub(crate) levels: &'a CoeffLevels,
    /// Scan index.
    pub(crate) c: usize,
    /// Adjusted row.
    pub(crate) row: usize,
    /// Adjusted column.
    pub(crate) col: usize,
    /// `get_lf_limits` puts the coefficient in the low-frequency region.
    pub(crate) is_lf: bool,
    /// The coefficient is the last one (`c == eob - 1`), coded by `coeff_base_eob`.
    pub(crate) is_last: bool,
    /// `(mag + 1) >> 1` capped at 4 over the base-level neighbour template.
    #[cfg(test)]
    pub(crate) base_class: usize,
    /// `(mag + 1) >> 1` capped at 6 over the `coeff_br` neighbour template.
    #[cfg(test)]
    pub(crate) br_class: usize,
}

/// Coefficient symbol costs in 1/256 bit.
///
/// The Golomb remainder is exact, so it is not part of the model. A
/// CDF-backed model holds the tile's `IntraTileSyntax` and the
/// `TransformBlock`, and reads the rows that the
/// writer will use: `txb_skip_cdf`, `eob_pt_cdf` and `eob_extra_cdf` (plus the
/// literal bits) for [`Self::eob`]; `coeff_base_eob_cdf` when `is_last`, else
/// `coeff_base_cdf(ctx.levels, ..)` for [`Self::base`];
/// `coeff_br_cdf(ctx.levels, ..)` for [`Self::br`]; `sign_cdf(ctx.levels, ..)`
/// for [`Self::sign`]. The writer derives the same rows, so it reports a facade
/// error; the model can return a high cost for it.
pub(crate) trait CoeffRates {
    /// The cost of `all_zero` and, for `eob >= 1`, of the `eob` syntax elements.
    fn eob(&mut self, block: &RdoqBlock<'_>, eob: usize) -> u32;

    /// Index `b` is the cost of base level `b` (`coeff_base_eob` symbol `b - 1`
    /// when `is_last`; index 0 is then not used).
    fn base(&mut self, ctx: &LevelContext<'_>) -> [u32; BASE_SYMBOLS];

    /// Index `s` is the cost of `coeff_br` symbol `s`.
    fn br(&mut self, ctx: &LevelContext<'_>) -> [u32; BR_SYMBOLS];

    /// The cost of the sign of a nonzero level (either value).
    fn sign(&mut self, ctx: &LevelContext<'_>) -> u32;

    /// The cost of the sign of a nonzero level with `negative` sign.
    fn sign_for(&mut self, ctx: &LevelContext<'_>, negative: bool) -> u32 {
        let _ = negative;
        self.sign(ctx)
    }

    /// Luma transform-type and IST constraints and costs by `eob`.
    fn eob_policy(&self) -> EobPolicy {
        EobPolicy::UNCONSTRAINED
    }
}

/// A static rate model that needs no CDF state.
#[cfg(test)]
pub(crate) struct ApproxCoeffRates;

/// Cost of base level 0 by neighbour class: more neighbour energy makes zero rarer.
#[cfg(test)]
const ZERO_COST: [u32; 5] = [
    BIT / 5,
    BIT * 7 / 10,
    BIT * 6 / 5,
    BIT * 9 / 5,
    BIT * 12 / 5,
];
/// Cost of base level 1 by neighbour class.
#[cfg(test)]
const ONE_COST: [u32; 5] = [BIT * 3, BIT * 2, BIT * 3 / 2, BIT * 11 / 10, BIT * 4 / 5];
/// Cost of each base level above 1.
#[cfg(test)]
const LEVEL_STEP_COST: u32 = BIT * 6 / 5;

#[cfg(test)]
impl CoeffRates for ApproxCoeffRates {
    fn eob(&mut self, block: &RdoqBlock<'_>, eob: usize) -> u32 {
        if eob == 0 {
            return BIT;
        }
        let eob_pt = if eob <= 2 {
            eob as u32
        } else {
            (eob - 1).ilog2() + 2
        };
        let multisize = block.log2_width + block.log2_height - 4;
        let pt_extra = if eob_pt >= 8 {
            multisize.saturating_sub(3).min(2)
        } else {
            0
        };
        let offset_bits = eob_pt.saturating_sub(2);
        BIT + BIT * eob_pt / 2 + BIT * (pt_extra + offset_bits)
    }

    fn base(&mut self, ctx: &LevelContext<'_>) -> [u32; BASE_SYMBOLS] {
        let class = (ctx.base_class + usize::from(ctx.is_lf)).min(4);
        core::array::from_fn(|b| match (b, ctx.is_last) {
            (_, true) => BIT / 2 + LEVEL_STEP_COST * (b.max(1) as u32 - 1),
            (0, false) => ZERO_COST[class],
            (_, false) => ONE_COST[class] + LEVEL_STEP_COST * (b as u32 - 1),
        })
    }

    fn br(&mut self, ctx: &LevelContext<'_>) -> [u32; BR_SYMBOLS] {
        let tilt = BIT * ctx.br_class as u32 / 8;
        [
            BIT + tilt,
            2 * BIT - tilt / 2,
            3 * BIT - tilt / 2,
            3 * BIT - tilt / 2,
        ]
    }

    fn sign(&mut self, _: &LevelContext<'_>) -> u32 {
        BIT
    }
}

/// RD-optimizes the quantization of `coeffs` (adjusted, row-major) into
/// `levels` and their exact § 7.14.4 reconstruction `dequant`; returns `eob` and,
/// for a block of class 2D whose writer has the contexts of the decisions, the
/// rate of `eob` and the levels.
///
/// # Errors
/// Returns [`KernelError::InvalidTransformShape`] for an adjusted side outside
/// `4..=32`, [`KernelError::BufferLength`] for a buffer that does not hold the
/// block, and [`KernelError::InvalidQuantizer`] for an invalid step.
pub(crate) fn rdoq<K: EncoderKernels, R: CoeffRates + ?Sized>(
    kernels: (&K, SimdBackend),
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    rates: &mut R,
    lambda_q8: u64,
    levels: &mut [i32],
    dequant: &mut [i32],
) -> Result<(usize, Option<Coded>), KernelError> {
    let mut scratch = RDOQ_SCRATCH.take();
    let end = rdoq_in(
        &mut scratch,
        kernels,
        block,
        coeffs,
        (rates, lambda_q8),
        levels,
        dequant,
    );
    RDOQ_SCRATCH.set(scratch);
    end
}

/// The rate of the end position and the levels of a block, and its squared
/// coefficient error less the energy of its coefficients.
pub(crate) type Coded = (Bits, i64);

/// The grids of [`rdoq`], kept between blocks: the levels chosen so far, and a
/// grid without levels.
#[derive(Default)]
struct RdoqScratch {
    grids: Option<Box<[CoeffLevels; 2]>>,
    saved: Vec<(i32, i32)>,
}

type RdoqBuffers<'a> = (&'a mut [CoeffLevels; 2], &'a mut Vec<(i32, i32)>);

impl RdoqScratch {
    /// Two zero grids of the shape and type of `block`, plus reusable level backup storage.
    fn grids(&mut self, block: &RdoqBlock<'_>) -> Result<RdoqBuffers<'_>, KernelError> {
        let (width, height) = (1 << block.log2_width, 1 << block.log2_height);
        if let Some(grids) = &mut self.grids {
            for grid in grids.iter_mut() {
                grid.reset(width, height, block.tx_type)
                    .map_err(|_| shape_error(block))?;
            }
        } else {
            self.grids = Some(Box::new([level_grid(block)?, level_grid(block)?]));
        }
        let grids = self
            .grids
            .as_deref_mut()
            .ok_or_else(|| shape_error(block))?;
        Ok((grids, &mut self.saved))
    }
}

/// A zero grid of the shape and type of `block`.
fn level_grid(block: &RdoqBlock<'_>) -> Result<CoeffLevels, KernelError> {
    if !(2..=5).contains(&block.log2_width) || !(2..=5).contains(&block.log2_height) {
        return Err(shape_error(block));
    }
    CoeffLevels::new(1 << block.log2_width, 1 << block.log2_height, block.tx_type)
        .map_err(|_| shape_error(block))
}

std::thread_local! {
    /// [`RdoqScratch`] kept between blocks; a nested call finds it empty.
    static RDOQ_SCRATCH: core::cell::Cell<RdoqScratch> = core::cell::Cell::default();
}

/// [`rdoq`] with its buffers in `scratch`. Measure each suffix relative to a
/// zero reconstruction. A quantized sample has `|q| <= 2^17`, so the delta
/// `(x - q)² - x² = q(q - 2x)` fits in i64 before scaling by 2^16. Each rate
/// term is below 2^96. The sum over at most 1024 coefficients fits in i128.
#[inline(never)]
fn rdoq_in<K: EncoderKernels, R: CoeffRates + ?Sized>(
    scratch: &mut RdoqScratch,
    (kernels, backend): (&K, SimdBackend),
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    (rates, lambda_q8): (&mut R, u64),
    levels: &mut [i32],
    dequant: &mut [i32],
) -> Result<(usize, Option<Coded>), KernelError> {
    if !(2..=5).contains(&block.log2_width) || !(2..=5).contains(&block.log2_height) {
        return Err(shape_error(block));
    }
    let (width, height) = (1usize << block.log2_width, 1usize << block.log2_height);
    let scan = type_scan(width, height, block.tx_type).map_err(|_| shape_error(block))?;
    let n = width * height;
    if coeffs.len() != n {
        return Err(KernelError::buffer_length(
            KernelBuffer::Coeffs,
            n,
            coeffs.len(),
        ));
    }
    let quantizer = block.quantizer(128)?;
    let nonzero = kernels.quantize(backend, &quantizer, coeffs, levels, dequant)?;
    if nonzero == 0 {
        return Ok((0, None));
    }
    let eob = eob::end(backend, block, scan, levels, nonzero)?;
    let policy = rates.eob_policy();
    let skip = rates.eob(block, 0);
    if policy.cost_for_eob(eob).is_none() && (1..=eob).all(|c| policy.cost_for_eob(c).is_none()) {
        eob::clear(backend, block, scan, 0..eob, levels, dequant)?;
        return Ok((0, Some((Bits(u64::from(skip)), 0))));
    }

    let rate_cost = |rate: u32| i128::from(lambda_q8) * i128::from(rate);
    let ([walk_levels, empty], saved) = scratch.grids(block)?;
    if eob > 1 {
        saved.clear();
        saved.extend(scan[..eob].iter().map(|&p| {
            let pos = usize::from(p);
            (levels[pos], dequant[pos])
        }));
    }
    let mut walk = Walk::new(block, walk_levels);
    let eval_coeff = |walk: &mut Walk<'_>,
                      rates: &mut R,
                      levels: &mut [i32],
                      dequant: &mut [i32],
                      c: usize,
                      pos: usize,
                      is_last: bool| {
        let level = levels[pos];
        if level == 0 {
            let rate = walk.zero_rate(rates, c);
            return (rate_cost(rate), rate, 0i128, 0u32);
        }
        let abs_l = level.unsigned_abs();
        let lo = level - level.signum();
        let delta = |dq: i32| {
            let q = i64::from(dq);
            i128::from(q * (q - 2 * i64::from(coeffs[pos]))) << 16
        };
        let costs = walk.costs(rates, c, is_last, abs_l, None, coeffs[pos] < 0);
        let price = |value: i32, dq| {
            let (rate, next) = costs.rate(value.unsigned_abs(), walk.hr_level_avg);
            let d = delta(dq);
            (d + rate_cost(rate), value, dq, next, rate, d)
        };
        let mut best = price(level, dequant[pos]);
        let mut consider = |value, dq| {
            let candidate = price(value, dq);
            if candidate.0 < best.0 {
                best = candidate;
            }
        };
        if lo != 0 {
            consider(lo, quantizer.dequant_at(pos, lo));
        }
        if abs_l >= 3 && lambda_q8 > 0 {
            let b = base_levels(costs.is_lf);
            let m = costs.max;
            let cliff = if abs_l > b && abs_l <= b + 3 {
                Some(b)
            } else if abs_l >= m && abs_l <= m + 2 {
                Some(m - 1)
            } else {
                None
            };
            if let Some(cliff) = cliff
                && cliff < abs_l - 1
            {
                let candidate = level.signum() * cliff as i32;
                consider(candidate, quantizer.dequant_at(pos, candidate));
            }
        }
        if !is_last {
            consider(0, 0);
        }
        let (j, selected, dq, next, rate, d_cost) = best;
        if selected != level {
            levels[pos] = selected;
            dequant[pos] = dq;
        }
        let selected_abs = selected.unsigned_abs();
        walk.commit(pos, selected_abs, &costs, next);
        (j, rate, d_cost, selected_abs)
    };

    let mut best_eob: Option<usize> = None;
    let mut best_cost = 0i128;
    let (mut coded, mut writes, mut later) = (0u64, false, usize::MAX);
    for c in (0..eob).rev() {
        let pos = usize::from(scan[c]);
        let is_last = c + 1 == eob;
        let (j, rate, d_cost, level) =
            eval_coeff(&mut walk, rates, levels, dequant, c, pos, is_last);
        if best_eob.is_some() {
            best_cost += j;
            coded += u64::from(rate);
        }
        if level != 0
            && (best_eob.is_none() || d_cost < best_cost)
            && let Some(type_cost) = policy.cost_for_eob(c + 1)
        {
            let last_rate = if is_last {
                rate
            } else {
                walk.costs(rates, c, true, level, Some(empty), coeffs[pos] < 0)
                    .rate(level, 0)
                    .0
            };
            let end = rates.eob(block, c + 1);
            let typed = d_cost + rate_cost(last_rate) + rate_cost(end) + rate_cost(type_cost);
            if best_eob.is_none() || typed < best_cost {
                best_eob = Some(c + 1);
                best_cost = typed;
                coded = u64::from(last_rate) + u64::from(end);
                writes = later == usize::MAX || walk.starts_at(c, later);
            }
        }
        if level != 0 {
            later = c;
        }
    }

    let Some(best_eob) = best_eob else {
        eob::clear(backend, block, scan, 0..eob, levels, dequant)?;
        return Ok((0, Some((Bits(u64::from(skip)), 0))));
    };
    let (mut cutoff, mut untyped_best) = if rate_cost(skip) < best_cost {
        (coded, writes) = (u64::from(skip), true);
        (0, rate_cost(skip))
    } else {
        let type_cost = policy.cost_for_eob(best_eob).unwrap_or(0);
        (best_eob, best_cost - rate_cost(type_cost))
    };
    if cutoff < eob {
        eob::clear(backend, block, scan, cutoff..eob, levels, dequant)?;
    }
    if cutoff > 0 && cutoff < eob && !writes {
        for (&p, &(lvl, dq)) in scan[..cutoff].iter().zip(saved.iter()) {
            let pos = usize::from(p);
            levels[pos] = lvl;
            dequant[pos] = dq;
        }
        walk.reset(width, height, block.tx_type)
            .map_err(|_| shape_error(block))?;
        let end = rates.eob(block, cutoff);
        untyped_best = rate_cost(end);
        coded = u64::from(end);
        for c in (0..cutoff).rev() {
            let pos = usize::from(scan[c]);
            let (j, rate, _, _) =
                eval_coeff(&mut walk, rates, levels, dequant, c, pos, c + 1 == cutoff);
            untyped_best += j;
            coded += u64::from(rate);
        }
        let type_cost = policy.cost_for_eob(cutoff).unwrap_or(0);
        if rate_cost(skip) < untyped_best + rate_cost(type_cost) {
            eob::clear(backend, block, scan, 0..cutoff, levels, dequant)?;
            cutoff = 0;
            coded = u64::from(skip);
            untyped_best = rate_cost(skip);
        }
        writes = true;
    }
    let distortion = (untyped_best - i128::from(lambda_q8) * i128::from(coded)) >> 16;
    Ok((cutoff, writes.then_some((Bits(coded), distortion as i64))))
}

/// Moving one level of a block by one: the `J` delta, the row-major
/// position, the new level and its reconstruction.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ParityMove {
    delta: i128,
    pos: usize,
    level: i32,
    dequant: i32,
}

/// RDOQ reports the scan end. Plain quantization reports a nonzero count.
pub(crate) enum QuantizedSpan {
    End(usize),
    Nonzero(SimdBackend, usize),
}

/// Repair a hidden parity mismatch. A unit change at DC always flips it.
/// At an AC position the clipped magnitude must change. A move below the
/// nonzero threshold also satisfies this because it removes a one.
/// Without rates only DC moves and no reverse context walk is needed.
pub(crate) fn hide_parity<R: CoeffRates + ?Sized, E: From<KernelError>>(
    holds: impl FnOnce(&[i32]) -> Result<bool, E>,
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    rates: Option<(&mut R, QuantizedSpan)>,
    lambda_q8: u64,
    (levels, dequant): (&mut [i32], &mut [i32]),
) -> Result<i128, E> {
    if holds(levels)? {
        return Ok(0);
    }
    let shape = || shape_error(block);
    let scan = type_scan(1 << block.log2_width, 1 << block.log2_height, block.tx_type)
        .map_err(|_| shape())?;
    if coeffs.len() != scan.len() || levels.len() != scan.len() {
        return Err(shape().into());
    }
    let (mut rates, end) = match rates {
        Some((rates, QuantizedSpan::End(end))) => (Some(rates), end),
        Some((rates, QuantizedSpan::Nonzero(backend, count))) => {
            (Some(rates), eob::end(backend, block, scan, levels, count)?)
        }
        None => (None, 1),
    };
    let mut grid = rates.is_some().then(|| level_grid(block)).transpose()?;
    let mut walk = grid.as_mut().map(|grid| Walk::new(block, grid));
    if let Some(walk) = &mut walk {
        walk.levels.set_hidden(true);
    }
    let lambda = i128::from(lambda_q8);
    let mut best = None;
    for c in (0..end).rev() {
        let pos = usize::from(scan[c]);
        let level = levels[pos].unsigned_abs();
        let negative = levels[pos] < 0 || (levels[pos] == 0 && coeffs[pos] < 0);
        let costs = rates
            .as_deref_mut()
            .zip(walk.as_ref())
            .map(|(rates, walk)| {
                (
                    walk.costs(rates, c, c + 1 == end, level + 1, None, negative),
                    walk.hr_level_avg,
                )
            });
        let q2 = block.q2(pos);
        let sign = if negative { -1 } else { 1 };
        let price = |m: u32| {
            let dq = dequant_coefficient(sign * m as i32, q2, block.dq_denom, block.bit_depth);
            let d = (i64::from(coeffs[pos]) - i64::from(dq))
                .unsigned_abs()
                .pow(2);
            let (rate, next) = costs
                .as_ref()
                .map_or((0, 0), |(costs, hr)| costs.rate(m, *hr));
            ((i128::from(d) << 16) + lambda * i128::from(rate), dq, next)
        };
        let (kept, _, next) = price(level);
        if pos < dequant.len() && (c == 0 || level <= ParityHiding::MAX_AC) {
            for m in [level + 1, level.wrapping_sub(1)] {
                if m >= MAX_QUANT_MAGNITUDE
                    || (c != 0 && (m.min(level) >= ParityHiding::MAX_AC || m == 0 && c + 1 == end))
                {
                    continue;
                }
                let (j, dq, _) = price(m);
                let candidate = ParityMove {
                    delta: j - kept,
                    pos,
                    level: sign * m as i32,
                    dequant: dq,
                };
                if best.is_none_or(|b| candidate < b) {
                    best = Some(candidate);
                }
            }
        }
        if let (Some(walk), Some((costs, _))) = (&mut walk, &costs) {
            walk.commit(pos, level, costs, next);
        }
    }
    let mv = best.ok_or(KernelError::HiddenParity)?;
    levels[mv.pos] = mv.level;
    dequant[mv.pos] = mv.dequant;
    Ok(mv.delta)
}

/// The writer's reverse-scan state: the level grids and `hrLevelAvg`.
struct Walk<'b> {
    block: &'b RdoqBlock<'b>,
    width: usize,
    #[cfg(test)]
    height: usize,
    scan: &'static [u16],
    levels: &'b mut CoeffLevels,
    /// The chosen levels by position, capped at `maxLevel`.
    #[cfg(test)]
    chosen: Vec<u8>,
    hr_level_avg: u32,
}

/// One coefficient's symbol costs.
struct LevelCosts {
    is_lf: bool,
    plane: usize,
    /// `maxLevel`.
    max: u32,
    /// `1` when the level codes half its magnitude (hidden parity).
    shift: u32,
    base: [u32; BASE_SYMBOLS],
    br: [u32; BR_SYMBOLS],
    sign: u32,
}

impl<'b> Walk<'b> {
    /// The walk of `block` over its zero grid `levels`.
    fn new(block: &'b RdoqBlock<'b>, levels: &'b mut CoeffLevels) -> Self {
        levels.touch_rows((1 << block.log2_height) - 1);
        Self {
            block,
            width: 1 << block.log2_width,
            #[cfg(test)]
            height: 1 << block.log2_height,
            scan: levels.scan(),
            levels,
            #[cfg(test)]
            chosen: vec![0; 1 << (block.log2_width + block.log2_height)],
            hr_level_avg: 0,
        }
    }

    /// Resets the grid and `hrLevelAvg` for a second suffix-exact pass.
    fn reset(
        &mut self,
        width: usize,
        height: usize,
        tx_type: TxType,
    ) -> crate::encoder_syntax::Result<()> {
        self.levels.reset(width, height, tx_type)?;
        self.levels.touch_rows(height - 1);
        #[cfg(test)]
        self.chosen.fill(0);
        self.hr_level_avg = 0;
        Ok(())
    }

    /// Whether no context from scan index `c` on reads the levels so far,
    /// the last one at `later`.
    fn starts_at(&self, c: usize, later: usize) -> bool {
        if self.hr_level_avg != 0 {
            return false;
        }
        let Some(&next_pos) = self.scan.get(later) else {
            return true;
        };
        let pos_rc = |pos: u16| {
            let pos = usize::from(pos);
            (pos >> self.block.log2_width, pos & (self.width - 1))
        };
        let (nr, nc) = pos_rc(next_pos);
        let (cr, cc) = pos_rc(self.scan[c]);
        match self.levels.tx_class() {
            TransformClass::TwoD => nr + nc > cr + cc + 2,
            TransformClass::Horizontal => nc > cc + 4,
            TransformClass::Vertical => nr > cr + 4,
        }
    }

    /// The cost of a zero level at scan index `c` before the last coefficient.
    fn zero_rate<R: CoeffRates + ?Sized>(&self, rates: &mut R, c: usize) -> u32 {
        rates.base(&self.context(c, false, self.levels))[0]
    }

    /// The context at scan index `c` among the later `levels`.
    #[inline]
    fn context<'a>(&self, c: usize, is_last: bool, levels: &'a CoeffLevels) -> LevelContext<'a> {
        let pos = usize::from(self.scan[c]);
        let (row, col) = (pos >> self.block.log2_width, pos & (self.width - 1));
        #[cfg(test)]
        let (base_class, br_class) = if core::ptr::eq(levels, self.levels) {
            self.classes(row, col)
        } else {
            (0, 0)
        };
        LevelContext {
            levels,
            c,
            row,
            col,
            is_lf: levels.is_low_frequency(row, col, self.block.plane),
            is_last,
            #[cfg(test)]
            base_class,
            #[cfg(test)]
            br_class,
        }
    }

    /// The costs at scan index `c` for levels up to `max_candidate`; `empty`
    /// replaces the grid (no later levels) for a coefficient priced as the last.
    fn costs<R: CoeffRates + ?Sized>(
        &self,
        rates: &mut R,
        c: usize,
        is_last: bool,
        max_candidate: u32,
        empty: Option<&CoeffLevels>,
        negative: bool,
    ) -> LevelCosts {
        let plane = self.block.plane;
        let levels = empty.unwrap_or(self.levels);
        let ctx = self.context(c, is_last, levels);
        let (row, col, is_lf) = (ctx.row, ctx.col, ctx.is_lf);
        let max = levels.max_level(c, is_lf, plane);
        let shift = u32::from(levels.hides(c));
        let has_br =
            |level: u32| (level >> shift).min(max) > base_levels(is_lf) && !(is_lf && plane > 0);
        LevelCosts {
            is_lf,
            plane,
            max,
            shift,
            base: rates.base(&ctx),
            br: if has_br(max_candidate) {
                rates.br(&ctx)
            } else {
                [0; BR_SYMBOLS]
            },
            sign: if levels.sign_has_cdf(row, col, plane) {
                rates.sign_for(&ctx, negative)
            } else {
                BIT
            },
        }
    }

    /// The approximate neighbour classes of [`LevelContext`].
    #[cfg(test)]
    fn classes(&self, row: usize, col: usize) -> (usize, usize) {
        let at = |&[dr, dc]: &[i32; 2], cap: u8| {
            let (r, c) = (row + dr as usize, col + dc as usize);
            if r < self.height && c < self.width {
                u32::from(self.chosen[r * self.width + c].min(cap))
            } else {
                0
            }
        };
        let template = &splot_core::tables::conversion::SIG_REF_DIFF_OFFSET[0];
        let near = if self.block.plane == 0 { 5 } else { 3 };
        let base: u32 = template[..near].iter().map(|o| at(o, 3)).sum();
        let br: u32 = template[..3].iter().map(|o| at(o, 5)).sum();
        (
            ((base + 1) >> 1).min(4) as usize,
            ((br + 1) >> 1).min(6) as usize,
        )
    }

    /// Records the chosen level at the raster position from this block's scan.
    #[inline]
    fn commit(&mut self, pos: usize, level: u32, costs: &LevelCosts, next_hr: u32) {
        let capped = (level >> costs.shift).min(costs.max);
        self.hr_level_avg = next_hr;
        #[cfg(test)]
        {
            self.chosen[pos] = capped as u8;
        }
        self.levels
            .set_in_bounds(pos >> self.block.log2_width, pos & (self.width - 1), capped);
    }
}

fn shape_error(block: &RdoqBlock<'_>) -> KernelError {
    KernelError::InvalidTransformShape {
        log2_width: block.log2_width,
        log2_height: block.log2_height,
    }
}

impl LevelCosts {
    /// The rate of `level` and the next `hrLevelAvg`.
    fn rate(&self, level: u32, hr_level_avg: u32) -> (u32, u32) {
        if level == 0 {
            return (self.base[0], hr_level_avg);
        }
        let (coded, max) = (level >> self.shift, self.max);
        let capped = coded.min(max);
        let base = capped.min(base_levels(self.is_lf) + 1);
        let mut rate = self.base[base as usize] + self.sign;
        if base > base_levels(self.is_lf) && !(self.is_lf && self.plane > 0) {
            rate += self.br[(capped - base) as usize];
        }
        if coded < max {
            return (rate, hr_level_avg);
        }
        let x = coded - max;
        let bits = golomb_bits(x, hr_level_avg >> self.shift);
        (rate + bits, ((x << self.shift) + hr_level_avg) >> 1)
    }
}

pub(crate) const fn base_levels(is_lf: bool) -> u32 {
    if is_lf {
        LF_NUM_BASE_LEVELS
    } else {
        NUM_BASE_LEVELS
    }
}

/// The exact bypass cost of the § 5.20.7.28 remainder `x` under `predLevel` `pred_level`.
pub(crate) fn golomb_bits(x: u32, pred_level: u32) -> u32 {
    let m = pred_level.checked_ilog2().unwrap_or(0).clamp(1, 6);
    let k = m + 1;
    let c_max = (m + 4).min(6);
    let bits = if x >> m < c_max {
        (x >> m) + 1 + m
    } else {
        let length = (x - (c_max << m) + (1 << k)).ilog2();
        c_max + (length - k + 1).min(MAX_GOLOMB_PREFIX_BITS) + length
    };
    bits * BIT
}

#[cfg(test)]
#[path = "rdoq_tests.rs"]
mod tests;
