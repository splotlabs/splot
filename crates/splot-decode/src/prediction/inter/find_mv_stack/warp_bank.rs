// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.12.2 warp-parameter bank and the WRL warp-parameter stack.

use splot_recon::IDENTITY_WARP_PARAMS;

use super::{
    LeafRecord, MAX_WARP_REF_CANDIDATES, MvBlockContext, NeighbourMvGrid, RelativeProbe,
    bank_ring_update, generate_points_from_corners, mv_stack_spatial_probes, probed_leaf,
    seed_walk_from_row_above, superblock_of,
};

const WARP_PARAM_BANK_SIZE: usize = 4;
const MAX_WARP_SB_HITS: u8 = 64;
const WARP_BANK_REFS: usize = 7;

pub_structs! {
    /// Per-reference ring buffer of recently used warp parameter models.
    #[derive(Clone, PartialEq, Eq)]
    pub struct WarpParamBank {
        entries: [[[i32; 6]; WARP_PARAM_BANK_SIZE]; WARP_BANK_REFS],
        sizes: [u8; WARP_BANK_REFS], starts: [u8; WARP_BANK_REFS],
        sb_hits: u8, current_sb: Option<(usize, usize)>,
    }
    /// Candidate warp parameter stack for WRL.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct WarpParamStack {
        pub(super) slots: [[i32; 6]; MAX_WARP_REF_CANDIDATES],
        pub(super) num_found: usize,
    }
}

impl Default for WarpParamBank {
    fn default() -> Self {
        Self::new()
    }
}
impl Default for WarpParamStack {
    fn default() -> Self {
        Self::new()
    }
}

impl WarpParamBank {
    fms_fns! {
        /// Creates an empty warp parameter bank.
        pub fn new() -> Self => Self {
            entries: [[IDENTITY_WARP_PARAMS; WARP_PARAM_BANK_SIZE]; WARP_BANK_REFS],
            sizes: [0; WARP_BANK_REFS], starts: [0; WARP_BANK_REFS], sb_hits: 0, current_sb: None,
        };
        pub(crate) fn reset(&mut self) => {
            self.sizes.fill(0); self.starts.fill(0); self.sb_hits = 0; self.current_sb = None;
        };
        /// Updates superblock state for the leaf at `(mi_row, mi_col)`.
        #[inline]
        pub fn reset_for_leaf(&mut self, grid: &NeighbourMvGrid, mi_row: usize, mi_col: usize, sb_size4: usize) => {
            let sb = superblock_of(mi_row, mi_col, sb_size4);
            if self.current_sb != Some(sb) { self.enter_superblock(grid, sb, sb_size4); }
        };
        fn enter_superblock(&mut self, grid: &NeighbourMvGrid, sb: (usize, usize), sb_size4: usize) => {
            let new_row = self.current_sb.is_none_or(|(r, _)| r != sb.0);
            (self.current_sb, self.sb_hits) = (Some(sb), 0);
            if new_row { self.sizes = [0; WARP_BANK_REFS]; self.starts = [0; WARP_BANK_REFS]; }
            seed_walk_from_row_above(grid, sb.0 * sb_size4, sb.1 * sb_size4, sb_size4, |cell| {
                if cell.flags.is_warp() && let Some(params) = cell.motion.warp_params() {
                    self.update(cell.flags.ref_frame0(), params);
                }
            });
        };
        pub(crate) fn update(&mut self, ref_frame0: i8, params: [i32; 6]) => {
            if self.sb_hits >= MAX_WARP_SB_HITS { return; }
            self.sb_hits += 1;
            let Some(idx) = usize::try_from(ref_frame0).ok().filter(|&i| i < WARP_BANK_REFS) else { return; };
            bank_ring_update(&mut self.entries[idx], &mut self.sizes[idx], &mut self.starts[idx], params, |c| c[2..6] == params[2..6]);
        };
        pub(super) fn fill(&self, ref_frame0: i8, warp: &mut WarpParamStack) => {
            let Some(idx) = usize::try_from(ref_frame0).ok().filter(|&i| i < WARP_BANK_REFS) else { return; };
            let (count, start) = (usize::from(self.sizes[idx]), usize::from(self.starts[idx]));
            for i in (0..count).rev() { warp.insert(self.entries[idx][(start + i) % WARP_PARAM_BANK_SIZE]); }
        };
        pub(crate) fn find_candidate(&self, grid: &NeighbourMvGrid, block: &MvBlockContext, global: [i32; 6], index: usize) -> [i32; 6] => {
            if index >= MAX_WARP_REF_CANDIDATES { return IDENTITY_WARP_PARAMS; }
            let mut warp = WarpParamStack::new();
            generate_points_from_corners(grid, block, &mut warp);
            if warp.num_found > index { return warp.slots[index]; }
            let (origin, (rows, cols, enabled)) = (grid.probe_origin(block), mv_stack_spatial_probes(block));
            for i in (0..9).filter(|i| enabled >> i & 1 != 0) {
                if let Some(leaf) = probed_leaf(grid, block, origin, RelativeProbe::new(rows[i], cols[i]), i >= 7) {
                    warp.insert_neighbour(block.ref_frame0, grid, leaf);
                    if warp.num_found > index { return warp.slots[index]; }
                }
            }
            self.fill(block.ref_frame0, &mut warp);
            warp.insert(global);
            warp.slots[index]
        };
    }
}

impl WarpParamStack {
    fms_fns! {
        /// Creates an empty warp parameter stack.
        pub fn new() -> Self => Self { slots: [IDENTITY_WARP_PARAMS; MAX_WARP_REF_CANDIDATES], num_found: 0 };
        pub(super) fn insert(&mut self, params: [i32; 6]) => {
            if self.num_found < MAX_WARP_REF_CANDIDATES { self.slots[self.num_found] = params; self.num_found += 1; }
        };
        pub(super) fn insert_neighbour(&mut self, reference: i8, grid: &NeighbourMvGrid, leaf: &LeafRecord) => {
            let f = leaf.flags;
            if f.is_inter() && f.is_warp() && f.ref_frame0() == reference && let Some(p) = grid.stored_warp(leaf) { self.insert(p); }
        };
    }
}

#[cfg(test)]
mod tests;
