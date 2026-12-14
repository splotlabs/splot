// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::facts::PlaneFacts;
use super::{DeblockBlock, DeblockError};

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

const fn record(cell: u32) -> usize {
    (cell as usize).wrapping_sub(1)
}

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
}

#[derive(Default)]
pub(crate) struct DeblockGridStorage {
    pub(super) cells: Vec<MiCell>,
    pub(super) chroma: Vec<MiCell>,
    pub(super) facts: [PlaneFacts; 2],
    pub(super) edges: [super::edges::PassEdges; 2],
}

impl DeblockGridStorage {
    pub(crate) fn has_storage(&self) -> bool {
        self.cells.capacity() != 0
            || self.chroma.capacity() != 0
            || self.facts.iter().any(PlaneFacts::has_storage)
            || self.edges.iter().any(super::edges::PassEdges::has_storage)
    }

    pub(crate) fn init_direct_facts(
        &mut self,
        mi_rows: usize,
        mi_cols: usize,
        luma_active: bool,
        chroma_sub: Option<(usize, usize)>,
    ) -> Result<(), DeblockError> {
        if luma_active {
            self.facts[0].reset((mi_rows, mi_cols), splot_recon::PlaneId::Y)?;
        }
        if let Some((sub_x, sub_y)) = chroma_sub {
            self.facts[1].reset(
                (shr_ceil(mi_rows, sub_y), shr_ceil(mi_cols, sub_x)),
                splot_recon::PlaneId::U,
            )?;
        }
        Ok(())
    }

    pub(crate) fn paint_direct_facts(
        &mut self,
        extent: (usize, usize),
        luma_active: bool,
        chroma_sub: Option<(usize, usize)>,
        blocks: &[DeblockBlock],
        chroma_blocks: &[DeblockBlock],
    ) {
        if luma_active {
            self.facts[0].paint_records(blocks, extent, (0, 0));
        }
        if let Some(sub) = chroma_sub {
            self.facts[1].paint_records(chroma_blocks, extent, sub);
        }
    }
}

pub(super) const fn shr_ceil(value: usize, shift: usize) -> usize {
    (value + ((1usize << shift) - 1)) >> shift
}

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

    pub(super) fn reset(&mut self, mi_rows: usize) -> Result<(), DeblockError> {
        let cell_rows = shr_ceil(mi_rows, self.sub_y);
        let len = cell_rows
            .checked_mul(self.cell_cols)
            .ok_or(DeblockError::Workspace)?;
        reset(&mut self.cells, len, MiCell::default(), self.plane)
    }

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
