// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! CDF selection-bounds validation and row lifecycle helpers.

use splot_core::symbol::CDF_COUNT_SHIFT;

use super::layout::{RowLenBounds, rows_of_len, rows_of_len_mut};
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

fn set_count<const N: usize>(cdf: &mut [u16; N], count: u16) {
    cdf[N - 2] = cdf[N - 2] % COUNT_STEP + count * COUNT_STEP;
}

fn avg_cdf_rows<const N: usize>(
    frame: &mut [[u16; N]],
    tile: &[[u16; N]],
    tile_num: u32,
    num_log2: u8,
) {
    let shift = u32::from(num_log2);
    for (cdf, tc) in frame.iter_mut().zip(tile) {
        if tile_num == 0 {
            for i in 0..N - 2 {
                cdf[i] = (CDF_PROB_SCALE - ((CDF_PROB_SCALE - u32::from(tc[i])) >> shift)) as u16;
            }
            cdf[N - 2] =
                tc[N - 2] % COUNT_STEP + (tc[N - 2] >> CDF_COUNT_SHIFT >> shift) * COUNT_STEP;
        } else {
            for i in 0..N - 2 {
                cdf[i] -= ((CDF_PROB_SCALE - u32::from(tc[i])) >> shift) as u16;
            }
            cdf[N - 2] += (tc[N - 2] >> CDF_COUNT_SHIFT >> shift) * COUNT_STEP;
        }
    }
}

fn blend_cdf_rows<const N: usize>(rows: &mut [[u16; N]], saved: &[[u16; N]]) {
    for (cdf, sc) in rows.iter_mut().zip(saved) {
        for i in 0..N - 2 {
            let (s_val, c_val) = (u32::from(sc[i]), u32::from(cdf[i]));
            cdf[i] = (CDF_PROB_SCALE
                - (((CDF_PROB_SCALE - s_val) + 7 * (CDF_PROB_SCALE - c_val) + 4) >> 3))
                as u16;
        }
        let cnt = |r: &[u16; N]| u32::from(r[N - 2] >> CDF_COUNT_SHIFT);
        set_count(cdf, ((cnt(sc) + 7 * cnt(cdf) + 4) >> 3) as u16);
    }
}

fn scale_cdf_rows<const N: usize>(rows: &mut [[u16; N]]) {
    for cdf in rows {
        set_count(cdf, ((cdf[N - 2] >> CDF_COUNT_SHIFT) * 3) >> 2);
    }
}

pub(in crate::bitstream::tile_payload::cdf) fn avg_cdf_store(
    frame: &mut [u16],
    tile: &[u16],
    bounds: &RowLenBounds,
    tile_num: u32,
    num_log2: u8,
) {
    macro_rules! go {
        ($n:literal) => {
            avg_cdf_rows::<$n>(
                rows_of_len_mut(frame, bounds),
                rows_of_len(tile, bounds),
                tile_num,
                num_log2,
            );
        };
    }
    for_each_cdf_row_len!(go);
}

pub(in crate::bitstream::tile_payload::cdf) fn blend_cdf_store(
    store: &mut [u16],
    saved: &[u16],
    bounds: &RowLenBounds,
) {
    macro_rules! go {
        ($n:literal) => {
            blend_cdf_rows::<$n>(rows_of_len_mut(store, bounds), rows_of_len(saved, bounds));
        };
    }
    for_each_cdf_row_len!(go);
}

pub(in crate::bitstream::tile_payload::cdf) fn scale_cdf_store(
    store: &mut [u16],
    bounds: &RowLenBounds,
) {
    macro_rules! go {
        ($n:literal) => {
            scale_cdf_rows::<$n>(rows_of_len_mut(store, bounds));
        };
    }
    for_each_cdf_row_len!(go);
}

#[cfg(any(debug_assertions, fuzzing, test))]
pub(in crate::bitstream::tile_payload::cdf) fn cdf_store_valid(
    store: &[u16],
    bounds: &RowLenBounds,
) -> bool {
    let mut valid = true;
    macro_rules! go {
        ($n:literal) => {
            valid &= rows_of_len::<$n>(store, bounds).iter().all(|row| {
                let p = &row[..$n - 2];
                p.is_sorted()
                    && p.last().is_none_or(|&l| u32::from(l) <= CDF_PROB_SCALE)
                    && row[$n - 2] >> CDF_COUNT_SHIFT <= 32
            });
        };
    }
    for_each_cdf_row_len!(go);
    valid
}
