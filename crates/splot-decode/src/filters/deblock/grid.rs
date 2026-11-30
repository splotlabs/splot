// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::facts::PlaneFacts;
use super::{DeblockBlock, DeblockError};

/// A cell holds its record index plus one, so that an empty cell is zero.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(super) struct MiCell {
    pub(super) base: u32,
}

pub(super) fn reset<T: Copy>(
    cells: &mut Vec<T>,
    len: usize,
    fill: T,
    plane: splot_recon::PlaneId,
) -> Result<(), DeblockError> {
    cells.clear();
    resize(cells, len, fill, plane)
}

/// Sizes `cells` to `len`, keeping the values of the cells it already had.
pub(super) fn resize<T: Copy>(
    cells: &mut Vec<T>,
    len: usize,
    fill: T,
    plane: splot_recon::PlaneId,
) -> Result<(), DeblockError> {
    cells.truncate(len);
    cells
        .try_reserve_exact(len - cells.len())
        .map_err(|_| DeblockError::Allocation {
            plane,
            context: "deblock MI grid",
        })?;
    cells.resize(len, fill);
    Ok(())
}

/// The record a cell value names; an empty cell names none.
const fn record(cell: u32) -> usize {
    (cell as usize).wrapping_sub(1)
}

/// One plane's mode-info record ring (luma or subsampled chroma), lazily
/// allocated only when sub-PU edge decisions are active.
pub(super) struct MiGridStorage {
    pub(super) cell_cols: usize,
    pub(super) sub_x: usize,
    pub(super) sub_y: usize,
    plane: splot_recon::PlaneId,
    pub(super) ring_rows: usize,
    row_mask: usize,
    pub(super) valid_start: usize,
    pub(super) valid_end: usize,
    pub(super) cells: Vec<MiCell>,
}

pub(super) struct MiGrid<'a> {
    pub(super) base: &'a MiGridStorage,
    pub(super) chroma: Option<&'a MiGridStorage>,
    pub(super) base_blocks: &'a [DeblockBlock],
    pub(super) overlay_blocks: &'a [DeblockBlock],
    /// The plane's cell facts, which the edge decisions of a frame without
    /// sub-PU edges read instead of the records.
    pub(super) facts: Option<&'a PlaneFacts>,
}

impl MiGrid<'_> {
    pub(super) const fn new<'a>(
        base: &'a MiGridStorage,
        chroma: Option<&'a MiGridStorage>,
        base_blocks: &'a [DeblockBlock],
        overlay_blocks: &'a [DeblockBlock],
    ) -> MiGrid<'a> {
        MiGrid {
            base,
            chroma,
            base_blocks,
            overlay_blocks,
            facts: None,
        }
    }

    /// The first `cols` cells of plane `PLANE` along mode-info row `row`.
    pub(super) fn row_cells<const PLANE: usize>(
        &self,
        row: usize,
        cols: usize,
    ) -> Result<&[MiCell], DeblockError> {
        let uncovered = || DeblockError::UncoveredMi { row, col: 0 };
        let (grid, cell_row) = if PLANE == 0 {
            (self.base, row)
        } else {
            let grid = self.chroma.ok_or_else(uncovered)?;
            (grid, row >> grid.sub_y)
        };
        if cell_row < grid.valid_start || cell_row >= grid.valid_end {
            return Err(uncovered());
        }
        let start = (cell_row & grid.row_mask).saturating_mul(grid.cell_cols);
        grid.cells
            .get(start..start.saturating_add(cols))
            .ok_or_else(uncovered)
    }

    /// The record `cell`, at mode-info (`row`, `col`) of plane `PLANE`, names.
    #[expect(clippy::inline_always, reason = "measured deblock hot path")]
    #[inline(always)]
    pub(super) fn record<const PLANE: usize>(
        &self,
        cell: MiCell,
        row: usize,
        col: usize,
    ) -> Result<&DeblockBlock, DeblockError> {
        let blocks = if PLANE == 0 {
            self.base_blocks
        } else {
            self.overlay_blocks
        };
        blocks
            .get(record(cell.base))
            .ok_or(DeblockError::UncoveredMi { row, col })
    }

    /// The record of the cell over mode-info (`row`, `col`).
    #[cfg(test)]
    pub(super) fn cell<const PLANE: usize>(&self, row: usize, col: usize) -> Option<&DeblockBlock> {
        let sub_x = if PLANE == 0 { 0 } else { self.chroma?.sub_x };
        let cells = self.row_cells::<PLANE>(row, (col >> sub_x) + 1).ok()?;
        self.record::<PLANE>(*cells.last()?, row, col).ok()
    }
}

/// The grid vectors one frame's deblock fills.
///
/// They travel on the frame filter records, so the next frame lays its grids
/// out over the ones the last frame left rather than sizing new ones.
#[derive(Default)]
pub(crate) struct DeblockGridStorage {
    pub(super) cells: Vec<MiCell>,
    pub(super) chroma: Vec<MiCell>,
    pub(super) facts: [PlaneFacts; 2],
    pub(super) edges: [super::edges::PassEdges; 2],
}

impl DeblockGridStorage {
    pub(crate) fn capacity_bytes(&self) -> usize {
        (self.cells.capacity() + self.chroma.capacity())
            .saturating_mul(size_of::<MiCell>())
            .saturating_add(self.facts[0].capacity_bytes())
            .saturating_add(self.facts[1].capacity_bytes())
            .saturating_add(self.edges[0].capacity_bytes())
            .saturating_add(self.edges[1].capacity_bytes())
    }
}

/// Ceiling right-shift by `shift` (`0` or `1`) without hardware integer division.
pub(super) const fn shr_ceil(value: usize, shift: usize) -> usize {
    (value + ((1usize << shift) - 1)) >> shift
}

/// The cell rows and columns `block` covers in a grid whose cells are
/// `1 << sub` mode-info units wide and high.
pub(super) fn block_cells(
    block: &DeblockBlock,
    (mi_rows, mi_cols): (usize, usize),
    (sub_x, sub_y): (usize, usize),
) -> [core::ops::Range<usize>; 2] {
    let (r, c) = (block.r as usize, block.c as usize);
    let row_end = r.saturating_add(block.n4h as usize).min(mi_rows);
    let col_end = c.saturating_add(block.n4w as usize).min(mi_cols);
    [
        (r >> sub_y)..shr_ceil(row_end, sub_y),
        (c.min(col_end) >> sub_x)..shr_ceil(col_end, sub_x),
    ]
}

impl MiGridStorage {
    pub(super) fn new(mi_cols: usize, storage: &mut DeblockGridStorage) -> Self {
        Self::with_subsampling(mi_cols, (0, 0), splot_recon::PlaneId::Y, &mut storage.cells)
    }

    pub(super) fn new_chroma(
        mi_cols: usize,
        subsampling: (usize, usize),
        storage: &mut Vec<MiCell>,
    ) -> Self {
        Self::with_subsampling(mi_cols, subsampling, splot_recon::PlaneId::U, storage)
    }

    fn with_subsampling(
        mi_cols: usize,
        (sub_x, sub_y): (usize, usize),
        plane: splot_recon::PlaneId,
        storage: &mut Vec<MiCell>,
    ) -> Self {
        Self {
            cell_cols: mi_cols.div_ceil(1 << sub_x),
            sub_x,
            sub_y,
            plane,
            ring_rows: 0,
            row_mask: usize::MAX,
            valid_start: 0,
            valid_end: 0,
            cells: core::mem::take(storage),
        }
    }

    #[cfg(test)]
    pub(super) fn from_cells(mi_cols: usize, cells: Vec<MiCell>) -> Self {
        let rows = cells.len().checked_div(mi_cols).unwrap_or(0);
        Self {
            cell_cols: mi_cols,
            sub_x: 0,
            sub_y: 0,
            plane: splot_recon::PlaneId::Y,
            ring_rows: rows,
            row_mask: usize::MAX,
            valid_start: 0,
            valid_end: rows,
            cells,
        }
    }

    /// Marks every cell of a `mi_rows`-row frame empty (full-frame mode).
    #[cfg(test)]
    pub(super) fn reset(&mut self, mi_rows: usize) -> Result<(), DeblockError> {
        let cell_rows = mi_rows.div_ceil(1 << self.sub_y);
        let len = cell_rows
            .checked_mul(self.cell_cols)
            .ok_or(DeblockError::Workspace)?;
        self.ring_rows = cell_rows;
        self.row_mask = usize::MAX;
        self.valid_start = 0;
        self.valid_end = cell_rows;
        reset(&mut self.cells, len, MiCell::default(), self.plane)
    }

    /// Sizes the sliding row ring to `ring_rows` (a power of two), initially
    /// empty (`valid_start == valid_end == 0`).
    pub(super) fn reset_ring(&mut self, ring_rows: usize) -> Result<(), DeblockError> {
        if ring_rows == 0 || !ring_rows.is_power_of_two() {
            return Err(DeblockError::Workspace);
        }
        let len = ring_rows
            .checked_mul(self.cell_cols)
            .ok_or(DeblockError::Workspace)?;
        self.ring_rows = ring_rows;
        self.row_mask = ring_rows - 1;
        self.valid_start = 0;
        self.valid_end = 0;
        resize(&mut self.cells, len, MiCell::default(), self.plane)
    }

    /// Retires rows below `new_start`, opens rows up to `new_end` (clearing
    /// their cells to empty), and returns the newly opened cell-row range.
    pub(super) fn advance_window(
        &mut self,
        new_start: usize,
        new_end: usize,
    ) -> Result<core::ops::Range<usize>, DeblockError> {
        let end = new_end.max(self.valid_end);
        let start = new_start.max(self.valid_start).min(end);
        if end.saturating_sub(start) > self.ring_rows {
            return Err(DeblockError::Workspace);
        }
        let clear_start = self.valid_end.max(start);
        for row in clear_start..end {
            let base = (row & self.row_mask) * self.cell_cols;
            if let Some(span) = self.cells.get_mut(base..base + self.cell_cols) {
                span.fill(MiCell::default());
            }
        }
        self.valid_start = start;
        self.valid_end = end;
        Ok(clear_start..end)
    }

    /// Advances `valid_start` to at least `new_start` and clears all remaining
    /// active ring rows for repopulation after record compaction.
    pub(super) fn clear_active(&mut self, new_start: usize) {
        self.valid_start = new_start.max(self.valid_start).min(self.valid_end);
        for row in self.valid_start..self.valid_end {
            let base = (row & self.row_mask) * self.cell_cols;
            if let Some(span) = self.cells.get_mut(base..base + self.cell_cols) {
                span.fill(MiCell::default());
            }
        }
    }

    /// Paints `records` (starting at record index `first`) clipped to
    /// `row_clip` in record order, returning the offset of the first record
    /// extending past `row_clip.end` (or `records.len()`).
    pub(super) fn fill_in_rows(
        &mut self,
        extent: (usize, usize),
        records: &[DeblockBlock],
        first: usize,
        row_clip: core::ops::Range<usize>,
    ) -> Result<usize, DeblockError> {
        if row_clip.is_empty() || records.is_empty() {
            return Ok(records.len());
        }
        match (self.sub_x, self.sub_y) {
            (0, 0) => self.fill_subsampled(extent, records, first, row_clip, (0, 0)),
            (1, 1) => self.fill_subsampled(extent, records, first, row_clip, (1, 1)),
            (1, 0) => self.fill_subsampled(extent, records, first, row_clip, (1, 0)),
            sub => self.fill_subsampled(extent, records, first, row_clip, sub),
        }
    }

    #[expect(
        clippy::inline_always,
        reason = "folds subsampling shifts in MI grid fill"
    )]
    #[inline(always)]
    fn fill_subsampled(
        &mut self,
        extent: (usize, usize),
        records: &[DeblockBlock],
        first: usize,
        row_clip: core::ops::Range<usize>,
        sub: (usize, usize),
    ) -> Result<usize, DeblockError> {
        let mut first_straddle = records.len();
        for (offset, block) in records.iter().enumerate() {
            let [rows, columns] = block_cells(block, extent, sub);
            if rows.end > row_clip.end && first_straddle == records.len() {
                first_straddle = offset;
            }
            let clip_start = rows.start.max(row_clip.start);
            let clip_end = rows.end.min(row_clip.end);
            if clip_start >= clip_end || columns.is_empty() {
                continue;
            }
            let mark = MiCell {
                base: mi_block_index(first + offset)? + 1,
            };
            for row in clip_start..clip_end {
                let base = (row & self.row_mask) * self.cell_cols;
                if let Some(span) = self.cells.get_mut(base + columns.start..base + columns.end) {
                    span.fill(mark);
                }
            }
        }
        Ok(first_straddle)
    }

    /// Lays `records` from record index `first` out over the valid window.
    #[cfg(test)]
    pub(super) fn fill(
        &mut self,
        extent: (usize, usize),
        records: &[DeblockBlock],
        first: usize,
    ) -> Result<(), DeblockError> {
        self.fill_in_rows(extent, records, first, self.valid_start..self.valid_end)
            .map(|_| ())
    }
}

fn mi_block_index(index: usize) -> Result<u32, DeblockError> {
    let index = u32::try_from(index).map_err(|_| DeblockError::Workspace)?;
    if index == u32::MAX {
        return Err(DeblockError::Workspace);
    }
    Ok(index)
}
