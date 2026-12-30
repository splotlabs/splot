// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! § 7.20.4 `get_tx_skip` sums of the 6x6 windows of a classification grid.

use fearless_simd::{Simd, SimdBase, SimdInt, mask8x16, prelude::*, u8x16, u8x32, u8x64};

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

#[cfg(target_arch = "x86_64")]
#[inline]
pub(super) fn wide_rows_token(
    backend: SimdBackend,
    stride: usize,
    rows: usize,
) -> Option<fearless_simd::Avx512> {
    if rows > 2 && matches!(stride, 64 | 128) {
        backend.avx512_token()
    } else {
        None
    }
}

pub(super) fn window_sums<'b, 'g>(
    backend: SimdBackend,
    params: &PcWienerClassifyParams,
    cell_cols: usize,
    cell_rows: usize,
    tx_skip: &mut impl FnMut(PcWienerTxSkipRun) -> Result<&'g [u8]>,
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
    let y0 = coordinate_add(params.y, -PC_WIENER_LEAD, "PC-Wiener tx-skip y")?;
    let y_end = coordinate_add(y0, bound(4 * cell_rows + 1)?, "PC-Wiener tx-skip y")?;
    let [first_y, last_y] = [y0, y_end].map(|row_y: isize| {
        (row_y.clamp(stripe[0], stripe[1]) as usize).clamp(params.tile_start_y, params.tile_end_y)
    });
    let first_row = first_y >> 2;
    let row_count = (last_y >> 2) - first_row + 1;
    let pre = usize::from(col == first);
    let aligned = pre == 1 && len >= stride;
    let stream = aligned
        && y0 & 3 == 3
        && (y0 >> 2) == first_row as isize - 1
        && row_count == cell_rows
        && matches!(stride, 16 | 32 | 48 | 64 | 96 | 128);
    let padded = stride + 2;
    let scratch_len = if stream {
        0
    } else {
        padded + LANES + row_count * stride
    };
    let total = scratch_len + cell_rows * stride;
    if buffer.len() < total {
        buffer
            .try_reserve(total - buffer.len())
            .map_err(|_| crate::error::alloc_err(crate::PlaneId::Y, "PC-Wiener tx-skip sums"))?;
        buffer.resize(total, 0);
    } else {
        buffer.truncate(total);
    }
    let (scratch, sums) = buffer.split_at_mut(scratch_len);
    let mut read = |index: usize| -> Result<&'g [u8]> {
        let row = first_row + index;
        let run = PcWienerTxSkipRun {
            x: (4 * col as usize).max(params.block_start_x),
            y: (4 * row).max(first_y),
            row,
            col: col as usize,
            len,
        };
        let cells = tx_skip(run)?;
        cells
            .get(..len)
            .ok_or(crate::error::len_err(len, cells.len()))
    };

    if stream {
        #[cfg(target_arch = "x86_64")]
        if let Some(s) = wide_rows_token(backend, stride, row_count) {
            s.vectorize(
                #[inline(always)]
                || match stride {
                    64 => stream_rows::<_, u8x64<_>, 1, 5>(s, &mut read, sums),
                    _ => stream_rows::<_, u8x64<_>, 2, 3>(s, &mut read, sums),
                },
            )?;
            return Ok(sums);
        }
        splot_core::with_simd!(backend, simd => match stride {
            16 => stream_rows::<_, u8x16<_>, 1, 1>(simd, &mut read, sums),
            32 => stream_rows::<_, u8x32<_>, 1, 3>(simd, &mut read, sums),
            48 => stream_rows::<_, u8x16<_>, 3, 1>(simd, &mut read, sums),
            64 => stream_rows::<_, u8x64<_>, 1, 1>(simd, &mut read, sums),
            96 => stream_rows::<_, u8x32<_>, 3, 1>(simd, &mut read, sums),
            _ => stream_rows::<_, u8x64<_>, 2, 1>(simd, &mut read, sums),
        })?;
        return Ok(sums);
    }
    let take = len.min(padded - pre);
    let (clipped, column_sums) = scratch.split_at_mut(padded + LANES);
    splot_core::with_simd!(backend, simd => {
        const IOTA: [u8; LANES] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let last = u8x16::splat(simd, BLOCK_CELLS - 1);
        let lanes = (u8x16::from_slice(simd, &IOTA) + u8x16::splat(simd, first as u8)) & last;
        let edges = [lanes.simd_eq(u8x16::splat(simd, 0)), lanes.simd_eq(last)];
        for (index, sums_row) in column_sums.chunks_exact_mut(stride).enumerate() {
            let cells = read(index)?;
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
        let dst = sums.as_chunks_mut::<LANES>().0;
        let mut vertical = core::convert::identity(
            #[inline(always)]
            |row_stride: usize| {
                let base = (y0 >> 2) - first_row as isize;
                let source = |index: isize| {
                    let start = index.clamp(0, row_count as isize - 1) as usize * row_stride;
                    &rows[start..][..row_stride]
                };
                let mut above = source(base);
                let mut middle = source(base + 1);
                for (r, out) in dst.chunks_exact_mut(row_stride).enumerate() {
                    let below = source(base + r as isize + 2);
                    let triplet = [above, middle, below];
                    match y0 & 3 {
                        0 => add_rows::<_, 4, 2, 0>(simd, triplet, out),
                        1 => add_rows::<_, 3, 3, 0>(simd, triplet, out),
                        2 => add_rows::<_, 2, 4, 0>(simd, triplet, out),
                        _ => add_rows::<_, 1, 4, 1>(simd, triplet, out),
                    }
                    (above, middle) = (middle, below);
                }
            },
        );
        match stride {
            LANES => vertical(1),
            32 => vertical(2),
            _ => vertical(stride / LANES),
        }
        Result::Ok(())
    })?;
    Ok(sums)
}

#[inline]
fn replicate_run<S: Simd>(simd: S, clipped: &mut [u8], pre: usize, cells: &[u8]) {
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
fn horizontal<S: Simd, V: SimdInt<S, Element = u8, ByteVector = V>>(center: V) -> V {
    let left = center
        .slide_within_blocks::<1>(center)
        .slide_within_blocks::<15>(center);
    let right = center.slide_within_blocks::<1>(center.slide_within_blocks::<15>(center));
    left + right + (center + center) + (center + center)
}

/// Filter complete rows in one pass. Each output combines three horizontal sums.
/// Read up to `BATCH` rows together so the common 16-row grid needs no partial
/// batch after the first row. Replicate the first and last sums at the edges.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn stream_rows<
    'g,
    S: Simd,
    V: SimdInt<S, Element = u8, ByteVector = V>,
    const GROUPS: usize,
    const BATCH: usize,
>(
    simd: S,
    read: &mut impl FnMut(usize) -> Result<&'g [u8]>,
    sums: &mut [u8],
) -> Result<()> {
    let mut rows = sums.chunks_exact_mut(GROUPS * V::LEN);
    let Some(last) = rows.next_back() else {
        return Ok(());
    };
    let offset = |k: usize| k * V::LEN;
    let mut checked = core::convert::identity(
        #[inline(always)]
        |i: usize| -> Result<[V; GROUPS]> {
            let cells = read(i)?;
            let mut invalid = false;
            let mut row = [V::splat(simd, 0); GROUPS];
            for k in 0..GROUPS {
                let center = V::from_slice(simd, &cells[offset(k)..][..V::LEN]);
                invalid |= center.simd_gt(V::splat(simd, 1)).to_bitmask() != 0;
                row[k] = horizontal::<S, _>(center);
            }
            if invalid {
                return Err(crate::error::param_err("PC-Wiener tx_skip"));
            }
            Ok(row)
        },
    );
    let mut middle = checked(0)?;
    let mut above = middle;
    let mut next = 1;
    let mut emit = core::convert::identity(
        #[inline(always)]
        |out: &mut [u8], below: [V; GROUPS]| {
            for k in 0..GROUPS {
                (above[k] + below[k] + (middle[k] + middle[k]) + (middle[k] + middle[k]))
                    .store_slice(&mut out[offset(k)..][..V::LEN]);
            }
            above = middle;
            middle = below;
        },
    );
    while BATCH > 1 && rows.len() >= BATCH {
        let mut group = [[V::splat(simd, 0); GROUPS]; BATCH];
        for row in &mut group {
            *row = checked(next)?;
            next += 1;
        }
        for (below, out) in group.into_iter().zip(&mut rows) {
            emit(out, below);
        }
    }
    for out in rows {
        emit(out, checked(next)?);
        next += 1;
    }
    for k in 0..GROUPS {
        (above[k] + middle[k] + (middle[k] + middle[k]) + (middle[k] + middle[k]))
            .store_slice(&mut last[offset(k)..][..V::LEN]);
    }
    Ok(())
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn aligned_row<S: Simd>(simd: S, cells: &[u8], out_row: &mut [u8]) -> bool {
    let mut any = u8x16::splat(simd, 0);
    for (src, out) in cells
        .chunks_exact(LANES)
        .zip(out_row.chunks_exact_mut(LANES))
    {
        let center = u8x16::from_slice(simd, src);
        any |= center;
        horizontal::<S, _>(center).store_slice(out);
    }
    any.simd_gt(u8x16::splat(simd, 1)).to_bitmask() != 0
}

#[inline]
fn column_row<S: Simd>(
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

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn add_rows<S: Simd, const W0: u8, const W1: u8, const W2: u8>(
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
