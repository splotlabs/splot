// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Lossless block masks shared by final in-loop filters.

use splot_recon::PlaneId;

use crate::Result;
use crate::filters::deblock::DeblockBlock;

const MI_SIZE: usize = 4;
const CDEF_BLOCK_MI: usize = 2;
const LUMA_BIT: u8 = 1 << 0;
const CHROMA_BIT: u8 = 1 << 1;

gen_structs! {
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct LosslessBlockGrid { mi_rows: usize, mi_cols: usize, row_offset: usize, cells: Vec<u8> }
}

impl LosslessBlockGrid {
    #[cfg(test)]
    pub(crate) fn from_deblock_blocks(
        mi_rows: usize,
        mi_cols: usize,
        luma_blocks: &[DeblockBlock],
        chroma_blocks: &[DeblockBlock],
    ) -> Result<Self> {
        Self::from_deblock_blocks_reusing(
            (mi_rows, mi_cols),
            luma_blocks,
            chroma_blocks,
            Vec::new(),
        )
    }

    def_fns! {
        pub(crate) fn new_reusing((mi_rows, mi_cols): (usize, usize), mut cells: Vec<u8>) -> Result<Self> => {
            let count = mi_rows.checked_mul(mi_cols).ok_or_else(crate::filters::wienerns_lr::recon::lr_pipeline_state_error)?;
            cells.clear();
            cells.try_reserve_exact(count).map_err(|_| splot_recon::ReconError::WorkspaceAllocationFailed { plane: PlaneId::Y, context: "lossless block grid" })?;
            cells.resize(count, 0);
            Ok(Self { mi_rows, mi_cols, row_offset: 0, cells })
        };
        pub(crate) fn window_slice(&self, row_start: usize, row_end: usize) -> Self => {
            let (s, e) = (row_start.min(self.mi_rows), row_end.min(self.mi_rows));
            let cells = self.cells.get(s * self.mi_cols..e * self.mi_cols).unwrap_or(&[]).to_vec();
            Self { mi_rows: e - s, mi_cols: self.mi_cols, row_offset: s, cells }
        };
        pub(crate) fn from_deblock_blocks_reusing((mi_rows, mi_cols): (usize, usize), luma_blocks: &[DeblockBlock], chroma_blocks: &[DeblockBlock], cells: Vec<u8>) -> Result<Self> => {
            let mut grid = Self::new_reusing((mi_rows, mi_cols), cells)?;
            grid.paint(luma_blocks, chroma_blocks);
            Ok(grid)
        };
        pub(crate) fn paint(&mut self, luma: &[DeblockBlock], chroma: &[DeblockBlock]) => {
            paint_lossless_cells(&mut self.cells, self.mi_rows, self.mi_cols, luma, LUMA_BIT);
            paint_lossless_cells(&mut self.cells, self.mi_rows, self.mi_cols, chroma, CHROMA_BIT);
        };
        pub(crate) fn into_cells(self) -> Vec<u8> => self.cells;
        #[inline]
        pub(crate) fn cdef_planes(&self, mi_row: usize, mi_col: usize) -> (bool, bool) => {
            let mut mask = 0u8;
            for rr in mi_row..mi_row.saturating_add(CDEF_BLOCK_MI).min(self.row_offset + self.mi_rows) {
                if let Some(lr) = rr.checked_sub(self.row_offset) {
                    for cc in mi_col..mi_col.saturating_add(CDEF_BLOCK_MI) { mask |= cell(&self.cells, self.mi_rows, self.mi_cols, lr, cc); }
                }
            }
            (mask & LUMA_BIT != 0, mask & CHROMA_BIT != 0)
        };
        pub(crate) fn plane_sample_lossless(&self, plane_id: PlaneId, x: usize, y: usize, sub_x: usize, sub_y: usize) -> bool => {
            let bit = if plane_id == PlaneId::Y { LUMA_BIT } else { CHROMA_BIT };
            let mi_col = x.checked_shl(sub_x as u32).unwrap_or(usize::MAX) / MI_SIZE;
            let mi_row = y.checked_shl(sub_y as u32).unwrap_or(usize::MAX) / MI_SIZE;
            mi_row.checked_sub(self.row_offset).is_some_and(|lr| cell(&self.cells, self.mi_rows, self.mi_cols, lr, mi_col) & bit != 0)
        };
    }
}

def_fns! {
    fn paint_lossless_cells(cells: &mut [u8], mi_rows: usize, mi_cols: usize, blocks: &[DeblockBlock], bit: u8) => {
        for block in blocks.iter().filter(|b| b.lossless()) {
            let (r, c) = (block.r as usize, block.c as usize);
            let (row_end, col_end) = (r.saturating_add(block.n4h as usize).min(mi_rows), c.saturating_add(block.n4w as usize).min(mi_cols));
            for row in r.min(mi_rows)..row_end {
                let base = row * mi_cols;
                if let Some(span) = cells.get_mut(base + c.min(mi_cols)..base + col_end) {
                    for cell in span { *cell |= bit; }
                }
            }
        }
    };
    #[inline]
    fn cell(cells: &[u8], mi_rows: usize, mi_cols: usize, row: usize, col: usize) -> u8 =>
        if row < mi_rows && col < mi_cols { cells.get(row * mi_cols + col).copied().unwrap_or(0) } else { 0 };
}

#[cfg(test)]
#[path = "lossless_tests.rs"]
mod tests;
