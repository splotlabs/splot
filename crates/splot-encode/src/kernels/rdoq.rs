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
pub(crate) use fsc::{FscCosts, fsc_rate_q8, rdoq_fsc};

use crate::encoder_syntax::{
    CoeffLevels, MAX_GOLOMB_PREFIX_BITS, MAX_QUANT_MAGNITUDE, ParityHiding, TxType, type_scan,
};
use splot_core::coefficient::{COEFF_BASE_RANGE, LF_NUM_BASE_LEVELS, NUM_BASE_LEVELS};
use splot_core::simd::SimdBackend;
use splot_core::tables::conversion::SIG_REF_DIFF_OFFSET;
use splot_recon::{BitDepth, TransformClass, dequant_coefficient, qm_weighted_quantizer, tx_class};

use crate::rd::Bits;
use crate::rd::coeff_rate::EobPolicy;

use super::{EncoderKernels, KernelBuffer, KernelError, Quantizer};

/// One bit in the rate unit (1/256 bit).
pub(crate) const BIT: u32 = 256;
/// Base-level symbol costs per coefficient: the low-frequency `0..=LF_NUM_BASE_LEVELS + 1`.
pub(crate) const BASE_SYMBOLS: usize = LF_NUM_BASE_LEVELS as usize + 2;
/// `coeff_br` symbol costs per coefficient.
pub(crate) const BR_SYMBOLS: usize = COEFF_BASE_RANGE as usize + 1;

/// Maximum value of `W_FULL_Q10` (`m <= 30`, `round(1024^2 / 30^2) = 1165`).
pub(crate) const MAX_W_Q10: u16 = 1165;

const W_FULL_Q10: [u16; 256] = {
    let mut lut = [MAX_W_Q10; 256];
    let mut m = 30usize;
    while m < 256 {
        let m2 = m * m;
        let w = (1024 * 1024 + m2 / 2) / m2;
        lut[m] = if w > MAX_W_Q10 as usize {
            MAX_W_Q10
        } else {
            w as u16
        };
        m += 1;
    }
    lut
};

/// Frequency distortion weight in Q10 (`1024` is identity) for QM weight `m`
/// and perceptual blend percentage `alpha` (`0..=100`).
pub(crate) const fn freq_weight_q10(m: u8, alpha: u8) -> u16 {
    if alpha == 0 || m == 32 {
        return 1024;
    }
    let a = alpha as u32;
    (((100 - a) * 1024 + a * W_FULL_Q10[m as usize] as u32 + 50) / 100) as u16
}

/// Band-pass AC-energy texture preservation boost in Q10 for natural blocks
/// without a bitstream quantizer matrix.
pub(crate) fn ac_texture_boost_q10(block: &RdoqBlock<'_>, ac_energy: u64, is_tcq: bool) -> u16 {
    if block.qm.is_some()
        || block.freq_weight_alpha == 0
        || block.plane != 0
        || block.tx_type == TxType::Idtx
        || ac_energy == 0
    {
        return 0;
    }
    let denom = if is_tcq { 4 } else { 8 } * block.dq_denom.max(1);
    let step = u64::from((block.ac_q2 / denom).max(1));
    let n_ac = ((1u64 << (block.log2_width + block.log2_height)) - 1).max(1);
    let ref_energy = u128::from(n_ac) * u128::from(step) * u128::from(step);
    let ratio_q8 = (u128::from(ac_energy) << 8) / ref_energy.max(1);
    if !(32..1024).contains(&ratio_q8) {
        return 0;
    }
    let max_boost = u32::from(block.freq_weight_alpha) * 48 / 100;
    if ratio_q8 <= 256 {
        ((ratio_q8 - 32) as u32 * max_boost / 224) as u16
    } else {
        ((1024 - ratio_q8) as u32 * max_boost / 768) as u16
    }
}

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
    /// Perceptual frequency-weighting percentage (`0..=100`).
    pub(crate) freq_weight_alpha: u8,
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

    /// Whether frequency distortion weighting is active for this block.
    #[inline]
    pub(crate) const fn has_freq_weights(&self) -> bool {
        self.freq_weight_alpha > 0 && (self.qm.is_some() || !matches!(self.tx_type, TxType::Idtx))
    }

    /// Frequency distortion weight in Q10 (`1024` is identity) at raster `pos`,
    /// adding `ac_boost` to low/mid-frequency AC positions when no QM is set.
    #[inline]
    pub(crate) fn weight_q10_with_boost(&self, pos: usize, ac_boost: u16) -> u16 {
        if self.freq_weight_alpha == 0 {
            return 1024;
        }
        if let Some(weights) = self.qm {
            return weights
                .get(pos)
                .map_or(1024, |&m| freq_weight_q10(m, self.freq_weight_alpha));
        }
        if self.tx_type == TxType::Idtx {
            return 1024;
        }
        let row = pos >> self.log2_width;
        let col = pos & ((1usize << self.log2_width) - 1);
        let fx = (col << 5) >> self.log2_width;
        let fy = (row << 5) >> self.log2_height;
        let r2 = match tx_class(self.tx_type as usize) {
            TransformClass::TwoD => fx * fx + fy * fy,
            TransformClass::Horizontal => fx * fx,
            TransformClass::Vertical => fy * fy,
        };
        let atten = ((r2 * 175) >> 10).min(340) as i32;
        let size_num = ((self.log2_width + self.log2_height).clamp(4, 10) - 2) as i32;
        let delta = ((100 - atten) * size_num * i32::from(self.freq_weight_alpha)) / 800;
        let boost = if pos != 0 && r2 <= 512 {
            i32::from(ac_boost)
        } else {
            0
        };
        (1024 + delta + boost).clamp(768, i32::from(MAX_W_Q10)) as u16
    }

    /// Frequency distortion weight in Q10 (`1024` is identity) at raster `pos`.
    #[inline]
    pub(crate) fn weight_q10(&self, pos: usize) -> u16 {
        self.weight_q10_with_boost(pos, 0)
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

    /// Whether parity hiding may trigger on this luma block.
    fn parity_hiding(&self) -> bool {
        false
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
    orig_hr: Vec<u32>,
    orig_rate: Vec<u32>,
    orig_d: Vec<i64>,
}

type RdoqBuffers<'a> = (&'a mut [CoeffLevels; 2], &'a mut Vec<(i32, i32)>);

type ParityBuffers<'a> = (
    &'a mut [CoeffLevels; 2],
    &'a mut Vec<u32>,
    &'a mut Vec<u32>,
    &'a mut Vec<i64>,
);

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

    /// Grids and baseline buffers sized to `end` for parity optimization.
    fn parity_buffers(
        &mut self,
        block: &RdoqBlock<'_>,
        end: usize,
    ) -> Result<ParityBuffers<'_>, KernelError> {
        let (width, height) = (1 << block.log2_width, 1 << block.log2_height);
        if let Some(grids) = &mut self.grids {
            grids[0]
                .reset(width, height, block.tx_type)
                .map_err(|_| shape_error(block))?;
        } else {
            self.grids = Some(Box::new([level_grid(block)?, level_grid(block)?]));
        }
        self.orig_hr.resize(end, 0);
        self.orig_rate.resize(end, 0);
        self.orig_d.resize(end, 0);
        let grids = self
            .grids
            .as_deref_mut()
            .ok_or_else(|| shape_error(block))?;
        Ok((
            grids,
            &mut self.orig_hr,
            &mut self.orig_rate,
            &mut self.orig_d,
        ))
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
#[cold]
#[inline(never)]
fn rdoq_in_weighted<K: EncoderKernels, R: CoeffRates + ?Sized>(
    scratch: &mut RdoqScratch,
    kernels: (&K, SimdBackend),
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    rate_params: (&mut R, u64),
    levels: &mut [i32],
    dequant: &mut [i32],
) -> Result<(usize, Option<Coded>), KernelError> {
    rdoq_in_impl::<true, K, R>(
        scratch,
        kernels,
        block,
        coeffs,
        rate_params,
        levels,
        dequant,
    )
}

#[inline(never)]
fn rdoq_in<K: EncoderKernels, R: CoeffRates + ?Sized>(
    scratch: &mut RdoqScratch,
    kernels: (&K, SimdBackend),
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    rate_params: (&mut R, u64),
    levels: &mut [i32],
    dequant: &mut [i32],
) -> Result<(usize, Option<Coded>), KernelError> {
    if block.has_freq_weights() {
        rdoq_in_weighted(
            scratch,
            kernels,
            block,
            coeffs,
            rate_params,
            levels,
            dequant,
        )
    } else {
        rdoq_in_impl::<false, K, R>(
            scratch,
            kernels,
            block,
            coeffs,
            rate_params,
            levels,
            dequant,
        )
    }
}

#[inline]
fn rdoq_in_impl<const WEIGHTED: bool, K: EncoderKernels, R: CoeffRates + ?Sized>(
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

    let ac_boost = if WEIGHTED && block.qm.is_none() && block.plane == 0 {
        let mut ac_energy = 0u64;
        for &p in &scan[1..eob] {
            let abs = u64::from(coeffs[usize::from(p)].unsigned_abs());
            ac_energy = ac_energy.saturating_add(abs.saturating_mul(abs));
        }
        ac_texture_boost_q10(block, ac_energy, false)
    } else {
        0
    };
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
        let w_q10 = if WEIGHTED {
            i128::from(block.weight_q10_with_boost(pos, ac_boost))
        } else {
            1024
        };
        let costs = walk.costs(rates, c, is_last, abs_l, None, coeffs[pos] < 0);
        let price = |value: i32, dq| {
            let (rate, next) = costs.rate(value.unsigned_abs(), walk.hr_level_avg);
            let q = i64::from(dq);
            let raw_d = q * (q - 2 * i64::from(coeffs[pos]));
            let d = if WEIGHTED {
                (i128::from(raw_d) * w_q10) << 6
            } else {
                i128::from(raw_d) << 16
            };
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

    let parity_hiding = rates.parity_hiding();
    let pick_hidden_dc = |walk: &mut Walk<'_>,
                          rates: &mut R,
                          levels: &mut [i32],
                          dequant: &mut [i32],
                          pos: usize,
                          ac_sum_abs1: u32|
     -> Result<(i128, u32, i128, u32), KernelError> {
        walk.levels.set_hidden(true);
        let orig_dc = levels[pos];
        let (pair, costs) = dc_choices(
            walk,
            rates,
            block,
            coeffs[pos],
            orig_dc,
            walk.hr_level_avg,
            lambda_q8,
        );
        let dc = pair[ac_sum_abs1 as usize].ok_or(KernelError::HiddenParity)?;
        if dc.level != orig_dc {
            levels[pos] = dc.level;
            dequant[pos] = dc.dequant;
        }
        let abs = dc.level.unsigned_abs();
        walk.commit(pos, abs, &costs, dc.next_hr);
        let d_cost = if WEIGHTED {
            weighted_err_q16(block, pos, dc.d)
        } else {
            i128::from(dc.d) << 16
        };
        Ok((dc.j, dc.rate, d_cost, abs))
    };
    let mut best_eob: Option<usize> = None;
    let mut best_cost = 0i128;
    let (mut coded, mut writes, mut later) = (0u64, false, usize::MAX);
    let (mut ac_nz, mut ac_sum_abs1) = (0u32, 0u32);
    for c in (0..eob).rev() {
        let pos = usize::from(scan[c]);
        let is_last = c + 1 == eob;
        let (j, rate, d_cost, level) = if c == 0 && parity_hiding && ac_nz >= ParityHiding::MIN_AC {
            pick_hidden_dc(&mut walk, rates, levels, dequant, pos, ac_sum_abs1)?
        } else {
            let res = eval_coeff(&mut walk, rates, levels, dequant, c, pos, is_last);
            if c > 0 && res.3 > 0 {
                ac_nz += 1;
                ac_sum_abs1 = (ac_sum_abs1 + res.3.min(ParityHiding::MAX_AC)) & 1;
            }
            res
        };
        if best_eob.is_some() {
            best_cost += j;
            coded += u64::from(rate);
        }
        if c == 0 && parity_hiding && ac_nz >= ParityHiding::MIN_AC {
            if let Some(type_cost) = policy.cost_for_eob(1) {
                let end = rates.eob(block, 1);
                let orig_dc = saved.first().map_or(levels[pos], |&(l, _)| l);
                let orig_dq = saved.first().map_or(dequant[pos], |&(_, dq)| dq);
                let abs_l = orig_dc.unsigned_abs();
                let costs = walk.costs(rates, 0, true, abs_l.max(1), Some(empty), coeffs[pos] < 0);
                let best_unhidden = [abs_l, abs_l.saturating_sub(1)]
                    .into_iter()
                    .filter(|&m| m > 0)
                    .map(|m| {
                        let lv = if orig_dc < 0 { -(m as i32) } else { m as i32 };
                        let dq = if m == abs_l {
                            orig_dq
                        } else {
                            quantizer.dequant_at(pos, lv)
                        };
                        let q = i64::from(dq);
                        let raw_d = q * (q - 2 * i64::from(coeffs[pos]));
                        let dc = if WEIGHTED {
                            weighted_err_q16(block, pos, raw_d)
                        } else {
                            i128::from(raw_d) << 16
                        };
                        let r = costs.rate(m, 0).0;
                        dc + rate_cost(r) + rate_cost(end) + rate_cost(type_cost)
                    })
                    .min();
                if let Some(typed) = best_unhidden
                    && best_eob.is_none_or(|_| typed < best_cost)
                {
                    best_eob = Some(1);
                    best_cost = typed;
                    coded = u64::from(end);
                    writes = later == usize::MAX;
                }
            }
        } else if level != 0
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
                writes = later == usize::MAX || (!parity_hiding && walk.starts_at(c, later));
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
    let mut final_ac_nz = ac_nz;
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
        let (mut nz2, mut sum2) = (0u32, 0u32);
        for c in (0..cutoff).rev() {
            let pos = usize::from(scan[c]);
            let (j, rate, _, abs) = if c == 0 && parity_hiding && nz2 >= ParityHiding::MIN_AC {
                pick_hidden_dc(&mut walk, rates, levels, dequant, pos, sum2)?
            } else {
                let res = eval_coeff(&mut walk, rates, levels, dequant, c, pos, c + 1 == cutoff);
                if c > 0 && res.3 > 0 {
                    nz2 += 1;
                    sum2 = (sum2 + res.3.min(ParityHiding::MAX_AC)) & 1;
                }
                res
            };
            let _ = abs;
            untyped_best += j;
            coded += u64::from(rate);
        }
        final_ac_nz = nz2;
        let type_cost = policy.cost_for_eob(cutoff).unwrap_or(0);
        if rate_cost(skip) < untyped_best + rate_cost(type_cost) {
            eob::clear(backend, block, scan, 0..cutoff, levels, dequant)?;
            cutoff = 0;
            coded = u64::from(skip);
            untyped_best = rate_cost(skip);
            final_ac_nz = 0;
        }
        writes = true;
    }
    let mut eval_err = None;
    if writes
        && cutoff > 1
        && parity_hiding
        && final_ac_nz >= ParityHiding::MIN_AC
        && walk.levels.tx_class() != TransformClass::TwoD
    {
        let (bits, err, _) = eval_block_rates(
            block,
            (coeffs, levels),
            rates,
            lambda_q8,
            (0, cutoff, true),
            &mut walk,
        )?;
        coded = bits.0;
        eval_err = Some(err);
        untyped_best = (i128::from(err) << 16) + i128::from(lambda_q8) * i128::from(bits.0);
    }
    let distortion = if !writes {
        None
    } else if let Some(err) = eval_err {
        Some((Bits(coded), err))
    } else if WEIGHTED {
        let mut unweighted_d = 0i64;
        for &p in &scan[..cutoff] {
            let pos = usize::from(p);
            let q = i64::from(dequant[pos]);
            unweighted_d += q * (q - 2 * i64::from(coeffs[pos]));
        }
        Some((Bits(coded), unweighted_d))
    } else {
        let d = (untyped_best - i128::from(lambda_q8) * i128::from(coded)) >> 16;
        Some((Bits(coded), d as i64))
    };
    Ok((cutoff, distortion))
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

/// Repair a hidden parity mismatch and jointly optimize `(DC, AC)` choices.
/// Without rates only DC moves and no reverse context walk is needed.
pub(crate) fn hide_parity<R: CoeffRates + ?Sized, E: From<KernelError>>(
    holds: impl FnOnce(&[i32]) -> Result<bool, E>,
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    rates: Option<(&mut R, QuantizedSpan)>,
    lambda_q8: u64,
    buffers: (&mut [i32], &mut [i32]),
) -> Result<i128, E> {
    hide_parity_in(holds, block, coeffs, rates, lambda_q8, buffers, false).map(|(d, _, _)| d)
}

/// Like [`hide_parity`], returning `(delta, new_eob, Option<Coded>)` for
/// updating cached block rates when the block or parity state changes.
pub(crate) fn hide_parity_coded<R: CoeffRates + ?Sized, E: From<KernelError>>(
    holds: impl FnOnce(&[i32]) -> Result<bool, E>,
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    rates: Option<(&mut R, QuantizedSpan)>,
    lambda_q8: u64,
    buffers: (&mut [i32], &mut [i32]),
) -> Result<(i128, usize, Option<Coded>), E> {
    hide_parity_in(holds, block, coeffs, rates, lambda_q8, buffers, true)
}

#[derive(Clone, Copy)]
struct DcChoice {
    j: i128,
    rate: u32,
    d: i64,
    level: i32,
    dequant: i32,
    next_hr: u32,
}

fn coeff_err_q16(coeff: i32, dq: i32) -> (i64, i128) {
    let q = i64::from(dq);
    let err = q * (q - 2 * i64::from(coeff));
    (err, i128::from(err) << 16)
}

#[inline]
fn weighted_err_q16(block: &RdoqBlock<'_>, pos: usize, err: i64) -> i128 {
    if block.has_freq_weights() {
        (i128::from(err) * i128::from(block.weight_q10(pos))) << 6
    } else {
        i128::from(err) << 16
    }
}

#[inline(never)]
fn dc_choices<R: CoeffRates + ?Sized>(
    walk: &Walk<'_>,
    rates: &mut R,
    block: &RdoqBlock<'_>,
    coeff0: i32,
    orig_dc: i32,
    hr0: u32,
    lambda_q8: u64,
) -> ([Option<DcChoice>; 2], LevelCosts) {
    let abs_l = orig_dc.unsigned_abs();
    let negative = orig_dc < 0 || (orig_dc == 0 && coeff0 < 0);
    let sign = if negative { -1 } else { 1 };
    let costs = walk.costs(
        rates,
        0,
        false,
        abs_l.saturating_add(1).max(1),
        None,
        negative,
    );
    let cands = [abs_l.saturating_sub(1), abs_l, abs_l + 1, 0, 1];
    let mut pair: [Option<DcChoice>; 2] = [None; 2];
    for (idx, &m) in cands.iter().enumerate() {
        if m >= MAX_QUANT_MAGNITUDE || cands[..idx].contains(&m) {
            continue;
        }
        let level = if m == 0 { 0 } else { sign * m as i32 };
        let dq = dequant_coefficient(level, block.q2(0), block.dq_denom, block.bit_depth);
        let (d, _) = coeff_err_q16(coeff0, dq);
        let d_q16 = weighted_err_q16(block, 0, d);
        let (rate, next_hr) = costs.rate(m, hr0);
        let j = d_q16 + i128::from(lambda_q8) * i128::from(rate);
        let slot = &mut pair[(m & 1) as usize];
        if slot.is_none_or(|b| j < b.j || (j == b.j && m < b.level.unsigned_abs())) {
            *slot = Some(DcChoice {
                j,
                rate,
                d,
                level,
                dequant: dq,
                next_hr,
            });
        }
    }
    (pair, costs)
}

#[inline(never)]
fn eval_block_rates<R: CoeffRates + ?Sized>(
    block: &RdoqBlock<'_>,
    (coeffs, levels): (&[i32], &[i32]),
    rates: &mut R,
    lambda_q8: u64,
    (start_c, end, hidden): (usize, usize, bool),
    walk: &mut Walk<'_>,
) -> Result<(Bits, i64, i128), KernelError> {
    let (width, height) = (1 << block.log2_width, 1 << block.log2_height);
    walk.reset(width, height, block.tx_type)
        .map_err(|_| shape_error(block))?;
    walk.levels.set_hidden(hidden);
    let end_rate = rates.eob(block, end);
    let type_cost = rates.eob_policy().cost_for_eob(end).unwrap_or(0);
    let mut coeff_bits = u64::from(end_rate);
    let mut coeff_err = 0i64;
    let mut coeff_w_err_q16 = 0i128;
    for c in (start_c..end).rev() {
        let pos = usize::from(walk.scan[c]);
        let lvl = levels[pos];
        let abs_l = lvl.unsigned_abs();
        let neg = lvl < 0 || (lvl == 0 && coeffs[pos] < 0);
        let costs = walk.costs(rates, c, c + 1 == end, abs_l.max(1), None, neg);
        let (rate, next_hr) = costs.rate(abs_l, walk.hr_level_avg);
        let dq = dequant_coefficient(lvl, block.q2(pos), block.dq_denom, block.bit_depth);
        let (err, _) = coeff_err_q16(coeffs[pos], dq);
        coeff_bits += u64::from(rate);
        coeff_err += err;
        coeff_w_err_q16 += weighted_err_q16(block, pos, err);
        walk.commit(pos, abs_l, &costs, next_hr);
    }
    let total_j =
        coeff_w_err_q16 + i128::from(lambda_q8) * i128::from(coeff_bits + u64::from(type_cost));
    Ok((Bits(coeff_bits), coeff_err, total_j))
}

#[derive(Clone, Copy)]
struct ParityAction {
    moves: [(usize, i32, i32); 3],
    move_count: usize,
    new_eob: usize,
    coded: Option<Coded>,
}

#[inline(never)]
fn eval_modified_block<R: CoeffRates + ?Sized>(
    work_walk: &mut Walk<'_>,
    block: &RdoqBlock<'_>,
    (coeffs, levels): (&[i32], &[i32]),
    rates: &mut R,
    lambda_q8: u64,
    (new_eob, parity): (usize, Option<bool>),
) -> Result<Option<(i128, DcChoice, Coded)>, KernelError> {
    let (Bits(bits_no0), err_no0, j_no0) = eval_block_rates(
        block,
        (coeffs, levels),
        rates,
        lambda_q8,
        (1, new_eob, parity.is_some()),
        work_walk,
    )?;
    let (pair, _) = dc_choices(
        work_walk,
        rates,
        block,
        coeffs[0],
        levels[0],
        work_walk.hr_level_avg,
        lambda_q8,
    );
    let dc_pick = if let Some(new_parity) = parity {
        pair[usize::from(new_parity)]
    } else {
        match (pair[0], pair[1]) {
            (Some(a), Some(b)) => Some(if a.j <= b.j { a } else { b }),
            (a, b) => a.or(b),
        }
    };
    let Some(dc) = dc_pick else {
        return Ok(None);
    };
    let total_bits = bits_no0 + u64::from(dc.rate);
    let total_err = err_no0 + dc.d;
    let total_j = j_no0 + dc.j;
    Ok(Some((total_j, dc, (Bits(total_bits), total_err))))
}

fn hide_parity_in<R: CoeffRates + ?Sized, E: From<KernelError>>(
    holds: impl FnOnce(&[i32]) -> Result<bool, E>,
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    rates: Option<(&mut R, QuantizedSpan)>,
    lambda_q8: u64,
    (levels, dequant): (&mut [i32], &mut [i32]),
    want_coded: bool,
) -> Result<(i128, usize, Option<Coded>), E> {
    let Some((rates, span)) = rates else {
        if holds(levels)? {
            return Ok((0, 0, None));
        }
        let shape = || shape_error(block);
        let scan = type_scan(1 << block.log2_width, 1 << block.log2_height, block.tx_type)
            .map_err(|_| shape())?;
        if coeffs.len() != scan.len() || levels.len() != scan.len() || dequant.is_empty() {
            return Err(KernelError::HiddenParity.into());
        }
        let pos = usize::from(scan[0]);
        let level = levels[pos].unsigned_abs();
        let negative = levels[pos] < 0 || (levels[pos] == 0 && coeffs[pos] < 0);
        let sign = if negative { -1 } else { 1 };
        let q2 = block.q2(pos);
        let orig_dq = dequant_coefficient(levels[pos], q2, block.dq_denom, block.bit_depth);
        let orig_d = (i64::from(coeffs[pos]) - i64::from(orig_dq))
            .unsigned_abs()
            .pow(2);
        let w_shift = if block.has_freq_weights() {
            i128::from(block.weight_q10(pos)) << 6
        } else {
            1i128 << 16
        };
        let mut best: Option<ParityMove> = None;
        for m in [level + 1, level.wrapping_sub(1)] {
            if m >= MAX_QUANT_MAGNITUDE {
                continue;
            }
            let dq = dequant_coefficient(sign * m as i32, q2, block.dq_denom, block.bit_depth);
            let d = (i64::from(coeffs[pos]) - i64::from(dq))
                .unsigned_abs()
                .pow(2);
            let cand = ParityMove {
                delta: (i128::from(d) - i128::from(orig_d)) * w_shift,
                pos,
                level: sign * m as i32,
                dequant: dq,
            };
            if best.is_none_or(|b| cand < b) {
                best = Some(cand);
            }
        }
        let mv = best.ok_or(KernelError::HiddenParity)?;
        levels[mv.pos] = mv.level;
        dequant[mv.pos] = mv.dequant;
        return Ok((mv.delta, 0, None));
    };

    let shape = || shape_error(block);
    let scan = type_scan(1 << block.log2_width, 1 << block.log2_height, block.tx_type)
        .map_err(|_| shape())?;
    if coeffs.len() != scan.len() || levels.len() != scan.len() {
        return Err(shape().into());
    }
    let mut end = match span {
        QuantizedSpan::End(end) => end,
        QuantizedSpan::Nonzero(backend, count) => eob::end(backend, block, scan, levels, count)?,
    };
    while end > 0 && levels[usize::from(scan[end - 1])] == 0 {
        end -= 1;
    }
    if end <= ParityHiding::MIN_AC as usize {
        if !holds(levels)? {
            return Err(KernelError::HiddenParity.into());
        }
        return Ok((0, end, None));
    }
    let mut ac_nz = 0u32;
    let mut sum_abs1 = 0u32;
    for &p in &scan[1..end] {
        let abs = levels[usize::from(p)].unsigned_abs();
        if abs > 0 {
            ac_nz += 1;
            sum_abs1 ^= abs.min(ParityHiding::MAX_AC) & 1;
        }
    }
    if ac_nz < ParityHiding::MIN_AC {
        if !holds(levels)? {
            return Err(KernelError::HiddenParity.into());
        }
        return Ok((0, end, None));
    }
    let already_holds = holds(levels)?;
    let mut scratch = RDOQ_SCRATCH.take();
    let res = hide_parity_with_scratch(
        &mut scratch,
        already_holds,
        (ac_nz, sum_abs1, end),
        block,
        coeffs,
        rates,
        lambda_q8,
        (levels, dequant),
        want_coded,
    );
    RDOQ_SCRATCH.set(scratch);
    Ok(res?)
}

#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "joint parity optimizer carries block state cleanly"
)]
fn hide_parity_with_scratch<R: CoeffRates + ?Sized>(
    scratch: &mut RdoqScratch,
    already_holds: bool,
    (ac_nz, sum_abs1, end): (u32, u32, usize),
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    rates: &mut R,
    lambda_q8: u64,
    (levels, dequant): (&mut [i32], &mut [i32]),
    want_coded: bool,
) -> Result<(i128, usize, Option<Coded>), KernelError> {
    let width = 1usize << block.log2_width;
    let scan =
        type_scan(width, 1 << block.log2_height, block.tx_type).map_err(|_| shape_error(block))?;
    let ([full_grid, work_grid], orig_hr, orig_rate, orig_d) =
        scratch.parity_buffers(block, end)?;
    let lambda = i128::from(lambda_q8);
    let policy = rates.eob_policy();

    let mut scan_inv = [u16::MAX; 1024];
    for (c, &p) in scan[..end].iter().enumerate() {
        scan_inv[usize::from(p)] = c as u16;
    }

    full_grid.set_hidden(true);
    let mut work_walk = Walk::deferred(block, work_grid, scan);
    let mut full_walk = Walk::new(block, full_grid);
    let orig_end_rate = rates.eob(block, end);
    let orig_type_cost = policy.cost_for_eob(end).unwrap_or(0);
    let mut orig_bits = u64::from(orig_end_rate);
    let mut orig_w_err_q16 = 0i128;
    for c in (0..end).rev() {
        let pos = usize::from(scan[c]);
        let lvl = levels[pos];
        let abs_l = lvl.unsigned_abs();
        let neg = lvl < 0 || (lvl == 0 && coeffs[pos] < 0);
        orig_hr[c] = full_walk.hr_level_avg;
        let costs = full_walk.costs(rates, c, c + 1 == end, abs_l + 1, None, neg);
        let (rate, next_hr) = costs.rate(abs_l, full_walk.hr_level_avg);
        let dq = dequant_coefficient(lvl, block.q2(pos), block.dq_denom, block.bit_depth);
        let (err, _) = coeff_err_q16(coeffs[pos], dq);
        orig_rate[c] = rate;
        orig_d[c] = err;
        orig_bits += u64::from(rate);
        orig_w_err_q16 += weighted_err_q16(block, pos, err);
        full_walk.commit(pos, abs_l, &costs, next_hr);
    }
    let orig_total_j = orig_w_err_q16 + lambda * i128::from(orig_bits + u64::from(orig_type_cost));
    let orig_j0 = weighted_err_q16(block, 0, orig_d[0]) + lambda * i128::from(orig_rate[0]);

    let (dc_pair_0, _) = dc_choices(
        &full_walk, rates, block, coeffs[0], levels[0], orig_hr[0], lambda_q8,
    );
    let mut best: Option<(i128, ParityAction)> = if already_holds {
        Some((
            orig_total_j,
            ParityAction {
                moves: [(0, 0, 0); 3],
                move_count: 0,
                new_eob: end,
                coded: None,
            },
        ))
    } else {
        None
    };
    if !dequant.is_empty()
        && let Some(dc0) = dc_pair_0[sum_abs1 as usize]
    {
        let total_j = orig_total_j - orig_j0 + dc0.j;
        if best.is_none_or(|(bj, _)| total_j < bj) {
            best = Some((
                total_j,
                ParityAction {
                    moves: [(0, dc0.level, dc0.dequant), (0, 0, 0), (0, 0, 0)],
                    move_count: usize::from(dc0.level != levels[0]),
                    new_eob: end,
                    coded: None,
                },
            ));
        }
    }

    let dc0_best = best;
    let tx_class = full_walk.levels.tx_class();
    let tx_class_idx = match tx_class {
        TransformClass::TwoD => 0,
        TransformClass::Horizontal => 1,
        TransformClass::Vertical => 2,
    };

    let dc1_cached = dc_pair_0[(1 ^ sum_abs1) as usize];
    let dc_affects = |row: usize, col: usize| {
        SIG_REF_DIFF_OFFSET[tx_class_idx].contains(&[row as i32, col as i32])
    };
    if !dequant.is_empty() {
        for c in 1..end {
            let pos = usize::from(scan[c]);
            let level = levels[pos].unsigned_abs();
            if pos >= dequant.len() || level > ParityHiding::MAX_AC {
                continue;
            }
            if level == 0 {
                let step = dequant_coefficient(1, block.q2(pos), block.dq_denom, block.bit_depth)
                    .unsigned_abs();
                if coeffs[pos].unsigned_abs().saturating_mul(4) < step {
                    continue;
                }
            }
            let negative = levels[pos] < 0 || (levels[pos] == 0 && coeffs[pos] < 0);
            let sign = if negative { -1 } else { 1 };
            let (r_c, col_c) = (pos >> block.log2_width, pos & (width - 1));
            let cands = if level == 0 {
                [1, 0]
            } else {
                [level + 1, level - 1]
            };
            for m in cands {
                if m == level || m >= MAX_QUANT_MAGNITUDE || m.min(level) >= ParityHiding::MAX_AC {
                    continue;
                }
                let new_ac_nz = ac_nz + u32::from(level == 0) - u32::from(m == 0);
                if m == 0 && (c + 1 == end || new_ac_nz < ParityHiding::MIN_AC) {
                    let new_eob = if c + 1 < end {
                        end
                    } else {
                        (0..c)
                            .rfind(|&k| k == 0 || levels[usize::from(scan[k])] != 0)
                            .map_or(0, |k| k + 1)
                    };
                    if new_eob >= 2 && policy.cost_for_eob(new_eob).is_some() {
                        let saved = levels[pos];
                        levels[pos] = 0;
                        let eval = eval_modified_block(
                            &mut work_walk,
                            block,
                            (coeffs, levels),
                            rates,
                            lambda_q8,
                            (
                                new_eob,
                                (new_ac_nz >= ParityHiding::MIN_AC).then_some(sum_abs1 == 0),
                            ),
                        )?;
                        levels[pos] = saved;
                        if let Some((total_j, dc, coded)) = eval
                            && best.is_none_or(|(bj, _)| total_j < bj)
                        {
                            best = Some((
                                total_j,
                                ParityAction {
                                    moves: [(pos, 0, 0), (0, dc.level, dc.dequant), (0, 0, 0)],
                                    move_count: 2,
                                    new_eob,
                                    coded: Some(coded),
                                },
                            ));
                        }
                    }
                    continue;
                }

                let is_last = c + 1 == end;
                let dq_m = dequant_coefficient(
                    sign * m as i32,
                    block.q2(pos),
                    block.dq_denom,
                    block.bit_depth,
                );
                let (err_c, _) = coeff_err_q16(coeffs[pos], dq_m);
                let d_delta_c =
                    weighted_err_q16(block, pos, err_c) - weighted_err_q16(block, pos, orig_d[c]);
                if !dc_affects(r_c, col_c) {
                    let Some(dc1) = dc1_cached else {
                        continue;
                    };
                    if let Some((bj, _)) = best {
                        let max_save_bits = if m == 0 { 16 } else { 8 };
                        let slack = max_save_bits * i128::from(BIT) * lambda;
                        if orig_total_j + d_delta_c + (dc1.j - orig_j0) - slack >= bj {
                            continue;
                        }
                    }
                }
                let costs_c =
                    full_walk.costs(rates, c, is_last, level.max(m).max(1), None, negative);
                let (rate_c, _) = costs_c.rate(m, orig_hr[c]);
                let c_delta = d_delta_c + lambda * (i128::from(rate_c) - i128::from(orig_rate[c]));

                let old_cap = level.min(costs_c.max);
                let new_cap = m.min(costs_c.max);
                let cap_changed = old_cap.min(5) != new_cap.min(5);
                let mut pred_delta = 0i128;
                let dc1 = if cap_changed {
                    full_walk.levels.set_in_bounds(r_c, col_c, new_cap);
                    #[cfg(test)]
                    {
                        full_walk.chosen[pos] = new_cap as u8;
                    }
                    for &[dr, dc_off] in &SIG_REF_DIFF_OFFSET[tx_class_idx] {
                        let (dr_u, dc_u) = (dr as usize, dc_off as usize);
                        if r_c >= dr_u && col_c >= dc_u {
                            let (pr, pc) = (r_c - dr_u, col_c - dc_u);
                            if (pr, pc) != (0, 0) {
                                let p_pos = pr * width + pc;
                                let c_prime = usize::from(scan_inv[p_pos]);
                                if c_prime < c {
                                    let p_lvl = levels[p_pos];
                                    let p_abs = p_lvl.unsigned_abs();
                                    let p_neg = p_lvl < 0 || (p_lvl == 0 && coeffs[p_pos] < 0);
                                    let p_costs = full_walk.costs(
                                        rates,
                                        c_prime,
                                        false,
                                        p_abs.max(1),
                                        None,
                                        p_neg,
                                    );
                                    let (new_p_rate, _) = p_costs.rate(p_abs, orig_hr[c_prime]);
                                    pred_delta += lambda
                                        * (i128::from(new_p_rate) - i128::from(orig_rate[c_prime]));
                                }
                            }
                        }
                    }
                    let dc_opt = if dc_affects(r_c, col_c) {
                        dc_choices(
                            &full_walk, rates, block, coeffs[0], levels[0], orig_hr[0], lambda_q8,
                        )
                        .0[(1 ^ sum_abs1) as usize]
                    } else {
                        dc1_cached
                    };
                    full_walk.levels.set_in_bounds(r_c, col_c, old_cap);
                    #[cfg(test)]
                    {
                        full_walk.chosen[pos] = old_cap as u8;
                    }
                    dc_opt
                } else {
                    dc1_cached
                };
                if let Some(dc1) = dc1 {
                    let total_j = orig_total_j + c_delta + pred_delta + (dc1.j - orig_j0);
                    if best.is_none_or(|(bj, _)| total_j < bj) {
                        best = Some((
                            total_j,
                            ParityAction {
                                moves: [
                                    (pos, sign * m as i32, dq_m),
                                    (0, dc1.level, dc1.dequant),
                                    (0, 0, 0),
                                ],
                                move_count: 2,
                                new_eob: end,
                                coded: None,
                            },
                        ));
                    }
                }
            }
        }

        if ac_nz == ParityHiding::MIN_AC + 1 {
            let mut ones = [(0i128, 0usize); 5];
            let mut n_ones = 0usize;
            for c in 1..end {
                let pos = usize::from(scan[c]);
                if levels[pos].unsigned_abs() == 1 && pos < dequant.len() && n_ones < 5 {
                    let est = -weighted_err_q16(block, pos, orig_d[c]) - lambda * i128::from(BIT);
                    ones[n_ones] = (est, c);
                    n_ones += 1;
                }
            }
            if n_ones >= 2 {
                ones[..n_ones].sort_unstable_by_key(|x| x.0);
                for &(a, b) in &[(0, 1), (0, 2), (1, 2)] {
                    if b >= n_ones {
                        continue;
                    }
                    let (pos0, pos1) = (usize::from(scan[ones[a].1]), usize::from(scan[ones[b].1]));
                    let (s0, s1) = (levels[pos0], levels[pos1]);
                    (levels[pos0], levels[pos1]) = (0, 0);
                    let new_eob = (0..end)
                        .rfind(|&k| k == 0 || levels[usize::from(scan[k])] != 0)
                        .map_or(0, |k| k + 1);
                    if new_eob >= 2 && policy.cost_for_eob(new_eob).is_some() {
                        let eval = eval_modified_block(
                            &mut work_walk,
                            block,
                            (coeffs, levels),
                            rates,
                            lambda_q8,
                            (new_eob, None),
                        )?;
                        if let Some((total_j, dc, coded)) = eval
                            && best.is_none_or(|(bj, _)| total_j < bj)
                        {
                            best = Some((
                                total_j,
                                ParityAction {
                                    moves: [(pos0, 0, 0), (pos1, 0, 0), (0, dc.level, dc.dequant)],
                                    move_count: 3,
                                    new_eob,
                                    coded: Some(coded),
                                },
                            ));
                        }
                    }
                    (levels[pos0], levels[pos1]) = (s0, s1);
                }
            }
        }
    }

    let (mut best_j, mut action) = best.ok_or(KernelError::HiddenParity)?;
    if action.coded.is_none() && action.move_count > 1 {
        let mut saved_moves = [(0usize, 0i32, 0i32); 3];
        for (i, &(pos, lvl, dq)) in action.moves[..action.move_count].iter().enumerate() {
            saved_moves[i] = (pos, levels[pos], dequant[pos]);
            levels[pos] = lvl;
            dequant[pos] = dq;
        }
        let (bits, err, exact_j) = eval_block_rates(
            block,
            (coeffs, levels),
            rates,
            lambda_q8,
            (0, action.new_eob, true),
            &mut work_walk,
        )?;
        for &(pos, lvl, dq) in saved_moves[..action.move_count].iter().rev() {
            levels[pos] = lvl;
            dequant[pos] = dq;
        }
        if let Some((dc0_j, dc0_action)) = dc0_best
            && dc0_j <= exact_j
        {
            best_j = dc0_j;
            action = dc0_action;
        } else {
            best_j = exact_j;
            action.coded = Some((bits, err));
        }
    }
    let mut modified = false;
    for &(pos, lvl, dq) in &action.moves[..action.move_count] {
        if levels[pos] != lvl {
            levels[pos] = lvl;
            dequant[pos] = dq;
            modified = true;
        }
    }
    if action.new_eob < end {
        for &p in &scan[action.new_eob..end] {
            let pos = usize::from(p);
            levels[pos] = 0;
            if pos < dequant.len() {
                dequant[pos] = 0;
            }
        }
        modified = true;
    }
    let coded = if want_coded {
        if let Some(c) = action.coded {
            Some(c)
        } else if modified || tx_class != TransformClass::TwoD {
            let final_ac = scan[1..action.new_eob]
                .iter()
                .filter(|&&p| levels[usize::from(p)] != 0)
                .count() as u32;
            let (bits, err, _) = eval_block_rates(
                block,
                (coeffs, levels),
                rates,
                lambda_q8,
                (0, action.new_eob, final_ac >= ParityHiding::MIN_AC),
                &mut work_walk,
            )?;
            Some((bits, err))
        } else {
            None
        }
    } else {
        None
    };
    Ok((best_j - orig_total_j, action.new_eob, coded))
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
        let scan = levels.scan();
        Self::deferred(block, levels, scan)
    }

    /// A walk whose grid will be [`Self::reset`] before any read.
    fn deferred(
        block: &'b RdoqBlock<'b>,
        levels: &'b mut CoeffLevels,
        scan: &'static [u16],
    ) -> Self {
        Self {
            block,
            width: 1 << block.log2_width,
            #[cfg(test)]
            height: 1 << block.log2_height,
            scan,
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
        self.scan = self.levels.scan();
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
        let tx_class_idx = self.levels.tx_class() as usize;
        let template = &SIG_REF_DIFF_OFFSET[tx_class_idx];
        let near = if self.block.plane == 0 { 5 } else { 3 };
        let base: u32 = template[..near].iter().map(|o| at(o, 3)).sum();
        let br_near = if tx_class_idx != 0 && self.block.plane > 0 {
            2
        } else {
            3
        };
        let br: u32 = template[..br_near].iter().map(|o| at(o, 5)).sum();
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
