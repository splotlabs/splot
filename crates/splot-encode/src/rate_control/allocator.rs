// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Exact rational clock and integer budget conservation allocator.

use std::cmp::Ordering;

/// Wide 256-bit unsigned integer for overflow-free rational rate arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct U256 {
    lo: u128,
    hi: u128,
}

impl U256 {
    const ZERO: Self = Self { lo: 0, hi: 0 };

    const fn from_u128(lo: u128) -> Self {
        Self { lo, hi: 0 }
    }

    fn mul_u128(a: u128, b: u128) -> Self {
        let (lo, hi) = a.carrying_mul(b, 0);
        Self { lo, hi }
    }

    const fn checked_add(self, rhs: Self) -> Option<Self> {
        let (lo, carry) = self.lo.overflowing_add(rhs.lo);
        let Some(hi) = self.hi.checked_add(rhs.hi) else {
            return None;
        };
        let Some(hi) = hi.checked_add(carry as u128) else {
            return None;
        };
        Some(Self { lo, hi })
    }

    const fn wrapping_sub(self, rhs: Self) -> Self {
        let (lo, borrow) = self.lo.overflowing_sub(rhs.lo);
        let hi = self.hi.wrapping_sub(rhs.hi).wrapping_sub(borrow as u128);
        Self { lo, hi }
    }

    const fn shl1_with_bit(self, bit: bool) -> Self {
        Self {
            lo: (self.lo << 1) | (bit as u128),
            hi: (self.hi << 1) | (self.lo >> 127),
        }
    }

    const fn bit(self, index: u32) -> bool {
        if index < 128 {
            ((self.lo >> index) & 1) != 0
        } else {
            ((self.hi >> (index - 128)) & 1) != 0
        }
    }

    fn set_bit(&mut self, index: u32) {
        if index < 128 {
            self.lo |= 1u128 << index;
        } else {
            self.hi |= 1u128 << (index - 128);
        }
    }

    const fn leading_zeros(self) -> u32 {
        if self.hi != 0 {
            self.hi.leading_zeros()
        } else {
            128 + self.lo.leading_zeros()
        }
    }

    #[inline(never)]
    fn div_rem(self, den: Self) -> (Self, Self) {
        if self < den {
            return (Self::ZERO, self);
        }
        let bits = 256 - self.leading_zeros();
        let mut q = Self::ZERO;
        let mut r = Self::ZERO;
        for i in (0..bits).rev() {
            let carry = (r.hi >> 127) != 0;
            r = r.shl1_with_bit(self.bit(i));
            if carry || r >= den {
                r = r.wrapping_sub(den);
                q.set_bit(i);
            }
        }
        (q, r)
    }
}

impl Ord for U256 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.hi.cmp(&other.hi).then_with(|| self.lo.cmp(&other.lo))
    }
}

impl PartialOrd for U256 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Failure returned by [`allocate`] when group constraints are invalid or infeasible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AllocatorError {
    /// Mismatched slices, zero duration, inverted bounds, or arithmetic overflow.
    InvalidArgument,
    /// Available `bits` fall short of the sum of `floors`.
    Infeasible { deficit: u128 },
}

/// Exact total target bits for `ticks` display intervals at `(bps, fps_num, fps_den)`
/// rounded half-up: `(2 * ticks * bps * fps_den + fps_num) / (2 * fps_num)`.
#[inline(never)]
pub(crate) fn clock_total_u128(ticks: u64, bps: u64, (fps_num, fps_den): (u32, u32)) -> u128 {
    if ticks == 0 || bps == 0 || fps_num == 0 || fps_den == 0 {
        return 0;
    }
    let frame_bits_num = u128::from(ticks) * u128::from(bps);
    let twice_den = 2 * u128::from(fps_den);
    let prod = U256::mul_u128(frame_bits_num, twice_den);
    let half = U256::from_u128(u128::from(fps_num));
    let Some(num) = prod.checked_add(half) else {
        return u128::MAX;
    };
    let den = U256::from_u128(2 * u128::from(fps_num));
    let (q, _) = num.div_rem(den);
    if q.hi != 0 { u128::MAX } else { q.lo }
}

/// Total target bits for `ticks` display intervals clamped to `u64`.
pub(crate) fn clock_total(ticks: u64, bps: u64, frame_rate: (u32, u32)) -> u64 {
    u64::try_from(clock_total_u128(ticks, bps, frame_rate)).unwrap_or(u64::MAX)
}

/// Target bits for display interval `index` (`T(index + 1) - T(index)`).
pub(crate) fn clock_interval(index: u64, bps: u64, frame_rate: (u32, u32)) -> u64 {
    let next = index.saturating_add(1);
    let delta = clock_total_u128(next, bps, frame_rate)
        .saturating_sub(clock_total_u128(index, bps, frame_rate));
    u64::try_from(delta).unwrap_or(u64::MAX)
}

/// Integer weighted filling above `floors` capped at `caps`. Returns `(grants, surplus)`
/// conserving `sum(grants) + surplus == bits`.
#[inline(never)]
pub(crate) fn allocate(
    bits: i128,
    weights: &[u128],
    durations: &[u128],
    floors: &[u128],
    caps: &[u128],
) -> Result<(Vec<u128>, u128), AllocatorError> {
    let n = weights.len();
    if durations.len() != n || floors.len() != n || caps.len() != n {
        return Err(AllocatorError::InvalidArgument);
    }
    let mut floor_sum = 0u128;
    for i in 0..n {
        if durations[i] == 0 || floors[i] > caps[i] {
            return Err(AllocatorError::InvalidArgument);
        }
        floor_sum = floor_sum
            .checked_add(floors[i])
            .ok_or(AllocatorError::InvalidArgument)?;
    }
    if bits < 0 {
        let deficit = floor_sum
            .checked_add(bits.unsigned_abs())
            .ok_or(AllocatorError::InvalidArgument)?;
        return Err(AllocatorError::Infeasible { deficit });
    }
    let budget = bits as u128;
    let Some(mut slack) = budget.checked_sub(floor_sum) else {
        return Err(AllocatorError::Infeasible {
            deficit: floor_sum - budget,
        });
    };

    let mut grants = floors.to_vec();
    let mut live: Vec<usize> = (0..n).filter(|&i| grants[i] < caps[i]).collect();

    while slack > 0 && !live.is_empty() {
        let use_weights = live.iter().any(|&i| weights[i] > 0);
        let active_weight = |i: usize| {
            if use_weights {
                weights[i]
            } else {
                durations[i]
            }
        };

        let mut den = U256::ZERO;
        for &i in &live {
            den = den
                .checked_add(U256::from_u128(active_weight(i)))
                .ok_or(AllocatorError::InvalidArgument)?;
        }

        let mut saturated = Vec::new();
        let mut shares = Vec::with_capacity(live.len());
        for &i in &live {
            let num = U256::mul_u128(slack, active_weight(i));
            let (q, r) = num.div_rem(den);
            let q = if q.hi != 0 { u128::MAX } else { q.lo };
            let room = caps[i] - grants[i];
            if q >= room {
                saturated.push(i);
            } else {
                shares.push((i, q, r));
            }
        }

        if !saturated.is_empty() {
            for i in saturated {
                let room = caps[i] - grants[i];
                slack -= room;
                grants[i] = caps[i];
            }
            live.retain(|&i| grants[i] < caps[i]);
            continue;
        }

        for &(i, q, _) in &shares {
            grants[i] += q;
            slack -= q;
        }
        let mut end = shares.len();
        for idx in (0..end / 2).rev() {
            sift_down(&mut shares, idx);
        }
        while slack > 0 && end > 0 {
            end -= 1;
            shares.swap(0, end);
            grants[shares[end].0] += 1;
            slack -= 1;
            sift_down(&mut shares[..end], 0);
        }
        break;
    }

    Ok((grants, slack))
}

fn share_better(a: &(usize, u128, U256), b: &(usize, u128, U256)) -> bool {
    a.2 > b.2 || (a.2 == b.2 && a.0 < b.0)
}

fn sift_down(items: &mut [(usize, u128, U256)], mut root: usize) {
    loop {
        let left = root * 2 + 1;
        if left >= items.len() {
            break;
        }
        let right = left + 1;
        let best = if right < items.len() && share_better(&items[right], &items[left]) {
            right
        } else {
            left
        };
        if !share_better(&items[best], &items[root]) {
            break;
        }
        items.swap(root, best);
        root = best;
    }
}
