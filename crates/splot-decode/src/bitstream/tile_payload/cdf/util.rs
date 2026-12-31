// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! CDF selection-bounds validation and row lifecycle helpers.

use splot_core::symbol::CDF_COUNT_SHIFT;

use super::layout::Entry;
use super::{
    CDF_PROB_SCALE, CdfSelectorAxis, DO_SPLIT_PLANE_CONTEXTS, DO_SQUARE_SPLIT_VALID_PLANE_CONTEXTS,
    TileCdfArray, TileCdfError,
};

const COUNT_STEP: u16 = 1 << CDF_COUNT_SHIFT;

crate_getters! {
    pub(crate) fn checked_plane(arr: TileCdfArray, ps: usize) -> Result<usize, TileCdfError> => checked_context(arr, CdfSelectorAxis::PlaneStart, ps, DO_SPLIT_PLANE_CONTEXTS);
    pub(crate) fn checked_square_split_plane(ps: usize) -> Result<usize, TileCdfError> => checked_context(TileCdfArray::DoSquareSplit, CdfSelectorAxis::PlaneStart, ps, DO_SQUARE_SPLIT_VALID_PLANE_CONTEXTS);
    pub(crate) fn checked_context(arr: TileCdfArray, ax: CdfSelectorAxis, act: usize, max_ex: usize) -> Result<usize, TileCdfError> => if act >= max_ex { Err(TileCdfError::selector_out_of_range(arr, ax, act, max_ex)) } else { Ok(act) };
    pub(crate) const fn tx_partition_type_array(reduced: bool) -> TileCdfArray => if reduced { TileCdfArray::TxPartitionTypeReduced } else { TileCdfArray::TxPartitionType };
}

/// For q = 2^shift, each probability subtracts floor((scale - x) / q).
/// This adds ceil(x / q) and subtracts scale / q. Counts round down.
/// EDGE folds three copies of the current store and a neighbour in one pass.
#[inline]
pub(super) fn average<const EDGE: bool>(
    store: &mut [u16],
    tile: &[u16],
    entries: &[Entry],
    tile_num: u32,
    shift: u8,
) {
    let probability = |x: u16| x.div_ceil(1 << shift);
    let count = |x: u16| (x >> shift) & !(COUNT_STEP - 1);
    for ((entry, &other), &role) in store.iter_mut().zip(tile).zip(entries) {
        let own = *entry;
        let (p, c) = if EDGE {
            (3 * probability(own), 3 * count(own) + own % COUNT_STEP)
        } else if tile_num == 0 {
            (
                (CDF_PROB_SCALE - (CDF_PROB_SCALE >> shift)) as u16,
                other % COUNT_STEP,
            )
        } else {
            (own.wrapping_sub((CDF_PROB_SCALE >> shift) as u16), own)
        };
        let p = p.wrapping_add(probability(other));
        let c = c.wrapping_add(count(other));
        let value = if role == Entry::Count { c } else { p };
        *entry = if role == Entry::End { own } else { value };
    }
}

/// Split each probability at bit 3 to keep the signed difference in i16.
/// Only the remainder needs the rounding bias before the final shift.
pub(super) fn blend_cdf_store(store: &mut [u16], primary: &[u16], saved: &[u16], state: &[Entry]) {
    for (((entry, &cur), &old), &state) in store.iter_mut().zip(primary).zip(saved).zip(state) {
        let delta = |shift: u32| (old >> shift) as i16 - (cur >> shift) as i16;
        let probability = delta(3) + (((old & 7) as i16 - (cur & 7) as i16 + 3) >> 3);
        let count = ((delta(CDF_COUNT_SHIFT) + 4) >> 3) << CDF_COUNT_SHIFT;
        *entry = cur.wrapping_add_signed(if state == Entry::Count {
            count
        } else {
            probability
        });
    }
}

pub(super) fn scale_cdf_store(store: &mut [u16], state: &[Entry]) {
    for (entry, &state) in store.iter_mut().zip(state) {
        let count = ((*entry >> CDF_COUNT_SHIFT) * 3) >> 2;
        let scaled = *entry % COUNT_STEP + (count << CDF_COUNT_SHIFT);
        *entry = if state == Entry::Count {
            scaled
        } else {
            *entry
        };
    }
}

#[cfg(any(debug_assertions, fuzzing, test))]
pub(super) fn cdf_store_valid(store: &[u16], bounds: &super::layout::RowLenBounds) -> bool {
    bounds.windows(2).enumerate().all(|(i, b)| {
        let n = super::layout::MIN_ROW_LEN + i;
        store[b[0]..b[1]].chunks_exact(n).all(|row| {
            let p = &row[..n - 2];
            p.is_sorted()
                && u32::from(p[n - 3]) <= CDF_PROB_SCALE
                && row[n - 2] >> CDF_COUNT_SHIFT <= 32
                && row[n - 1] == 0
        })
    })
}
