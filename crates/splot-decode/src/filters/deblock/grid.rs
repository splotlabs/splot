// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::facts::PlaneFacts;
use super::{DeblockBlock, DeblockError};

gen_structs! {
    #[derive(Default)]
    pub(crate) struct DeblockGridStorage { pub(super) facts: [PlaneFacts; 2], pub(super) edges: [super::edges::PassEdges; 2] }
}

def_fns! {
    pub(super) fn reset[T: Copy](cells: &mut Vec<T>, len: usize, fill: T, plane: splot_recon::PlaneId) -> Result<(), DeblockError> => {
        cells.clear();
        resize(cells, len, fill, plane)
    };
    pub(super) fn resize[T: Copy](cells: &mut Vec<T>, len: usize, fill: T, plane: splot_recon::PlaneId) -> Result<(), DeblockError> => {
        cells.truncate(len);
        cells.try_reserve_exact(len - cells.len()).map_err(|_| DeblockError::Allocation { plane, context: "deblock MI grid" })?;
        cells.resize(len, fill);
        Ok(())
    };
    pub(super) const fn shr_ceil(value: usize, shift: usize) -> usize => (value + ((1usize << shift) - 1)) >> shift;
    pub(super) fn block_cells(block: &DeblockBlock, (mi_rows, mi_cols): (usize, usize), (sub_x, sub_y): (usize, usize)) -> [core::ops::Range<usize>; 2] => {
        let (r, c) = (block.r as usize, block.c as usize);
        let (row_end, col_end) = (r.saturating_add(block.n4h as usize).min(mi_rows), c.saturating_add(block.n4w as usize).min(mi_cols));
        [(r >> sub_y)..shr_ceil(row_end, sub_y), (c.min(col_end) >> sub_x)..shr_ceil(col_end, sub_x)]
    };
}

impl DeblockGridStorage {
    def_fns! {
        pub(crate) fn has_storage(&self) -> bool =>
            self.facts.iter().any(PlaneFacts::has_storage) || self.edges.iter().any(super::edges::PassEdges::has_storage);
        pub(crate) fn init_direct_facts(&mut self, mi_rows: usize, mi_cols: usize, luma_active: bool, chroma_sub: Option<(usize, usize)>) -> Result<(), DeblockError> => {
            if luma_active { self.facts[0].reset((mi_rows, mi_cols), splot_recon::PlaneId::Y)?; }
            if let Some((sub_x, sub_y)) = chroma_sub { self.facts[1].reset((shr_ceil(mi_rows, sub_y), shr_ceil(mi_cols, sub_x)), splot_recon::PlaneId::U)?; }
            Ok(())
        };
        pub(crate) fn paint_direct_facts(&mut self, extent: (usize, usize), luma_active: bool, chroma_sub: Option<(usize, usize)>, blocks: &[DeblockBlock], chroma_blocks: &[DeblockBlock]) => {
            if luma_active { self.facts[0].paint_records(blocks, extent, (0, 0), false); }
            if let Some(sub) = chroma_sub { self.facts[1].paint_records(chroma_blocks, extent, sub, false); }
        };
    }
}
