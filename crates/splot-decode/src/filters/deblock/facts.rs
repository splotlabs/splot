// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! One plane's § 7.17.2 per-4x4 inputs, painted straight from the deblock
//! records as they arrive: a transform-base key, an info word and the
//! `qindex` of every cell, row-major at a stride padded so that sixteen-lane
//! loads past a row's last cell stay inside the row.

use splot_core::tables::conversion::{TX_HEIGHT_LOG2, TX_WIDTH_LOG2};

use super::grid::{block_cells, reset, resize};
use super::{DeblockBlock, DeblockError, DeblockPredictionUnit, MI_SIZE};
use crate::support::fill_mi_run;

/// Info bits past the § 7.17.4 size codes (`log2 - 1` of `Tx_Width` in bits
/// `0..3`, of `Tx_Height` in bits `3..6`): the cell's record is skipped or
/// lossless, the cell starts its prediction unit's column (`EDGE_V`) or row
/// (`EDGE_H`), and a record covers the cell.
pub(super) const SKIP: u16 = 1 << 6;
pub(super) const LOSSLESS: u16 = 1 << 7;
pub(super) const EDGE_V: u16 = 1 << 8;
pub(super) const EDGE_H: u16 = 1 << 9;
pub(super) const COVERED: u16 = 1 << 10;

/// The § 7.17.2 `TxRowBase`/`TxColBase` pair of a cell as its low eight bits
/// each. Two neighbouring cells lie inside the blocks their bases start, at
/// most 64 mode-info units across, so their bases differ exactly when these
/// keys do.
const fn key(row: u16, col: u16) -> u16 {
    (row & 0xff) << 8 | col & 0xff
}

/// Cells per row of a plane `cols` cells wide: padded so that a sixteen-lane
/// group from any cell of the row stays inside it.
pub(super) const fn padded_stride(cols: usize) -> usize {
    cols.next_multiple_of(16) + 16
}

/// The size codes (`log2 - 1`) of every transform size.
const SIZE_CODES_BY_TX: [u16; TX_WIDTH_LOG2.len()] = {
    let mut codes = [0; TX_WIDTH_LOG2.len()];
    let mut tx = 0;
    while tx < codes.len() {
        codes[tx] = (TX_WIDTH_LOG2[tx] - 1) as u16 | ((TX_HEIGHT_LOG2[tx] - 1) as u16) << 3;
        tx += 1;
    }
    codes
};

/// The size codes of transform `tx`.
fn size_codes(tx: u8) -> u16 {
    SIZE_CODES_BY_TX.get(usize::from(tx)).copied().unwrap_or(0)
}

/// A record's own info bits.
fn block_bits(block: &DeblockBlock) -> u16 {
    let flags = if block.skip { SKIP } else { 0 } | if block.lossless { LOSSLESS } else { 0 };
    flags | COVERED
}

/// The plane sample origin of `prediction`, kept to 16 bits as the cell
/// positions it is compared with.
fn origin(prediction: DeblockPredictionUnit, (sub_x, sub_y): (usize, usize)) -> [usize; 2] {
    let at = |base: u16, sub: usize| usize::from(((base as usize * MI_SIZE) >> sub) as u16);
    [at(prediction.base_c, sub_x), at(prediction.base_r, sub_y)]
}

/// The cell from cell `first` on, along one axis, whose cells start the
/// prediction unit at plane sample `origin` on that axis, if any.
fn edge(origin: usize, first: usize) -> Option<usize> {
    origin
        .is_multiple_of(MI_SIZE)
        .then(|| (origin / MI_SIZE).checked_sub(first))
        .flatten()
}

#[derive(Default)]
pub(crate) struct PlaneFacts {
    pub(super) stride: usize,
    ring_rows: usize,
    row_mask: usize,
    valid_start: usize,
    valid_end: usize,
    pub(super) keys: Vec<u16>,
    pub(super) info: Vec<u16>,
    pub(super) qindex: Vec<u16>,
}

impl PlaneFacts {
    pub(super) fn capacity_bytes(&self) -> usize {
        (self.keys.capacity() + self.info.capacity() + self.qindex.capacity())
            .saturating_mul(size_of::<u16>())
    }

    /// Marks every cell of a `rows` by `cols` plane uncovered (full-frame mode).
    pub(super) fn reset(
        &mut self,
        (rows, cols): (usize, usize),
        plane: splot_recon::PlaneId,
    ) -> Result<(), DeblockError> {
        self.stride = padded_stride(cols);
        self.ring_rows = rows;
        self.row_mask = usize::MAX;
        self.valid_start = 0;
        self.valid_end = rows;
        let len = rows
            .checked_mul(self.stride)
            .ok_or(DeblockError::Workspace)?;
        resize(&mut self.keys, len, 0, plane)?;
        reset(&mut self.info, len, 0, plane)?;
        resize(&mut self.qindex, len, 0, plane)
    }

    /// Sizes the sliding row ring to `ring_rows` (a power of two) by `cols`,
    /// with an initially empty valid window `0..0`.
    pub(super) fn reset_ring(
        &mut self,
        (ring_rows, cols): (usize, usize),
        plane: splot_recon::PlaneId,
    ) -> Result<(), DeblockError> {
        if ring_rows == 0 || !ring_rows.is_power_of_two() {
            return Err(DeblockError::Workspace);
        }
        self.stride = padded_stride(cols);
        self.ring_rows = ring_rows;
        self.row_mask = ring_rows - 1;
        self.valid_start = 0;
        self.valid_end = 0;
        let len = ring_rows
            .checked_mul(self.stride)
            .ok_or(DeblockError::Workspace)?;
        resize(&mut self.keys, len, 0, plane)?;
        resize(&mut self.info, len, 0, plane)?;
        resize(&mut self.qindex, len, 0, plane)
    }

    pub(super) const fn ring_rows(&self) -> usize {
        self.ring_rows
    }

    pub(super) const fn valid_start(&self) -> usize {
        self.valid_start
    }

    pub(super) const fn valid_end(&self) -> usize {
        self.valid_end
    }

    pub(super) const fn valid_rows(&self) -> core::ops::Range<usize> {
        self.valid_start..self.valid_end
    }

    const fn slot(&self, row: usize) -> usize {
        row & self.row_mask
    }

    /// Retires rows below `new_start`, opens newly addressable rows up to
    /// `new_end` (clearing their `info` words to uncovered), and returns the
    /// newly opened cell-row range.
    pub(super) fn advance_window(
        &mut self,
        new_start: usize,
        new_end: usize,
    ) -> Result<core::ops::Range<usize>, DeblockError> {
        let end = new_end.max(self.valid_end);
        let valid_start = new_start.max(self.valid_start).min(end);
        if end.saturating_sub(valid_start) > self.ring_rows {
            return Err(DeblockError::Workspace);
        }
        let old_end = self.valid_end;
        let clear_start = old_end.max(valid_start);
        let clear_count = end - clear_start;
        if clear_count > 0 {
            let stride = self.stride;
            let first_slot = self.slot(clear_start);
            let part1 = clear_count.min(self.ring_rows - first_slot);
            if let Some(cells) = self
                .info
                .get_mut(first_slot * stride..(first_slot + part1) * stride)
            {
                cells.fill(0);
            }
            let part2 = clear_count - part1;
            if part2 > 0
                && let Some(cells) = self.info.get_mut(..part2 * stride)
            {
                cells.fill(0);
            }
        }
        self.valid_start = valid_start;
        self.valid_end = end;
        Ok(clear_start..end)
    }

    /// The keys, info and `qindex` of the `len` cells from column `from` of
    /// cell row `row`.
    #[expect(clippy::inline_always, reason = "measured deblock hot path")]
    #[inline(always)]
    pub(super) fn row(&self, row: usize, from: usize, len: usize) -> Option<[&[u16]; 3]> {
        if row < self.valid_start || row >= self.valid_end {
            return None;
        }
        let start = self.slot(row).checked_mul(self.stride)?.checked_add(from)?;
        let cells = start..start.checked_add(len)?;
        Some([
            self.keys.get(cells.clone())?,
            self.info.get(cells.clone())?,
            self.qindex.get(cells)?,
        ])
    }

    /// Paints `records` over a `mi_rows` by `mi_cols` frame whose cells are
    /// `1 << sub` mode-info units wide and high, in record order, so that a
    /// later record overwrites an earlier one.
    #[cfg(test)]
    pub(super) fn paint_records(
        &mut self,
        records: &[DeblockBlock],
        extent: (usize, usize),
        sub: (usize, usize),
    ) {
        self.paint_records_in_rows(records, extent, sub, self.valid_start..self.valid_end);
    }

    /// Paints `records` clipped to cell-row range `row_clip` in record order,
    /// returning the index of the first record extending past `row_clip.end`
    /// (or `records.len()` when all records finish within `row_clip.end`).
    pub(super) fn paint_records_in_rows(
        &mut self,
        records: &[DeblockBlock],
        extent: (usize, usize),
        sub: (usize, usize),
        row_clip: core::ops::Range<usize>,
    ) -> usize {
        if row_clip.is_empty() || records.is_empty() {
            return records.len();
        }
        match sub {
            (0, 0) => self.paint_subsampled(records, extent, (0, 0), row_clip),
            (1, 1) => self.paint_subsampled(records, extent, (1, 1), row_clip),
            (1, 0) => self.paint_subsampled(records, extent, (1, 0), row_clip),
            sub => self.paint_subsampled(records, extent, sub, row_clip),
        }
    }

    /// Paints a single `block` clipped to cell-row range `row_clip`, returning
    /// whether the block extends past `row_clip.end`.
    #[expect(clippy::inline_always, reason = "folds the subsampling shifts")]
    #[inline(always)]
    fn paint_block_in_rows(
        &mut self,
        block: &DeblockBlock,
        extent: (usize, usize),
        sub: (usize, usize),
        row_clip: core::ops::Range<usize>,
    ) -> bool {
        let [rows, cols] = block_cells(block, extent, sub);
        let extends_past = rows.end > row_clip.end;
        let clip_start = rows.start.max(row_clip.start);
        let clip_end = rows.end.min(row_clip.end);
        if clip_start >= clip_end || cols.is_empty() {
            return extends_past;
        }
        let stride = self.stride;
        let [x, y] = origin(block.prediction, sub);
        let values = [
            key(block.r, block.c),
            block_bits(block) | size_codes(block.tx),
            block.qindex,
        ];
        let edge_col = edge(x, cols.start);
        let edge_row = edge(y, clip_start);
        let first_slot = self.slot(clip_start);
        let count = clip_end - clip_start;
        let width = cols.len();
        if first_slot + count <= self.ring_rows {
            self.paint(
                Rect {
                    at: first_slot * stride + cols.start,
                    rows: count,
                    values,
                    edges: [edge_col, edge_row],
                },
                width,
            );
        } else {
            self.paint_wrapped(
                first_slot,
                cols.start,
                width,
                count,
                self.ring_rows - first_slot,
                values,
                [edge_col, edge_row],
            );
        }
        extends_past
    }

    /// Cold split path for the rare block straddling the ring wrap boundary.
    #[cold]
    #[inline(never)]
    #[expect(
        clippy::too_many_arguments,
        reason = "cold wraparound split preserves register layout of paint_block_in_rows"
    )]
    fn paint_wrapped(
        &mut self,
        first_slot: usize,
        col_start: usize,
        width: usize,
        count: usize,
        part1: usize,
        values: [u16; 3],
        [edge_col, edge_row]: [Option<usize>; 2],
    ) {
        let stride = self.stride;
        let part2 = count - part1;
        self.paint(
            Rect {
                at: first_slot * stride + col_start,
                rows: part1,
                values,
                edges: [edge_col, edge_row.filter(|&row| row < part1)],
            },
            width,
        );
        self.paint(
            Rect {
                at: col_start,
                rows: part2,
                values,
                edges: [edge_col, edge_row.and_then(|row| row.checked_sub(part1))],
            },
            width,
        );
    }

    #[expect(clippy::inline_always, reason = "folds the subsampling shifts")]
    #[inline(always)]
    fn paint_subsampled(
        &mut self,
        records: &[DeblockBlock],
        extent: (usize, usize),
        sub: (usize, usize),
        row_clip: core::ops::Range<usize>,
    ) -> usize {
        let mut first_straddle = records.len();
        for (idx, block) in records.iter().enumerate() {
            if self.paint_block_in_rows(block, extent, sub, row_clip.clone())
                && first_straddle == records.len()
            {
                first_straddle = idx;
            }
        }
        first_straddle
    }

    #[expect(clippy::inline_always, reason = "keeps the rect in registers")]
    #[inline(always)]
    fn paint(&mut self, rect: Rect, width: usize) {
        match width {
            1 => self.fill_rect::<1>(rect),
            2 => self.fill_rect::<2>(rect),
            4 => self.fill_rect::<4>(rect),
            8 => self.fill_rect::<8>(rect),
            16 => self.fill_rect::<16>(rect),
            width => self.fill_rect_any(rect, width),
        }
    }

    /// Writes one record's [`Rect`] of `N` cells per row.
    #[expect(clippy::inline_always, reason = "one fixed-width store per row")]
    #[inline(always)]
    fn fill_rect<const N: usize>(&mut self, rect: Rect) {
        let [key, info, qindex] = rect.values;
        let [edge_col, edge_row] = rect.edges;
        let mut row_info = [info; N];
        if let Some(cell) = edge_col.and_then(|col| row_info.get_mut(col)) {
            *cell |= EDGE_V;
        }
        let (keys, infos, qindexes) =
            (&mut self.keys[..], &mut self.info[..], &mut self.qindex[..]);
        let Some(last) = keys
            .len()
            .min(infos.len())
            .min(qindexes.len())
            .checked_sub(N)
        else {
            return;
        };
        let mut at = rect.at;
        for _ in 0..rect.rows {
            if at > last {
                break;
            }
            keys[at..at + N].copy_from_slice(&[key; N]);
            infos[at..at + N].copy_from_slice(&row_info);
            qindexes[at..at + N].copy_from_slice(&[qindex; N]);
            at += self.stride;
        }
        if let Some(row) = edge_row.filter(|&row| row < rect.rows)
            && let Some(cells) = infos.get_mut(rect.at + row * self.stride..)
            && let Some(cells) = cells.first_chunk_mut::<N>()
            && rect.at + row * self.stride <= last
        {
            for cell in cells {
                *cell |= EDGE_H;
            }
        }
    }

    fn fill_rect_any(&mut self, rect: Rect, width: usize) {
        let [key, info, qindex] = rect.values;
        let [edge_col, edge_row] = rect.edges;
        let mut at = rect.at;
        for row in 0..rect.rows {
            let (Some(keys), Some(infos), Some(qindexes)) = (
                self.keys.get_mut(at..at + width),
                self.info.get_mut(at..at + width),
                self.qindex.get_mut(at..at + width),
            ) else {
                return;
            };
            fill_mi_run(keys, key);
            let edge = if Some(row) == edge_row { EDGE_H } else { 0 };
            fill_mi_run(infos, info | edge);
            fill_mi_run(qindexes, qindex);
            if let Some(cell) = edge_col.and_then(|col| infos.get_mut(col)) {
                *cell |= EDGE_V;
            }
            at += self.stride;
        }
    }
}

/// One record's cells: the first, its row count, the key, info and `qindex`
/// it writes, and the column and row (from its first) that start its
/// prediction unit.
#[derive(Clone, Copy)]
struct Rect {
    at: usize,
    rows: usize,
    values: [u16; 3],
    edges: [Option<usize>; 2],
}
