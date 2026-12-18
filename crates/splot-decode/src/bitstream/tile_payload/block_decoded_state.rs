// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.20.2.3 per-block `BlockDecoded` flag state.

const MAX_PLANES: usize = 3;
const MAX_CELLS: usize = 64;

pub_structs! {
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct TileBlockDecodedState {
        subsampling_x: usize, subsampling_y: usize, num_planes: usize, sb_size4: usize,
        mi_col_end: usize, mi_row_end: usize, above_len: [usize; MAX_PLANES],
        left_len: [usize; MAX_PLANES], plane_rows: [usize; MAX_PLANES],
        rows: [[u64; MAX_CELLS]; MAX_PLANES],
    }
}

pub_enums! {
    #[derive(Debug, thiserror::Error)]
    pub enum TileBlockDecodedStateError {
        #[error("BlockDecoded state requires 1..=3 planes, got {num_planes}")]
        InvalidPlanes { num_planes: usize },
        #[error("BlockDecoded state requires a non-empty superblock")]
        EmptySuperblock,
        #[error("BlockDecoded state has invalid {axis} subsampling shift {value}")]
        InvalidSubsampling { axis: &'static str, value: usize },
        #[error("BlockDecoded state dimension overflow")]
        Overflow,
    }
}

impl Default for TileBlockDecodedState {
    fn default() -> Self {
        Self {
            subsampling_x: 0,
            subsampling_y: 0,
            num_planes: 0,
            sb_size4: 0,
            mi_col_end: 0,
            mi_row_end: 0,
            above_len: [0; MAX_PLANES],
            left_len: [0; MAX_PLANES],
            plane_rows: [0; MAX_PLANES],
            rows: [[0; MAX_CELLS]; MAX_PLANES],
        }
    }
}

impl TileBlockDecodedState {
    crate_getters! {
        #[cfg(test)] pub(crate) fn new(np: usize, sx: usize, sy: usize, sb: usize, ce: usize, re: usize) -> Result<Self, TileBlockDecodedStateError> {
            let mut s = Self::default(); s.reset(np, sx, sy, sb, ce, re)?; Ok(s)
        }
        pub(crate) const fn subsampling(&self, plane: usize) -> (usize, usize) => crate::tile::block_context::plane_subsampling_idx(plane, self.subsampling_x, self.subsampling_y);
        pub(crate) fn transform_origin4(&self, plane: usize, x: u32, y: u32) -> (usize, usize) {
            let (sx, sy) = self.subsampling(plane);
            let mask = self.sb_size4.saturating_sub(1);
            ((x as usize >> 2) & (mask >> sx), (y as usize >> 2) & (mask >> sy))
        }
        pub(crate) fn set_transform(&mut self, plane: usize, x: u32, y: u32, w4: usize, h4: usize) {
            if plane >= self.num_planes { return; }
            let (x4, y4) = self.transform_origin4(plane, x, y);
            self.mark_planes(plane..plane + 1, x4, y4, w4, h4, self.plane_rows[plane]);
        }
    }

    #[inline]
    pub fn reset(
        &mut self,
        num_planes: usize,
        sx: usize,
        sy: usize,
        sb_size4: usize,
        mi_col_end: usize,
        mi_row_end: usize,
    ) -> Result<(), TileBlockDecodedStateError> {
        use TileBlockDecodedStateError as E;
        if num_planes == 0 || num_planes > MAX_PLANES {
            return Err(E::InvalidPlanes { num_planes });
        }
        if sb_size4 == 0 {
            return Err(E::EmptySuperblock);
        }
        if sb_size4 > MAX_CELLS {
            return Err(E::Overflow);
        }
        if sx > 1 {
            return Err(E::InvalidSubsampling {
                axis: "horizontal",
                value: sx,
            });
        }
        if sy > 1 {
            return Err(E::InvalidSubsampling {
                axis: "vertical",
                value: sy,
            });
        }
        *self = Self {
            subsampling_x: sx,
            subsampling_y: sy,
            num_planes,
            sb_size4,
            mi_col_end,
            mi_row_end,
            ..Self::default()
        };
        for plane in 0..num_planes {
            self.plane_rows[plane] = sb_size4 >> self.subsampling(plane).1;
        }
        Ok(())
    }

    #[inline]
    pub fn clear_superblock(&mut self, r: usize, c: usize) {
        for plane in 0..self.num_planes {
            let (sx, sy) = self.subsampling(plane);
            let rows = self.plane_rows[plane];
            self.above_len[plane] =
                (self.mi_col_end.saturating_sub(c) >> sx).min(((2 * self.sb_size4) >> sx) + 1);
            self.left_len[plane] = (self.mi_row_end.saturating_sub(r) >> sy).min(rows);
            self.rows[plane][..rows].fill(0);
        }
    }

    #[expect(
        clippy::inline_always,
        reason = "shared hot body of set_block and set_leaf"
    )]
    #[inline(always)]
    fn mark_planes(
        &mut self,
        planes: core::ops::Range<usize>,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        max_rows: usize,
    ) {
        let width = w.max(1).min(MAX_CELLS.saturating_sub(x));
        let end_y = (y + h.max(1)).min(max_rows);
        if width == 0 || y >= end_y {
            return;
        }
        let mask = (u64::MAX >> (MAX_CELLS - width)) << x;
        for plane in planes {
            for row in &mut self.rows[plane][y..end_y] {
                *row |= mask;
            }
        }
    }

    #[inline]
    pub fn set_block(
        &mut self,
        plane: usize,
        mi_row: usize,
        mi_col: usize,
        step_x4: usize,
        step_y4: usize,
    ) {
        if plane >= self.num_planes {
            return;
        }
        let (sx, sy) = self.subsampling(plane);
        self.mark_planes(
            plane..plane + 1,
            mi_col >> sx,
            mi_row >> sy,
            step_x4,
            step_y4,
            self.plane_rows[plane],
        );
    }

    #[inline]
    pub(crate) fn set_leaf(
        &mut self,
        planes: core::ops::Range<usize>,
        mi_row: usize,
        mi_col: usize,
        w4: usize,
        h4: usize,
    ) {
        if planes.start == 0 {
            self.set_block(0, mi_row, mi_col, w4, h4);
        }
        let chroma = planes.start.max(1)..planes.end.min(self.num_planes);
        if !chroma.is_empty() {
            self.mark_planes(
                chroma,
                mi_col >> self.subsampling_x,
                mi_row >> self.subsampling_y,
                w4 >> self.subsampling_x,
                h4 >> self.subsampling_y,
                self.plane_rows[1],
            );
        }
    }

    #[inline]
    pub(crate) fn count_top_right_avail(
        &self,
        plane: usize,
        x4: usize,
        y4: usize,
        w4: usize,
    ) -> usize {
        if plane >= self.num_planes {
            return 0;
        }
        let start = x4 + w4;
        let decoded = match y4.checked_sub(1) {
            None => self.above_len[plane].saturating_sub(start),
            Some(y) if y < self.plane_rows[plane] && start < MAX_CELLS => {
                (self.rows[plane][y] >> start).trailing_ones() as usize
            }
            Some(_) => 0,
        };
        decoded.min(w4)
    }

    #[inline]
    pub(crate) fn count_bottom_left_avail(
        &self,
        plane: usize,
        x4: usize,
        y4: usize,
        h4: usize,
    ) -> usize {
        if plane >= self.num_planes {
            return 0;
        }
        let start = y4 + h4;
        let Some(x) = x4.checked_sub(1) else {
            return self.left_len[plane].saturating_sub(start).min(h4);
        };
        let end = (start + h4).min(self.plane_rows[plane]);
        if x >= MAX_CELLS || start >= end {
            return 0;
        }
        self.rows[plane][start..end]
            .iter()
            .rev()
            .fold(0u64, |bits, row| bits << 1 | (row >> x & 1))
            .trailing_ones() as usize
    }

    pub_getters! {
        "Number of active planes." const fn num_planes(&self) -> usize => self.num_planes;
        "Superblock size in 4x4 units." const fn sb_size4(&self) -> usize => self.sb_size4;
        "Vertical subsampling shift for `plane`." const fn sub_y(&self, plane: usize) -> usize => self.subsampling(plane).1;
        "Superblock row count for `plane`." const fn plane_rows(&self, plane: usize) -> usize => self.plane_rows[plane];
        "Bitset rows for `plane`." fn raw_rows(&self, plane: usize) -> &[u64] => &self.rows[plane];
        "Mutable bitset rows for `plane`." fn raw_rows_mut(&mut self, plane: usize) -> &mut [u64] => &mut self.rows[plane];
    }
}

#[cfg(test)]
#[path = "block_decoded_state_tests.rs"]
mod tests;
