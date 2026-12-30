// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! § 7.20.4 `get_tx_skip` sums of the 6x6 windows of a classification grid.

use fearless_simd::{SimdBase, mask8x16, prelude::*, u8x16};

use super::{
    PC_WIENER_LEAD, PcWienerClassifyParams, PcWienerTxSkipRun, coordinate_add, usize_to_isize,
};
use crate::Result;
use splot_core::simd::SimdBackend;

const LANES: usize = 16;
const BLOCK_CELLS: u8 = 16;

pub(super) fn sums_stride(cell_cols: usize) -> usize {
    cell_cols.div_ceil(LANES) * LANES
}

pub(super) fn window_sums<'b, 'g>(
    backend: SimdBackend,
    params: &PcWienerClassifyParams,
    cell_cols: usize,
    cell_rows: usize,
    tx_skip: &mut dyn FnMut(PcWienerTxSkipRun) -> Result<&'g [u8]>,
    buffer: &'b mut Vec<u8>,
) -> Result<&'b [u8]> {
    let bound = |value: usize| usize_to_isize(value, "PC-Wiener tx-skip bounds");
    let stride = sums_stride(cell_cols);
    let first = params.x >> 2;
    let [lo, hi] = [
        bound(params.block_start_x >> 2)?,
        bound(params.block_end_x >> 2)?,
    ];
    let col = (first - 1).clamp(lo, hi);
    let last = coordinate_add(first, bound(cell_cols)?, "PC-Wiener tx-skip x")?.clamp(lo, hi);
    let len = (last - col) as usize + 1;
    debug_assert_eq!(params.x & 3, 0);
    let stripe = [
        bound(params.luma_stripe_start_y)?,
        bound(params.luma_stripe_end_y)?,
    ];
    let row_of = |row_y: isize| {
        (row_y.clamp(stripe[0], stripe[1]) as usize).clamp(params.tile_start_y, params.tile_end_y)
    };
    let y0 = coordinate_add(params.y, -PC_WIENER_LEAD, "PC-Wiener tx-skip y")?;
    let y_end = coordinate_add(y0, bound(4 * cell_rows + 1)?, "PC-Wiener tx-skip y")?;
    let first_y = row_of(y0);
    let first_row = first_y >> 2;
    let row_count = (row_of(y_end) >> 2) - first_row + 1;
    let padded = stride + 2;
    let total = padded + LANES + (row_count + cell_rows) * stride;
    buffer
        .try_reserve(total.saturating_sub(buffer.len()))
        .map_err(|_| crate::error::alloc_err(crate::PlaneId::Y, "PC-Wiener tx-skip sums"))?;
    buffer.resize(total, 0);
    let (clipped, rest) = buffer.split_at_mut(padded + LANES);
    let (column_sums, sums) = rest.split_at_mut(row_count * stride);
    let pre = usize::from(col == first);
    let take = len.min(padded - pre);
    let aligned = pre == 1 && len >= stride;
    splot_core::with_simd!(backend, simd => {
        const IOTA: [u8; LANES] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let last = u8x16::splat(simd, BLOCK_CELLS - 1);
        let lanes = (u8x16::from_slice(simd, &IOTA) + u8x16::splat(simd, first as u8)) & last;
        let edges = [lanes.simd_eq(u8x16::splat(simd, 0)), lanes.simd_eq(last)];
        for (index, sums_row) in column_sums.chunks_exact_mut(stride).enumerate() {
            let row = first_row + index;
            let run = PcWienerTxSkipRun {
                x: (4 * col as usize).max(params.block_start_x),
                y: (4 * row).max(first_y),
                row,
                col: col as usize,
                len,
            };
            let cells = tx_skip(run)?;
            let cells = cells
                .get(..len)
                .ok_or(crate::error::len_err(len, cells.len()))?;
            let exceeds = if aligned {
                aligned_row(simd, cells, sums_row)
            } else if pre == 1 && stride == LANES && matches!(len, 4 | 5 | 8 | 9) {
                let mut padded = [cells[len - 1]; LANES];
                if len >= 8 {
                    padded[..8].copy_from_slice(&cells[..8]); // splot-copy-ok: assemble one edge-padded SIMD block
                } else {
                    padded[..4].copy_from_slice(&cells[..4]); // splot-copy-ok: assemble one edge-padded SIMD block
                }
                aligned_row(simd, &padded, sums_row)
            } else {
                replicate_run(simd, clipped, pre, &cells[..take]);
                column_row(simd, clipped, sums_row, edges)
            };
            if exceeds {
                return Err(crate::error::param_err("PC-Wiener tx_skip"));
            }
        }
        let rows = column_sums.as_chunks::<LANES>().0;
        let row_stride = stride / LANES;
        for (cell_row, out) in sums
            .as_chunks_mut::<LANES>()
            .0
            .chunks_exact_mut(row_stride)
            .enumerate()
        {
            let base = (y0 >> 2) - first_row as isize + cell_row as isize;
            let row = |offset: isize| {
                let start = (base + offset).clamp(0, row_count as isize - 1) as usize * row_stride;
                &rows[start..][..row_stride]
            };
            let triplet = [row(0), row(1), row(2)];
            match y0 & 3 {
                0 => add_rows::<_, 4, 2, 0>(simd, triplet, out),
                1 => add_rows::<_, 3, 3, 0>(simd, triplet, out),
                2 => add_rows::<_, 2, 4, 0>(simd, triplet, out),
                _ => add_rows::<_, 1, 4, 1>(simd, triplet, out),
            }
        }
        Result::Ok(())
    })?;
    Ok(sums)
}

#[inline]
fn replicate_run<S: fearless_simd::Simd>(simd: S, clipped: &mut [u8], pre: usize, cells: &[u8]) {
    let (Some(&first), Some(&last)) = (cells.first(), cells.last()) else {
        return;
    };
    let end = pre + cells.len();
    if pre != 0 {
        clipped[0] = first;
    }
    let (run, rest) = clipped.split_at_mut(end);
    if let Some(tail) = cells.last_chunk::<LANES>() {
        for (lanes, out) in cells
            .chunks_exact(LANES)
            .zip(run[pre..].chunks_exact_mut(LANES))
        {
            u8x16::from_slice(simd, lanes).store_slice(out);
        }
        u8x16::from_slice(simd, tail).store_slice(&mut run[end - LANES..]);
    } else {
        run[pre..].copy_from_slice(cells); // splot-copy-ok: short edge-replicated run
    }
    for out in rest.chunks_exact_mut(LANES) {
        u8x16::splat(simd, last).store_slice(out);
    }
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn aligned_row<S: fearless_simd::Simd>(simd: S, cells: &[u8], out_row: &mut [u8]) -> bool {
    let mut any = u8x16::splat(simd, 0);
    for (src, out) in cells
        .chunks_exact(LANES)
        .zip(out_row.chunks_exact_mut(LANES))
    {
        let center = u8x16::from_slice(simd, src);
        let left = simd.slide_u8x16::<15>(simd.slide_u8x16::<1>(center, center), center);
        let right = simd.slide_u8x16::<1>(center, simd.slide_u8x16::<15>(center, center));
        any |= center;
        (left + right + (center + center) + (center + center)).store_slice(out);
    }
    any.simd_gt(u8x16::splat(simd, 1)).to_bitmask() != 0
}

#[inline]
fn column_row<S: fearless_simd::Simd>(
    simd: S,
    clipped: &[u8],
    sums: &mut [u8],
    [block_start, block_end]: [mask8x16<S>; 2],
) -> bool {
    let mut any = u8x16::splat(simd, 0);
    for (c0, out) in (0..).step_by(LANES).zip(sums.chunks_exact_mut(LANES)) {
        let window = &clipped[c0..][..LANES + 2];
        let load = |offset: usize| u8x16::from_slice(simd, &window[offset..offset + LANES]);
        let center = load(1);
        let (left, right) = (
            block_start.select(center, load(0)),
            block_end.select(center, load(2)),
        );
        any |= left | center | right;
        (left + right + (center + center) + (center + center)).store_slice(out);
    }
    any.simd_gt(u8x16::splat(simd, 1)).to_bitmask() != 0
}

#[inline]
fn add_rows<S: fearless_simd::Simd, const W0: u8, const W1: u8, const W2: u8>(
    simd: S,
    [r0, r1, r2]: [&[[u8; LANES]]; 3],
    out: &mut [[u8; LANES]],
) {
    let weigh = |lanes: &[u8; LANES], weight: u8| {
        let row = u8x16::from_slice(simd, lanes);
        (0..weight).fold(u8x16::splat(simd, 0), |sum, _| sum + row)
    };
    for (((out, r0), r1), r2) in out.iter_mut().zip(r0).zip(r1).zip(r2) {
        (weigh(r0, W0) + weigh(r1, W1) + weigh(r2, W2)).store_slice(out);
    }
}
