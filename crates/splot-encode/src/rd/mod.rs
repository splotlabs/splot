// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Rate-distortion framework: symbol rates from CDF rows, the Lagrange
//! multiplier, and the recursive partition search.
//!
//! Every quantity is an integer, so a decision never depends on float rounding.

pub(crate) mod coeff_rate;
pub(crate) mod partition;
pub(crate) mod stages;

use core::ops::{Add, AddAssign};

use crate::encoder_syntax::dct_recon_params;
use crate::symbol_encoder::symbol_split_q12;
use splot_core::symbol::{CDF_PROB_SCALE, EC_PROB_SHIFT};
use splot_core::tables::conversion::PROB_INC;
use splot_recon::{BitDepth, PlaneId};

use crate::tile_writer::Result;

/// The 8-bit qindex whose quantizer step is that of `qindex` relative to the
/// sample range: the step doubles every 24 qindex (§ 7.14.2) and the range every
/// bit. Limits on a qindex compare this value.
#[must_use]
pub(crate) const fn qindex_8bit(qindex: u32, bit_depth: BitDepth) -> u32 {
    qindex.saturating_sub(24 * (bit_depth.bits() as u32 - 8))
}

/// A rate in units of `1 / 256` bit. Sums saturate, so [`Bits::IMPOSSIBLE`] stays impossible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Bits(pub(crate) u64);

impl Bits {
    /// Fractional bits of the fixed-point unit.
    pub(crate) const FRAC_BITS: u32 = 8;
    /// The rate of a symbol the row cannot code.
    pub(crate) const IMPOSSIBLE: Self = Self(u64::MAX);

    /// `n` whole bits.
    pub(crate) const fn whole(n: u32) -> Self {
        Self((n as u64) << Self::FRAC_BITS)
    }
}

impl Add for Bits {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self(self.0.saturating_add(other.0))
    }
}

impl AddAssign for Bits {
    fn add_assign(&mut self, other: Self) {
        *self = *self + other;
    }
}

impl core::iter::Sum for Bits {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        iter.fold(Self::default(), Add::add)
    }
}

/// The § 8.2.6 interval scale: a symbol of interval `d` costs `log2(4096 / d)` bits.
const INTERVAL_LOG2: u32 = 12;

/// `floor(1024 * log2(x))` for `x >= 1`, by repeated squaring of the mantissa.
const fn log2_q10(x: u32) -> u32 {
    let int = x.ilog2();
    let mut mantissa = ((x as u64) << 30) >> int;
    let mut frac = 0;
    let mut bit = 0;
    while bit < 10 {
        mantissa = (mantissa * mantissa) >> 30;
        frac <<= 1;
        if mantissa >= 1 << 31 {
            mantissa >>= 1;
            frac |= 1;
        }
        bit += 1;
    }
    (int << 10) | frac
}

/// `256 * log2(x)` in Q8, for `x >= 1` (0 for `x = 0`).
pub(crate) fn log2_q8(x: u32) -> u32 {
    LOG2_Q8
        .get(x as usize)
        .map_or_else(|| (log2_q10(x) + 2) >> 2, |&value| u32::from(value))
}

/// `LOG2_Q8[x]`: [`log2_q8`] of the small arguments motion and filter rates use.
static LOG2_Q8: [u16; 4096] = {
    let mut table = [0u16; 4096];
    let mut x = 1;
    while x < table.len() {
        table[x] = ((log2_q10(x as u32) + 2) >> 2) as u16;
        x += 1;
    }
    table
};

/// `COST_Q8[d]`: `round(256 * log2(4096 / d))`, the cost of an interval of `d / 4096`.
static COST_Q8: [u16; 4097] = {
    let mut table = [0u16; 4097];
    let mut d = 1;
    while d < table.len() {
        table[d] = (((INTERVAL_LOG2 << 10) - log2_q10(d as u32) + 2) >> 2) as u16;
        d += 1;
    }
    table
};

/// The cost of coding `symbol` with the CDF `row` (layout of
/// `SymbolEncoder::write_symbol_u16`) before the row adapts.
///
/// The symbol takes `pp(s - 1) - pp(s)` of the § 8.2.6 4096 scale
/// ([`symbol_split_q12`]). A malformed row or an out-of-range symbol costs
/// [`Bits::IMPOSSIBLE`].
pub(crate) fn symbol_cost(row: &[u16], symbol: usize) -> Bits {
    let Some(low) = symbol_split_q12(row, symbol) else {
        return Bits::IMPOSSIBLE;
    };
    let high = match symbol.checked_sub(1) {
        Some(previous) => symbol_split_q12(row, previous).unwrap_or(0),
        None => 1 << INTERVAL_LOG2,
    };
    interval_cost(high, low)
}

#[inline]
pub(crate) fn symbol_cost_n<const N: usize>(row: &[u16], symbol: usize) -> Bits {
    if (2..=8).contains(&N)
        && row.len() == N + 1
        && let Some(inc) = PROB_INC.get(N - 2)
    {
        if symbol == 0 {
            let f = CDF_PROB_SCALE.saturating_sub(u32::from(row[0]));
            let low = ((f >> EC_PROB_SHIFT) << 4) + inc[0] as u32;
            return interval_cost(1 << INTERVAL_LOG2, low);
        }
        if symbol >= N {
            return Bits::IMPOSSIBLE;
        }
        let prev_f = CDF_PROB_SCALE.saturating_sub(u32::from(row[symbol - 1]));
        let high = ((prev_f >> EC_PROB_SHIFT) << 4) + inc[symbol - 1] as u32;
        let cur_f = if symbol == N - 1 {
            0
        } else {
            CDF_PROB_SCALE.saturating_sub(u32::from(row[symbol]))
        };
        let low = ((cur_f >> EC_PROB_SHIFT) << 4) + inc[symbol] as u32;
        return interval_cost(high, low);
    }
    symbol_cost(row, symbol)
}

/// [`symbol_cost`] with a row of four symbols in the lanes of one word.
#[inline(always)]
pub(crate) fn symbol_cost_row4(row: u64, symbol: usize) -> Bits {
    const SCALE: u64 = CDF_PROB_SCALE as u64;
    /// `PROB_INC` of the symbol before, less that of the symbol.
    const STEP: [i32; 4] = {
        let inc = PROB_INC[2];
        [-inc[0], inc[0] - inc[1], inc[1] - inc[2], inc[2] - inc[3]]
    };
    let lane = |lanes: u64| (lanes >> ((16 * symbol) as u32 & 63)) as u16;
    let split =
        |cumulative: u16| CDF_PROB_SCALE.saturating_sub(u32::from(cumulative)) >> EC_PROB_SHIFT;
    let high = split(lane(row << 16));
    let low = split(lane(row & (u64::MAX >> 16) | SCALE << 48));
    let width = ((high as i32 - low as i32) << 4) + STEP[symbol & 3];
    interval_cost(width as u32, 0)
}

/// Writes clamped costs of every symbol of a fixed-arity `S`-symbol `row` into
/// `out`, returning `false` when `row` does not match `S`.
#[inline]
pub(crate) fn fill_row_costs_n<const S: usize>(
    row: &[u16],
    out: &mut [u32],
    max_cost: u32,
) -> bool {
    if !(2..=8).contains(&S) || row.len() != S + 1 || out.len() < S {
        return false;
    }
    let Some(inc) = PROB_INC.get(S - 2) else {
        return false;
    };
    let mut high = 1u32 << INTERVAL_LOG2;
    for s in 0..S {
        let f = if s == S - 1 {
            0
        } else {
            CDF_PROB_SCALE.saturating_sub(u32::from(row[s]))
        };
        let low = ((f >> EC_PROB_SHIFT) << 4) + inc[s] as u32;
        let bits = interval_cost(high, low);
        out[s] = bits.0.min(u64::from(max_cost)) as u32;
        high = low;
    }
    true
}

/// [`symbol_cost`] of every symbol of `row` in symbol order, in one pass.
pub(crate) fn row_costs(row: &[u16]) -> impl Iterator<Item = Bits> + '_ {
    (0..)
        .map_while(|s| symbol_split_q12(row, s))
        .scan(1u32 << INTERVAL_LOG2, |high, low| {
            let cost = interval_cost(*high, low);
            *high = low;
            Some(cost)
        })
}

/// The cost of the interval `high - low` of a 4096 scale.
#[inline]
fn interval_cost(high: u32, low: u32) -> Bits {
    let width = high.saturating_sub(low);
    match COST_Q8.get(width as usize) {
        Some(&cost) if width > 0 => Bits(u64::from(cost)),
        _ => Bits::IMPOSSIBLE,
    }
}

/// The cost of `SymbolEncoder::write_unary(value, max_bits)`.
pub(crate) const fn unary_cost(value: u32, max_bits: u32) -> Bits {
    Bits::whole(if value < max_bits {
        value + 1
    } else {
        max_bits
    })
}

/// `value * 2^(log2_q8 / 256)`, with the fraction from
/// `1 + 0.6565 f + 0.3435 f^2`, exact at both ends of `[0, 1)`.
pub(crate) fn times_exp2(value: u64, log2_q8: i32) -> u64 {
    let frac = u64::from(log2_q8.rem_euclid(256).unsigned_abs());
    let mantissa_q16 = 65_536 + ((frac * 43_025) >> 8) + ((frac * frac * 22_511) >> 16);
    let scaled = (u128::from(value) * u128::from(mantissa_q16)) >> 16;
    let octaves = log2_q8.div_euclid(256);
    let scaled = if octaves >= 0 {
        scaled << octaves.unsigned_abs().min(32)
    } else {
        scaled >> octaves.unsigned_abs().min(127)
    };
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

/// The Lagrange multiplier of `J = D + lambda * R`, with `D` a sum of squared
/// sample errors and `R` in bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Lambda {
    /// `lambda / step^2` in Q16; presets may tune it.
    pub(crate) scale_q16: u32,
    /// The squared luma AC step in sample units, in Q12 (`ac_quant^2 / 4096`).
    step_sq_q12: u64,
}

impl Lambda {
    /// `threshold` in bits moved to the SAD domain of this lambda, in Q8: it
    /// grows with the quantizer step, so thresholds keep their meaning at
    /// every qindex.
    pub(crate) fn qp_scaled(self, threshold: u64) -> u64 {
        threshold * self.sse_per_bit_q16().isqrt()
    }

    /// `2 * ln(2) / 12 = 0.1155` in Q16: the high-rate slope `dD/dR` of a uniform
    /// quantizer with step `q`, whose distortion `q^2 / 12` halves per half bit.
    pub(crate) const DEFAULT_SCALE_Q16: u32 = 7_570;

    /// The multiplier of `qindex` at `bit_depth`. The luma AC quantizer of the
    /// decoder's dequantization is 64 times the step in sample units, at every
    /// bit depth, so `lambda = scale * (ac_quant / 64)^2`.
    ///
    /// # Errors
    /// Returns an error when the decoder rejects `qindex`.
    pub(crate) fn from_qindex(qindex: u32, bit_depth: BitDepth) -> Result<Self> {
        let (params, _) = dct_recon_params(qindex, PlaneId::Y, 3, 3, bit_depth)?;
        let ac = u64::from(params.ac_quant);
        Ok(Self {
            scale_q16: Self::DEFAULT_SCALE_Q16,
            step_sq_q12: ac * ac,
        })
    }

    /// The multiplier times `2^(log2_q8 / 256)`.
    #[must_use]
    pub(crate) fn scaled(self, log2_q8: i32) -> Self {
        Self {
            step_sq_q12: times_exp2(self.step_sq_q12, log2_q8).max(1),
            ..self
        }
    }

    /// Scales `scale_q16` by `pct` percent (`100` returns `self` unchanged).
    #[must_use]
    pub(crate) const fn with_scale_pct(self, pct: u16) -> Self {
        if pct == 100 {
            return self;
        }
        let scaled = self.scale_q16 as u64 * pct as u64 / 100;
        let scale_q16 = if scaled == 0 {
            1
        } else if scaled > u32::MAX as u64 {
            u32::MAX
        } else {
            scaled as u32
        };
        Self { scale_q16, ..self }
    }

    /// Subsampling-attenuated chroma multiplier: returns `self` unchanged when
    /// `chroma_lambda_pct == 100`. Otherwise attenuates the adjustment from
    /// 100% by chroma sample density (`w = 1 << (sub_x + sub_y)`): full at
    /// 4:2:0 (`w = 4`), half at 4:2:2 (`w = 2`), and quarter at 4:4:4 (`w = 1`).
    #[must_use]
    pub(crate) const fn for_chroma(self, chroma_lambda_pct: u8, sub_x: u8, sub_y: u8) -> Self {
        if chroma_lambda_pct == 100 {
            return self;
        }
        let shift = sub_x.saturating_add(sub_y);
        let w = 1u32 << if shift > 2 { 2 } else { shift };
        let eff_q2 = 100 * (4 - w) + chroma_lambda_pct as u32 * w;
        let scaled = self.scale_q16 as u64 * eff_q2 as u64 / 400;
        let scale_q16 = if scaled == 0 {
            1
        } else if scaled > u32::MAX as u64 {
            u32::MAX
        } else {
            scaled as u32
        };
        Self { scale_q16, ..self }
    }

    #[must_use]
    pub(crate) const fn for_chroma_at_q8(
        self,
        chroma_lambda_pct: u8,
        sub_x: u8,
        sub_y: u8,
        q8: u32,
    ) -> Self {
        if chroma_lambda_pct >= 100 {
            return self.for_chroma(chroma_lambda_pct, sub_x, sub_y);
        }
        let adj = if q8 <= 112 {
            let d = 112 - if q8 < 48 { 48 } else { q8 };
            let pct = chroma_lambda_pct as u32 * (256 + d / 2) / 256;
            if pct > 100 { 100 } else { pct as u8 }
        } else {
            let d = if q8 > 208 { 208 } else { q8 } - 112;
            let pct = chroma_lambda_pct as u32 * (256 - d / 6) / 256;
            if pct < 25 { 25 } else { pct as u8 }
        };
        self.for_chroma(adj, sub_x, sub_y)
    }

    #[must_use]
    pub(crate) const fn weight_chroma_sse(self, chroma: Self, sse: u64) -> u64 {
        if self.scale_q16 == chroma.scale_q16 || sse == 0 {
            return sse;
        }
        let den = if chroma.scale_q16 == 0 {
            4u128
        } else {
            4 * chroma.scale_q16 as u128
        };
        let num = self.scale_q16 as u128 + 3 * chroma.scale_q16 as u128;
        let weighted = (sse as u128 * num + den / 2) / den;
        if weighted > u64::MAX as u128 {
            u64::MAX
        } else {
            weighted as u64
        }
    }

    /// The RDOQ multiplier of a transform with `dq_denom`: `lambda` per 1/256
    /// bit in the squared error of its coefficients, Q16. Coefficient energy is
    /// `64 / dq_denom^2` times sample energy.
    #[must_use]
    pub(crate) const fn coefficient_q8(self, dq_denom: u32) -> u64 {
        self.sse_per_bit_q16() / (4 * dq_denom as u64 * dq_denom as u64)
    }

    /// Plane-aware RDOQ/TCQ coefficient multiplier: luma (`plane == 0`) keeps
    /// `self`, while chroma (`plane > 0`) applies [`Self::for_chroma`].
    #[must_use]
    pub(crate) const fn plane_coefficient_q8(
        self,
        plane: usize,
        dq_denom: u32,
        chroma_lambda_pct: u8,
        (sub_x, sub_y): (u8, u8),
    ) -> u64 {
        let lambda = if plane == 0 {
            self
        } else {
            self.for_chroma(chroma_lambda_pct, sub_x, sub_y)
        };
        lambda.coefficient_q8(dq_denom)
    }

    /// `lambda` in squared-error units per bit, Q16.
    #[must_use]
    pub(crate) const fn sse_per_bit_q16(self) -> u64 {
        (self.scale_q16 as u64 * self.step_sq_q12) >> 12
    }

    /// Estimated `D + lambda * R` of a residual with Hadamard SATD `satd`
    /// in a block of log2 size `size`: linear up to `n * lambda`, logarithmic
    /// (`0.5` bit/sample per doubling) above. SATD tiles of side 8 (or 4)
    /// scale each coefficient by their side.
    pub(crate) fn residual_estimate(self, satd: u64, size: (u32, u32)) -> u64 {
        let tile_log2 = size.0.min(size.1).min(3);
        let lam_q16 = u128::from(self.sse_per_bit_q16());
        let sq_q8 = u128::from(self.sse_per_bit_q16().isqrt());
        let lin_q16 = ((u128::from(satd) * sq_q8) >> tile_log2) << 8;
        let n = 1u128 << (size.0 + size.1);
        let cap_q16 = n * lam_q16;
        if cap_q16 == 0 || lin_q16 <= cap_q16 {
            return (lin_q16 >> 16) as u64;
        }
        let oct = (lin_q16 / cap_q16).ilog2();
        let den_oct = cap_q16 << oct;
        let total_q16 = cap_q16 + ((u128::from(oct) * cap_q16 + ((lin_q16 - den_oct) >> oct)) >> 1);
        u64::try_from(total_q16 >> 16).unwrap_or(u64::MAX)
    }
}

/// Distortion and rate of a coding choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RdCost {
    /// Sum of squared sample errors.
    pub(crate) distortion: u64,
    /// Coded rate.
    pub(crate) rate: Bits,
}

impl RdCost {
    /// `J = D + lambda * R`, scaled by `2^24` to stay an exact integer.
    #[must_use]
    pub(crate) fn cost(self, lambda: Lambda) -> u128 {
        (u128::from(self.distortion) << (16 + Bits::FRAC_BITS))
            + u128::from(lambda.sse_per_bit_q16()) * u128::from(self.rate.0)
    }
}

impl RdCost {
    /// The cost of a block coded at `own`, for sums and comparisons at `outer`:
    /// the distortion takes the weight that made `own` out of `outer`.
    #[must_use]
    pub(crate) fn weighted(self, own: Lambda, outer: Lambda) -> Self {
        let (own, outer) = (own.sse_per_bit_q16().max(1), outer.sse_per_bit_q16());
        let distortion = u128::from(self.distortion) * u128::from(outer) / u128::from(own);
        Self {
            distortion: u64::try_from(distortion).unwrap_or(u64::MAX),
            ..self
        }
    }
}

impl Add for RdCost {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            distortion: self.distortion.saturating_add(other.distortion),
            rate: self.rate + other.rate,
        }
    }
}

#[cfg(test)]
#[path = "tests.rs"]
pub(crate) mod tests;
