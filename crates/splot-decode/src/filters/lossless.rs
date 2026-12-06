// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Lossless block masks shared by final in-loop filters.

use splot_recon::PlaneId;

use crate::filters::deblock::DeblockBlock;

const MI_SIZE: usize = 4;
/// The MI side of a CDEF 8x8 block.
const CDEF_BLOCK_MI: usize = 2;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LosslessBlockGrid {
    mi_rows: usize,
    mi_cols: usize,
    luma: Vec<bool>,
    /// Shared by U and V, whose records are one list.
    chroma: Vec<bool>,
}

impl LosslessBlockGrid {
    #[cfg(test)]
    pub(crate) fn from_deblock_blocks(
        mi_rows: usize,
        mi_cols: usize,
        luma_blocks: &[DeblockBlock],
        chroma_blocks: &[DeblockBlock],
    ) -> Result<Self, LosslessGridError> {
        Self::from_deblock_blocks_reusing(
            (mi_rows, mi_cols),
            luma_blocks,
            chroma_blocks,
            Default::default(),
        )
    }

    /// Allocates an empty grid sized to `(mi_rows, mi_cols)`, reusing the
    /// storage of `[luma, chroma]`.
    pub(crate) fn new_reusing(
        (mi_rows, mi_cols): (usize, usize),
        [luma, chroma]: [Vec<bool>; 2],
    ) -> Result<Self, LosslessGridError> {
        Ok(Self {
            mi_rows,
            mi_cols,
            luma: allocate_cells(mi_rows, mi_cols, luma, PlaneId::Y)?,
            chroma: allocate_cells(mi_rows, mi_cols, chroma, PlaneId::U)?,
        })
    }

    /// The grid of `luma_blocks` and `chroma_blocks`, laid out in the
    /// storage of `[luma, chroma]`.
    pub(crate) fn from_deblock_blocks_reusing(
        (mi_rows, mi_cols): (usize, usize),
        luma_blocks: &[DeblockBlock],
        chroma_blocks: &[DeblockBlock],
        cells: [Vec<bool>; 2],
    ) -> Result<Self, LosslessGridError> {
        let mut grid = Self::new_reusing((mi_rows, mi_cols), cells)?;
        grid.paint_luma(luma_blocks);
        grid.paint_chroma(chroma_blocks);
        Ok(grid)
    }

    /// Marks cells covered by lossless luma `blocks`.
    pub(crate) fn paint_luma(&mut self, blocks: &[DeblockBlock]) {
        paint_lossless_cells(&mut self.luma, self.mi_rows, self.mi_cols, blocks);
    }

    /// Marks cells covered by lossless chroma `blocks`.
    pub(crate) fn paint_chroma(&mut self, blocks: &[DeblockBlock]) {
        paint_lossless_cells(&mut self.chroma, self.mi_rows, self.mi_cols, blocks);
    }

    pub(crate) fn into_cells(self) -> [Vec<bool>; 2] {
        [self.luma, self.chroma]
    }

    #[inline]
    pub(crate) fn cdef_luma_lossless(&self, mi_row: usize, mi_col: usize) -> bool {
        any_cells(&self.luma, self.mi_rows, self.mi_cols, mi_row, mi_col)
    }

    /// Whether the 8x8 block at `(mi_row, mi_col)` has a lossless chroma
    /// cell, in U and V alike, whose records are one list.
    #[inline]
    pub(crate) fn cdef_chroma_lossless(&self, mi_row: usize, mi_col: usize) -> bool {
        any_cells(&self.chroma, self.mi_rows, self.mi_cols, mi_row, mi_col)
    }

    pub(crate) fn plane_sample_lossless(
        &self,
        plane_id: PlaneId,
        x: usize,
        y: usize,
        sub_x: usize,
        sub_y: usize,
    ) -> bool {
        let luma_x = x.checked_shl(sub_x as u32).unwrap_or(usize::MAX);
        let luma_y = y.checked_shl(sub_y as u32).unwrap_or(usize::MAX);
        let mi_col = luma_x / MI_SIZE;
        let mi_row = luma_y / MI_SIZE;
        cell(
            self.cells(plane_id),
            self.mi_rows,
            self.mi_cols,
            mi_row,
            mi_col,
        )
    }

    fn cells(&self, plane_id: PlaneId) -> &[bool] {
        if plane_id == PlaneId::Y {
            &self.luma
        } else {
            &self.chroma
        }
    }
}

fn allocate_cells(
    mi_rows: usize,
    mi_cols: usize,
    mut cells: Vec<bool>,
    plane: PlaneId,
) -> Result<Vec<bool>, LosslessGridError> {
    let count = mi_rows
        .checked_mul(mi_cols)
        .ok_or(LosslessGridError::Geometry)?;
    cells.clear();
    cells
        .try_reserve_exact(count)
        .map_err(|_| LosslessGridError::Allocation(plane))?;
    cells.resize(count, false);
    Ok(cells)
}

fn paint_lossless_cells(
    cells: &mut [bool],
    mi_rows: usize,
    mi_cols: usize,
    blocks: &[DeblockBlock],
) {
    for block in blocks {
        if !block.lossless {
            continue;
        }
        let (r, c) = (block.r as usize, block.c as usize);
        let row_end = r.saturating_add(block.n4h as usize).min(mi_rows);
        let col_end = c.saturating_add(block.n4w as usize).min(mi_cols);
        for row in r.min(mi_rows)..row_end {
            let base = row * mi_cols;
            if let Some(span) = cells.get_mut(base + c.min(mi_cols)..base + col_end) {
                span.fill(true);
            }
        }
    }
}

/// Whether any cell of the 8x8 block at `(row, col)`, clipped to the grid,
/// is lossless.
fn any_cells(cells: &[bool], mi_rows: usize, mi_cols: usize, row: usize, col: usize) -> bool {
    let row_end = row.saturating_add(CDEF_BLOCK_MI).min(mi_rows);
    let col_end = col.saturating_add(CDEF_BLOCK_MI).min(mi_cols);
    for rr in row..row_end {
        for cc in col..col_end {
            if cell(cells, mi_rows, mi_cols, rr, cc) {
                return true;
            }
        }
    }
    false
}

fn cell(cells: &[bool], mi_rows: usize, mi_cols: usize, row: usize, col: usize) -> bool {
    if row >= mi_rows || col >= mi_cols {
        return false;
    }
    cells
        .get(row.saturating_mul(mi_cols).saturating_add(col))
        .copied()
        .unwrap_or(false)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum LosslessGridError {
    #[error("lossless grid geometry is inconsistent")]
    Geometry,
    #[error("lossless grid storage could not be reserved")]
    Allocation(splot_recon::PlaneId),
}

#[cfg(test)]
#[path = "lossless_tests.rs"]
mod tests;
