// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Constrained base-qindex search across target-rate and buffer-limited modes.

use core::ops::RangeInclusive;

use super::reservoir::Reservoir;

/// Non-monotone neighbor radius checked around the binary-search crossover.
const NON_MONOTONE_PROBE: u16 = 16;
/// Coarse scan stride catching multi-step non-monotone humps or drops outside
/// the local binary-bracket neighborhood while keeping search cost bounded.
const COARSE_STRIDE: u16 = 8;

/// Prefix buffer check outcome for a candidate base qindex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrefixFit {
    /// Needs a coarser qindex to avoid buffer underflow.
    TooSmall,
    /// Every prefix fits within `[0, capacity]`.
    Feasible,
    /// Saturates the buffer above `capacity`; a finer qindex fits too.
    TooLarge,
}

/// Failure when strict prefix or range constraints admit no base qindex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchError {
    /// No qindex in the permitted range satisfied the constraints.
    Infeasible,
}

/// Simulates a temporal-unit schedule `(bits, strict, ticks_after)` on a fresh
/// [`Reservoir`]. Each item's `bits` must fit prior to its `ticks_after`
/// refill when `strict` is `true`, matching temporal-unit removal order.
pub(crate) fn check_reservoir_prefixes<I>(
    capacity: u64,
    initial_credit: u64,
    bps: u64,
    frame_rate: (u32, u32),
    units: I,
    check_overflow: impl Fn(usize, bool) -> bool,
) -> PrefixFit
where
    I: IntoIterator<Item = (u64, bool, u64)>,
{
    let mut iter = units.into_iter();
    check_reservoir_prefixes_dyn(
        capacity,
        initial_credit,
        bps,
        frame_rate,
        &mut iter,
        &check_overflow,
    )
}

#[inline(never)]
fn check_reservoir_prefixes_dyn(
    capacity: u64,
    initial_credit: u64,
    bps: u64,
    frame_rate: (u32, u32),
    units: &mut dyn Iterator<Item = (u64, bool, u64)>,
    check_overflow: &dyn Fn(usize, bool) -> bool,
) -> PrefixFit {
    let Ok(mut sim) = Reservoir::new(capacity, initial_credit, bps, frame_rate) else {
        return PrefixFit::Feasible;
    };
    for (idx, (bits, strict, ticks_after)) in units.enumerate() {
        if sim.add(bits, strict).is_err() {
            return PrefixFit::TooSmall;
        }
        if ticks_after > 0 {
            let full = sim.finish_ticks(ticks_after);
            if check_overflow(idx, full) {
                return PrefixFit::TooLarge;
            }
        }
    }
    PrefixFit::Feasible
}

fn refine_left(start: u16, from: u16, limit: u16, fits: &mut dyn FnMut(u16) -> bool) -> u16 {
    let min_q = from.saturating_sub(limit).max(start);
    let mut best = from;
    let mut q = from;
    while q > min_q {
        q -= 1;
        if fits(q) {
            best = q;
        }
    }
    best
}

/// Binary-brackets `fits` over `range`, then probes leftward around the crossover
/// and across a bounded coarse stride so local moving-reference plateaus (#3218),
/// multi-step non-monotone humps, and drops back to `false` at `end` still find
/// the true first-fit qindex instead of skipping over it or returning `end`.
pub(crate) fn first_feasible(range: RangeInclusive<u16>, mut fits: impl FnMut(u16) -> bool) -> u16 {
    first_feasible_dyn(range, &mut fits)
}

#[inline(never)]
fn first_feasible_dyn(range: RangeInclusive<u16>, fits: &mut dyn FnMut(u16) -> bool) -> u16 {
    let (start, end) = (*range.start(), *range.end());
    if start >= end {
        return start;
    }
    let (mut lo, mut hi) = (start, end);
    while lo < hi {
        let mid = lo.midpoint(hi);
        if fits(mid) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let mut best = if fits(lo) {
        Some(refine_left(start, lo, NON_MONOTONE_PROBE, fits))
    } else {
        None
    };
    let coarse_end = best.map_or(end, |b| b.saturating_sub(NON_MONOTONE_PROBE));
    if coarse_end > start || best.is_none() {
        for q in (start..=coarse_end).step_by(usize::from(COARSE_STRIDE)) {
            if fits(q) {
                best = Some(refine_left(start, q, COARSE_STRIDE - 1, fits));
                break;
            }
        }
        if best.is_none() {
            best = (end.saturating_sub(COARSE_STRIDE - 1).max(start)..=end).find(|&q| fits(q));
        }
    }
    best.unwrap_or(end)
}

/// Finds the inclusive `[finest, coarsest]` base-qindex bounds whose temporal
/// unit prefixes neither underflow nor prematurely saturate the buffer.
pub(crate) fn buffer_range(
    range: RangeInclusive<u16>,
    mut eval: impl FnMut(u16) -> PrefixFit,
) -> (u16, u16) {
    buffer_range_dyn(range, &mut eval)
}

#[inline(never)]
fn buffer_range_dyn(
    range: RangeInclusive<u16>,
    eval: &mut dyn FnMut(u16) -> PrefixFit,
) -> (u16, u16) {
    let (start, end) = (*range.start(), *range.end());
    let finest = first_feasible_dyn(start..=end, &mut |q| eval(q) != PrefixFit::TooSmall);
    let coarsest = first_feasible_dyn(finest..=end, &mut |q| {
        eval(q.saturating_add(1)) == PrefixFit::TooLarge
    });
    (finest, coarsest)
}

/// Selects the feasible base qindex in `range` whose predicted total `bits`
/// comes closest to `target`, breaking ties by smaller total bits then smaller
/// qindex. Returns [`SearchError::Infeasible`] when no qindex in `range` fits.
pub(crate) fn nearest_feasible(
    range: RangeInclusive<u16>,
    target: u64,
    mut eval: impl FnMut(u16) -> Option<u64>,
) -> Result<u16, SearchError> {
    nearest_feasible_dyn(range, target, &mut eval)
}

#[inline(never)]
fn nearest_feasible_dyn(
    range: RangeInclusive<u16>,
    target: u64,
    eval: &mut dyn FnMut(u16) -> Option<u64>,
) -> Result<u16, SearchError> {
    let (start, end) = (*range.start(), *range.end());
    if start > end {
        return Err(SearchError::Infeasible);
    }
    let finest_ok = first_feasible_dyn(start..=end, &mut |q| eval(q).is_some());
    let Some(seed_bits) = eval(finest_ok) else {
        let tail_start = end.saturating_sub(NON_MONOTONE_PROBE).max(start);
        return (tail_start..=end)
            .filter_map(|q| eval(q).map(|bits| (bits.abs_diff(target), bits, q)))
            .min()
            .map(|(_, _, q)| q)
            .ok_or(SearchError::Infeasible);
    };
    let mut best = (seed_bits.abs_diff(target), seed_bits, finest_ok);
    let mut consider = |q: u16, bits: u64| {
        let key = (bits.abs_diff(target), bits, q);
        if key < best {
            best = key;
        }
    };
    let cross = first_feasible_dyn(finest_ok..=end, &mut |q| {
        eval(q).is_some_and(|bits| bits <= target)
    });
    let lo = cross.saturating_sub(NON_MONOTONE_PROBE).max(finest_ok);
    let hi = cross.saturating_add(NON_MONOTONE_PROBE).min(end);
    for q in lo..=hi {
        if let Some(bits) = eval(q) {
            consider(q, bits);
        }
    }
    let mut best_coarse: Option<(u64, u64, u16)> = None;
    for q in (finest_ok..=end)
        .step_by(usize::from(COARSE_STRIDE))
        .chain(core::iter::once(end))
    {
        if let Some(bits) = eval(q) {
            consider(q, bits);
            let key = (bits.abs_diff(target), bits, q);
            if best_coarse.is_none_or(|cur| key < cur) {
                best_coarse = Some(key);
            }
        }
    }
    if let Some((_, _, center)) = best_coarse {
        let c_lo = center.saturating_sub(COARSE_STRIDE - 1).max(finest_ok);
        let c_hi = center.saturating_add(COARSE_STRIDE - 1).min(end);
        for q in c_lo..=c_hi {
            if let Some(bits) = eval(q) {
                consider(q, bits);
            }
        }
    }
    Ok(best.2)
}
