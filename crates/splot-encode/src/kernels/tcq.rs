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
    Bytes as _, MaskNarrow as _, Select as _, Simd, SimdBase as _, SimdCombine as _, SimdInt as _,
    SimdMask as _, SimdSplit as _, mask8x16, mask16x8, u8x16, u32x8, u64x2, u64x8,
};

use crate::encoder_syntax::{
    MAX_QUANT_MAGNITUDE, TCQ_STATES, split_tcq_level, tcq_next_state, tcq_quantizer, type_scan,
    visible_max_level,
};
use crate::rd::coeff_rate::{CdfCoeffRates, LF_CONTEXTS};
use splot_recon::{TransformClass, dequant_coefficient, tx_class};

use super::rdoq::{BIT, BR_SYMBOLS, CoeffRates as _, RdoqBlock, base_levels, golomb_bits};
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

/// A distortion of `MAX_DIST` marks a missing slot; real distortions are below it.
pub(crate) const MAX_DIST: u64 = 1 << 40;
const MAX_LAMBDA: u64 = 1 << 30;
/// The cost of a state no path reaches. A reached path saturates at
/// [`MAX_COST`], so it stays reached.
pub(crate) const UNREACHED: u64 = u64::MAX;
/// The largest cost of a reached path.
pub(crate) const MAX_COST: u64 = u64::MAX - 1;

/// `prev + j` for a reached `prev`, capped at [`MAX_COST`].
#[cfg(test)]
const fn extend(prev: u64, j: u64) -> u64 {
    if prev == UNREACHED {
        UNREACHED
    } else {
        let sum = prev.saturating_add(j);
        if sum > MAX_COST { MAX_COST } else { sum }
    }
}

/// The distortion and rate of each slot at one coefficient.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Branches {
    /// By quantizer, at most [`MAX_DIST`].
    pub(crate) dist: [[u64; SLOTS]; 2],
    /// By quantizer, the part of the rate that all its states share, in 1/256 bit.
    pub(crate) shared: [[u32; SLOTS]; 2],
    /// By state, the rest of the rate.
    pub(crate) rate: [[u32; TCQ_STATES]; SLOTS],
}

/// The path cost into each next state, and its pick: `slot | predecessor << 2`.
#[cfg(test)]
pub(crate) type Survivors = ([u64; TCQ_STATES], [u8; TCQ_STATES]);

/// The scalar twin of [`step_simd`].
#[cfg(test)]
pub(crate) fn step_scalar(prev: &[u64; TCQ_STATES], b: &Branches, lambda: u32) -> Survivors {
    let j = |k: usize, s: usize| {
        let z = tcq_quantizer(s);
        let rate = b.shared[z][k] + b.rate[k][s];
        (b.dist[z][k] << 16).saturating_add(u64::from(lambda) * u64::from(rate))
    };
    let mut lanes = [(0u64, 0u8); 2 * TCQ_STATES];
    for s in 0..TCQ_STATES {
        let (zero, even) = (j(ZERO, s), j(EVEN, s));
        let (even, slot) = if zero <= even {
            (zero, ZERO)
        } else {
            (even, EVEN)
        };
        lanes[s] = (extend(prev[s], even), slot as u8 | (s as u8) << 2);
        lanes[TCQ_STATES + s] = (extend(prev[s], j(ODD, s)), ODD as u8 | (s as u8) << 2);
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
pub(crate) fn step_simd(prev: &[u64; TCQ_STATES], b: &Branches, lambda: u32) -> Survivors {
    super::encode_simd!(simd => {
        let (cost, picks) = step(simd, u64x8::load_array_ref(simd, prev), b, lambda);
        (*cost, core::array::from_fn(|t| picks[t]))
    })
}

/// Reorders the eight even-parity and eight odd-parity branch lanes into the
/// [`FIRST`] and [`SECOND`] predecessor lanes of each next TCQ state.
#[inline]
fn permute_branches<S: Simd>(even: u64x8<S>, odd: u64x8<S>) -> (u64x8<S>, u64x8<S>) {
    let (e_lo, e_hi) = even.split();
    let (o_lo, o_hi) = odd.split();
    let (first_lo, second_hi) = e_lo.deinterleave(o_hi);
    let (first_hi, second_lo) = o_lo.deinterleave(e_hi);
    (first_lo.combine(first_hi), second_lo.combine(second_hi))
}

/// Packed `FIRST` followed by `SECOND` lane indices for 16-byte pick swizzle.
const PICK_SWIZZLE: [u8; 2 * TCQ_STATES] = [
    FIRST[0] as u8,
    FIRST[1] as u8,
    FIRST[2] as u8,
    FIRST[3] as u8,
    FIRST[4] as u8,
    FIRST[5] as u8,
    FIRST[6] as u8,
    FIRST[7] as u8,
    SECOND[0] as u8,
    SECOND[1] as u8,
    SECOND[2] as u8,
    SECOND[3] as u8,
    SECOND[4] as u8,
    SECOND[5] as u8,
    SECOND[6] as u8,
    SECOND[7] as u8,
];

/// Base pick bytes: `EVEN | (s << 2)` for lanes `0..8`, `ODD | (s << 2)` for lanes `8..16`.
const BASE_PICKS: [u8; 2 * TCQ_STATES] = [
    EVEN as u8,
    EVEN as u8 | (1 << 2),
    EVEN as u8 | (2 << 2),
    EVEN as u8 | (3 << 2),
    EVEN as u8 | (4 << 2),
    EVEN as u8 | (5 << 2),
    EVEN as u8 | (6 << 2),
    EVEN as u8 | (7 << 2),
    ODD as u8,
    ODD as u8 | (1 << 2),
    ODD as u8 | (2 << 2),
    ODD as u8 | (3 << 2),
    ODD as u8 | (4 << 2),
    ODD as u8 | (5 << 2),
    ODD as u8 | (6 << 2),
    ODD as u8 | (7 << 2),
];

/// All bits in the lanes of the states with quantizer 1.
const QUANTIZER_1: [u64; TCQ_STATES] = [0, 0, u64::MAX, u64::MAX, 0, 0, u64::MAX, u64::MAX];

/// Adds the branch metrics of `b` to the path costs `prev` of every state and
/// keeps the cheaper branch into each next state (the first on a tie). The
/// upper eight picks are [`START`].
#[inline]
fn step<S: Simd>(simd: S, prev: u64x8<S>, b: &Branches, lambda: u32) -> (u64x8<S>, u8x16<S>) {
    let narrow_mask = u32x8::load_array(simd, QUANTIZER_1.map(|lane| lane as u32));
    let mask = u64x8::load_array(simd, QUANTIZER_1);
    let j = |k: usize| {
        let [q0, q1] = b.shared.map(|slots| slots[k]);
        let shared = u32x8::splat(simd, q0) ^ (u32x8::splat(simd, q0 ^ q1) & narrow_mask);
        let rates = u32x8::load_array_ref(simd, &b.rate[k]) + shared;
        let (lo, hi) = simd.widening_mul_u32x8(rates, u32x8::splat(simd, lambda));
        let [q0, q1] = b.dist.map(|slots| slots[k] << 16);
        let dist = u64x8::splat(simd, q0) ^ (u64x8::splat(simd, q0 ^ q1) & mask);
        dist.saturating_add(lo.combine(hi))
    };
    let (zero, even) = (j(ZERO), j(EVEN));
    let take_zero = zero.simd_le(even);
    let unreached = u64x8::splat(simd, UNREACHED);
    let is_unreached = prev.simd_eq(unreached);
    let extend = |j: u64x8<S>| {
        let sum = prev.saturating_add(j);
        let overflow = sum.simd_eq(unreached) & !is_unreached;
        sum + overflow.to_vector().bitcast::<u64x8<S>>()
    };
    let even_cost = extend(take_zero.select(zero, even));
    let odd_cost = extend(j(ODD));
    let (first, second) = permute_branches(even_cost, odd_cost);
    let take_second = second.simd_lt(first);

    let masks: u8x16<S> = mask16x8::from(take_zero)
        .narrow(mask16x8::from(take_second))
        .to_vector()
        .bitcast();
    let zero_adj =
        masks & u8x16::load_array(simd, [1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    let all_picks = u8x16::load_array(simd, BASE_PICKS) - zero_adj;
    let permuted = simd.swizzle_dyn_u8x16(all_picks, u8x16::load_array(simd, PICK_SWIZZLE));
    let second_picks = simd.slide_u8x16::<TCQ_STATES>(permuted, permuted);
    let take_second_lo =
        mask8x16::from_vector(simd.slide_u8x16::<TCQ_STATES>(masks, masks).bitcast());
    let picked = take_second_lo.select(second_picks, permuted);
    let starts = u8x16::splat(simd, START << 2);
    let picked = simd.zip_low_u64x2(picked.bitcast(), starts.bitcast::<u64x2<S>>());
    (take_second.select(second, first), picked.bitcast())
}

/// One coefficient's candidates per quantizer and slot: the level magnitude
/// and its distortion.
pub(crate) type Candidates = [[(u32, u64); SLOTS]; 2];

/// The sign a level of `coeff` takes: a zero coefficient takes `+`, so every
/// candidate level keeps its parity.
const fn sign(coeff: i32) -> i32 {
    if coeff < 0 { -1 } else { 1 }
}

/// Whether `coeff` at `pos` reaches the first nonzero reconstruction, half a step.
fn reaches_half_step(block: &RdoqBlock<'_>, pos: usize, coeff: i32) -> bool {
    let q2 = block.q2(pos);
    u64::from(coeff.unsigned_abs()) * 8 * u64::from(block.dq_denom) >= u64::from(q2)
}

#[inline]
fn bracket_candidates(below: u64, zero: u64, mut dist: impl FnMut(u32) -> u64) -> Candidates {
    core::array::from_fn(|z| {
        let low = ((below + z as u64) / 2).min(u64::from(MAX_QUANT_MAGNITUDE)) as u32;
        let mut out = [(0, zero), (0, MAX_DIST), (0, MAX_DIST)];
        for quant in [low, low + 1].into_iter().filter(|&q| q > 0) {
            out[if quant & 1 == 0 { EVEN } else { ODD }] = (quant, dist(2 * quant - z as u32));
        }
        out
    })
}

/// Zero and the two levels around `coeff` at `pos` of each quantizer, with
/// their distortions; [`MAX_DIST`] marks a missing even level. A level `q` of
/// quantizer `z` reconstructs reconstruction index `2q - z` (§ 5.20.7.27).
pub(crate) fn candidates(block: &RdoqBlock<'_>, pos: usize, coeff: i32) -> Candidates {
    let q2 = block.q2(pos);
    let below =
        u64::from(coeff.unsigned_abs()) * 8 * u64::from(block.dq_denom) / u64::from(q2.max(1));
    let dist = |index: u32| {
        let dq = dequant_coefficient(
            sign(coeff) * index as i32,
            q2,
            block.dq_denom,
            block.bit_depth,
        );
        (i64::from(coeff) - i64::from(dq))
            .unsigned_abs()
            .pow(2)
            .min(MAX_DIST - 1)
    };
    let zero = dist(0);
    bracket_candidates(below, zero, dist)
}

const SMALL_CODED: [[Coded; SLOTS]; 2] = [[
    Coded {
        level: 0,
        base: 0,
        br: u8::MAX,
        remainder: NO_REMAINDER,
    },
    Coded {
        level: 0,
        base: 0,
        br: u8::MAX,
        remainder: NO_REMAINDER,
    },
    Coded {
        level: 1,
        base: 1,
        br: u8::MAX,
        remainder: NO_REMAINDER,
    },
]; 2];

struct AcStep {
    q2: u32,
    dq_shift: u32,
    bound: i32,
    recip: u128,
    thresh: u32,
    dq1: [u32; 2],
    dq2: [u32; 2],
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
        let dq = |i: i32| dequant_coefficient(i, q2, denom, block.bit_depth).unsigned_abs();
        Some(Self {
            q2,
            dq_shift: denom.trailing_zeros(),
            bound: 1i32 << (7 + u32::from(block.bit_depth.bits())),
            recip: ((1u128 << 64) + u128::from(q2) - 1) / u128::from(q2),
            thresh: q2.div_ceil(8 * denom),
            dq1: [dq(1), dq(-1)],
            dq2: [dq(2), dq(-2)],
        })
    }

    #[inline]
    fn small_candidates(&self, coeff: i32) -> Candidates {
        let abs_c = coeff.unsigned_abs();
        let zero = (u64::from(abs_c) * u64::from(abs_c)).min(MAX_DIST - 1);
        let neg = usize::from(coeff < 0);
        let sq = |dq: u32| u64::from(abs_c.abs_diff(dq)).pow(2).min(MAX_DIST - 1);
        [
            [(0, zero), (0, MAX_DIST), (1, sq(self.dq2[neg]))],
            [(0, zero), (0, MAX_DIST), (1, sq(self.dq1[neg]))],
        ]
    }

    #[inline]
    fn candidates(&self, coeff: i32) -> Candidates {
        let abs_c = coeff.unsigned_abs();
        if abs_c < self.thresh {
            return self.small_candidates(coeff);
        }
        let zero = (u64::from(abs_c) * u64::from(abs_c)).min(MAX_DIST - 1);
        let shift = 3 + self.dq_shift;
        let below = ((u128::from(u64::from(abs_c) << shift) * self.recip) >> 64) as u64;
        let max_mag = (self.bound - i32::from(coeff >= 0)) as u32;
        bracket_candidates(below, zero, |index| {
            let dq = (((index.wrapping_mul(self.q2) & 0xFF_FFFF) + 4) >> shift).min(max_mag);
            u64::from(abs_c.abs_diff(dq)).pow(2).min(MAX_DIST - 1)
        })
    }
}

type StepRow = ([u8; LANES], [[u32; SLOTS]; 2]);

/// The buffers of [`tcq`], kept across blocks.
#[derive(Debug, Default)]
pub(crate) struct TcqScratch {
    zero_suffix: Vec<u64>,
    /// The picks of each coefficient, and the magnitude of each slot by quantizer.
    steps: Vec<StepRow>,
}

/// TCQ-quantizes `coeffs` (adjusted, row-major) into the coded `levels` of a
/// luma block of class 2D, whose `dq_denom` is the TCQ `dqDenom`; returns `eob`.
///
/// # Errors
/// Returns [`KernelError::InvalidTransformShape`] for an adjusted side outside
/// `4..=32` or a block of another class or plane, and
/// [`KernelError::BufferLength`] for a buffer that does not hold the block.
pub(crate) fn tcq(
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    (rates, scratch): (&mut CdfCoeffRates<'_>, &mut TcqScratch),
    lambda_q8: u64,
    levels: &mut [i32],
) -> Result<usize, KernelError> {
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
    let ac = AcStep::for_block(block);
    let end = if let Some(ac) = &ac {
        let dc_thresh = block.dc_q2.div_ceil(8 * block.dq_denom);
        scan.iter()
            .rposition(|&pos| {
                let thresh = if pos == 0 { dc_thresh } else { ac.thresh };
                coeffs[usize::from(pos)].unsigned_abs() >= thresh
            })
            .map_or(0, |last| last + 1)
    } else {
        scan.iter()
            .rposition(|&pos| reaches_half_step(block, usize::from(pos), coeffs[usize::from(pos)]))
            .map_or(0, |last| last + 1)
    };
    if end == 0 {
        return Ok(0);
    }
    let lambda = lambda_q8.min(MAX_LAMBDA) as u32;
    let scan = &scan[..end];
    let weigh = |rate: u32| u64::from(lambda) * u64::from(rate);
    let TcqScratch { zero_suffix, steps } = scratch;
    if zero_suffix.len() <= end {
        zero_suffix.resize(end + 1, 0);
    }
    zero_suffix[end] = 0;
    for c in (0..end).rev() {
        let d = u64::from(coeffs[usize::from(scan[c])].unsigned_abs()).pow(2);
        zero_suffix[c] = zero_suffix[c + 1].saturating_add(d.min(MAX_DIST - 1) << 16);
    }
    let zero_cost = zero_suffix[0].saturating_add(weigh(rates.eob(block, 0)));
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
    if zero_cost <= weigh(min_eob).saturating_add(weigh(min_sign)).min(MAX_COST) {
        return Ok(0);
    }
    if steps.len() < end {
        steps.resize(end, ([0; LANES], [[0; SLOTS]; 2]));
    }
    let final_cost = super::encode_simd!(simd => {
        trellis(simd, block, ac.as_ref(), (coeffs, scan), (rates, zero_suffix, steps), (lambda, dc_sign))
    });
    let (mut state, best) = (0..TCQ_STATES)
        .map(|t| (t, final_cost[t]))
        .min_by_key(|&(_, j)| j)
        .unwrap_or((0, u64::MAX));
    if zero_cost <= best {
        return Ok(0);
    }
    for (c, ((picks, magnitudes), &pos)) in steps.iter().zip(scan).enumerate() {
        let (from, k) = (
            usize::from(picks[state] >> 2),
            usize::from(picks[state] & 3),
        );
        let pos = usize::from(pos);
        levels[pos] = sign(coeffs[pos]) * magnitudes[usize::from(QUANTIZERS[from])][k] as i32;
        if from >= TCQ_STATES {
            return Ok(c + 1);
        }
        state = from;
    }
    Ok(end)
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

    /// Adds the coefficient in `row`: `slots` are the levels by
    /// `quantizer << 2 | slot`.
    #[inline]
    fn push(&mut self, row: usize, pick: u8x16<S>, slots: [u8; LANES]) {
        let simd = self.simd;
        let from = pick >> 2;
        let quantizer = simd.swizzle_dyn_u8x16(u8x16::load_array(simd, QUANTIZERS), from);
        let slot = (pick & u8x16::splat(simd, 3)) + (quantizer << 2);
        let level = simd.swizzle_dyn_u8x16(u8x16::load_array(simd, slots), slot);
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
        [limit, cap]: [u8; 2],
    ) -> u8x16<S> {
        let row = row % MAX_SIDE;
        let limit = u8x16::splat(self.simd, limit);
        let mut sum = u8x16::splat(self.simd, 1);
        for i in near {
            sum += self.near[row..row + 3][i].min(limit);
        }
        for i in far {
            sum += self.far[row..row + 3][i].min(limit);
        }
        let contexts = (sum >> 1).min(u8x16::splat(self.simd, cap));
        self.simd.swizzle_dyn_u8x16(contexts, self.lanes)
    }

    /// [`CdfCoeffRates::luma_base`] rows of the coefficient in `row` of `diagonal`.
    #[inline]
    fn base_rows(&self, row: usize, diagonal: usize) -> u8x16<S> {
        let (limit, cap, first) = match diagonal {
            0 => (5, 8, 0),
            1 => (5, 6, 9),
            2 | 3 => (5, 4, 16),
            4 | 5 => (3, 4, LF_CONTEXTS as u8),
            6 | 7 => (3, 4, LF_CONTEXTS as u8 + 5),
            _ => (3, 4, LF_CONTEXTS as u8 + 10),
        };
        let contexts = self.contexts(row, ([0, 1], [0, 1, 2]), [limit, cap]);
        contexts
            + contexts
            + u8x16::splat(self.simd, 2 * first)
            + u8x16::load_array(self.simd, QUANTIZERS)
    }

    /// The `coeff_br` contexts of the coefficient in `row`, from `first` on.
    #[inline]
    fn br_contexts(&self, row: usize, first: usize) -> u8x16<S> {
        self.contexts(row, ([0, 1], [1]), [5, 6]) + u8x16::splat(self.simd, first as u8)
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
    (rates, zero_suffix, steps): (&mut CdfCoeffRates<'_>, &[u64], &mut [StepRow]),
    (lambda, dc_sign): (u32, u32),
) -> [u64; TCQ_STATES] {
    let end = scan.len();
    let weigh = |rate: u32| u64::from(lambda) * u64::from(rate);

    let mut paths = Paths::new(simd);
    let mut diagonal = usize::MAX;
    let mut cost = u64x8::splat(simd, UNREACHED);
    let mut hr = [0u32; TCQ_STATES];
    for c in (0..end).rev() {
        let pos = usize::from(scan[c]);
        let (row, col) = (pos >> block.log2_width, pos & ((1 << block.log2_width) - 1));
        if row + col != diagonal {
            if diagonal != usize::MAX {
                paths.end_diagonal();
            }
            diagonal = row + col;
        }
        let is_lf = diagonal < 4;
        let first_br = if is_lf && c > 0 { 7 } else { 0 };
        let coeff = coeffs[pos];
        let (cand, coded, has_br, has_remainder) = match ac {
            Some(ac) if pos != 0 && coeff.unsigned_abs() < ac.thresh => {
                (ac.small_candidates(coeff), SMALL_CODED, false, false)
            }
            _ => {
                let cand = match ac {
                    Some(ac) if pos != 0 => ac.candidates(coeff),
                    _ => candidates(block, pos, coeff),
                };
                let coded = cand.map(|slots| slots.map(|(quant, _)| Coded::new(quant, is_lf)));
                let mut all = coded.iter().flatten();
                let has_br = all.clone().any(|coded| coded.br != u8::MAX);
                let has_remainder = all.any(|coded| coded.remainder != NO_REMAINDER);
                (cand, coded, has_br, has_remainder)
            }
        };
        let sign = if c == 0 { dc_sign } else { BIT };

        let mut next = cost;
        let mut pick = u8x16::splat(simd, START << 2);
        if c + 1 < end {
            let rows = paths.base_rows(row, diagonal);
            let mut branches = Branches {
                dist: cand.map(|slots| slots.map(|(_, dist)| dist)),
                shared: coded.map(|slots| slots.map(|coded| coded.sign(sign))),
                rate: [[0; TCQ_STATES]; SLOTS],
            };
            for s in 0..TCQ_STATES {
                let z = tcq_quantizer(s);
                let base = rates.luma_base(rows[s]);
                for k in [ZERO, EVEN, ODD] {
                    branches.rate[k][s] = base[usize::from(coded[z][k].base)];
                }
            }
            if has_br {
                let contexts = paths.br_contexts(row, first_br);
                for s in 0..TCQ_STATES {
                    let br = rates.br_in(is_lf, usize::from(contexts[s]));
                    for k in [EVEN, ODD] {
                        let coded = &coded[tcq_quantizer(s)][k];
                        branches.rate[k][s] += coded.br(br) + coded.golomb(hr[s]);
                    }
                }
            }
            (next, pick) = step(simd, cost, &branches, lambda);
        }

        let zero = cand[0][ZERO].1;
        let starts = [EVEN, ODD].map(|k| (k, tcq_next_state(0, coded[0][k].level)));
        let mut costs = *next;
        if starts
            .iter()
            .any(|&(k, t)| cand[0][k].1 < zero && zero_suffix[c + 1] < costs[t])
        {
            let start = zero_suffix[c + 1].saturating_add(weigh(rates.eob(block, c + 1)));
            let base = *rates.base_eob(c, is_lf);
            let mut picks = *pick;
            for (k, t) in starts {
                let (coded, dist) = (&coded[0][k], cand[0][k].1);
                let br = if has_br {
                    coded.br(rates.br_in(is_lf, first_br))
                } else {
                    0
                };
                let rate = base[usize::from(coded.base)] + coded.sign(sign) + br + coded.golomb(0);
                let j = start
                    .saturating_add(dist << 16)
                    .saturating_add(weigh(rate))
                    .min(MAX_COST);
                if dist < zero && j < costs[t] {
                    (costs[t], picks[t]) = (j, k as u8 | START << 2);
                }
            }
            next = u64x8::load_array(simd, costs);
            pick = u8x16::load_array(simd, picks);
        }

        let picks = *pick;
        if has_remainder || hr != [0; TCQ_STATES] {
            hr = core::array::from_fn(|t| {
                let (from, k) = (usize::from(picks[t] >> 2), usize::from(picks[t] & 3));
                let before = hr.get(from).copied().unwrap_or(0);
                coded[usize::from(QUANTIZERS[from])][k].next_average(before)
            });
        }
        let mut slots = [0; LANES];
        for (slots, coded) in slots.chunks_exact_mut(4).zip(&coded) {
            for (slot, coded) in slots.iter_mut().zip(coded) {
                *slot = coded.level as u8;
            }
        }
        paths.push(row, pick, slots);
        steps[c] = (picks, cand.map(|slots| slots.map(|(quant, _)| quant)));
        cost = next;
    }

    *cost
}

/// A `Coded::remainder` of a level without a remainder.
const NO_REMAINDER: u32 = u32::MAX;

/// How one level magnitude codes: its `Level`, base symbol, `coeff_br`
/// symbol (`u8::MAX` without one), and § 5.20.7.28 remainder.
#[derive(Clone, Copy)]
struct Coded {
    level: u32,
    base: u8,
    br: u8,
    remainder: u32,
}

impl Coded {
    #[inline]
    fn new(quant: u32, is_lf: bool) -> Self {
        let (level, remainder) = split_tcq_level(quant, visible_max_level(is_lf, 0));
        let base = level.min(base_levels(is_lf) + 1);
        Self {
            level,
            base: base as u8,
            br: if base > base_levels(is_lf) {
                (level - base) as u8
            } else {
                u8::MAX
            },
            remainder: remainder.unwrap_or(NO_REMAINDER),
        }
    }

    /// The rate of the sign, which costs `sign` unless the level is zero.
    #[inline]
    fn sign(&self, sign: u32) -> u32 {
        if self.level == 0 { 0 } else { sign }
    }

    /// The rate of the `coeff_br` symbol.
    #[inline]
    fn br(&self, br: &[u32; BR_SYMBOLS]) -> u32 {
        br.get(usize::from(self.br)).copied().unwrap_or(0)
    }

    /// The rate of the remainder under the `hrLevelAvg` `average`.
    #[inline]
    fn golomb(&self, average: u32) -> u32 {
        match self.remainder {
            NO_REMAINDER => 0,
            x => golomb_bits(x, average),
        }
    }

    /// The `hrLevelAvg` after this level.
    #[inline]
    fn next_average(&self, average: u32) -> u32 {
        match self.remainder {
            NO_REMAINDER => average,
            x => (x + average) >> 1,
        }
    }
}

#[cfg(test)]
#[path = "tcq_tests.rs"]
mod tests;
