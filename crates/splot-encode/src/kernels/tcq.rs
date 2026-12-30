// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Trellis-coded quantization of one block whose levels are TCQ levels
//! (§ 5.20.7.27, § 7.14.4): a luma block of class 2D.
//!
//! A Viterbi search runs over the reverse scan, the order the writer codes the
//! levels in, and keeps the cheapest path into each of the eight TCQ states by
//! `J = D * 2^16 + lambda_q8 * R`. In each state a coefficient offers zero and
//! the two levels of the state's quantizer whose reconstructions bracket it;
//! the even and the odd one lead to different next states. `D` is the squared
//! error of the exact § 7.14.4 reconstruction, and `R` comes from the CDF
//! rows of the state's own path. A path may also start at a coefficient whose
//! nonzero level beats zero, as the last one, with the zeroed later
//! coefficients and the `eob` syntax in its cost.
//!
//! The scan of class 2D visits one anti-diagonal after the other, and the
//! contexts of a coefficient read levels of the two diagonals after its own
//! only (§ 8.3.2). So the levels of a position are one vector with a lane for
//! each path that reaches the diagonal, one lookup turns the lanes into the
//! paths that survive, and the levels of a diagonal follow the survivors once,
//! at its end.

use fearless_simd::{
    Bytes as _, Select, Simd, SimdBase as _, SimdCombine as _, SimdInt, SimdIntWiden,
    SimdMask as _, SimdNarrow as _, SimdSplit as _, i16x16, i32x4, i32x16, i64x2, i64x4, i64x8,
    mask8x16, mask64x8, u8x16, u8x32, u16x8, u16x16, u32x4, u32x8, u32x16, u64x2, u64x4,
};

use crate::encoder_syntax::{
    MAX_QUANT_MAGNITUDE, TCQ_STATES, split_tcq_level, tcq_next_state, tcq_quantizer, type_scan,
    visible_max_level,
};
use crate::rd::{
    Bits,
    coeff_rate::{BandCosts, CdfCoeffRates, UNPRICED},
};
use splot_core::simd::{SimdBackend, lanes_from_fn};
use splot_recon::{TransformClass, dequant_coefficient, tx_class};

use super::rdoq::{BIT, BR_SYMBOLS, Coded, CoeffRates as _, RdoqBlock, base_levels, golomb_bits};
use super::{KernelBuffer, KernelError};

/// The candidate slots of a coefficient in one state: zero, the even nonzero
/// level, and the odd level.
pub(crate) const ZERO: usize = 0;
/// See [`ZERO`].
pub(crate) const EVEN: usize = 1;
/// See [`ZERO`].
pub(crate) const ODD: usize = 2;
const SLOTS: usize = 3;
/// The predecessor of a path that starts at the coefficient, in a pick.
const START: u8 = TCQ_STATES as u8;

/// The two branches into each next state `t`, as lanes `parity * 8 + state`
/// of the predecessor: `Tcq_Next_State[state][parity] == t`. The SIMD
/// survivor selection needs them as constants; a test checks them against
/// [`tcq_next_state`].
pub(crate) const FIRST: [usize; TCQ_STATES] = [0, 2, 12, 14, 8, 10, 4, 6];
/// See [`FIRST`].
pub(crate) const SECOND: [usize; TCQ_STATES] = [9, 11, 5, 7, 1, 3, 13, 15];

/// The nonzero candidates of a coefficient, by `quantizer << 1 | parity`.
const LEVELS: usize = 4;

/// Squared errors are below it: it is twice the square of the largest
/// coefficient of 10-bit samples.
const MAX_DIST: u64 = 1 << 35;
const MAX_COEFF: u32 = MAX_DIST.isqrt() as u32;
const MAX_LAMBDA: u64 = 1 << 30;
/// Path costs are relative to a block of zeros, and stay below this magnitude:
/// each of `32 * 32` coefficients changes the distortion by less than
/// [`MAX_DIST`] and has a rate below `2^16`.
pub(crate) const COST_LIMIT: i64 = (32 * 32 * (MAX_DIST + MAX_LAMBDA) as i64) << 16;
/// The cost of a state no path reaches. Plain adds keep it above all path costs.
pub(crate) const UNREACHED: i64 = 5 << 60;
const _: () = assert!(UNREACHED - COST_LIMIT > COST_LIMIT && UNREACHED < i64::MAX - COST_LIMIT);

/// What each slot adds to the path cost at one coefficient.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Branches {
    /// The cost of each level over zero without the rates of `rate`.
    pub(crate) levels: [i64; LEVELS],
    /// By slot and state, the rate that depends on the path.
    pub(crate) rate: [[u32; TCQ_STATES]; SLOTS],
}

/// The path cost into each next state, and its pick: `slot | predecessor << 2`.
#[cfg(test)]
pub(crate) type Survivors = ([i64; TCQ_STATES], [u8; TCQ_STATES]);

/// The scalar twin of [`step_simd`].
#[cfg(test)]
pub(crate) fn step_scalar(prev: &[i64; TCQ_STATES], b: &Branches, lambda: u32) -> Survivors {
    let mut lanes = [(0i64, 0u8); 2 * TCQ_STATES];
    for s in 0..TCQ_STATES {
        let [even, odd] = [0, 1].map(|parity| b.levels[tcq_quantizer(s) << 1 | parity]);
        let j = |k: usize, level: i64| {
            let cost = prev[s] + level + i64::from(lambda) * i64::from(b.rate[k][s]);
            (cost, k as u8 | (s as u8) << 2)
        };
        let (zero, even) = (j(ZERO, 0), j(EVEN, even));
        lanes[s] = if even.0 < zero.0 { even } else { zero };
        lanes[TCQ_STATES + s] = j(ODD, odd);
    }
    let mut out = ([0; TCQ_STATES], [0; TCQ_STATES]);
    for t in 0..TCQ_STATES {
        let (a, b) = (lanes[FIRST[t]], lanes[SECOND[t]]);
        (out.0[t], out.1[t]) = if b.0 < a.0 { b } else { a };
    }
    out
}

/// [`step`] between arrays.
#[cfg(test)]
pub(crate) fn step_simd(
    backend: Option<SimdBackend>,
    prev: &[i64; TCQ_STATES],
    b: &Branches,
    lambda: u32,
) -> Survivors {
    super::encode_simd!(backend, simd => {
        let rate = b.rate.map(|rate| by_quantizer(simd, rate));
        let (cost, picks) = step(simd, i64x8::load_array_ref(simd, prev), &b.levels, rate, lambda);
        (*cost, core::array::from_fn(|t| picks[t]))
    })
}

/// Reorders the eight even-parity and eight odd-parity branch lanes into the
/// [`FIRST`] and [`SECOND`] predecessor lanes of each next TCQ state.
#[inline]
fn permute_branches<S: Simd>(even: i64x8<S>, odd: i64x8<S>) -> (i64x8<S>, i64x8<S>) {
    let (e_lo, e_hi) = even.split();
    let (o_lo, o_hi) = odd.split();
    let (first_lo, second_hi) = e_lo.deinterleave(o_hi);
    let (first_hi, second_lo) = o_lo.deinterleave(e_hi);
    (first_lo.combine(first_hi), second_lo.combine(second_hi))
}

/// The branch lanes `order` as byte indices.
const fn byte_lanes(order: [usize; TCQ_STATES]) -> [u8; LANES] {
    let mut lanes = [0; LANES];
    let mut t = 0;
    while t < TCQ_STATES {
        lanes[t] = order[t] as u8;
        t += 1;
    }
    lanes
}

/// The pick of each branch lane: zero for even parity, [`ODD`] for odd parity.
const LANE_PICKS: [u8; LANES] = {
    let mut picks = [0; LANES];
    let mut s = 0;
    while s < TCQ_STATES {
        picks[s] = (ZERO | s << 2) as u8;
        picks[TCQ_STATES + s] = (ODD | s << 2) as u8;
        s += 1;
    }
    picks
};
/// What an [`EVEN`] level adds to the pick of its lane.
const EVEN_PICKS: [u8; LANES] = [1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0];

/// The state in each lane of a vector of rates. Each 128-bit block has the states of one
/// quantizer, so one lookup in the costs of both reads all.
const RATE_STATES: [usize; TCQ_STATES] = [0, 4, 1, 5, 2, 6, 3, 7];

/// The `rate` of each state in the order of [`RATE_STATES`].
#[inline]
fn by_quantizer<S: Simd>(simd: S, rate: [u32; TCQ_STATES]) -> u32x8<S> {
    let (low, high) = u32x8::load_array(simd, rate).split();
    let (q0, q1) = low.interleave(high);
    q0.combine(q1)
}

/// `lambda * rate` of each state, from the order of [`RATE_STATES`].
#[inline]
fn weigh<S: Simd>(simd: S, rate: u32x8<S>, lambda: u32) -> i64x8<S> {
    if S::i32s::LEN > 4 {
        let (pairs, mask) = (rate.bitcast::<u64x4<S>>(), u64::from(u32::MAX));
        let lambda = u64x4::splat(simd, u64::from(lambda));
        let low = (pairs & u64x4::splat(simd, mask)) * lambda;
        return low.combine((pairs >> 32) * lambda).bitcast();
    }
    let (q0, q1) = rate.split();
    let (low, high) = q0.deinterleave(q1);
    let lambda = u32x4::splat(simd, lambda);
    let ((s01, s23), (s45, s67)) = (low.widening_mul(lambda), high.widening_mul(lambda));
    s01.combine(s23).combine(s45.combine(s67)).bitcast()
}

/// Adds the costs of the slots, from `levels` and the `rate` of each slot in the order of
/// [`RATE_STATES`], to the path costs `prev` of every state and keeps the cheaper branch into
/// each next state (the first on a tie). The upper eight picks are [`START`].
#[inline]
fn step<S: Simd>(
    simd: S,
    prev: i64x8<S>,
    levels: &[i64; LEVELS],
    rate: [u32x8<S>; SLOTS],
    lambda: u32,
) -> (i64x8<S>, u8x16<S>) {
    let rate = |k: usize| weigh(simd, rate[k], lambda);
    let level = |parity: usize| {
        let q0 = i64x2::splat(simd, levels[parity]);
        let half = q0.combine(i64x2::splat(simd, levels[2 + parity]));
        half.combine(half)
    };
    let (zero, even, odd) = (rate(ZERO), rate(EVEN) + level(0), rate(ODD) + level(1));
    let take_even = even.simd_lt(zero);
    let (first, second) = permute_branches(prev + take_even.select(even, zero), prev + odd);
    let take_second = second.simd_lt(first);

    let narrow = |mask: mask64x8<S>| {
        let (lo, hi) = mask.to_vector().split();
        simd.unzip_low_i32x8(lo.bitcast(), hi.bitcast())
    };
    let (lo, hi) = narrow(take_even)
        .saturating_narrow(narrow(take_second))
        .split();
    let masks: u8x16<S> = lo.saturating_narrow(hi).bitcast();
    let picks = u8x16::load_array(simd, LANE_PICKS) + (masks & u8x16::load_array(simd, EVEN_PICKS));
    let lanes = mask8x16::from_vector(simd.slide_u8x16::<TCQ_STATES>(masks, masks).bitcast())
        .select(
            u8x16::load_array(simd, byte_lanes(SECOND)),
            u8x16::load_array(simd, byte_lanes(FIRST)),
        );
    let picked = simd.swizzle_dyn_u8x16(picks, lanes);
    let starts = u8x16::splat(simd, START << 2);
    let picked = simd.zip_low_u64x2(picked.bitcast(), starts.bitcast::<u64x2<S>>());
    (take_second.select(second, first), picked.bitcast())
}

/// The level magnitude of each nonzero candidate of a coefficient, and its
/// squared error over that of zero. An even level can be zero: the cost of its
/// sign lets [`ZERO`] win.
pub(crate) type Candidates = ([u32; LEVELS], [i64; LEVELS]);

/// Whether `coeff` at `pos` reaches the first nonzero reconstruction, half a step.
fn reaches_half_step(block: &RdoqBlock<'_>, pos: usize, coeff: i32) -> bool {
    let q2 = block.q2(pos);
    u64::from(coeff.unsigned_abs()) * 8 * u64::from(block.dq_denom) >= u64::from(q2)
}

/// Two-dimensional ranks start at zero for DC. Every valid shape contains
/// whole groups of sixteen coefficients. Rejected lanes become -1 so that
/// the signed maximum starts at DC and rank loads can be unconditional.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn last_ac<S: Simd>(
    simd: S,
    coeffs: &[i32],
    ranks: &[u16],
    threshold: impl Fn(usize) -> u32x16<S>,
) -> usize {
    let mut high = i16x16::splat(simd, 0);
    let groups = coeffs.as_chunks::<16>().0;
    for (i, (c, r)) in groups.iter().zip(ranks.as_chunks::<16>().0).enumerate() {
        let abs = i32x16::load_array_ref(simd, c).unsigned_abs();
        let rank = u16x16::load_array_ref(simd, r).cast_signed();
        let (lo, hi) = abs.simd_lt(threshold(i)).to_vector().split();
        high = high.max(lo.saturating_narrow(hi) | rank);
    }
    if S::i32s::LEN == 16 && high.simd_eq(0).all_true() {
        return 0;
    }
    high.reduce_max() as usize
}

/// The last reachable scan position plus one and its prefix distortion at zero.
/// With a matrix, ceil(floor((w*q+16)/32)/(8*d)) folds to (w*q+256*d-16)/(256*d).
/// For the fast path, 255 * 2^24 + 256 * 8 fits in u32.
fn trellis_prefix(
    backend: SimdBackend,
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    scan: &[u16],
) -> (usize, u64) {
    #[cfg(target_arch = "x86_64")]
    if coeffs.len() > 32
        && let Some(v) = backend.avx512_token()
    {
        return v.vectorize(
            #[inline(always)]
            || prefix(v, block, coeffs, scan),
        );
    }
    super::encode_simd!(Some(backend), simd => prefix(simd, block, coeffs, scan))
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn prefix<S: Simd>(simd: S, block: &RdoqBlock<'_>, coeffs: &[i32], scan: &[u16]) -> (usize, u64) {
    let ranks = super::rdoq::ranks_2d(1 << block.log2_width, 1 << block.log2_height);
    let n = coeffs.len();
    let reached = |i: usize| reaches_half_step(block, i, coeffs[i]);
    let end = if reached(n - 1) {
        n
    } else if block.qm.is_some() && reached(usize::from(scan[n - 2])) {
        n - 1
    } else {
        let denom = block.dq_denom;
        let threshold = |pos| {
            let step = block.q2(pos);
            if denom == 0 {
                u32::from(step != 0).wrapping_neg()
            } else {
                step.div_ceil(denom.saturating_mul(8))
            }
        };
        let last = if let Some(matrix) = block.qm {
            if matrix.len() >= n && block.ac_q2 <= 1 << 24 && denom.is_power_of_two() && denom <= 8
            {
                let weights = matrix.as_chunks::<16>().0;
                let shift = 8 + denom.trailing_zeros();
                last_ac(simd, coeffs, ranks, |k| {
                    let w = u32x16::load_array(simd, weights[k].map(u32::from));
                    (w * block.ac_q2 + (256 * denom - 16)) >> shift
                })
            } else {
                last_ac(simd, coeffs, ranks, |k| {
                    u32x16::load_array(simd, lanes_from_fn(|j| threshold(k * 16 + j)))
                })
            }
        } else {
            let ac = u32x16::splat(simd, threshold(1));
            last_ac(simd, coeffs, ranks, |_| ac)
        };
        if last == 0 {
            usize::from(reached(0))
        } else {
            last + 1
        }
    };
    if end == 0 {
        return (0, 0);
    }
    if end == 1 {
        return (1, u64::from(coeffs[0].unsigned_abs().min(MAX_COEFF)).pow(2));
    }
    if end <= 4 {
        let c = i32x4::load_array(simd, lanes_from_fn(|i| coeffs[usize::from(scan[i])]));
        let active = u32x4::load_array(simd, [0, 1, 2, 3]).simd_lt(end as u32);
        let v = active.select(c.unsigned_abs().min(MAX_COEFF), u32x4::splat(simd, 0));
        let (lo, hi) = v.widening_mul(v);
        return (end, (lo + hi).reduce_sum());
    }
    let dist = if S::i32s::LEN == 16 {
        prefix_dist::<_, u32x16<S>, 16>(simd, coeffs, ranks, end)
    } else {
        prefix_dist::<_, u32x8<S>, 8>(simd, coeffs, ranks, end)
    };
    (end, dist)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn prefix_dist<S: Simd, V, const N: usize>(
    simd: S,
    coeffs: &[i32],
    ranks: &[u16],
    end: usize,
) -> u64
where
    V: SimdIntWiden<
            S,
            Element = u32,
            Array = [u32; N],
            Mask: Select<V>,
            Signed: SimdInt<S, Element = i32, Array = [i32; N], Unsigned = V>,
            Widened: SimdInt<S, Element = u64>,
        >,
{
    let mut sums = [V::Widened::splat(simd, 0); 2];
    let groups = coeffs.as_chunks::<N>().0;
    for (c, r) in groups.iter().zip(ranks.as_chunks::<N>().0) {
        let abs = V::Signed::load_array_ref(simd, c).unsigned_abs();
        let rank = V::load_array(simd, r.map(u32::from));
        let v = rank
            .simd_lt(end as u32)
            .select(abs, V::splat(simd, 0))
            .min(MAX_COEFF);
        let (lo, hi) = v.widening_mul(v);
        sums[0] += lo;
        sums[1] += hi;
    }
    (sums[0] + sums[1]).reduce_sum()
}

/// The two levels around `coeff` at `pos` of each quantizer. A level `q` of
/// quantizer `z` reconstructs reconstruction index `2q - z` (§ 5.20.7.27).
pub(crate) fn candidates(block: &RdoqBlock<'_>, pos: usize, coeff: i32) -> Candidates {
    let q2 = block.q2(pos);
    let abs = coeff.unsigned_abs().min(MAX_COEFF);
    let below = u64::from(abs) * 8 * u64::from(block.dq_denom) / u64::from(q2.max(1));
    let quants = core::array::from_fn(|level| {
        let low = ((below + (level >> 1) as u64) / 2).min(u64::from(MAX_QUANT_MAGNITUDE)) as u32;
        if level & 1 == 0 {
            low.next_multiple_of(2)
        } else {
            low | 1
        }
    });
    let deltas = core::array::from_fn(|level| {
        let index = (2 * quants[level]).saturating_sub(level as u32 >> 1) as i32;
        let index = if coeff < 0 { -index } else { index };
        let dq = dequant_coefficient(index, q2, block.dq_denom, block.bit_depth);
        let dq = i64::from(dq.unsigned_abs());
        dq * (dq - 2 * i64::from(abs))
    });
    (quants, deltas)
}

/// [`candidates`] of the coefficients with one quantizer step.
struct AcStep {
    q2: u32,
    shift: u32,
    bound: i32,
    recip: u128,
}

impl AcStep {
    fn for_block(block: &RdoqBlock<'_>) -> Option<Self> {
        let (q2, denom) = (block.ac_q2, block.dq_denom);
        if block.qm.is_some()
            || !denom.is_power_of_two()
            || denom > 8
            || !(2..=(1 << 24)).contains(&q2)
        {
            return None;
        }
        Some(Self {
            q2,
            shift: 3 + denom.trailing_zeros(),
            bound: 1i32 << (7 + u32::from(block.bit_depth.bits())),
            recip: ((1u128 << 64) + u128::from(q2) - 1) / u128::from(q2),
        })
    }

    #[inline]
    fn candidates<S: Simd>(&self, simd: S, coeff: i32) -> Candidates {
        let splat = |x: u32| u32x4::splat(simd, x);
        let abs = coeff.unsigned_abs().min(MAX_COEFF);
        let below = ((u128::from(u64::from(abs) << self.shift) * self.recip) >> 64) as u32;
        let quantizer = u32x4::load_array(simd, [0, 0, 1, 1]);
        let odd = u32x4::load_array(simd, [0, 1, 0, 1]);
        let low = ((splat(below) + quantizer) >> 1).min(splat(MAX_QUANT_MAGNITUDE));
        let quants = ((low + (odd ^ splat(1))) & splat(!1)) | odd;
        let index = (quants + quants).max(quantizer) - quantizer;
        let dq = (((index * splat(self.q2)) & splat(0xFF_FFFF)) + splat(4)) >> self.shift;
        let dq = dq.min(splat((self.bound - i32::from(coeff >= 0)) as u32));
        let (lo, hi) = simd.widening_mul_i32x4(dq.bitcast(), (dq - splat(2 * abs)).bitcast());
        (*quants, *lo.combine(hi))
    }
}

/// The picks of a coefficient, and the [`Candidates`] they choose from.
type StepRow = ([u8; LANES], [u32; LEVELS], [i64; LEVELS]);

/// The buffers of [`tcq`], kept across blocks.
#[derive(Debug, Default)]
pub(crate) struct TcqScratch {
    steps: Vec<StepRow>,
}

/// TCQ-quantizes `coeffs` (adjusted, row-major) into the coded `levels` of a
/// luma block of class 2D, whose `dq_denom` is the TCQ `dqDenom`; returns `eob` and
/// [`Coded`], `None` when `lambda_q8` is 0 or no coefficient can have a level.
///
/// # Errors
/// Returns [`KernelError::InvalidTransformShape`] for an adjusted side outside
/// `4..=32` or a block of another class or plane, and
/// [`KernelError::BufferLength`] for a buffer that does not hold the block.
pub(crate) fn tcq(
    backend: SimdBackend,
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    (rates, scratch): (&mut CdfCoeffRates<'_>, &mut TcqScratch),
    lambda_q8: u64,
    levels: &mut [i32],
) -> Result<(usize, Option<Coded>), KernelError> {
    let shape = || KernelError::InvalidTransformShape {
        log2_width: block.log2_width,
        log2_height: block.log2_height,
    };
    if !(2..=5).contains(&block.log2_width)
        || !(2..=5).contains(&block.log2_height)
        || block.plane != 0
        || tx_class(block.tx_type as usize) != TransformClass::TwoD
    {
        return Err(shape());
    }
    let scan = type_scan(1 << block.log2_width, 1 << block.log2_height, block.tx_type)
        .map_err(|_| shape())?;
    for (buffer, len) in [
        (KernelBuffer::Coeffs, coeffs.len()),
        (KernelBuffer::Levels, levels.len()),
    ] {
        if len != scan.len() {
            return Err(KernelError::buffer_length(buffer, scan.len(), len));
        }
    }
    levels.fill(0);
    let (end, zero_dist) = trellis_prefix(backend, block, coeffs, scan);
    if end == 0 {
        return Ok((0, None));
    }
    let lambda = lambda_q8.min(MAX_LAMBDA) as u32;
    let scan = &scan[..end];
    let weigh = |rate: u32| i64::from(lambda) * i64::from(rate);
    let zero_rate = rates.eob(block, 0);
    let zero = (0, Some((Bits(u64::from(zero_rate)), 0)));
    let zero_cost = weigh(zero_rate);
    let mut min_eob = rates.eob(block, 1);
    if end >= 2 {
        min_eob = min_eob.min(rates.eob(block, 2));
        let (mut lo, mut step_hi) = (3usize, 1usize);
        while lo <= end {
            min_eob = min_eob.min(rates.eob(block, lo));
            if lo + step_hi <= end {
                min_eob = min_eob.min(rates.eob(block, lo + step_hi));
            }
            lo = (lo - 1) * 2 + 1;
            step_hi <<= 1;
        }
    }
    let dc_sign = rates.dc_sign();
    let min_sign = if end == 1 { dc_sign } else { BIT.min(dc_sign) };
    if ((zero_dist as i64) << 16) + zero_cost <= weigh(min_eob) + weigh(min_sign) {
        return Ok(zero);
    }
    let TcqScratch { steps } = scratch;
    if steps.len() < end {
        steps.resize(end, StepRow::default());
    }
    let ac = AcStep::for_block(block);
    let final_cost = super::encode_simd!(Some(backend), simd => {
        trellis(simd, block, ac.as_ref(), (coeffs, scan), (rates, steps), (lambda, dc_sign))
    });
    let (mut state, best) = (0..TCQ_STATES)
        .map(|t| (t, final_cost[t]))
        .min_by_key(|&(_, j)| j)
        .unwrap_or((0, UNREACHED));
    if zero_cost <= best {
        return Ok(zero);
    }
    let (mut eob, mut distortion) = (end, 0);
    for (c, ((picks, magnitudes, deltas), &pos)) in steps.iter().zip(scan).enumerate() {
        let (from, k) = (
            usize::from(picks[state] >> 2),
            usize::from(picks[state] & 3),
        );
        let pos = usize::from(pos);
        if k != ZERO {
            let slot = usize::from(QUANTIZERS[from]) << 1 | (k - EVEN);
            let level = magnitudes[slot] as i32;
            levels[pos] = if coeffs[pos] < 0 { -level } else { level };
            distortion += deltas[slot];
        }
        if from >= TCQ_STATES {
            eob = c + 1;
            break;
        }
        state = from;
    }
    let rate = (best - (distortion << 16)).checked_div(i64::from(lambda));
    Ok((eob, rate.map(|rate| (Bits(rate as u64), distortion))))
}

/// The lanes of a vector over the paths: the eight states, then paths without levels.
const LANES: usize = 16;
/// Each lane's own number.
const IDENTITY: [u8; LANES] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
/// [`tcq_quantizer`] of each state.
const QUANTIZERS: [u8; LANES] = [0, 0, 1, 1, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0];
/// The largest adjusted side.
const MAX_SIDE: usize = 32;
/// The rows of a diagonal, with the two after the largest block that a context
/// can read.
const DIAGONAL_ROWS: usize = MAX_SIDE + 2;

/// The levels that the contexts of the current diagonal read, for each path.
struct Paths<S: Simd> {
    simd: S,
    /// The levels of the next and of the second next diagonal by row, in the
    /// lanes of the paths into the current diagonal.
    near: [u8x16<S>; DIAGONAL_ROWS],
    far: [u8x16<S>; DIAGONAL_ROWS],
    near_end: usize,
    far_end: usize,
    /// The lane of each state's path in `near` and `far`.
    lanes: u8x16<S>,
    /// The coded coefficients of the current diagonal: the row, the level of
    /// each state's path, and the state the path came from.
    own: [(usize, u8x16<S>, u8x16<S>); MAX_SIDE],
    own_len: usize,
}

impl<S: Simd> Paths<S> {
    #[inline]
    fn new(simd: S) -> Self {
        let zero = u8x16::splat(simd, 0);
        Self {
            simd,
            near: [zero; DIAGONAL_ROWS],
            far: [zero; DIAGONAL_ROWS],
            near_end: 0,
            far_end: 0,
            lanes: u8x16::load_array(simd, IDENTITY),
            own: [(0, zero, zero); MAX_SIDE],
            own_len: 0,
        }
    }

    /// Goes on to the next diagonal of a block.
    #[inline]
    fn end_diagonal(&mut self) {
        let simd = self.simd;
        let zero = u8x16::splat(simd, 0);
        for (far, near) in self.far.iter_mut().zip(&mut self.near).take(self.near_end) {
            *far = simd.swizzle_dyn_u8x16(*near, self.lanes);
            *near = zero;
        }
        if self.far_end > self.near_end {
            self.far[self.near_end..self.far_end].fill(zero);
        }
        self.far_end = self.near_end;
        self.near_end = 0;
        self.lanes = u8x16::load_array(simd, IDENTITY);
        let mut after = self.lanes;
        for &(row, level, from) in self.own[..self.own_len].iter().rev() {
            self.near[row] = simd.swizzle_dyn_u8x16(level, after);
            self.near_end = self.near_end.max(row + 1);
            after = simd.swizzle_dyn_u8x16(from, after);
        }
        self.own_len = 0;
    }

    /// Adds the coefficient in `row` with the nonzero `levels`.
    #[inline]
    fn push(&mut self, row: usize, pick: u8x16<S>, levels: u32x4<S>) {
        /// The bytes of `levels` by `quantizer << 2 | slot`; byte 1 is zero.
        const SLOT_BYTES: [u8; LANES] = [1, 0, 4, 1, 1, 8, 12, 1, 1, 1, 1, 1, 1, 1, 1, 1];
        let simd = self.simd;
        let from = pick >> 2;
        let quantizer = u8x16::load_array(simd, QUANTIZERS) << 2;
        let slot = (pick & u8x16::splat(simd, 3)) + simd.swizzle_dyn_u8x16(quantizer, from);
        let slots = simd.swizzle_dyn_u8x16(levels.bitcast(), u8x16::load_array(simd, SLOT_BYTES));
        let level = simd.swizzle_dyn_u8x16(slots, slot);
        self.own[self.own_len] = (row, level, from);
        self.own_len += 1;
        self.lanes = simd.swizzle_dyn_u8x16(self.lanes, from);
    }

    /// `(sum + 1) >> 1`, at most `cap`, over the levels at the given places of
    /// `near` and `far` from `row` on, each at most `limit`, in each state.
    #[inline]
    fn contexts<const N: usize, const F: usize>(
        &self,
        row: usize,
        (near, far): ([usize; N], [usize; F]),
        [limit, cap]: [u8x16<S>; 2],
    ) -> u8x16<S> {
        let row = row % MAX_SIDE;
        let mut sum = u8x16::splat(self.simd, 1);
        for i in near {
            sum += self.near[row..row + 3][i].min(limit);
        }
        for i in far {
            sum += self.far[row..row + 3][i].min(limit);
        }
        self.simd.swizzle_dyn_u8x16((sum >> 1).min(cap), self.lanes)
    }
}

/// The places of the costs for the context of each state in the vectors of a [`BandCosts`].
#[derive(Clone, Copy)]
struct Places<S: Simd> {
    contexts: u8x16<S>,
    /// The places as bytes, in the order of [`RATE_STATES`].
    bytes: u8x32<S>,
}

impl<S: Simd> Places<S> {
    #[inline]
    fn new(simd: S, contexts: u8x16<S>) -> Self {
        /// The state of each byte.
        const STATES: [u8; 32] = {
            let mut states = [0; 32];
            let mut i = 0;
            while i < 32 {
                states[i] = RATE_STATES[i / 4] as u8;
                i += 1;
            }
            states
        };
        /// The two bytes of a cost and, twice, the last byte of the vector, which is zero.
        const BYTES: [u8; 32] = {
            let mut bytes = [15; 32];
            let mut i = 0;
            while i < 32 {
                (bytes[i], bytes[i + 1]) = (0, 1);
                i += 4;
            }
            bytes
        };
        let states = u8x32::load_array(simd, STATES);
        let places = contexts + contexts;
        let places = simd.swizzle_dyn_within_blocks_u8x32(places.combine(places), states);
        Self {
            contexts,
            bytes: places | u8x32::load_array(simd, BYTES),
        }
    }

    /// The costs in the vector `q0` of `band` for the states of quantizer 0, and in `q1` for
    /// the others. SSE2 has no shuffle by a vector of places and reads one state at a time.
    #[inline]
    fn costs<const N: usize>(self, simd: S, band: &BandCosts<N>, q0: usize, q1: usize) -> u32x8<S> {
        let (q0, q1) = (&band.0[q0], &band.0[q1]);
        if cfg!(target_arch = "x86_64") && S::i32s::LEN == 4 {
            let state = |lane: usize| {
                let context = usize::from(self.contexts[RATE_STATES[lane]]);
                u32::from(if lane < 4 { q0 } else { q1 }[context % q0.len()])
            };
            return u32x8::load_array(simd, lanes_from_fn(state));
        }
        let costs = u16x8::load_array_ref(simd, q0).combine(u16x8::load_array_ref(simd, q1));
        simd.swizzle_dyn_within_blocks_u8x32(costs.bitcast(), self.bytes)
            .bitcast()
    }
}

/// [`tcq`] of the coefficients at `scan`, which ends with the last one that
/// can have a nonzero level.
#[inline]
fn trellis<S: Simd>(
    simd: S,
    block: &RdoqBlock<'_>,
    ac: Option<&AcStep>,
    (coeffs, scan): (&[i32], &[u16]),
    (rates, steps): (&mut CdfCoeffRates<'_>, &mut [StepRow]),
    (lambda, dc_sign): (u32, u32),
) -> [i64; TCQ_STATES] {
    let end = scan.len();
    let weigh = |rate: u32| i64::from(lambda) * i64::from(rate);

    let mut paths = Paths::new(simd);
    let splat = |limits: [u8; 2]| limits.map(|limit| u8x16::splat(simd, limit));
    let br_limits = splat([5, 6]);
    let (mut diagonal, mut band, mut base_limits) = (usize::MAX, 0, br_limits);
    let mut cost = i64x8::splat(simd, UNREACHED);
    let mut hr = [0u32; TCQ_STATES];
    for c in (0..end).rev() {
        let pos = usize::from(scan[c]);
        let (row, col) = (pos >> block.log2_width, pos & ((1 << block.log2_width) - 1));
        if row + col != diagonal {
            if diagonal != usize::MAX {
                paths.end_diagonal();
            }
            diagonal = row + col;
            let limits;
            (band, limits) = match diagonal {
                0 => (0, [5, 8]),
                1 => (0, [5, 6]),
                2 | 3 => (1, [5, 4]),
                4 | 5 => (2, [3, 4]),
                6 | 7 => (3, [3, 4]),
                _ => (4, [3, 4]),
            };
            base_limits = splat(limits);
        }
        let is_lf = diagonal < 4;
        let br_band = if is_lf { usize::from(c > 0) } else { 2 };
        let (quants, deltas) = match ac {
            Some(ac) if pos != 0 => ac.candidates(simd, coeffs[pos]),
            _ => candidates(block, pos, coeffs[pos]),
        };
        let sign = weigh(if c == 0 { dc_sign } else { BIT });
        let costs = *((i64x4::load_array(simd, deltas) << 16) + sign);
        let max_base = base_levels(is_lf) + 1;
        let base = quants.map(|quant| quant.min(max_base) as usize);
        let max_level = visible_max_level(is_lf, 0);
        let top = quants[2].max(quants[3]);
        let (has_br, has_remainder) = (top >= max_base, top >= max_level - 1);
        let beyond = if has_br {
            quants.map(|quant| Beyond::new(quant, is_lf))
        } else {
            [Beyond::NOTHING; LEVELS]
        };

        let mut next = cost;
        let mut pick = u8x16::splat(simd, START << 2);
        if c + 1 < end {
            let contexts = paths.contexts(row, ([0, 1], [0, 1, 2]), base_limits);
            let rows = contexts + contexts + u8x16::load_array(simd, QUANTIZERS);
            let mut rate = if diagonal == 0 {
                let rows: [u8; TCQ_STATES] = core::array::from_fn(|s| rows[s]);
                let table = rates.luma_base(rows);
                let rate = |[q0, q1]: [usize; 2]| {
                    let state = |s: usize| {
                        let symbol = if tcq_quantizer(s) == 0 { q0 } else { q1 };
                        table[usize::from(rows[s])].costs[symbol]
                    };
                    by_quantizer(simd, lanes_from_fn(state))
                };
                [
                    rate([0, 0]),
                    rate([base[0], base[2]]),
                    rate([base[1], base[3]]),
                ]
            } else {
                let places = Places::new(simd, contexts);
                let mut zero = places.costs(simd, rates.base_band(band), 0, 1);
                if zero.simd_eq(u32::from(UNPRICED)).any_true() {
                    rates.price_base_band(band, core::array::from_fn(|s| rows[s]));
                    zero = places.costs(simd, rates.base_band(band), 0, 1);
                }
                let costs = rates.base_band(band);
                [
                    zero,
                    places.costs(simd, costs, 2 * base[0], 2 * base[2] + 1),
                    places.costs(simd, costs, 2 * base[1], 2 * base[3] + 1),
                ]
            };
            if has_br {
                let contexts = paths.contexts(row, ([0, 1], [1]), br_limits);
                let places = Places::new(simd, contexts);
                let first = places.costs(simd, rates.br_band(br_band), 0, 0);
                if first.simd_eq(u32::from(UNPRICED)).any_true() {
                    rates.price_br_band(br_band, core::array::from_fn(|s| contexts[s]));
                }
                let costs = rates.br_band(br_band);
                rate[EVEN] += places.costs(simd, costs, beyond[0].br, beyond[2].br);
                rate[ODD] += places.costs(simd, costs, beyond[1].br, beyond[3].br);
            }
            if has_remainder {
                let golomb = |parity: usize| {
                    let state = |s| beyond[tcq_quantizer(s) << 1 | parity].golomb(hr[s]);
                    by_quantizer(simd, lanes_from_fn(state))
                };
                rate[EVEN] += golomb(0);
                rate[ODD] += golomb(1);
            }
            (next, pick) = step(simd, cost, &costs, rate, lambda);
            debug_assert!(next.iter().all(|&cost| {
                cost.abs() <= COST_LIMIT || (cost - UNREACHED).abs() <= COST_LIMIT
            }));
        }

        let starts = [(0, tcq_next_state(0, 0)), (1, tcq_next_state(0, 1))];
        let mut reached = *next;
        if starts
            .iter()
            .any(|&(level, t)| deltas[level] < 0 && costs[level] < reached[t])
        {
            let start = weigh(rates.eob(block, c + 1));
            let base_rates = *rates.base_eob(c, is_lf);
            let br = if has_br {
                *rates.br_in(is_lf, if br_band == 1 { 7 } else { 0 })
            } else {
                [0; BR_SYMBOLS]
            };
            let mut picks = *pick;
            for (level, t) in starts {
                let rate = base_rates[base[level]] + beyond[level].rate(&br, 0);
                let j = start + costs[level] + weigh(rate);
                if deltas[level] < 0 && j < reached[t] {
                    (reached[t], picks[t]) = (j, (EVEN + level) as u8 | START << 2);
                }
            }
            next = i64x8::load_array(simd, reached);
            pick = u8x16::load_array(simd, picks);
        }

        let picks = *pick;
        if has_remainder || hr != [0; TCQ_STATES] {
            hr = core::array::from_fn(|t| {
                let (from, k) = (usize::from(picks[t] >> 2), usize::from(picks[t] & 3));
                let before = hr.get(from).copied().unwrap_or(0);
                if k == ZERO {
                    before
                } else {
                    beyond[usize::from(QUANTIZERS[from]) << 1 | (k - EVEN)].next_average(before)
                }
            });
        }
        let max_levels =
            u32x4::load_array(simd, [max_level, max_level - 1, max_level, max_level - 1]);
        paths.push(row, pick, u32x4::load_array(simd, quants).min(max_levels));
        steps[c] = (picks, quants, deltas);
        cost = next;
    }

    *cost
}

/// How one level magnitude codes beyond its base symbol.
#[derive(Clone, Copy)]
struct Beyond {
    /// The `coeff_br` symbol; [`BR_SYMBOLS`] without one.
    br: usize,
    /// The § 5.20.7.28 remainder.
    remainder: Option<u32>,
}

impl Beyond {
    const NOTHING: Self = Self {
        br: BR_SYMBOLS,
        remainder: None,
    };

    #[inline]
    fn new(quant: u32, is_lf: bool) -> Self {
        let (level, remainder) = split_tcq_level(quant, visible_max_level(is_lf, 0));
        let br = level.checked_sub(base_levels(is_lf) + 1);
        Self {
            br: br.map_or(BR_SYMBOLS, |br| br as usize),
            remainder,
        }
    }

    /// The rate under the `coeff_br` costs `br` and the `hrLevelAvg` `average`.
    #[inline]
    fn rate(&self, br: &[u32; BR_SYMBOLS], average: u32) -> u32 {
        br.get(self.br).copied().unwrap_or(0) + self.golomb(average)
    }

    /// The rate of the remainder under the `hrLevelAvg` `average`.
    #[inline]
    fn golomb(&self, average: u32) -> u32 {
        self.remainder.map_or(0, |x| golomb_bits(x, average))
    }

    /// The `hrLevelAvg` after this level.
    #[inline]
    fn next_average(&self, average: u32) -> u32 {
        self.remainder.map_or(average, |x| (x + average) >> 1)
    }
}

#[cfg(test)]
#[path = "tcq_tests.rs"]
mod tests;
#[cfg(test)]
pub(super) use tests::register_trellis;
