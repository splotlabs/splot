// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.20.4.1 tile-local MI-size state and immediate neighbour facts.

use std::collections::TryReserveError;
use std::ops::Range;

use super::intra_joint_modes::{IntraFacts, IntraNeighbours, LumaPalette, PALETTE_MAX_SIZE};
use super::partition_size::BlockSize;
use crate::support::reusable_scratch::{PooledSlot, recycle_pooled_vec, take_pooled_vec};

const PLANE_COUNT: usize = 2;
const LUMA_PLANE: usize = 0;
const CHROMA_PLANE: usize = 1;
const CLEAR_PARTITION_CONTEXT: u8 = 0;
const SB_ROW_SPAN: usize = 64;
const INTRA_FACTS: u8 = 1 << 6;
pub(crate) const UV_CFL: u8 = 1 << 6;
pub(crate) const UV_SMOOTH: u8 = 1 << 7;

const PARTITION_CONTEXT_ABOVE: [u8; 32] = [
    63, 63, 62, 62, 62, 60, 60, 60, 56, 56, 56, 48, 48, 48, 32, 32, 32, 0, 0, 63, 60, 62, 56, 60,
    48, 63, 56, 62, 48, 0, 0, 0,
];
const PARTITION_CONTEXT_LEFT: [u8; 32] = [
    63, 62, 63, 62, 60, 62, 60, 56, 60, 56, 48, 56, 48, 32, 48, 32, 0, 32, 0, 60, 63, 56, 62, 48,
    60, 56, 63, 48, 62, 0, 0, 0,
];

const _: () = {
    let mut i = 0;
    while i < PARTITION_CONTEXT_ABOVE.len() {
        assert!(
            PARTITION_CONTEXT_ABOVE[i] < INTRA_FACTS && PARTITION_CONTEXT_LEFT[i] < INTRA_FACTS
        );
        i += 1;
    }
};

pub_structs! {
    #[derive(Clone, Copy)]
    pub struct UvEdges { above: u8, left: u8 }
    #[derive(Debug, Eq, PartialEq)]
    pub struct TileMiSizeState {
        origin_row: usize, origin_col: usize, rows: usize, above_len: usize, above_stride: usize,
        tile_rows: usize, tile_cols: usize, sb_size4: usize,
        left: [[u8; SB_ROW_SPAN]; PLANE_COUNT], above: Vec<u8>,
        left_facts: [IntraFacts; SB_ROW_SPAN], above_facts: Vec<IntraFacts>,
        palettes: Vec<LumaPalette>,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct PartitionNeighbours {
        pub(crate) left: [u8; 2], pub(crate) above: [u8; 2],
        pub(crate) luma_left: u8, pub(crate) luma_above: u8,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct TileMiSizeStateAllocation {
        padded_rows: usize, padded_cols: usize, entry_count: usize,
    }
}

error_enums! {
    #[derive(Debug, thiserror::Error)]
    pub enum TileMiSizeStateError {
        #[error("MI-size state dimensions must be nonzero, got {mi_rows}x{mi_cols}")]
        EmptyDimensions { mi_rows: usize, mi_cols: usize },
        #[error("{operation} overflow: left {left}, right {right}")]
        ArithmeticOverflow { operation: &'static str, left: usize, right: usize },
        #[error("MI-size state allocation failed: {0}")]
        Allocation(#[from] TryReserveError),
        #[error("MI-size state plane {plane} block at ({r},{c}) leaves the tile's padded extent")]
        BlockOutOfBounds { plane: usize, r: usize, c: usize },
        #[error("MI-size state padded {axis} dimension overflow: dimension {dimension}, superblock span {sb_span}")]
        PaddedDimensionOverflow { axis: &'static str, dimension: usize, sb_span: usize },
    }
}

impl UvEdges {
    pub_getters! {
        "The § 8.3.2 `is_cfl` context." const fn cfl_ctx(self) -> usize => (self.above & UV_CFL != 0) as usize + (self.left & UV_CFL != 0) as usize;
        "`(above, left)` § 7.13.2.15/16 `UVSmooth`." const fn smoothness(self) -> (bool, bool) => (self.above & UV_SMOOTH != 0, self.left & UV_SMOOTH != 0);
    }
}

impl TileMiSizeState {
    pub(crate) fn allocation(
        mi_rows: usize,
        mi_cols: usize,
        sb_size: BlockSize,
    ) -> Result<TileMiSizeStateAllocation, TileMiSizeStateError> {
        if mi_rows == 0 || mi_cols == 0 {
            return Err(TileMiSizeStateError::EmptyDimensions { mi_rows, mi_cols });
        }
        let padded_rows = padded_dimension("rows", mi_rows, sb_size.num_4x4_high())?;
        let padded_cols = padded_dimension("cols", mi_cols, sb_size.num_4x4_wide())?;
        let aligned = padded_cols.next_multiple_of(SB_ROW_SPAN);
        let entry_count =
            aligned
                .checked_mul(PLANE_COUNT)
                .ok_or(TileMiSizeStateError::ArithmeticOverflow {
                    operation: "padded_cols * planes",
                    left: aligned,
                    right: PLANE_COUNT,
                })?;
        Ok(TileMiSizeStateAllocation {
            padded_rows,
            padded_cols,
            entry_count,
        })
    }

    pub fn new_for_tile(
        rr: Range<usize>,
        cr: Range<usize>,
        sb_size: BlockSize,
    ) -> Result<Self, TileMiSizeStateError> {
        let (mi_rows, mi_cols) = (
            rr.end.saturating_sub(rr.start),
            cr.end.saturating_sub(cr.start),
        );
        let alloc = Self::allocation(mi_rows, mi_cols, sb_size)?;
        let mut above = take_pooled_vec::<u8>(alloc.entry_count);
        above.try_reserve_exact(alloc.entry_count)?;
        above.resize(alloc.entry_count, CLEAR_PARTITION_CONTEXT);
        let mut above_facts = take_pooled_vec::<IntraFacts>(alloc.padded_cols);
        above_facts.try_reserve_exact(alloc.padded_cols)?;
        above_facts.resize(alloc.padded_cols, IntraFacts::NONE);
        Ok(Self {
            origin_row: rr.start,
            origin_col: cr.start,
            rows: alloc.padded_rows,
            above_len: alloc.padded_cols,
            above_stride: alloc.entry_count / PLANE_COUNT,
            tile_rows: mi_rows,
            tile_cols: mi_cols,
            sb_size4: sb_size.num_4x4_high(),
            left: [[CLEAR_PARTITION_CONTEXT; SB_ROW_SPAN]; PLANE_COUNT],
            above,
            left_facts: [IntraFacts::NONE; SB_ROW_SPAN],
            above_facts,
            palettes: take_pooled_vec(0),
        })
    }

    pub_getters! {
        "Starts a superblock row: clears the left context lines."
        fn enter_sb_row(&mut self) => { self.left = [[CLEAR_PARTITION_CONTEXT; SB_ROW_SPAN]; PLANE_COUNT]; self.palettes.clear(); };
        "Chroma entries above and left of `(r, c)`."
        fn uv_edges(&self, r: usize, c: usize) -> UvEdges => UvEdges {
            above: self.above.get(self.above_base(CHROMA_PLANE) + c.wrapping_sub(self.origin_col)).copied().unwrap_or(0),
            left: self.left[CHROMA_PLANE][r % SB_ROW_SPAN],
        };
        "Palette list for encoder rollback." fn palettes_mut(&mut self) -> &mut Vec<LumaPalette> => &mut self.palettes;
        "Checks block lies in padded tile extent."
        fn check_extent(&self, r: usize, c: usize, rows: usize, cols: usize) -> Result<(), TileMiSizeStateError> => match (r.checked_sub(self.origin_row), c.checked_sub(self.origin_col)) {
            (Some(row), Some(col)) if row.saturating_add(rows) <= self.rows && col.saturating_add(cols) <= self.above_len => Ok(()),
            _ => Err(TileMiSizeStateError::BlockOutOfBounds { plane: LUMA_PLANE, r, c }),
        };
    }

    crate_getters! {
        const fn above_base(&self, plane: usize) -> usize => plane * self.above_stride;
        #[cfg(test)] fn left_at(&self, plane: usize, row: usize) -> u8 => self.left[plane][row % SB_ROW_SPAN];
        #[cfg(test)] fn above_plane(&self, plane: usize) -> &[u8] => &self.above[self.above_base(plane)..self.above_base(plane) + self.above_len];
        pub(crate) fn update_chroma_block(&mut self, r: usize, c: usize, mi_size: BlockSize, uv: u8) -> Result<(), TileMiSizeStateError> => self.update_plane_block(CHROMA_PLANE, r, c, mi_size, uv).map(drop);
    }

    #[expect(clippy::inline_always, reason = "measured: per-leaf edge reads")]
    #[inline(always)]
    fn left_luma(&self, r: usize) -> IntraFacts {
        let i = r % SB_ROW_SPAN;
        if self.left[LUMA_PLANE][i] & INTRA_FACTS != 0 {
            self.left_facts[i]
        } else {
            IntraFacts::NONE
        }
    }

    #[expect(clippy::inline_always, reason = "measured: per-leaf edge reads")]
    #[inline(always)]
    fn above_luma(&self, col: usize) -> IntraFacts {
        match (self.above.get(col), self.above_facts.get(col)) {
            (Some(e), Some(&f)) if e & INTRA_FACTS != 0 => f,
            _ => IntraFacts::NONE,
        }
    }

    #[expect(clippy::inline_always, reason = "measured: once per intra luma leaf")]
    #[inline(always)]
    pub fn intra_neighbours(&self, r: usize, c: usize, n4w: usize, n4h: usize) -> IntraNeighbours {
        let (row, col) = (
            r.wrapping_sub(self.origin_row),
            c.wrapping_sub(self.origin_col),
        );
        let (has_up, has_left) = (row != 0, col != 0);
        let (bottom, right, absent) = (
            n4h.saturating_sub(1),
            col + n4w.saturating_sub(1),
            IntraFacts::ABSENT,
        );
        IntraNeighbours::from_probes(
            [
                if has_left && row + bottom < self.tile_rows {
                    self.left_luma(r + bottom)
                } else {
                    absent
                },
                if has_up && right < self.tile_cols {
                    self.above_luma(right)
                } else {
                    absent
                },
                if has_left { self.left_luma(r) } else { absent },
                if has_up { self.above_luma(col) } else { absent },
            ],
            has_up && !r.is_multiple_of(self.sb_size4),
        )
    }

    pub fn palette_cache(&self, r: usize, c: usize) -> ([u16; 2 * PALETTE_MAX_SIZE], usize) {
        const MIN_SB_SIZE4: usize = 16;
        let pal = |f: IntraFacts| {
            self.palettes
                .get(usize::try_from(f.palette?.get() - 1).ok()?)
                .copied()
        };
        let above = (!r.is_multiple_of(MIN_SB_SIZE4))
            .then(|| self.above_luma(c.wrapping_sub(self.origin_col)))
            .and_then(pal);
        let left = pal(self.left_luma(r));
        let (mut cache, mut len) = ([0u16; 2 * PALETTE_MAX_SIZE], 0);
        for index in 0..PALETTE_MAX_SIZE {
            for p in [above, left].into_iter().flatten() {
                if index < p.size() && len < cache.len() {
                    cache[len] = p.colors()[index];
                    len += 1;
                }
            }
        }
        (cache, len)
    }

    /// The spans of the left and above lines along luma 4x4 `rows` x `cols`.
    fn region(&self, rows: &Range<usize>, cols: &Range<usize>) -> [Range<usize>; 2] {
        let local = |r: &Range<usize>, o: usize, l: usize| {
            r.start.saturating_sub(o).min(l)..r.end.saturating_sub(o).min(l)
        };
        let r = local(rows, self.origin_row, self.rows);
        let start = (self.origin_row + r.start) % SB_ROW_SPAN;
        [
            start..(start + r.len()).min(SB_ROW_SPAN),
            local(cols, self.origin_col, self.above_len),
        ]
    }

    #[inline]
    pub fn visit_region(
        &mut self,
        rows: Range<usize>,
        cols: &Range<usize>,
        mut visit: impl FnMut(&mut [u8]),
        mut visit_facts: impl FnMut(&mut [IntraFacts]),
    ) {
        let [r, c] = self.region(&rows, cols);
        for plane in [LUMA_PLANE, CHROMA_PLANE] {
            let above = self.above_base(plane);
            visit(&mut self.left[plane][r.clone()]);
            visit(&mut self.above[above + c.start..above + c.end]);
        }
        visit_facts(&mut self.left_facts[r]);
        visit_facts(&mut self.above_facts[c]);
    }

    /// Copies the palettes and the lines along luma 4x4 `rows` x `cols` from `other`, a state of
    /// the same tile.
    pub fn copy_region(&mut self, other: &Self, rows: &Range<usize>, cols: &Range<usize>) {
        let [r, c] = self.region(rows, cols);
        for plane in [LUMA_PLANE, CHROMA_PLANE] {
            let above = self.above_base(plane) + c.start..self.above_base(plane) + c.end;
            self.left[plane][r.clone()].copy_from_slice(&other.left[plane][r.clone()]);
            self.above[above.clone()].copy_from_slice(&other.above[above]);
        }
        self.palettes.clone_from(&other.palettes);
        self.left_facts[r.clone()].copy_from_slice(&other.left_facts[r]);
        self.above_facts[c.clone()].copy_from_slice(&other.above_facts[c]);
    }

    #[expect(clippy::inline_always, reason = "measured: once per decoded leaf")]
    #[inline(always)]
    pub(crate) fn update_luma_block(
        &mut self,
        r: usize,
        c: usize,
        mi_size: BlockSize,
        facts: Option<IntraFacts>,
        palette: Option<LumaPalette>,
    ) -> Result<(), TileMiSizeStateError> {
        let (left, above) = self.update_plane_block(
            LUMA_PLANE,
            r,
            c,
            mi_size,
            if facts.is_some() { INTRA_FACTS } else { 0 },
        )?;
        if let Some(mut facts) = facts {
            facts.palette = palette.and_then(|p| {
                let idx = u32::try_from(self.palettes.len().checked_add(1)?).ok()?;
                self.palettes.push(p);
                core::num::NonZeroU32::new(idx)
            });
            if let (Some(l), Some(a)) = (
                self.left_facts.get_mut(left),
                self.above_facts.get_mut(above),
            ) {
                crate::support::fill_mi_run(l, facts);
                crate::support::fill_mi_run(a, facts);
            }
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn partition_neighbours(
        &self,
        plane: usize,
        r: usize,
        c: usize,
        half_h: usize,
        half_w: usize,
    ) -> Option<PartitionNeighbours> {
        let col = c.wrapping_sub(self.origin_col);
        let (chunk, at) = (col / SB_ROW_SPAN, col % SB_ROW_SPAN);
        let lines = self.above.as_chunks::<SB_ROW_SPAN>().0;
        let above = lines.get(self.above_base(plane) / SB_ROW_SPAN + chunk)?;
        let (left, row) = (&self.left[plane & 1], r % SB_ROW_SPAN);
        Some(PartitionNeighbours {
            left: [left[row], left[(row + half_h) % SB_ROW_SPAN]],
            above: [above[at], above[(at + half_w) % SB_ROW_SPAN]],
            luma_left: self.left[LUMA_PLANE][row],
            luma_above: lines.get(chunk)?[at],
        })
    }

    #[expect(clippy::inline_always, reason = "measured: two calls per decoded leaf")]
    #[inline(always)]
    fn update_plane_block(
        &mut self,
        plane: usize,
        r: usize,
        c: usize,
        mi_size: BlockSize,
        flags: u8,
    ) -> Result<(Range<usize>, Range<usize>), TileMiSizeStateError> {
        let (Some(lr), Some(lc)) = (
            r.checked_sub(self.origin_row),
            c.checked_sub(self.origin_col),
        ) else {
            return Err(TileMiSizeStateError::BlockOutOfBounds { plane, r, c });
        };
        let (re, ce) = (
            lr.saturating_add(mi_size.num_4x4_high()),
            lc.saturating_add(mi_size.num_4x4_wide()),
        );
        if re > self.rows || ce > self.above_len {
            return Err(TileMiSizeStateError::BlockOutOfBounds { plane, r, c });
        }
        let row = r % SB_ROW_SPAN;
        let left_run = row..row + (re - lr);
        if let Some(run) = self.left[plane & 1].get_mut(left_run.clone()) {
            crate::support::fill_mi_run(run, mi_size.entry(&PARTITION_CONTEXT_LEFT) as u8 | flags);
        }
        let base = self.above_base(plane);
        if let Some(run) = self.above.get_mut(base + lc..base + ce) {
            crate::support::fill_mi_run(run, mi_size.entry(&PARTITION_CONTEXT_ABOVE) as u8 | flags);
        }
        Ok((left_run, lc..ce))
    }
}

#[cfg(test)]
impl TileMiSizeStateAllocation {
    crate_getters! {
        pub(crate) const fn padded_rows(self) -> usize => self.padded_rows;
        pub(crate) const fn padded_cols(self) -> usize => self.padded_cols;
        pub(crate) const fn entry_count(self) -> usize => self.entry_count;
    }
}

crate_getters! {
    fn padded_dimension(axis: &'static str, dimension: usize, sb_span: usize) -> Result<usize, TileMiSizeStateError> {
        let err = || TileMiSizeStateError::PaddedDimensionOverflow { axis, dimension, sb_span };
        let pad = sb_span.checked_sub(1).ok_or_else(err)?;
        (dimension.checked_add(pad).ok_or_else(err)? / sb_span).checked_mul(sb_span).ok_or_else(err)
    }
    #[cfg(test)] fn partition_context_above(i: usize) -> Option<u8> => PARTITION_CONTEXT_ABOVE.get(i).copied();
    #[cfg(test)] fn partition_context_left(i: usize) -> Option<u8> => PARTITION_CONTEXT_LEFT.get(i).copied();
}

impl Clone for TileMiSizeState {
    fn clone(&self) -> Self {
        fn copy_line<T: Copy + PooledSlot>(src: &[T]) -> Vec<T> {
            let mut l = take_pooled_vec(src.len());
            l.extend_from_slice(src);
            l
        }
        Self {
            above: copy_line(&self.above),
            above_facts: copy_line(&self.above_facts),
            palettes: copy_line(&self.palettes),
            ..*self
        }
    }
}

impl Drop for TileMiSizeState {
    fn drop(&mut self) {
        recycle_pooled_vec(core::mem::take(&mut self.above));
        recycle_pooled_vec(core::mem::take(&mut self.above_facts));
        recycle_pooled_vec(core::mem::take(&mut self.palettes));
    }
}

#[cfg(test)]
#[path = "mi_size_state_tests.rs"]
mod tests;
