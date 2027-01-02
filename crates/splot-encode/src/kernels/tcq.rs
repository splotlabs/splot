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
    coeff_rate::{BandCosts, CdfCoeffRates, EobPolicy, UNPRICED},
};
use splot_core::simd::{SimdBackend, lanes_from_fn};
use splot_decode::codec_shared::tile_payload::cdf::coeff_context::coeff_base_eob_ctx;
use splot_recon::{TransformClass, dequant_coefficient, tx_class};

use super::rdoq::{
    BIT, BR_SYMBOLS, Coded, CoeffRates as _, MAX_W_Q10, RdoqBlock, ac_texture_boost_q10,
    base_levels, golomb_bits,
};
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

/// The largest TCQ quantizer level whose reconstruction index `2 * q - z`
/// stays strictly below [`MAX_QUANT_MAGNITUDE`].
const MAX_TCQ_QUANT: u32 = MAX_QUANT_MAGNITUDE / 2 - 2;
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
/// Maximum absolute weighted path cost with [`MAX_W_Q10`] frequency scaling.
pub(crate) const WEIGHTED_COST_LIMIT: i64 = ((COST_LIMIT as i128 * MAX_W_Q10 as i128) >> 10) as i64;
/// The cost of a state no path reaches. Plain adds keep it above all path costs.
pub(crate) const UNREACHED: i64 = 5 << 60;
const _: () = assert!(
    UNREACHED - WEIGHTED_COST_LIMIT > WEIGHTED_COST_LIMIT
        && UNREACHED < i64::MAX - WEIGHTED_COST_LIMIT
);

#[inline]
fn weight_delta(delta: i64, w_q10: u16) -> i64 {
    if w_q10 == 1024 {
        delta
    } else {
        ((i128::from(delta) * i128::from(w_q10)) >> 10) as i64
    }
}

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
        let costs = [
            weigh(simd, rate[ZERO], lambda),
            weigh(simd, rate[EVEN], lambda) + level_costs(simd, &b.levels, 0),
            weigh(simd, rate[ODD], lambda) + level_costs(simd, &b.levels, 1),
        ];
        let (cost, picks) = step::<false, _>(
            simd,
            i64x8::load_array_ref(simd, prev),
            costs,
            u8x16::splat(simd, 0),
        );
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
/// Keeps bit 6 (`alt` candidate) active unconditionally for the eight [`ODD`] lanes.
const ODD_ALT_MASK: [u8; LANES] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
];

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

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn golomb_cost<S: Simd>(
    simd: S,
    hr: &[u32; TCQ_STATES],
    b: &[Beyond; LEVELS],
    parity: usize,
) -> u32x8<S> {
    let state = |s| b[tcq_quantizer(s) << 1 | parity].golomb(hr[s]);
    by_quantizer(simd, lanes_from_fn(state))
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

/// Expands `levels[parity]` (for `z = 0`) and `levels[2 + parity]` (for `z = 1`)
/// into state order `[0, 1, 2, 3, 4, 5, 6, 7]`.
#[inline]
fn level_costs<S: Simd>(simd: S, levels: &[i64; LEVELS], parity: usize) -> i64x8<S> {
    let q0 = i64x2::splat(simd, levels[parity]);
    let half = q0.combine(i64x2::splat(simd, levels[2 + parity]));
    half.combine(half)
}

/// Narrows two 8-lane 64-bit masks into the 16 byte lanes of a pick mask.
#[inline]
fn narrow_masks<S: Simd>(simd: S, low: mask64x8<S>, high: mask64x8<S>) -> u8x16<S> {
    let narrow = |mask: mask64x8<S>| {
        let (lo, hi) = mask.to_vector().split();
        simd.unzip_low_i32x8(lo.bitcast(), hi.bitcast())
    };
    let (lo, hi) = narrow(low).saturating_narrow(narrow(high)).split();
    lo.saturating_narrow(hi).bitcast()
}

/// Adds the precomputed slot costs `[zero, even, odd]` (in state order) to `prev`,
/// keeps the cheaper branch into each next state (the first on a tie), and encodes
/// `slot | (from << 2)` (plus `alt_mask` bit 6 when `ALT`) in the lower eight picks
/// and [`START`] in the upper eight.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn step<const ALT: bool, S: Simd>(
    simd: S,
    prev: i64x8<S>,
    [zero, even, odd]: [i64x8<S>; SLOTS],
    alt_mask: u8x16<S>,
) -> (i64x8<S>, u8x16<S>) {
    let take_even = even.simd_lt(zero);
    let (first, second) = permute_branches(prev + take_even.select(even, zero), prev + odd);
    let take_second = second.simd_lt(first);

    let masks = narrow_masks(simd, take_even, take_second);
    let base = u8x16::load_array(simd, LANE_PICKS) + (masks & u8x16::load_array(simd, EVEN_PICKS));
    let picks = if ALT {
        base | (alt_mask & (masks | u8x16::load_array(simd, ODD_ALT_MASK)))
    } else {
        base
    };
    let from_second = mask8x16::from_vector(simd.slide_u8x16::<TCQ_STATES>(masks, masks).bitcast());
    let first_lanes = u8x16::load_array(simd, byte_lanes(FIRST));
    let second_lanes = u8x16::load_array(simd, byte_lanes(SECOND));
    let picked = if cfg!(target_arch = "x86_64") && S::i32s::LEN == 4 {
        from_second.select(
            simd.swizzle_dyn_u8x16(picks, second_lanes),
            simd.swizzle_dyn_u8x16(picks, first_lanes),
        )
    } else {
        simd.swizzle_dyn_u8x16(picks, from_second.select(second_lanes, first_lanes))
    };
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

/// Distortion delta over zero for one candidate `quant` of quantizer `z`.
#[inline]
fn quant_delta(block: &RdoqBlock<'_>, pos: usize, coeff: i32, abs: u32, quant: u32, z: u32) -> i64 {
    let q2 = block.q2(pos);
    let index = (2 * quant).saturating_sub(z) as i32;
    let index = if coeff < 0 { -index } else { index };
    let dq = dequant_coefficient(index, q2, block.dq_denom, block.bit_depth);
    let dq = i64::from(dq.unsigned_abs());
    dq * (dq - 2 * i64::from(abs))
}

/// The two levels around `coeff` at `pos` of each quantizer. A level `q` of
/// quantizer `z` reconstructs reconstruction index `2q - z` (§ 5.20.7.27).
pub(crate) fn candidates(block: &RdoqBlock<'_>, pos: usize, coeff: i32) -> Candidates {
    let q2 = block.q2(pos);
    let abs = coeff.unsigned_abs().min(MAX_COEFF);
    let below = u64::from(abs) * 8 * u64::from(block.dq_denom) / u64::from(q2.max(1));
    let quants = core::array::from_fn(|level| {
        let low = ((below + (level >> 1) as u64) / 2).min(u64::from(MAX_TCQ_QUANT)) as u32;
        if level & 1 == 0 {
            low.next_multiple_of(2)
        } else {
            low | 1
        }
    });
    let deltas = core::array::from_fn(|level| {
        quant_delta(block, pos, coeff, abs, quants[level], (level >> 1) as u32)
    });
    (quants, deltas)
}

/// Same-parity step-down candidates `q - 2` for slots with `q >= 3`.
fn alt_candidates(
    block: &RdoqBlock<'_>,
    pos: usize,
    coeff: i32,
    quants: [u32; LEVELS],
    deltas: [i64; LEVELS],
) -> Candidates {
    let abs = coeff.unsigned_abs().min(MAX_COEFF);
    let alt_quants = quants.map(|q| if q >= 3 { q - 2 } else { q });
    let alt_deltas = core::array::from_fn(|level| {
        if quants[level] >= 3 {
            quant_delta(
                block,
                pos,
                coeff,
                abs,
                alt_quants[level],
                (level >> 1) as u32,
            )
        } else {
            deltas[level]
        }
    });
    (alt_quants, alt_deltas)
}

/// [`candidates`] of the coefficients with one quantizer step.
struct AcStep {
    q2: u32,
    shift: u32,
    bound: i32,
    recip: u128,
}

impl AcStep {
    fn for_block(block: &RdoqBlock<'_>, q2_buf: &[u32]) -> Option<Self> {
        let (q2, denom) = (block.ac_q2, block.dq_denom);
        if !denom.is_power_of_two() || denom > 8 || !(2..=(1 << 24)).contains(&q2) {
            return None;
        }
        if let Some(weights) = block.qm
            && (weights.len() < q2_buf.len()
                || q2_buf.iter().any(|&v| !(2..=(1 << 24)).contains(&v)))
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

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn deltas_with_q2<S: Simd>(
        &self,
        simd: S,
        coeff: i32,
        quants: u32x4<S>,
        q2: u32,
    ) -> [i64; LEVELS] {
        let splat = |x: u32| u32x4::splat(simd, x);
        let abs = coeff.unsigned_abs().min(MAX_COEFF);
        let quantizer = u32x4::load_array(simd, [0, 0, 1, 1]);
        let index = (quants + quants).max(quantizer) - quantizer;
        let dq = (((index * splat(q2)) & splat(0xFF_FFFF)) + splat(4)) >> self.shift;
        let dq = dq.min(splat((self.bound - i32::from(coeff >= 0)) as u32));
        let (lo, hi) = simd.widening_mul_i32x4(dq.bitcast(), (dq - splat(2 * abs)).bitcast());
        *lo.combine(hi)
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn candidates_from_below<S: Simd>(
        &self,
        simd: S,
        coeff: i32,
        below: u32,
        q2: u32,
    ) -> Candidates {
        let splat = |x: u32| u32x4::splat(simd, x);
        let quantizer = u32x4::load_array(simd, [0, 0, 1, 1]);
        let odd = u32x4::load_array(simd, [0, 1, 0, 1]);
        let low = ((splat(below) + quantizer) >> 1).min(splat(MAX_TCQ_QUANT));
        let quants = ((low + (odd ^ splat(1))) & splat(!1)) | odd;
        (*quants, self.deltas_with_q2(simd, coeff, quants, q2))
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn candidates<S: Simd>(&self, simd: S, coeff: i32) -> Candidates {
        let abs = coeff.unsigned_abs().min(MAX_COEFF);
        let below = ((u128::from(u64::from(abs) << self.shift) * self.recip) >> 64) as u32;
        self.candidates_from_below(simd, coeff, below, self.q2)
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn candidates_with_q2<S: Simd>(&self, simd: S, coeff: i32, q2: u32) -> Candidates {
        let abs = coeff.unsigned_abs().min(MAX_COEFF);
        let below = ((u64::from(abs) << self.shift) / u64::from(q2)) as u32;
        self.candidates_from_below(simd, coeff, below, q2)
    }

    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    fn alt_candidates_with_q2<S: Simd>(
        &self,
        simd: S,
        coeff: i32,
        quants: [u32; LEVELS],
        q2: u32,
    ) -> Candidates {
        let alt_quants = quants.map(|q| if q >= 3 { q - 2 } else { q });
        (
            alt_quants,
            self.deltas_with_q2(simd, coeff, u32x4::load_array(simd, alt_quants), q2),
        )
    }
}

/// The picks of a coefficient, and the [`Candidates`] they choose from.
type StepRow = ([u8; LANES], [u32; LEVELS], [i64; LEVELS]);

/// Lazy per-position QM buffers for [`TcqScratch`], allocated only when
/// quantizer matrices or frequency weights are active.
#[derive(Debug, Default)]
struct TcqQmScratch {
    q2: Vec<u32>,
    w: Vec<u16>,
}

/// The buffers of [`tcq`], kept across blocks.
#[derive(Debug, Default)]
pub(crate) struct TcqScratch {
    steps: Vec<StepRow>,
    qm: Option<Box<TcqQmScratch>>,
}

#[cfg(test)]
#[cold]
#[inline(never)]
fn eff_weighted_zero_dist(block: &RdoqBlock<'_>, coeffs: &[i32], scan: &[u16]) -> i64 {
    eff_weighted_zero_dist_with_boost(block, coeffs, scan, 0)
}

#[cold]
#[inline(never)]
fn eff_weighted_zero_dist_with_boost(
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    scan: &[u16],
    ac_boost: u16,
) -> i64 {
    let mut sum = 0u128;
    for &p in scan {
        let pos = usize::from(p);
        let abs = u128::from(coeffs[pos].unsigned_abs().min(MAX_COEFF));
        let e_i = abs * abs;
        let w_i = u128::from(block.weight_q10_with_boost(pos, ac_boost));
        sum += (e_i * w_i + 1023) >> 10;
    }
    sum.min((WEIGHTED_COST_LIMIT as u128) >> 16) as i64
}

#[cold]
#[inline(never)]
fn eff_weighted_zero_dist_and_boost(
    block: &RdoqBlock<'_>,
    coeffs: &[i32],
    scan: &[u16],
    zero_dist: u64,
) -> (i64, u16) {
    let ac_boost = if block.qm.is_none() {
        let dc_abs = u64::from(coeffs[0].unsigned_abs().min(MAX_COEFF));
        ac_texture_boost_q10(block, zero_dist.saturating_sub(dc_abs * dc_abs), true)
    } else {
        0
    };
    (
        eff_weighted_zero_dist_with_boost(block, coeffs, scan, ac_boost),
        ac_boost,
    )
}

#[cold]
#[inline(never)]
fn prepare_qm_scratch<'s>(
    slot: &'s mut Option<Box<TcqQmScratch>>,
    block: &RdoqBlock<'_>,
    full_n: usize,
    scan: &[u16],
    ac_boost: u16,
) -> (&'s [u32], &'s [u16]) {
    let bufs = slot.get_or_insert_with(Box::default);
    if block.qm.is_some() {
        bufs.q2.resize(full_n, 0);
        for (pos, dst) in bufs.q2.iter_mut().enumerate() {
            *dst = block.q2(pos);
        }
    } else {
        bufs.q2.clear();
    }
    if block.has_freq_weights() {
        if bufs.w.len() < full_n {
            bufs.w.resize(full_n, 1024);
        }
        for &p in scan {
            let pos = usize::from(p);
            bufs.w[pos] = block.weight_q10_with_boost(pos, ac_boost);
        }
    } else {
        bufs.w.clear();
    }
    (
        &bufs.q2,
        &bufs.w[..if block.has_freq_weights() { full_n } else { 0 }],
    )
}

/// TCQ-quantizes `coeffs` (adjusted, row-major) into the coded `levels` of a
/// luma block of class 2D, whose `dq_denom` is the TCQ `dqDenom`; returns `eob` and
/// [`Coded`], `None` when `lambda_q8` is 0 or no coefficient can have a level
/// (leaving `levels` untouched when `eob == 0`).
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
    let full_n = scan.len();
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
    let policy = rates.eob_policy();
    let Some(min_type) = policy.min_cost(end) else {
        return Ok(zero);
    };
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
    let dc_sign = rates.dc_sign_for(coeffs[0] < 0);
    let min_sign = if end == 1 { dc_sign } else { BIT.min(dc_sign) };
    let min_base_rate = min_eob.saturating_add(min_sign).saturating_add(min_type);
    let use_weights = block.has_freq_weights();
    let (eff_zero_dist, ac_boost) = if use_weights {
        eff_weighted_zero_dist_and_boost(block, coeffs, scan, zero_dist)
    } else {
        (zero_dist as i64, 0)
    };
    if (eff_zero_dist << 16) + zero_cost <= weigh(min_base_rate) {
        return Ok(zero);
    }
    if (eff_zero_dist << 16) + zero_cost <= weigh(min_base_rate.saturating_add(8 * BIT)) {
        let min_base_eob = min_base_eob_cost(rates, block, scan, end);
        if (eff_zero_dist << 16) + zero_cost <= weigh(min_base_rate.saturating_add(min_base_eob)) {
            return Ok(zero);
        }
    }
    let TcqScratch { steps, qm } = scratch;
    if steps.len() < end {
        steps.resize(end, StepRow::default());
    }
    let (q2_buf, w_buf): (&[u32], &[u16]) = if block.qm.is_some() || use_weights {
        prepare_qm_scratch(qm, block, full_n, scan, ac_boost)
    } else {
        (&[], &[])
    };
    let ac = AcStep::for_block(block, q2_buf);
    let final_cost = super::encode_simd!(Some(backend), simd => {
        if q2_buf.is_empty() && w_buf.is_empty() {
            trellis::<_, false>(simd, block, ac.as_ref(), (coeffs, scan, &[], &[]), (rates, steps), (lambda, dc_sign, policy))
        } else {
            trellis::<_, true>(simd, block, ac.as_ref(), (coeffs, scan, q2_buf, w_buf), (rates, steps), (lambda, dc_sign, policy))
        }
    });
    let (mut state, best) = (0..TCQ_STATES)
        .map(|t| (t, final_cost[t]))
        .min_by_key(|&(_, j)| j)
        .unwrap_or((0, UNREACHED));
    if zero_cost <= best {
        return Ok(zero);
    }
    levels.fill(0);
    let (mut eob, mut distortion, mut w_distortion) = (end, 0i64, 0i64);
    for (c, ((picks, magnitudes, deltas), &pos)) in steps.iter().zip(scan).enumerate() {
        let pick = picks[state];
        let (from, k, alt) = (
            usize::from((pick >> 2) & 0x0F),
            usize::from(pick & 3),
            (pick >> 6) & 1 != 0,
        );
        let pos = usize::from(pos);
        if k != ZERO {
            let slot = usize::from(QUANTIZERS[from]) << 1 | (k - EVEN);
            let (mag, delta) = if alt {
                let mag = magnitudes[slot].saturating_sub(2);
                let z = u32::from(QUANTIZERS[from]);
                let abs = coeffs[pos].unsigned_abs().min(MAX_COEFF);
                (mag, quant_delta(block, pos, coeffs[pos], abs, mag, z))
            } else {
                (magnitudes[slot], deltas[slot])
            };
            let level = mag as i32;
            levels[pos] = if coeffs[pos] < 0 { -level } else { level };
            distortion += delta;
            if use_weights {
                w_distortion += weight_delta(delta, w_buf[pos]);
            }
        }
        if from >= TCQ_STATES {
            eob = c + 1;
            break;
        }
        state = from;
    }
    if !use_weights {
        w_distortion = distortion;
    }
    let type_cost = weigh(policy.cost_for_eob(eob).unwrap_or(0));
    let rate = (best - type_cost - (w_distortion << 16)).checked_div(i64::from(lambda));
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
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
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

    /// Adds the coefficient in `row` with the nonzero `levels`, using `alt_levels`
    /// where bit 6 of `pick` selects the stepped-down candidate.
    #[inline(always)]
    fn push<const ALT: bool>(
        &mut self,
        row: usize,
        pick: u8x16<S>,
        levels: u32x4<S>,
        alt_levels: u32x4<S>,
    ) {
        /// The bytes of `levels` by slot and the quantizer bit of `pick`. Byte 1 is zero.
        const SLOT_BYTES: [u8; LANES] = [1, 0, 4, 1, 1, 1, 1, 1, 1, 8, 12, 1, 1, 1, 1, 1];
        let simd = self.simd;
        let from = if ALT {
            (pick >> 2) & u8x16::splat(simd, 0x0F)
        } else {
            pick >> 2
        };
        let slot = pick & u8x16::splat(simd, 0b1011);
        let candidate = |q: u32x4<S>| {
            if cfg!(target_arch = "x86_64") && S::i32s::LEN == 4 {
                let at = |i: usize, k: u8| {
                    slot.simd_eq(k)
                        .select(u8x16::splat(simd, q[i] as u8), u8x16::splat(simd, 0))
                };
                (at(0, 1) | at(1, 2)) | (at(2, 9) | at(3, 10))
            } else {
                let slots =
                    simd.swizzle_dyn_u8x16(q.bitcast(), u8x16::load_array(simd, SLOT_BYTES));
                simd.swizzle_dyn_u8x16(slots, slot)
            }
        };
        let near = candidate(levels);
        let level = if ALT {
            let take_alt = (pick & u8x16::splat(simd, 1 << 6)).simd_ne(0);
            take_alt.select(candidate(alt_levels), near)
        } else {
            near
        };
        self.own[self.own_len] = (row, level, from);
        self.own_len += 1;
        self.lanes = simd.swizzle_dyn_u8x16(self.lanes, from);
    }

    /// `(sum + 1) >> 1`, at most `cap`, over the levels at the given places of
    /// `near` and `far` from `row` on, each at most `limit`, in each state.
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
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
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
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

/// Step-down candidate quantizers, deltas, and optional genuinely computed
/// `(alt_base, alt_beyond)` pairs (omitted when interior step skipped them).
#[derive(Clone, Copy)]
struct AltCache {
    quants: [u32; LEVELS],
    deltas: [i64; LEVELS],
    base_beyond: Option<([usize; LEVELS], [Beyond; LEVELS])>,
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn stepped<S: Simd, const QM: bool>(
    simd: S,
    block: &RdoqBlock<'_>,
    ac: Option<&AcStep>,
    pos: usize,
    coeff: i32,
    q2_buf: &[u32],
    (quants, deltas): Candidates,
) -> Candidates {
    match ac {
        Some(ac) if pos != 0 => {
            let q2 = if QM && !q2_buf.is_empty() {
                q2_buf[pos]
            } else {
                ac.q2
            };
            ac.alt_candidates_with_q2(simd, coeff, quants, q2)
        }
        _ => alt_candidates(block, pos, coeff, quants, deltas),
    }
}

/// Updates `hrLevelAvg` in state order. State `t` follows either state
/// `2 * (t % 4)` or its odd neighbor. A new path starts with an average of zero.
#[inline(always)]
fn next_averages<S: Simd>(
    simd: S,
    pick: u8x16<S>,
    hr: [u32; TCQ_STATES],
    beyond: [Beyond; LEVELS],
    alt_b: [Beyond; LEVELS],
    has_remainder: bool,
    alt_used: bool,
) -> [u32; TCQ_STATES] {
    const NO_REMAINDER: u32 = 1 << 31;
    let splat = |x: u32| u32x8::splat(simd, x);
    let (low_picks, high_picks) = simd.widen_u16x8(simd.widen_u8x16(pick).0);
    let decisions = low_picks.combine(high_picks);
    let history = u32x8::load_array(simd, hr);

    let (lo, hi) = history.split();
    let (even, odd) = lo.deinterleave(hi);
    let predecessor = (decisions & splat(1 << 2))
        .simd_ne(0)
        .select(odd.combine(odd), even.combine(even));
    let before = (decisions & splat(u32::from(START) << 2))
        .simd_eq(0)
        .select(predecessor, splat(0));
    if !has_remainder {
        return *before;
    }
    let remainder = |q: Beyond| q.remainder.unwrap_or(NO_REMAINDER);
    let selected_remainders = {
        #[inline(always)]
        |levels: [Beyond; LEVELS]| {
            let second_quantizer = (decisions & splat(1 << 3)).simd_ne(0);
            let even_level =
                second_quantizer.select(splat(remainder(levels[2])), splat(remainder(levels[0])));
            let odd_level =
                second_quantizer.select(splat(remainder(levels[3])), splat(remainder(levels[1])));
            (decisions & splat(2))
                .simd_ne(0)
                .select(odd_level, even_level)
        }
    };
    let near = selected_remainders(beyond);
    let chosen = if alt_used {
        (decisions & splat(1 << 6))
            .simd_ne(0)
            .select(selected_remainders(alt_b), near)
    } else {
        near
    };
    let valid = (decisions & splat(3)).simd_ne(0) & chosen.simd_ne(NO_REMAINDER);
    *valid.select((chosen + before) >> 1, before)
}

/// [`tcq`] of the coefficients at `scan`, which ends with the last one that
/// can have a nonzero level.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn trellis<S: Simd, const QM: bool>(
    simd: S,
    block: &RdoqBlock<'_>,
    ac: Option<&AcStep>,
    (coeffs, scan, q2_buf, w_buf): (&[i32], &[u16], &[u32], &[u16]),
    (rates, steps): (&mut CdfCoeffRates<'_>, &mut [StepRow]),
    (lambda, dc_sign, policy): (u32, u32, EobPolicy),
) -> [i64; TCQ_STATES] {
    let end = scan.len();
    let weigh = |rate: u32| i64::from(lambda) * i64::from(rate);
    let cand_for = |pos: usize| {
        if QM && !q2_buf.is_empty() {
            match ac {
                Some(ac) if pos != 0 => ac.candidates_with_q2(simd, coeffs[pos], q2_buf[pos]),
                _ => candidates(block, pos, coeffs[pos]),
            }
        } else {
            match ac {
                Some(ac) if pos != 0 => ac.candidates(simd, coeffs[pos]),
                _ => candidates(block, pos, coeffs[pos]),
            }
        }
    };
    let weighted = QM && !w_buf.is_empty();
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
        let (quants, deltas) = cand_for(pos);
        let w_q10 = if weighted { w_buf[pos] } else { 1024 };
        let w_deltas = if weighted {
            deltas.map(|d| weight_delta(d, w_q10))
        } else {
            deltas
        };
        let max_base = base_levels(is_lf) + 1;
        let max_level = visible_max_level(is_lf, 0);
        let base = quants.map(|quant| quant.min(max_base) as usize);
        let top = quants[2].max(quants[3]);
        let (has_br, has_remainder) = (top >= max_base, top >= max_level - 1);
        let beyond = if has_br {
            quants.map(|quant| Beyond::new(quant, is_lf))
        } else {
            [Beyond::NOTHING; LEVELS]
        };

        let sign = weigh(if c == 0 { dc_sign } else { BIT });
        let costs = *((i64x4::load_array(simd, w_deltas) << 16) + sign);

        let check_alt = lambda > 0
            && top >= 3
            && (u32x4::load_array(simd, quants) - 3)
                .simd_le(max_base)
                .any_true();
        let mut alt_cache: Option<AltCache> = None;
        let mut alt_used = false;
        let mut next = cost;
        let mut pick = u8x16::splat(simd, START << 2);
        if c + 1 < end {
            let contexts = paths.contexts(row, ([0, 1], [0, 1, 2]), base_limits);
            let rows = contexts + contexts + u8x16::load_array(simd, QUANTIZERS);
            let (mut rate, rows_arr, base_places) = if diagonal == 0 {
                let rows_arr: [u8; TCQ_STATES] = core::array::from_fn(|s| rows[s]);
                let table = rates.luma_base(rows_arr);
                let rate_of = |[q0, q1]: [usize; 2]| {
                    let state = |s: usize| {
                        let symbol = if tcq_quantizer(s) == 0 { q0 } else { q1 };
                        table[usize::from(rows_arr[s])].costs[symbol]
                    };
                    by_quantizer(simd, lanes_from_fn(state))
                };
                let even = rate_of([base[0], base[2]]);
                let odd = rate_of([base[1], base[3]]);
                ([rate_of([0, 0]), even, odd], Some(rows_arr), None)
            } else {
                let places = Places::new(simd, contexts);
                let mut zero = places.costs(simd, rates.base_band(band), 0, 1);
                if zero.simd_eq(u32::from(UNPRICED)).any_true() {
                    rates.price_base_band(band, core::array::from_fn(|s| rows[s]));
                    zero = places.costs(simd, rates.base_band(band), 0, 1);
                }
                let band_costs = rates.base_band(band);
                let even = places.costs(simd, band_costs, 2 * base[0], 2 * base[2] + 1);
                let odd = places.costs(simd, band_costs, 2 * base[1], 2 * base[3] + 1);
                ([zero, even, odd], None, Some(places))
            };
            let br_info = if has_br {
                let br_contexts = paths.contexts(row, ([0, 1], [1]), br_limits);
                let br_places = Places::new(simd, br_contexts);
                let first = br_places.costs(simd, rates.br_band(br_band), 0, 0);
                if first.simd_eq(u32::from(UNPRICED)).any_true() {
                    rates.price_br_band(br_band, core::array::from_fn(|s| br_contexts[s]));
                }
                let br_costs = rates.br_band(br_band);
                let br_even = br_places.costs(simd, br_costs, beyond[0].br, beyond[2].br);
                let br_odd = br_places.costs(simd, br_costs, beyond[1].br, beyond[3].br);
                rate[EVEN] += br_even;
                rate[ODD] += br_odd;
                Some((br_places, br_even, br_odd))
            } else {
                None
            };
            let rem_info = if has_remainder {
                let rem_even = golomb_cost(simd, &hr, &beyond, 0);
                let rem_odd = golomb_cost(simd, &hr, &beyond, 1);
                rate[EVEN] += rem_even;
                rate[ODD] += rem_odd;
                Some((rem_even, rem_odd))
            } else {
                None
            };
            let zero_cost = super::tcq::weigh(simd, rate[ZERO], lambda);
            let even_near =
                super::tcq::weigh(simd, rate[EVEN], lambda) + level_costs(simd, &costs, 0);
            let odd_near =
                super::tcq::weigh(simd, rate[ODD], lambda) + level_costs(simd, &costs, 1);

            if check_alt {
                let (alt_quants, alt_deltas) =
                    stepped::<_, QM>(simd, block, ac, pos, coeffs[pos], q2_buf, (quants, deltas));
                let w_alt_deltas = if weighted {
                    alt_deltas.map(|d| weight_delta(d, w_q10))
                } else {
                    alt_deltas
                };
                let r_max = [rate[EVEN].reduce_max(), rate[ODD].reduce_max()];
                let slot_plausible = |k: usize| {
                    (3..=max_base + 3).contains(&quants[k])
                        && ((w_alt_deltas[k] - w_deltas[k]) << 16)
                            < i64::from(lambda) * i64::from(r_max[k & 1])
                };
                let plausible_even = slot_plausible(0) || slot_plausible(2);
                let plausible_odd = slot_plausible(1) || slot_plausible(3);
                if plausible_even || plausible_odd {
                    let alt_base = alt_quants.map(|quant| quant.min(max_base) as usize);
                    let alt_even_base =
                        plausible_even && (alt_base[0] != base[0] || alt_base[2] != base[2]);
                    let alt_odd_base =
                        plausible_odd && (alt_base[1] != base[1] || alt_base[3] != base[3]);
                    let alt_beyond = if has_br {
                        alt_quants.map(|quant| Beyond::new(quant, is_lf))
                    } else {
                        [Beyond::NOTHING; LEVELS]
                    };
                    let alt_even_br = plausible_even
                        && has_br
                        && (alt_beyond[0].br != beyond[0].br || alt_beyond[2].br != beyond[2].br);
                    let alt_odd_br = plausible_odd
                        && has_br
                        && (alt_beyond[1].br != beyond[1].br || alt_beyond[3].br != beyond[3].br);
                    if alt_even_base || alt_odd_base || alt_even_br || alt_odd_br {
                        alt_used = true;
                        let alt_costs = *((i64x4::load_array(simd, w_alt_deltas) << 16) + sign);
                        let (mut alt_even, mut alt_odd) = match (rows_arr, base_places) {
                            (Some(rows_arr), None) => {
                                let table = rates.luma_base(rows_arr);
                                let rate_of = |[q0, q1]: [usize; 2]| {
                                    let state = |s: usize| {
                                        let symbol = if tcq_quantizer(s) == 0 { q0 } else { q1 };
                                        table[usize::from(rows_arr[s])].costs[symbol]
                                    };
                                    by_quantizer(simd, lanes_from_fn(state))
                                };
                                (
                                    if alt_even_base {
                                        rate_of([alt_base[0], alt_base[2]])
                                    } else {
                                        rate[EVEN]
                                    },
                                    if alt_odd_base {
                                        rate_of([alt_base[1], alt_base[3]])
                                    } else {
                                        rate[ODD]
                                    },
                                )
                            }
                            (None, Some(places)) => {
                                let band_costs = rates.base_band(band);
                                (
                                    if alt_even_base {
                                        places.costs(
                                            simd,
                                            band_costs,
                                            2 * alt_base[0],
                                            2 * alt_base[2] + 1,
                                        )
                                    } else {
                                        rate[EVEN]
                                    },
                                    if alt_odd_base {
                                        places.costs(
                                            simd,
                                            band_costs,
                                            2 * alt_base[1],
                                            2 * alt_base[3] + 1,
                                        )
                                    } else {
                                        rate[ODD]
                                    },
                                )
                            }
                            _ => (rate[EVEN], rate[ODD]),
                        };
                        if let Some((br_places, br_even, br_odd)) = br_info {
                            let br_costs = rates.br_band(br_band);
                            if alt_even_base {
                                let add = br_places.costs(
                                    simd,
                                    br_costs,
                                    alt_beyond[0].br,
                                    alt_beyond[2].br,
                                );
                                alt_even += add;
                            } else if alt_even_br {
                                let add = br_places.costs(
                                    simd,
                                    br_costs,
                                    alt_beyond[0].br,
                                    alt_beyond[2].br,
                                );
                                alt_even = alt_even - br_even + add;
                            }
                            if alt_odd_base {
                                let add = br_places.costs(
                                    simd,
                                    br_costs,
                                    alt_beyond[1].br,
                                    alt_beyond[3].br,
                                );
                                alt_odd += add;
                            } else if alt_odd_br {
                                let add = br_places.costs(
                                    simd,
                                    br_costs,
                                    alt_beyond[1].br,
                                    alt_beyond[3].br,
                                );
                                alt_odd = alt_odd - br_odd + add;
                            }
                        }
                        if let Some((rem_even, rem_odd)) = rem_info {
                            if alt_even_base || alt_even_br {
                                let add = golomb_cost(simd, &hr, &alt_beyond, 0);
                                alt_even = if alt_even_base {
                                    alt_even + add
                                } else {
                                    alt_even - rem_even + add
                                };
                            }
                            if alt_odd_base || alt_odd_br {
                                let add = golomb_cost(simd, &hr, &alt_beyond, 1);
                                alt_odd = if alt_odd_base {
                                    alt_odd + add
                                } else {
                                    alt_odd - rem_odd + add
                                };
                            }
                        }
                        let (even_cost, take_alt_even) = if alt_even_base || alt_even_br {
                            let even_alt = super::tcq::weigh(simd, alt_even, lambda)
                                + level_costs(simd, &alt_costs, 0);
                            let take = even_alt.simd_lt(even_near);
                            (take.select(even_alt, even_near), take)
                        } else {
                            (even_near, even_near.simd_lt(even_near))
                        };
                        let (odd_cost, take_alt_odd) = if alt_odd_base || alt_odd_br {
                            let odd_alt = super::tcq::weigh(simd, alt_odd, lambda)
                                + level_costs(simd, &alt_costs, 1);
                            let take = odd_alt.simd_lt(odd_near);
                            (take.select(odd_alt, odd_near), take)
                        } else {
                            (odd_near, odd_near.simd_lt(odd_near))
                        };
                        let alt_mask = narrow_masks(simd, take_alt_even, take_alt_odd)
                            & u8x16::splat(simd, 1 << 6);
                        (next, pick) =
                            step::<true, S>(simd, cost, [zero_cost, even_cost, odd_cost], alt_mask);
                    }
                    alt_cache = Some(AltCache {
                        quants: alt_quants,
                        deltas: w_alt_deltas,
                        base_beyond: Some((alt_base, alt_beyond)),
                    });
                } else {
                    alt_cache = Some(AltCache {
                        quants: alt_quants,
                        deltas: w_alt_deltas,
                        base_beyond: None,
                    });
                }
            }
            if !alt_used {
                (next, pick) = step::<false, S>(
                    simd,
                    cost,
                    [zero_cost, even_near, odd_near],
                    u8x16::splat(simd, 0),
                );
            }
            debug_assert!(next.iter().all(|&cost| {
                cost.abs() <= WEIGHTED_COST_LIMIT || (cost - UNREACHED).abs() <= WEIGHTED_COST_LIMIT
            }));
        }

        let mut beyond_alt_for_hr = [Beyond::NOTHING; LEVELS];
        if let Some(type_cost) = policy.cost_for_eob(c + 1) {
            let starts = [(0, tcq_next_state(0, 0)), (1, tcq_next_state(0, 1))];
            let mut reached = *next;
            let start_near = starts
                .iter()
                .any(|&(level, t)| w_deltas[level] < 0 && costs[level] < reached[t]);
            let start_alt_eligible = check_alt
                && starts
                    .iter()
                    .any(|&(level, _)| (3..=max_base + 3).contains(&quants[level]));
            if start_near || start_alt_eligible {
                let (alt_quants, w_alt_deltas, alt_base, alt_beyond) = if start_alt_eligible {
                    let (aq, w_ad, base_beyond) = if let Some(cache) = alt_cache {
                        (cache.quants, cache.deltas, cache.base_beyond)
                    } else {
                        let (aq, ad) = stepped::<_, QM>(
                            simd,
                            block,
                            ac,
                            pos,
                            coeffs[pos],
                            q2_buf,
                            (quants, deltas),
                        );
                        let w_ad = if weighted {
                            ad.map(|d| weight_delta(d, w_q10))
                        } else {
                            ad
                        };
                        (aq, w_ad, None)
                    };
                    let (ab, abey) = base_beyond.unwrap_or_else(|| {
                        let ab = aq.map(|quant| quant.min(max_base) as usize);
                        let abey = if has_br {
                            aq.map(|quant| Beyond::new(quant, is_lf))
                        } else {
                            [Beyond::NOTHING; LEVELS]
                        };
                        (ab, abey)
                    });
                    (aq, w_ad, ab, abey)
                } else {
                    (quants, w_deltas, base, [Beyond::NOTHING; LEVELS])
                };
                let alt_costs = *((i64x4::load_array(simd, w_alt_deltas) << 16) + sign);
                if start_near
                    || (start_alt_eligible
                        && starts.iter().any(|&(level, t)| {
                            (3..=max_base + 3).contains(&quants[level])
                                && w_alt_deltas[level] < 0
                                && alt_costs[level] < reached[t]
                        }))
                {
                    let start = weigh(rates.eob(block, c + 1) + type_cost);
                    let base_rates = *rates.base_eob(c, is_lf);
                    let br = if has_br {
                        *rates.br_in(is_lf, if br_band == 1 { 7 } else { 0 })
                    } else {
                        [0; BR_SYMBOLS]
                    };
                    let mut picks = *pick;
                    let mut start_alt_used = false;
                    for (level, t) in starts {
                        let rate = base_rates[base[level]] + beyond[level].rate(&br, 0);
                        let mut best_start = (w_deltas[level] < 0)
                            .then_some((start + costs[level] + weigh(rate), 0u8));
                        if start_alt_eligible
                            && (3..=max_base + 3).contains(&quants[level])
                            && w_alt_deltas[level] < 0
                        {
                            let alt_r =
                                base_rates[alt_base[level]] + alt_beyond[level].rate(&br, 0);
                            let alt_j = start + alt_costs[level] + weigh(alt_r);
                            if best_start.is_none_or(|(j, _)| alt_j < j) {
                                best_start = Some((alt_j, 1 << 6));
                            }
                        }
                        if let Some((j, alt_bit)) = best_start
                            && j < reached[t]
                        {
                            if alt_bit != 0 {
                                alt_used = true;
                                start_alt_used = true;
                                beyond_alt_for_hr = alt_beyond;
                            }
                            (reached[t], picks[t]) =
                                (j, (EVEN + level) as u8 | (START << 2) | alt_bit);
                        }
                    }
                    next = i64x8::load_array(simd, reached);
                    pick = u8x16::load_array(simd, picks);
                    if start_alt_used {
                        alt_cache = Some(AltCache {
                            quants: alt_quants,
                            deltas: w_alt_deltas,
                            base_beyond: Some((alt_base, alt_beyond)),
                        });
                    }
                }
            }
        }

        let picks = *pick;
        if has_remainder || u32x8::load_array(simd, hr).simd_ne(0).any_true() {
            let alt_b = alt_cache
                .and_then(|cache| cache.base_beyond.map(|(_, abey)| abey))
                .unwrap_or(beyond_alt_for_hr);

            hr = next_averages(simd, pick, hr, beyond, alt_b, has_remainder, alt_used);
        }
        let max_levels =
            u32x4::load_array(simd, [max_level, max_level - 1, max_level, max_level - 1]);
        let near_levels = u32x4::load_array(simd, quants).min(max_levels);
        if alt_used {
            let alt_quants = alt_cache.map_or_else(
                || quants.map(|q| if q >= 3 { q - 2 } else { q }),
                |cache| cache.quants,
            );
            let alt_levels = u32x4::load_array(simd, alt_quants).min(max_levels);
            paths.push::<true>(row, pick, near_levels, alt_levels);
        } else {
            paths.push::<false>(row, pick, near_levels, near_levels);
        }
        steps[c] = (picks, quants, deltas);
        cost = next;
    }

    *cost
}

/// Minimum `coeff_base_eob` symbol cost across scan positions `0..end`.
fn min_base_eob_cost(
    rates: &mut CdfCoeffRates<'_>,
    block: &RdoqBlock<'_>,
    scan: &[u16],
    end: usize,
) -> u32 {
    let mut min_cost = u32::MAX;
    let mut seen = 0u8;
    let width_mask = (1usize << block.log2_width) - 1;
    let adj_height = 1usize << block.log2_height;
    let mut consider = |c: usize, is_lf: bool| {
        let ctx = coeff_base_eob_ctx(c, block.log2_width, adj_height);
        let bit = 1u8 << (2 * ctx + usize::from(is_lf));
        if seen & bit == 0 {
            seen |= bit;
            let max_sym = if is_lf { 5 } else { 3 };
            let row = rates.base_eob(c, is_lf);
            for &cost in &row[1..=max_sym] {
                min_cost = min_cost.min(cost);
            }
        }
    };
    if end <= 16 {
        for (c, &pos) in scan[..end].iter().enumerate() {
            let pos = usize::from(pos);
            let is_lf = (pos >> block.log2_width) + (pos & width_mask) < 4;
            consider(c, is_lf);
        }
        return min_cost;
    }
    for (c, &pos) in scan[..16].iter().enumerate() {
        let pos = usize::from(pos);
        let is_lf = (pos >> block.log2_width) + (pos & width_mask) < 4;
        consider(c, is_lf);
    }
    let n = 1usize << (block.log2_width + block.log2_height);
    for c in [16, (n / 8 + 1).max(16), (n / 4 + 1).max(16)] {
        if c < end {
            consider(c, false);
        }
    }
    min_cost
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
}

#[cfg(test)]
#[path = "tcq_tests.rs"]
mod tests;
#[cfg(test)]
pub(super) use tests::register_trellis;
