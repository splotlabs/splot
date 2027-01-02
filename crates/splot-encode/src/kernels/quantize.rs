// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Deadzone quantizer matched to the § 7.14.4 dequantizer.
//!
//! § 7.14.4
//! ([`07-decoding-process.md`](../../../../docs/spec/av2/1.0.0/07-decoding-process.md)
//! `#s-7-14-4`) reconstructs a level `l` as
//! `sign * Clip3(Round2(|l| * q2 & 0xFFFFFF, 3) / dqDenom)`. With
//! `q2 >= 8 * dqDenom` (no quantization matrix, TCQ off) the magnitude
//! `r(l) = ((l * q2 + 4) >> 3) >> log2(dqDenom)` rises by at least one per
//! level, so the quantizer finds `lo`, the largest level with `r(lo) <= |c|`,
//! and rounds up to `lo + 1` when
//! `(|c| - r(lo)) * 256 > (256 - rounding) * (r(lo + 1) - r(lo))`. Rounding 128
//! (one half) picks the nearest reconstruction level; smaller values widen the
//! deadzone toward zero.
//!
//! With `D = 8 * dqDenom` the first saturated level is `ceil(T / q2)` for
//! `T = (bound - 1) * D - 4 < 2^23`. Since `q2 >= D`, the level is below
//! `bound <= 2^17`. Its product with `q2` is either `q2` or less than `2*T`,
//! so neither the § 6.19.7.24 limit nor the 24-bit mask can truncate it.
//!
//! Let `a = |c|`. Below the clip limit, the largest
//! level before capping is `floor((a * D + D - 5) / q2)`. For `a <= limit`,
//! `a * D < 2^23`. Rounding the reciprocal and product to `f32` gives an
//! estimate `t` with `|t * q2 - a * D| < 2`. Since `8 <= D <= q2`, the exact
//! quotient lies between `t` and `t + 1`. At the limit, `floor(t) + 1` reaches
//! at least `ceil((limit * D - 4) / q2)`. Larger inputs also reach the cap.

use fearless_simd::{
    Select, Simd, SimdBase as _, SimdCvtFloat, SimdCvtTruncate, SimdFloat, SimdInt, SimdIntWiden,
    SimdMask, f32x8, i32x8,
};
use splot_core::simd::SimdBackend;
use splot_recon::{BitDepth, qm_weighted_quantizer};

use super::{KernelBuffer, KernelError};

/// The § 7.14.4 `dqHigh & 0xFFFFFF` mask width.
const PRODUCT_BITS: u32 = 24;

/// One quantizer step (DC or AC).
#[derive(Clone, Copy, Debug)]
pub(super) struct Step {
    pub(super) q2: u32,
    pub(super) max_level: u32,
    pub(super) zero_below: i32,
    pub(super) reciprocal: f32,
}

impl Step {
    pub(super) fn new(
        q2: u32,
        dq_denom: u32,
        bound: u32,
        rounding_q8: u32,
    ) -> Result<Self, KernelError> {
        if !dq_denom.is_power_of_two()
            || dq_denom > 8
            || q2 < 8 * dq_denom
            || q2 >= 1 << PRODUCT_BITS
        {
            return Err(KernelError::InvalidQuantizer { q2, dq_denom });
        }
        let denom_shift = dq_denom.trailing_zeros();
        let limit = bound - 1;
        let target = (limit << (3 + denom_shift)) - 4;
        let first = ((q2 + 4) >> (3 + denom_shift)).min(limit);
        let threshold = (256 - rounding_q8) * first;
        Ok(Self {
            q2,
            max_level: target.div_ceil(q2),
            zero_below: (threshold >> 8) as i32 + i32::from(rounding_q8 != 0),
            reciprocal: (8.0 * f64::from(dq_denom) / f64::from(q2)) as f32,
        })
    }

    /// `r(l)` without the `Clip3`, for `l <= max_level`.
    fn raw(self, level: u32, shift: u32) -> u32 {
        (level * self.q2 + 4) >> shift
    }

    /// `r(l)` with the positive `Clip3` bound.
    #[cfg(test)]
    fn recon(self, level: u32, quantizer: &Quantizer) -> u32 {
        self.raw(level, quantizer.shift).min(quantizer.bound - 1)
    }
}

/// A validated quantizer for one transform block.
#[derive(Clone, Debug)]
pub(crate) struct Quantizer {
    dc: Step,
    ac: Step,
    /// `log2(8 * dqDenom)`, shared by every step.
    shift: u32,
    bound: u32,
    rounding_q8: u32,
    /// The quantization-matrix weighted step of each raster coefficient.
    weighted: Option<Box<[Step]>>,
}

impl Quantizer {
    /// A quantizer for the § 7.14.2 `dc_q2` / `ac_q2` steps (optionally
    /// quantization-matrix weighted), the § 7.14.4 `dq_denom`, the active
    /// `bit_depth`, and a deadzone `rounding_q8` in `0..=128` (`128` is
    /// round-to-nearest).
    ///
    /// # Errors
    /// Returns [`KernelError::InvalidQuantizer`] if a step is below
    /// `8 * dq_denom` or reaches `2^24`, or `dq_denom` is not a power of two in
    /// `1..=8`, and [`KernelError::InvalidRounding`] if `rounding_q8 > 128`.
    pub(crate) fn new(
        dc_q2: u32,
        ac_q2: u32,
        dq_denom: u32,
        bit_depth: BitDepth,
        rounding_q8: u32,
    ) -> Result<Self, KernelError> {
        if rounding_q8 > 128 {
            return Err(KernelError::InvalidRounding { rounding_q8 });
        }
        let bound = 1u32 << (7 + u32::from(bit_depth.bits()));
        Ok(Self {
            dc: Step::new(dc_q2, dq_denom, bound, rounding_q8)?,
            ac: Step::new(ac_q2, dq_denom, bound, rounding_q8)?,
            bound,
            rounding_q8,
            shift: 3 + dq_denom.trailing_zeros(),
            weighted: None,
        })
    }

    /// This quantizer with the § 7.14.4 matrix weight `m` of each raster
    /// coefficient in `weights`, whose step is `q2 = Round2(q * m, 5)`.
    ///
    /// # Errors
    /// Returns [`KernelError::InvalidQuantizer`] for a weighted step that
    /// [`Self::new`] rejects.
    pub(crate) fn with_weights(mut self, weights: Option<&[u8]>) -> Result<Self, KernelError> {
        if let Some(weights) = weights {
            let denom = 1 << (self.shift - 3);
            let steps = weights.iter().enumerate().map(|(i, &m)| {
                let q = if i == 0 { self.dc.q2 } else { self.ac.q2 };
                Step::new(
                    qm_weighted_quantizer(q, i32::from(m)),
                    denom,
                    self.bound,
                    self.rounding_q8,
                )
            });
            self.weighted = Some(steps.collect::<Result<_, _>>()?);
        }
        Ok(self)
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub(super) fn wide_token(
        &self,
        backend: SimdBackend,
        len: usize,
    ) -> Option<fearless_simd::Avx512> {
        if len >= 64 && self.weighted.is_none() {
            backend.avx512_token()
        } else {
            None
        }
    }

    /// The step of raster coefficient `i`.
    fn step(&self, i: usize) -> Step {
        match self.weighted.as_deref().and_then(|steps| steps.get(i)) {
            Some(&step) => step,
            None if i == 0 => self.dc,
            None => self.ac,
        }
    }

    /// The energy below which a residual has no level in any type with the steps
    /// `q2` and above: a transform keeps the energy, so no coefficient can reach
    /// the first level. The integer kernels raise a coefficient by up to 1.8%: a
    /// 1/32 covers it with the secondary transform, and one unit the rounding.
    pub(crate) fn empty_energy(q2: u32, dq_denom: u32, rounding_q8: u32) -> f32 {
        let first_level = ((q2 + 4) >> 3) / dq_denom;
        let zero_below = (first_level * (256 - rounding_q8)) as f32 / 256.0;
        let coefficient = (zero_below * (31.0 / 32.0) - 1.0).max(0.0);
        let error = coefficient * dq_denom as f32 / 8.0;
        error * error
    }

    /// The exact § 7.14.4 reconstruction of `level` at raster coefficient `i`.
    #[inline]
    pub(crate) fn dequant_at(&self, i: usize, level: i32) -> i32 {
        if level == 0 {
            return 0;
        }
        let r = self.step(i).raw(level.unsigned_abs(), self.shift);
        if level < 0 {
            -(r.min(self.bound) as i32)
        } else {
            r.min(self.bound - 1) as i32
        }
    }

    /// The § 7.14.4 `dqDenom` with `allow_tcq` off for an original
    /// `2^log2_width x 2^log2_height` transform: `1 << ((pels > 256) + (pels > 1024))`.
    pub(crate) fn dq_denom_without_tcq(log2_width: u32, log2_height: u32) -> u32 {
        let pels = 1u32 << (log2_width + log2_height);
        1 << (u32::from(pels > 256) + u32::from(pels > 1024))
    }
}

fn check_lengths(coeffs: &[i32], levels: &[i32], dequant: &[i32]) -> Result<(), KernelError> {
    for (buffer, len) in [
        (KernelBuffer::Levels, levels.len()),
        (KernelBuffer::Dequant, dequant.len()),
    ] {
        if len != coeffs.len() {
            return Err(KernelError::buffer_length(buffer, coeffs.len(), len));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn quantize_levels_scalar(
    _: SimdBackend,
    quantizer: &Quantizer,
    coeffs: &[i32],
    levels: &mut [i32],
) -> Result<usize, KernelError> {
    if levels.len() != coeffs.len() {
        return Err(KernelError::buffer_length(
            KernelBuffer::Levels,
            coeffs.len(),
            levels.len(),
        ));
    }
    let mut nonzero = 0;
    for (i, (&c, level)) in coeffs.iter().zip(levels.iter_mut()).enumerate() {
        let step = quantizer.step(i);
        let a = c.unsigned_abs();
        let estimate = (u64::from(a) << quantizer.shift) / u64::from(step.q2);
        let mut lo = estimate.min(u64::from(step.max_level)) as u32;
        while lo < step.max_level && step.recon(lo + 1, quantizer) <= a {
            lo += 1;
        }
        while lo > 0 && step.recon(lo, quantizer) > a {
            lo -= 1;
        }
        let r_lo = step.recon(lo, quantizer);
        let up = lo < step.max_level
            && (a - r_lo) * 256
                > (256 - quantizer.rounding_q8) * (step.recon(lo + 1, quantizer) - r_lo);
        let magnitude = lo + u32::from(up);
        *level = if c < 0 {
            -(magnitude as i32)
        } else {
            magnitude as i32
        };
        nonzero += usize::from(magnitude != 0);
    }
    Ok(nonzero)
}

#[cfg(test)]
pub(super) fn quantize_scalar(
    _: SimdBackend,
    quantizer: &Quantizer,
    coeffs: &[i32],
    levels: &mut [i32],
    dequant: &mut [i32],
) -> Result<usize, KernelError> {
    check_lengths(coeffs, levels, dequant)?;
    let mut nonzero = 0;
    for (i, ((&c, level), dq)) in coeffs
        .iter()
        .zip(levels.iter_mut())
        .zip(dequant.iter_mut())
        .enumerate()
    {
        let step = quantizer.step(i);
        let a = c.unsigned_abs();
        let estimate = (u64::from(a) << quantizer.shift) / u64::from(step.q2);
        let mut lo = estimate.min(u64::from(step.max_level)) as u32;
        while lo < step.max_level && step.recon(lo + 1, quantizer) <= a {
            lo += 1;
        }
        while lo > 0 && step.recon(lo, quantizer) > a {
            lo -= 1;
        }
        let r_lo = step.recon(lo, quantizer);
        let up = lo < step.max_level
            && (a - r_lo) * 256
                > (256 - quantizer.rounding_q8) * (step.recon(lo + 1, quantizer) - r_lo);
        let magnitude = lo + u32::from(up);
        let r = step.raw(magnitude, quantizer.shift);
        (*level, *dq) = if c < 0 {
            (-(magnitude as i32), -(r.min(quantizer.bound) as i32))
        } else {
            (magnitude as i32, r.min(quantizer.bound - 1) as i32)
        };
        nonzero += usize::from(magnitude != 0);
    }
    Ok(nonzero)
}

/// [`quantize_scalar`] with `Σ (|c| - |dq|)²`, the squared error of the
/// reconstruction in the coefficient domain (wrapping in `u64`).
#[cfg(test)]
pub(super) fn quantize_error_scalar(
    backend: SimdBackend,
    quantizer: &Quantizer,
    coeffs: &[i32],
    levels: &mut [i32],
    dequant: &mut [i32],
) -> Result<(usize, u64), KernelError> {
    let nonzero = quantize_scalar(backend, quantizer, coeffs, levels, dequant)?;
    let error = coeffs
        .iter()
        .zip(dequant.iter())
        .fold(0u64, |sum, (&c, &dq)| {
            let e = u64::from(c.unsigned_abs().abs_diff(dq.unsigned_abs()));
            sum.wrapping_add(e * e)
        });
    Ok((nonzero, error))
}

pub(super) trait QuantLanes<S: Simd, const N: usize>:
    SimdIntWiden<
        S,
        Element = i32,
        Array = [i32; N],
        Signed = Self,
        Mask: SimdMask<S, Ints = Self> + Select<Self> + Select<Self::Floats>,
        Widened: SimdInt<S, Element = i64>,
    > + SimdCvtTruncate<Self::Floats>
{
    type Floats: SimdFloat<S, Element = f32, Mask = Self::Mask> + SimdCvtFloat<Self>;
}
impl<S: Simd> QuantLanes<S, 8> for i32x8<S> {
    type Floats = f32x8<S>;
}
#[cfg(target_arch = "x86_64")]
impl<S: Simd> QuantLanes<S, 16> for fearless_simd::i32x16<S> {
    type Floats = fearless_simd::f32x16<S>;
}

/// Per-lane [`Step`] fields. All values and their products are below `2^31`.
#[derive(Clone, Copy)]
pub(super) struct StepLanes<S: Simd, V: QuantLanes<S, N>, const N: usize> {
    pub(super) q2: V,
    pub(super) max_level: V,
    pub(super) reciprocal: V::Floats,
    /// Smallest nonzero magnitude. Below `r(1)` rounding requires a strict
    /// threshold crossing. With rounding disabled, `r(1)` itself qualifies.
    pub(super) zero_below: V,
}

const LANES: usize = 8;

/// The values that all steps of a [`Quantizer`] share.
pub(super) struct Shared<V> {
    /// `log2(8 * dqDenom)`.
    pub(super) shift: V,
    /// The positive `Clip3` bound.
    pub(super) limit: V,
    /// `256 - rounding`.
    pub(super) threshold: V,
}

impl<S: Simd, V: QuantLanes<S, N>, const N: usize> StepLanes<S, V, N> {
    /// Lane `i` takes `steps[i]`.
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    pub(super) fn from_steps(simd: S, steps: &[Step; N]) -> Self {
        Self {
            q2: V::from_fn(simd, |i| steps[i].q2 as i32),
            max_level: V::from_fn(simd, |i| steps[i].max_level as i32),
            reciprocal: V::Floats::from_fn(simd, |i| steps[i].reciprocal),
            zero_below: V::from_fn(simd, |i| steps[i].zero_below),
        }
    }

    /// Lane `i` takes `step(i)`.
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn new(simd: S, step: impl Fn(usize) -> Step) -> Self {
        let steps: [Step; N] = core::array::from_fn(step);
        Self::from_steps(simd, &steps)
    }

    /// `self` with the first lane of `dc`.
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    pub(super) fn with_first(self, simd: S, dc: Self) -> Self {
        let first = V::load_array(simd, {
            let mut mask = [0; N];
            mask[0] = 1;
            mask
        })
        .simd_ne(0);
        Self {
            q2: first.select(dc.q2, self.q2),
            max_level: first.select(dc.max_level, self.max_level),
            reciprocal: first.select(dc.reciprocal, self.reciprocal),
            zero_below: first.select(dc.zero_below, self.zero_below),
        }
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    pub(super) fn splat(simd: S, step: Step) -> Self {
        Self {
            q2: V::splat(simd, step.q2 as i32),
            max_level: V::splat(simd, step.max_level as i32),
            reciprocal: V::Floats::splat(simd, step.reciprocal),
            zero_below: V::splat(simd, step.zero_below),
        }
    }
}

pub(super) fn quantize_levels_simd(
    backend: SimdBackend,
    quantizer: &Quantizer,
    coeffs: &[i32],
    levels: &mut [i32],
) -> Result<usize, KernelError> {
    if levels.len() != coeffs.len() {
        return Err(KernelError::buffer_length(
            KernelBuffer::Levels,
            coeffs.len(),
            levels.len(),
        ));
    }
    Ok(quantize_kernel::<false, false>(backend, quantizer, coeffs, levels, &mut []).0)
}

pub(super) fn quantize_simd(
    backend: SimdBackend,
    quantizer: &Quantizer,
    coeffs: &[i32],
    levels: &mut [i32],
    dequant: &mut [i32],
) -> Result<usize, KernelError> {
    check_lengths(coeffs, levels, dequant)?;
    Ok(quantize_kernel::<false, true>(backend, quantizer, coeffs, levels, dequant).0)
}

/// [`quantize_simd`] that also sums the squared coefficient-domain error in
/// the same pass ([`quantize_error_scalar`]).
pub(super) fn quantize_error_simd(
    backend: SimdBackend,
    quantizer: &Quantizer,
    coeffs: &[i32],
    levels: &mut [i32],
    dequant: &mut [i32],
) -> Result<(usize, u64), KernelError> {
    check_lengths(coeffs, levels, dequant)?;
    Ok(quantize_kernel::<true, true>(
        backend, quantizer, coeffs, levels, dequant,
    ))
}

/// Squared error of a first-pass residual, at most 64×64 samples of 10 bits.
pub(crate) fn residual_energy(backend: SimdBackend, residual: &[i32]) -> u32 {
    super::encode_simd!(Some(backend), simd => {
        let mut sums = fearless_simd::u32x8::splat(simd, 0);
        for chunk in residual.as_chunks::<LANES>().0 {
            let error = i32x8::load_array_ref(simd, chunk);
            sums += (error * error).cast_unsigned();
        }
        sums.reduce_sum()
    })
}

/// Turns `other`, the residual of a second prediction of the block of
/// `residual`, into that of the rounded average of both predictions. Gives the
/// squared errors of `residual` and of the average, as [`residual_energy`] does.
pub(crate) fn average_residual(
    backend: SimdBackend,
    residual: &[i32],
    other: &mut [i32],
) -> [u32; 2] {
    super::encode_simd!(Some(backend), simd => {
        let mut sums = [fearless_simd::u32x8::splat(simd, 0); 2];
        let pairs = residual.as_chunks::<LANES>().0.iter();
        for (chunk, other) in pairs.zip(other.as_chunks_mut::<LANES>().0) {
            let error = i32x8::load_array_ref(simd, chunk);
            let average = (error + i32x8::load_array_ref(simd, other)) >> 1;
            average.store_array(other);
            sums[0] += (error * error).cast_unsigned();
            sums[1] += (average * average).cast_unsigned();
        }
        [sums[0].reduce_sum(), sums[1].reduce_sum()]
    })
}

/// Squared error in the same floating-point order as [`limited_energy`], for the empty-block test.
pub(crate) fn residual_energy_f32(backend: SimdBackend, residual: &[i32]) -> f32 {
    super::encode_simd!(Some(backend), simd => {
        let mut sums = f32x8::splat(simd, 0.0);
        for chunk in residual.as_chunks::<LANES>().0 {
            let error = f32x8::float_from(i32x8::load_array_ref(simd, chunk));
            sums += error * error;
        }
        sums.to_array().into_iter().sum()
    })
}

pub(super) const LIMITED_BASELINE_MAX: usize = 16;

/// The sums of `min(c * c, limit)` and of `c * c` over the `coeffs`, whose
/// length is a multiple of eight.
pub(crate) fn limited_energy(backend: SimdBackend, coeffs: &[i32], limit: f32) -> [f32; 2] {
    if coeffs.len() <= LIMITED_BASELINE_MAX {
        return super::encode_simd!(None, simd => limited_groups(simd, coeffs, limit));
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(simd) = wide_energy_token(backend, coeffs.len()) {
        fearless_simd::kernel!(
            #[inline]
            fn limited_wide(simd: Avx512, coeffs: &[i32], limit: f32) -> [f32; 2] {
                use fearless_simd::f32x16;
                let limit = f32x16::splat(simd, limit);
                let terms = {
                    #[inline(always)]
                    |input| {
                        let value = f32x16::float_from(input);
                        let energy = value * value;
                        [energy.min(limit), energy]
                    }
                };
                let chunks = coeffs.as_chunks::<16>().0;
                energy_pairs(simd, chunks, terms)
            }
        );
        return limited_wide(simd, coeffs, limit);
    }
    super::encode_simd!(Some(backend), simd => {
        if let Some(batch) = coeffs.as_array::<32>() {
            limited_groups(simd, batch, limit)
        } else {
            limited_groups(simd, coeffs, limit)
        }
    })
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn limited_groups<S: Simd>(simd: S, coeffs: &[i32], limit: f32) -> [f32; 2] {
    let chunks = coeffs.as_chunks::<LANES>().0;
    let limit = f32x8::splat(simd, limit);
    let terms = {
        #[inline(always)]
        |chunk| {
            let c = f32x8::float_from(i32x8::load_array_ref(simd, chunk));
            let energy = c * c;
            [energy.min(limit), energy]
        }
    };
    let mut chunks = chunks.iter();
    let mut sums = if let Some(first) = chunks.next() {
        terms(first)
    } else {
        return [0.0; 2];
    };
    for chunk in chunks {
        let [cost, energy] = terms(chunk);
        sums[0] += cost;
        sums[1] += energy;
    }
    sum_energy(simd, sums)
}

#[cfg(target_arch = "x86_64")]
#[inline]
pub(super) fn wide_energy_token(backend: SimdBackend, len: usize) -> Option<fearless_simd::Avx512> {
    if len >= 64 && len.is_multiple_of(16) {
        backend.avx512_token()
    } else {
        None
    }
}

/// Level cost and scaled energy over complete groups of eight samples or coefficients.
pub(crate) fn screen_energy(
    backend: SimdBackend,
    values: &[i32],
    unit: f32,
    price: [f32; 2],
) -> [f32; 2] {
    #[cfg(target_arch = "x86_64")]
    if let Some(simd) = wide_energy_token(backend, values.len()) {
        return simd.vectorize(
            #[inline(always)]
            || {
                let terms = {
                    #[inline(always)]
                    |input| screen_terms(input, unit, price)
                };
                let chunks = values.as_chunks::<16>().0;
                if let Some(chunks) = chunks.as_array::<4>() {
                    return energy_pairs(simd, chunks, terms);
                }
                energy_pairs(simd, chunks, terms)
            },
        );
    }
    super::encode_simd!(Some(backend), simd => {
        let mut sums = [f32x8::splat(simd, 0.0); 2];
        for chunk in values.as_chunks::<8>().0 {
            let vector = i32x8::load_array_ref(simd, chunk);
            let [cost, energy]: [f32x8<_>; 2] = screen_terms(vector, unit, price);
            sums[0] += cost;
            sums[1] += energy;
        }
        sum_energy(simd, sums)
    })
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn screen_terms<S, I, F>(input: I, unit: f32, [level, step_log2]: [f32; 2]) -> [F; 2]
where
    S: Simd,
    I: SimdInt<S, Element = i32>,
    F: SimdFloat<S, Element = f32, ByteVector = I::ByteVector> + SimdCvtFloat<I>,
{
    let value = F::float_from(input);
    let energy = value * value * unit;

    let bits = F::float_from(energy.bitcast::<I>());
    let scaled_log = bits * (1.0 / 32_768.0) - 127.0 * 256.0;
    let rate = (scaled_log - step_log2 * 256.0).max(0.0) + level;
    [energy.min(rate), energy]
}

#[inline]
fn sum_energy<S: Simd>(simd: S, [cost, energy]: [f32x8<S>; 2]) -> [f32; 2] {
    let first = simd.zip_low_f32x8(cost, energy);
    let second = simd.zip_high_f32x8(cost, energy);
    ordered_totals(simd, (first, second))
}

#[inline(always)]
fn ordered_totals<S: Simd>(simd: S, (first, second): (f32x8<S>, f32x8<S>)) -> [f32; 2] {
    use fearless_simd::SimdSplit as _;
    let (a, b) = first.split();
    let (c, d) = second.split();
    let flip = {
        #[inline(always)]
        |v| simd.slide_f32x4::<2>(v, v)
    };
    let sums = a + flip(a) + b + flip(b) + c + flip(c) + d + flip(d);
    let [cost, energy, _, _] = sums.to_array();
    [cost, energy]
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn energy_pairs<S: Simd>(
    simd: S,
    chunks: &[[i32; 16]],
    evaluate: impl Fn(fearless_simd::i32x16<S>) -> [fearless_simd::f32x16<S>; 2],
) -> [f32; 2] {
    use fearless_simd::{SimdSplit as _, i32x16};
    let terms = {
        #[inline(always)]
        |chunk: &[i32; 16]| {
            let input = i32x16::load_array_ref(simd, chunk);
            let [cost, energy] = evaluate(input);
            [
                simd.zip_low_f32x16(cost, energy),
                simd.zip_high_f32x16(cost, energy),
            ]
        }
    };
    let Some((chunk, rest)) = chunks.split_first() else {
        return [0.0; 2];
    };
    let [first, second] = terms(chunk);
    let mut sums = first + second;

    for chunk in rest {
        let [first, second] = terms(chunk);
        sums += first;
        sums += second;
    }
    ordered_totals(simd, sums.split())
}

/// Sum nearest-color costs in histogram order, counting overlapping vector lanes only once.
pub(crate) fn palette_loss(
    backend: SimdBackend,
    values: &[(u32, u16)],
    colors: &[u16],
    unit: f32,
    price: [f32; 2],
) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if values.len() > 8
        && let Some(simd) = backend.avx512_token()
    {
        return simd.vectorize(
            #[inline(always)]
            || {
                palette_terms::<_, fearless_simd::i32x16<_>, fearless_simd::f32x16<_>, 16, 8>(
                    simd, values, colors, unit, price,
                )
            },
        );
    }
    super::encode_simd!(Some(backend), simd => {
        if values.len() <= 4 {
            palette_terms::<_, fearless_simd::i32x4<_>, fearless_simd::f32x4<_>, 4, 2>(
                simd, values, colors, unit, price,
            )
        } else {
            palette_terms::<_, i32x8<_>, f32x8<_>, 8, 4>(simd, values, colors, unit, price)
        }
    })
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn palette_terms<S, I, F, const N: usize, const HALF: usize>(
    simd: S,
    values: &[(u32, u16)],
    colors: &[u16],
    unit: f32,
    price: [f32; 2],
) -> f32
where
    S: Simd,
    I: SimdInt<S, Element = i32, Array = [i32; N]>,
    F: SimdFloat<S, Element = f32, ByteVector = I::ByteVector, Array = [f32; N]> + SimdCvtFloat<I>,
{
    const { assert!(HALF * 2 == N) };
    let Some((&first, others)) = colors.split_first() else {
        return 0.0;
    };
    let apply = {
        #[inline(always)]
        |chunk: &[(u32, u16); N]| {
            let bins = I::load_array_ref(simd, &chunk.map(|x| i32::from(x.1)));
            let freq = I::load_array_ref(simd, &chunk.map(|x| x.0 as i32));
            let distance = {
                #[inline(always)]
                |color: u16| {
                    let delta = bins - I::splat(simd, i32::from(color));
                    delta.abs()
                }
            };
            let mut d = distance(first);
            for &c in others {
                d = d.min(distance(c));
            }
            let [cost, _]: [F; 2] = screen_terms(d, unit, price);
            (cost * F::float_from(freq)).to_array()
        }
    };

    let Some((head, rest)) = values.split_first_chunk::<N>() else {
        if let Some((&first, extra)) = values.split_first_chunk::<HALF>()
            && let Some(&last) = values.last_chunk::<HALF>()
            && let Some(block) = [first, last].as_flattened().first_chunk::<N>()
        {
            let costs = apply(block);
            let suffix = &costs[N - extra.len()..];
            return costs[..HALF].iter().chain(suffix).sum();
        }
        let padded = core::array::from_fn(|i| values.get(i).copied().unwrap_or_default());
        return apply(&padded).into_iter().sum();
    };
    let init = apply(head);
    if !rest.is_empty() && rest.len() < N {
        let extra = apply(values.last_chunk().unwrap_or(head));
        return init.iter().chain(&extra[N - rest.len()..]).sum();
    }
    let (middle, tail) = rest.as_chunks::<N>();
    let mut total: f32 = init.into_iter().sum();
    for chunk in middle {
        for x in apply(chunk) {
            total += x;
        }
    }
    if !tail.is_empty() {
        let extra = apply(values.last_chunk().unwrap_or(head));
        for &x in &extra[N - tail.len()..] {
            total += x;
        }
    }
    total
}

/// The count of nonzero levels and, with `ERROR`, the squared error.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn quantize_kernel<const ERROR: bool, const DEQUANT: bool>(
    backend: SimdBackend,
    quantizer: &Quantizer,
    coeffs: &[i32],
    levels: &mut [i32],
    dequant: &mut [i32],
) -> (usize, u64) {
    if quantizer.weighted.is_some() {
        return super::encode_simd!(Some(backend), simd => {
            quantize_chunks::<_, i32x8<_>, 8, ERROR, DEQUANT, true>(simd, quantizer, coeffs, levels, dequant)
        });
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(simd) = quantizer.wide_token(backend, coeffs.len()) {
        return simd.vectorize(
            #[inline(always)]
            || {
                quantize_chunks::<_, fearless_simd::i32x16<_>, 16, ERROR, DEQUANT, false>(
                    simd, quantizer, coeffs, levels, dequant,
                )
            },
        );
    }
    super::encode_simd!(Some(backend), simd => {
        quantize_chunks::<_, i32x8<_>, 8, ERROR, DEQUANT, false>(simd, quantizer, coeffs, levels, dequant)
    })
}

/// [`quantize_kernel`] with or without a step for each coefficient.
///
/// The bound of a negative reconstruction is one higher. A coefficient and its
/// reconstruction have one sign, so their difference does not overflow.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn quantize_chunks<
    S: Simd,
    V: QuantLanes<S, N>,
    const N: usize,
    const ERROR: bool,
    const DEQUANT: bool,
    const WEIGHTED: bool,
>(
    simd: S,
    quantizer: &Quantizer,
    coeffs: &[i32],
    levels: &mut [i32],
    dequant: &mut [i32],
) -> (usize, u64) {
    let rounding = quantizer.rounding_q8;
    let shared = Shared {
        shift: V::splat(simd, quantizer.shift as i32),
        limit: V::splat(simd, quantizer.bound as i32 - 1),
        threshold: V::splat(simd, 256 - rounding as i32),
    };
    let steps_at = {
        #[inline(always)]
        |chunk: usize| StepLanes::<S, V, N>::new(simd, |i| quantizer.step(N * chunk + i))
    };
    let rest = StepLanes::<S, V, N>::splat(simd, quantizer.ac);
    let mut steps = rest.with_first(simd, StepLanes::<S, V, N>::splat(simd, quantizer.dc));
    let limit = shared.limit;
    let mut nonzero = 0usize;
    let mut error = [V::Widened::splat(simd, 0); 2];
    let mut quantize = {
        #[inline(always)]
        |steps: &StepLanes<S, V, N>, c: &[i32; N], l: &mut [i32; N], d: Option<&mut [i32; N]>| {
            let c = V::load_array_ref(simd, c);
            let a = c.unsigned_abs();
            let mut add_error = {
                #[inline(always)]
                |e: V| {
                    if ERROR {
                        let (lo, hi) = e.widening_mul(e);
                        error[0] += lo;
                        error[1] += hi;
                    }
                }
            };
            let active = a.simd_ge(steps.zero_below.cast_unsigned()).to_bitmask();
            if active == 0 {
                *l = [0; N];
                if let Some(d) = d {
                    *d = [0; N];
                }
                return add_error(c);
            }
            let negative = c.simd_lt(0);
            let level = magnitudes(&shared, steps, a.min(limit.cast_unsigned()).cast_signed());
            nonzero += active.count_ones() as usize;
            negative
                .select(V::splat(simd, 0) - level, level)
                .store_array(l);
            if let Some(d) = d {
                let dq = dequant_lanes(simd, &shared, steps, level, negative);
                dq.store_array(d);
                add_error(c - dq);
            }
        }
    };
    let (c_chunks, c_tail) = coeffs.as_chunks();
    let (l_chunks, l_tail) = levels.as_chunks_mut();
    let (d_chunks, d_tail) = dequant.as_chunks_mut();
    for (i, (c, l)) in c_chunks.iter().zip(l_chunks).enumerate() {
        if WEIGHTED {
            steps = steps_at(i);
        }
        quantize(&steps, c, l, DEQUANT.then(|| &mut d_chunks[i]));
        steps = rest;
    }
    let n = c_tail.len();
    if n > 0 {
        if WEIGHTED {
            steps = steps_at(c_chunks.len());
        }
        let (mut c, mut l, mut d) = ([0; N], [0; N], [0; N]);
        c[..n].copy_from_slice(c_tail);
        quantize(&steps, &c, &mut l, Some(&mut d));
        l_tail.copy_from_slice(&l[..n]);
        d_tail.copy_from_slice(&d[..d_tail.len()]);
    }
    (nonzero, (error[0] + error[1]).reduce_sum().cast_unsigned())
}

/// The level magnitudes of values with the magnitudes `a <= limit`.
///
/// One level more adds `q2` to the product, so one multiplication gives the
/// reconstructions of three levels. The estimate is not above the largest level
/// whose reconstruction fits `a`, and at most one below it. At the largest level
/// the next reconstruction is the same, so no value rounds up from it.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn magnitudes<S: Simd, V: QuantLanes<S, N>, const N: usize>(
    shared: &Shared<V>,
    steps: &StepLanes<S, V, N>,
    a: V,
) -> V {
    let estimate = V::truncate_from(V::Floats::float_from(a) * steps.reciprocal);
    let product = estimate * steps.q2 + 4;
    let r0 = product >> shared.shift;
    let r1 = ((product + steps.q2) >> shared.shift).min(shared.limit);
    let r2 = ((product + steps.q2 + steps.q2) >> shared.shift).min(shared.limit);
    let stay = r1.simd_gt(a);
    let (r, next) = (stay.select(r0, r1), stay.select(r1, r2));
    let level = stay.select(estimate, estimate + 1).min(steps.max_level);
    let up = ((a - r) << 8).simd_gt((next - r) * shared.threshold);
    up.select(level + 1, level)
}

/// Signed § 7.14.4 reconstruction of nonnegative `level` magnitudes with `negative` sign mask.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(super) fn dequant_lanes<S: Simd, V: QuantLanes<S, N>, const N: usize>(
    simd: S,
    shared: &Shared<V>,
    steps: &StepLanes<S, V, N>,
    level: V,
    negative: V::Mask,
) -> V {
    let dq = ((level * steps.q2 + 4) >> shared.shift).min(shared.limit - negative.to_vector());
    negative.select(V::splat(simd, 0) - dq, dq)
}

#[cfg(test)]
#[path = "quantize_tests.rs"]
mod tests;
