// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Find the last nonzero scan position while reading levels in raster order.

use fearless_simd::{i32x16, prelude::*, u16x16};
use splot_core::simd::SimdBackend;
use splot_recon::{TransformClass, coefficient_scan_position, tx_class};

use super::{KernelError, RdoqBlock, TxType, shape_error, type_scan};
use crate::encoder_syntax;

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
    let size = (1 << block.log2_width, 1 << block.log2_height);
    let ranks = positions(size, block.tx_type, scan).map_err(|_| shape_error(block))?;
    Ok(
        crate::kernels::encode_simd!(Some(backend), simd => last_rank(simd, levels, ranks, Some(nonzero)))
            + 1,
    )
}

#[inline]
fn positions(
    (width, height): (usize, usize),
    ty: TxType,
    scan: &[u16],
) -> encoder_syntax::Result<&[u16]> {
    Ok(match tx_class(ty as usize) {
        TransformClass::TwoD => &RANKS[offset(width, height)..][..scan.len()],
        TransformClass::Vertical => scan,
        TransformClass::Horizontal => type_scan(height, width, ty)?,
    })
}

/// The scan end without a nonzero count. Missing levels are zero and
/// positions beyond the adjusted block do not participate.
#[inline]
pub(crate) fn scan_end(
    backend: SimdBackend,
    size: (usize, usize),
    ty: TxType,
    scan: &[u16],
    levels: &[i32],
) -> encoder_syntax::Result<usize> {
    let levels = &levels[..levels.len().min(scan.len())];
    if levels.is_empty() {
        return Ok(0);
    }
    if levels.len() == scan.len() && levels[levels.len() - 1] != 0 {
        return Ok(levels.len());
    }
    let ranks = positions(size, ty, scan)?;
    let high =
        crate::kernels::encode_simd!(Some(backend), simd => last_rank(simd, levels, ranks, None));
    Ok(high + usize::from(high != 0 || levels[0] != 0))
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn last_rank<S: Simd>(simd: S, levels: &[i32], ranks: &[u16], mut left: Option<usize>) -> usize {
    let mask = {
        #[inline(always)]
        |group| {
            let (low, upper) = i32x16::load_array_ref(simd, group).split();
            low.saturating_narrow(upper).simd_ne(0)
        }
    };
    let mut high = u16x16::splat(simd, 0);
    let (groups, tail) = levels.as_chunks::<16>();
    let rows = ranks.as_chunks::<16>().0;
    for (group, positions) in groups.iter().zip(rows) {
        let keep = mask(group);
        let candidates = keep.to_vector().cast_unsigned() & u16x16::load_array_ref(simd, positions);
        high = high.max(candidates);
        if let Some(count) = &mut left {
            *count -= keep.to_bitmask().count_ones() as usize;
            if *count == 0 {
                break;
            }
        }
    }
    if left.is_none() && !tail.is_empty() {
        let mut last = [0; 16];
        last[..tail.len()].copy_from_slice(tail);
        let positions = u16x16::load_array_ref(simd, &rows[groups.len()]);
        high = high.max(mask(&last).to_vector().cast_unsigned() & positions);
    }
    high.reduce_max() as usize
}
