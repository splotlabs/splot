// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Find the last nonzero scan position while reading levels in raster order.

use fearless_simd::{i32x16, prelude::*, u16x16};
use splot_core::simd::SimdBackend;
use splot_recon::{TransformClass, coefficient_scan_position, tx_class};

use super::{KernelError, RdoqBlock, shape_error, type_scan};

const SIDES: usize = 4 + 8 + 16 + 32;

const fn offset(width: usize, height: usize) -> usize {
    (width - 4) * SIDES + width * (height - 4)
}

/// The inverse of the 2D scan, packed by width, then height. Each smaller
/// power-of-two side contributes to a prefix of total length `side - 4`.
static RANKS: [u16; SIDES * SIDES] = {
    let mut ranks = [0; SIDES * SIDES];
    let mut shape = 0;
    while shape < 16 {
        let (wi, hi) = (shape / 4, shape % 4);
        let (width, height) = (4 << wi, 4 << hi);
        let mut rank = 0;
        while rank < width * height {
            let at = coefficient_scan_position(wi, hi, TransformClass::TwoD, rank);
            ranks[offset(width, height) + at as usize] = rank as u16;
            rank += 1;
        }
        shape += 1;
    }
    ranks
};

/// Quantization checked the shape and both output lengths. All three
/// scans start at DC and end at the bottom right corner.
#[inline]
pub(super) fn end(
    backend: SimdBackend,
    block: &RdoqBlock<'_>,
    scan: &[u16],
    levels: &[i32],
    nonzero: usize,
) -> Result<usize, KernelError> {
    if nonzero == 0 || (nonzero == 1 && levels[0] != 0) {
        return Ok(nonzero);
    }
    if levels[levels.len() - 1] != 0 {
        return Ok(levels.len());
    }
    let (width, height) = (1 << block.log2_width, 1 << block.log2_height);
    let ranks = match tx_class(block.tx_type as usize) {
        TransformClass::TwoD => &RANKS[offset(width, height)..][..levels.len()],
        TransformClass::Vertical => scan,
        TransformClass::Horizontal => {
            type_scan(height, width, block.tx_type).map_err(|_| shape_error(block))?
        }
    };
    Ok(
        crate::kernels::encode_simd!(Some(backend), simd => last_rank(simd, levels, ranks, nonzero))
            + 1,
    )
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn last_rank<S: Simd>(simd: S, levels: &[i32], ranks: &[u16], mut left: usize) -> usize {
    let mut high = u16x16::splat(simd, 0);
    for (group, positions) in levels
        .as_chunks::<16>()
        .0
        .iter()
        .zip(ranks.as_chunks::<16>().0)
    {
        let (low, upper) = i32x16::load_array_ref(simd, group).split();
        let mask = low.saturating_narrow(upper).simd_ne(0);
        let candidates = mask.to_vector().cast_unsigned() & u16x16::load_array_ref(simd, positions);
        high = high.max(candidates);
        left -= mask.to_bitmask().count_ones() as usize;
        if left == 0 {
            break;
        }
    }
    high.reduce_max() as usize
}
