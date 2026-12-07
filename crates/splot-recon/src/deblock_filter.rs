// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.17 deblocking-filter parameter derivations and batched edge filters.

use crate::BitDepth;
use crate::dequant::quantizer_value;

mod edges;
#[cfg(any(test, feature = "test-oracle"))]
mod oracle;

pub use edges::{
    DeblockEdge, deblock_horizontal_edges_with, deblock_vertical_edge_band_with,
    deblock_vertical_edges_with,
};
#[cfg(any(test, feature = "test-oracle"))]
pub use oracle::{
    DeblockFilterChoice, DeblockSampleFilter, deblock_filter_choice, deblock_filter_choice_strided,
    deblock_sample_filter, deblock_sample_filter_strided, deblock_sample_filter_strided_4,
};

const MAX_SIDE_TABLE: usize = 296;
const QUANT_TABLE_BITS: u32 = 3;

/// Derives AV2 § 7.17.3 `(maxWidthNeg, maxWidthPos)` for a deblocking edge.
pub const fn deblock_filter_max_width(
    filter_size: usize,
    is_chroma: bool,
    sb_edge: bool,
) -> (usize, usize) {
    let max_width_pos = if filter_size <= 4 {
        1
    } else if filter_size == 8 {
        3
    } else if filter_size == 16 {
        if is_chroma { 4 } else { 6 }
    } else if is_chroma {
        4
    } else {
        8
    };
    let max_width_neg = if sb_edge {
        let cap = if is_chroma { 2 } else { 6 };
        if max_width_pos < cap {
            max_width_pos
        } else {
            cap
        }
    } else {
        max_width_pos
    };
    (max_width_neg, max_width_pos)
}

const _MAX_WIDTH_CONST_CHECK: () =
    assert!(matches!(deblock_filter_max_width(32, false, false), (8, 8)));

/// Derives AV2 § 7.17.5 `qInd` into `Side_Thresholds`.
pub const fn deblock_side_threshold_index(lvl: u32, bit_depth: BitDepth) -> usize {
    let adjustment = 24 * (bit_depth.bits() - 8) as u32;
    let q = lvl.saturating_sub(adjustment) as usize;
    if q < MAX_SIDE_TABLE {
        q
    } else {
        MAX_SIDE_TABLE - 1
    }
}

/// Derives AV2 § 7.17.5 adaptive filter strength `(qThr, side)`.
pub fn deblock_adaptive_filter_strength(
    lvl: u32,
    side_threshold: i32,
    bit_depth: BitDepth,
) -> (i32, i32) {
    let bits = u32::from(bit_depth.bits());
    let get_q = quantizer_value(lvl, 0, bit_depth) as i32;
    let q_thr = ((get_q + (1 << (QUANT_TABLE_BITS - 1))) >> QUANT_TABLE_BITS) >> 6;
    let side = side_threshold.saturating_add(1i32 << (12 - bits)).max(0) >> (13 - bits);
    (q_thr, side)
}

#[cfg(test)]
#[path = "deblock_filter_tests.rs"]
mod tests;
