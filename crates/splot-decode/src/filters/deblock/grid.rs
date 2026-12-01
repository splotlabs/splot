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

/// One plane's mode-info record grid (luma or subsampled chroma), lazily
/// allocated only when sub-PU edge decisions are active.
pub(super) struct MiGridStorage {
    pub(super) cell_cols: usize,
    pub(super) sub_x: usize,
    pub(super) sub_y: usize,
    plane: splot_recon::PlaneId,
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
    #[inline]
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
        let start = cell_row.saturating_mul(grid.cell_cols);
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
            cell_cols: shr_ceil(mi_cols, sub_x),
            sub_x,
            sub_y,
            plane,
            cells: core::mem::take(storage),
        }
    }

    #[cfg(test)]
    pub(super) fn from_cells(mi_cols: usize, cells: Vec<MiCell>) -> Self {
        Self {
            cell_cols: mi_cols,
            sub_x: 0,
            sub_y: 0,
            plane: splot_recon::PlaneId::Y,
            cells,
        }
    }

    /// Marks every cell of a `mi_rows`-row frame empty.
    pub(super) fn reset(&mut self, mi_rows: usize) -> Result<(), DeblockError> {
        let cell_rows = shr_ceil(mi_rows, self.sub_y);
        let len = cell_rows
            .checked_mul(self.cell_cols)
            .ok_or(DeblockError::Workspace)?;
        reset(&mut self.cells, len, MiCell::default(), self.plane)
    }

    /// Lays `records` from record index `first` out over the plane grid.
    pub(super) fn fill(
        &mut self,
        extent: (usize, usize),
        records: &[DeblockBlock],
        first: usize,
    ) -> Result<(), DeblockError> {
        if records.is_empty() {
            return Ok(());
        }
        match (self.sub_x, self.sub_y) {
            (0, 0) => self.fill_subsampled(extent, records, first, (0, 0)),
            (1, 1) => self.fill_subsampled(extent, records, first, (1, 1)),
            (1, 0) => self.fill_subsampled(extent, records, first, (1, 0)),
            sub => self.fill_subsampled(extent, records, first, sub),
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
        sub: (usize, usize),
    ) -> Result<(), DeblockError> {
        let cols = self.cell_cols;
        for (offset, block) in records.iter().enumerate() {
            let [rows, columns] = block_cells(block, extent, sub);
            if rows.is_empty() || columns.is_empty() {
                continue;
            }
            let mark = MiCell {
                base: mi_block_index(first + offset)? + 1,
            };
            let mut at = rows.start * cols + columns.start;
            let width = columns.len();
            for _ in rows {
                if let Some(span) = self.cells.get_mut(at..at + width) {
                    span.fill(mark);
                }
                at += cols;
            }
        }
        Ok(())
    }
}

fn mi_block_index(index: usize) -> Result<u32, DeblockError> {
    let index = u32::try_from(index).map_err(|_| DeblockError::Workspace)?;
    if index == u32::MAX {
        return Err(DeblockError::Workspace);
    }
    Ok(index)
}
