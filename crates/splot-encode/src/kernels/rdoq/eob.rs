// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Find the last nonzero scan position while reading levels in raster order.

use fearless_simd::{i16x16, i32x16, prelude::*, u16x16};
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

/// Inverse 2D scan for a validated adjusted block.
#[inline]
pub(crate) fn ranks_2d(width: usize, height: usize) -> &'static [u16] {
    &RANKS[offset(width, height)..][..width * height]
}

#[inline]
fn positions(
    (width, height): (usize, usize),
    ty: TxType,
    scan: &[u16],
) -> encoder_syntax::Result<&[u16]> {
    Ok(match tx_class(ty as usize) {
        TransformClass::TwoD => ranks_2d(width, height),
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

/// The one- and two-group transforms have fixed one-based ranks.
#[inline]
pub(crate) fn short_end(size: (usize, usize), ty: TxType, levels: &[i32]) -> Option<usize> {
    let shape = match (size, levels.len()) {
        ((4, 4), 16) => 0,
        ((4, 8), 32) => 1,
        ((8, 4), 32) => 2,
        _ => return None,
    };
    if levels[levels.len() - 1] != 0 {
        return Some(levels.len());
    }
    Some(
        fearless_simd::dispatch!(fearless_simd::Level::baseline(), simd => short_rank(simd, shape, ty, levels)),
    )
}

#[inline(always)]
fn short_rank<S: Simd>(simd: S, shape: usize, ty: TxType, levels: &[i32]) -> usize {
    const fn ranks(wi: usize, hi: usize) -> [[i16; 32]; 3] {
        let mut table = [[0; 32]; 3];
        let mut i = 0;
        while i < 16 << (wi + hi) {
            let mut j = 0;
            while j < 3 {
                let class = [
                    TransformClass::TwoD,
                    TransformClass::Horizontal,
                    TransformClass::Vertical,
                ][j];
                table[class as usize][coefficient_scan_position(wi, hi, class, i) as usize] =
                    1 + i as i16;
                j += 1;
            }
            i += 1;
        }
        table
    }
    const SMALL: [[[i16; 32]; 3]; 3] = [ranks(0, 0), ranks(0, 1), ranks(1, 0)];
    let order = &SMALL[shape][tx_class(ty as usize) as usize];
    let load = {
        #[inline(always)]
        |k: usize| {
            let mask = nonzero(simd, &levels[k..k + 16]).to_vector();
            i16x16::from_slice(simd, &order[k..k + 16]) & mask
        }
    };
    let mut result = load(0);
    if levels.len() == 32 {
        result = result.max(load(16));
    }
    result.reduce_max() as usize
}

/// The adjusted raster prefix including the last nonzero level.
#[inline(never)]
pub(crate) fn raster_end(backend: SimdBackend, levels: &[i32]) -> usize {
    if levels.last().is_some_and(|&q| q != 0) {
        return levels.len();
    }
    crate::kernels::encode_simd!(Some(backend), simd => last_level(simd, levels))
}

/// The reconstruction buffer keeps the last partial group in full.
#[inline]
pub(crate) fn coded_len(backend: SimdBackend, levels: &[i32], eob: usize) -> usize {
    if eob == 0 {
        return 0;
    }
    if levels.len() <= 32 && levels.first().is_some_and(|&q| q != 0) {
        return levels.len();
    }
    if levels.len().is_multiple_of(32) {
        if levels.last().is_some_and(|&q| q != 0) {
            return levels.len();
        }
        return crate::kernels::encode_simd!(Some(backend), simd => whole_groups(simd, levels));
    }
    raster_end(backend, levels)
        .next_multiple_of(32)
        .min(levels.len())
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn whole_groups<S: Simd>(simd: S, levels: &[i32]) -> usize {
    let groups = levels.as_chunks::<16>().0.as_chunks::<2>().0;
    for (i, [a, b]) in groups.iter().enumerate().rev() {
        let combined = i32x16::load_array_ref(simd, a) | i32x16::load_array_ref(simd, b);
        if simd.any_true_mask32x16(combined.simd_ne(0)) {
            return (i + 1) * 32;
        }
    }
    0
}

#[expect(
    clippy::inline_always,
    reason = "keep the mask in the calling SIMD scope"
)]
#[inline(always)]
fn nonzero<S: Simd>(simd: S, group: &[i32]) -> fearless_simd::mask16x16<S> {
    let (a, b) = i32x16::from_slice(simd, group).split();
    a.saturating_narrow(b).simd_ne(0)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn last_level<S: Simd>(simd: S, levels: &[i32]) -> usize {
    let width = |mask: u32| (32 - mask.leading_zeros()) as usize;
    let bits = {
        #[inline(always)]
        |group: &[i32; 16]| nonzero(simd, group).to_bitmask() as u32
    };
    let (groups, tail) = levels.as_chunks::<16>();
    if !tail.is_empty() {
        let mut pad = [0; 16];
        crate::kernels::copy_short(&mut pad[..tail.len()], tail);
        let mask = bits(&pad);
        if mask != 0 {
            return groups.len() * 16 + width(mask);
        }
    }
    let (pairs, last) = groups.as_chunks::<2>();
    if let Some(group) = last.first() {
        let mask = bits(group);
        if mask != 0 {
            return pairs.len() * 32 + width(mask);
        }
    }
    for (i, [a, b]) in pairs.iter().enumerate().rev() {
        let mask = bits(a) | (bits(b) << 16);
        if mask != 0 {
            return i * 32 + width(mask);
        }
    }
    0
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn last_rank<S: Simd>(simd: S, levels: &[i32], ranks: &[u16], mut left: Option<usize>) -> usize {
    let mut high = u16x16::splat(simd, 0);
    let (groups, tail) = levels.as_chunks::<16>();
    let rows = ranks.as_chunks::<16>().0;
    for (group, positions) in groups.iter().zip(rows) {
        let keep = nonzero(simd, group);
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
        high = high.max(nonzero(simd, &last).to_vector().cast_unsigned() & positions);
    }
    high.reduce_max() as usize
}

#[expect(clippy::inline_always, reason = "use the caller's SIMD scope")]
#[inline(always)]
fn clear_group<S: Simd>(
    simd: S,
    ranks: &[u16],
    first: u16,
    levels: &mut [i32],
    dequant: &mut [i32],
) {
    let rank = u16x16::from_slice(simd, ranks).cast_signed();
    let (lo, hi) = rank.simd_lt(first as i16).to_vector().widen();
    let mask = lo.combine(hi);
    (i32x16::from_slice(simd, levels) & mask).store_slice(levels);
    (i32x16::from_slice(simd, dequant) & mask).store_slice(dequant);
}

/// Keep the one-pack case in the baseline scope. On a square block
/// the row and column scans are their own inverses.
#[expect(clippy::inline_always, reason = "avoid a call on the 4×4 cutoff path")]
#[inline(always)]
pub(super) fn clear(
    backend: SimdBackend,
    block: &RdoqBlock<'_>,
    scan: &[u16],
    discard: core::ops::Range<usize>,
    levels: &mut [i32],
    dequant: &mut [i32],
) -> Result<(), KernelError> {
    if levels.len() == 16 && dequant.len() == 16 {
        if discard.start == 0 {
            levels[..16].fill(0);
            dequant[..16].fill(0);
        } else {
            let ranks = if tx_class(block.tx_type as usize) == TransformClass::TwoD {
                &RANKS[..16]
            } else {
                scan
            };
            crate::kernels::encode_simd!(None, simd =>
                clear_group(simd, ranks, discard.start as u16, levels, dequant)
            );
        }
    } else if discard.start == 0 {
        levels.fill(0);
        dequant.fill(0);
    } else {
        return clear_tail(backend, block, scan, discard, levels, dequant);
    }
    Ok(())
}

/// Quantization left both buffers zero beyond the original EOB, and the
/// reverse walk never visits that suffix. Each 16-coefficient raster group
/// is a rectangle, so the first and last ranks bound all ranks in it.
#[inline(never)]
fn clear_tail(
    backend: SimdBackend,
    block: &RdoqBlock<'_>,
    scan: &[u16],
    discard: core::ops::Range<usize>,
    levels: &mut [i32],
    dequant: &mut [i32],
) -> Result<(), KernelError> {
    if tx_class(block.tx_type as usize) == TransformClass::Vertical {
        levels[discard.clone()].fill(0);
        dequant[discard].fill(0);
    } else if discard.len() == 1 {
        let pos = usize::from(scan[discard.start]);
        (levels[pos], dequant[pos]) = (0, 0);
    } else {
        let size = (1 << block.log2_width, 1 << block.log2_height);
        let ranks = positions(size, block.tx_type, scan).map_err(|_| shape_error(block))?;
        let (first, end) = (discard.start as u16, discard.end as u16);
        let chunks = ranks.as_chunks::<16>().0;
        let l = levels.as_chunks_mut::<16>().0;
        let d = dequant.as_chunks_mut::<16>().0;
        crate::kernels::encode_simd!(Some(backend), simd => {
            for ((ranks, levels), dequant) in chunks.iter().zip(l).zip(d) {
                if ranks[15] < first || ranks[0] >= end {
                    continue;
                }
                clear_group(simd, ranks, first, levels, dequant);
            }
        });
    }
    Ok(())
}
