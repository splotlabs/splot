// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::tables::conversion::{
    MI_HEIGHT_LOG2, MI_WIDTH_LOG2, TX_HEIGHT_LOG2, TX_WIDTH_LOG2,
};
use splot_recon::{BitDepth, PlaneId};

use crate::bitstream::tile_payload::BlockSize;

#[inline]
pub(crate) const fn plane_subsampling(chroma: ChromaFormatIdc, plane: PlaneId) -> (u32, u32) {
    match plane {
        PlaneId::Y => (0, 0),
        PlaneId::U | PlaneId::V => {
            let (sx, sy) = chroma.subsampling();
            (sx as u32, sy as u32)
        }
    }
}
#[inline]
pub(crate) const fn plane_subsampling_idx(
    plane: usize,
    subsampling_x: usize,
    subsampling_y: usize,
) -> (usize, usize) {
    if plane == 0 {
        (0, 0)
    } else {
        (subsampling_x, subsampling_y)
    }
}
#[inline]
pub(crate) const fn normalize_intra_corner_counts(
    plane: PlaneId,
    width_log2: u32,
    height_log2: u32,
    num_above_right: usize,
    num_below_left: usize,
) -> (usize, usize) {
    match plane {
        PlaneId::Y => (num_above_right, num_below_left),
        PlaneId::U | PlaneId::V => (
            if width_log2 > 5 { 0 } else { num_above_right },
            if height_log2 > 5 { 0 } else { num_below_left },
        ),
    }
}
macro_rules! inline_const_fns {
    ($($vis:vis fn $name:ident($($a:tt)*) -> $ret:ty => $body:expr;)*) => {$(
        #[inline] $vis const fn $name($($a)*) -> $ret { $body }
    )*};
}
pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct BlockRect { row4: u16, col4: u16, width4: u16, height4: u16 }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct TxShape { width_log2: u8, height_log2: u8 }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct PlaneBlock { x: u32, y: u32, width4: u16, height4: u16, tx: TxShape }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct NeighbourAvailability {
        has_above: bool, has_left: bool, num_above_right: u16, num_below_left: u16,
    }
    /// The frame and tile facts shared by every block of one tile.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct FrameTileCtx {
        frame_mi_cols: u16, frame_mi_rows: u16, tile_mi_col_start: u16,
        tile_mi_col_end: u16, tile_mi_row_start: u16, bit_depth: BitDepth, chroma: ChromaFormatIdc,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct BlockCtx {
        block: BlockRect, tx: TxShape, chroma_ref: Option<(BlockRect, TxShape)>, frame: FrameTileCtx,
    }
}
impl BlockRect {
    inline_const_fns! {
        pub(crate) fn new(row4: usize, col4: usize, width4: usize, height4: usize) -> Self => Self { row4: row4 as u16, col4: col4 as u16, width4: width4 as u16, height4: height4 as u16 };
        pub fn row4(self) -> usize => self.row4 as usize;
        pub fn col4(self) -> usize => self.col4 as usize;
        pub(crate) fn width4(self) -> usize => self.width4 as usize;
        pub(crate) fn height4(self) -> usize => self.height4 as usize;
    }
}
impl TxShape {
    const fn shapes<const N: usize>(width: &[i32; N], height: &[i32; N], offset: u8) -> [Self; N] {
        let mut shapes = [Self {
            width_log2: 0,
            height_log2: 0,
        }; N];
        let mut i = 0;
        while i < N {
            shapes[i] = Self {
                width_log2: width[i] as u8 + offset,
                height_log2: height[i] as u8 + offset,
            };
            i += 1;
        }
        shapes
    }
    #[inline]
    pub(crate) const fn from_av2_block_size(block_size: BlockSize) -> Self {
        const SHAPES: [TxShape; MI_WIDTH_LOG2.len()] =
            TxShape::shapes(&MI_WIDTH_LOG2, &MI_HEIGHT_LOG2, 2);
        SHAPES[block_size.index()]
    }
    #[inline]
    pub(crate) fn from_tx_size(index: usize) -> Option<Self> {
        const SHAPES: [TxShape; TX_WIDTH_LOG2.len()] =
            TxShape::shapes(&TX_WIDTH_LOG2, &TX_HEIGHT_LOG2, 0);
        SHAPES.get(index).copied()
    }
    #[inline]
    pub(crate) fn from_luma_4x4(width4: usize, height4: usize) -> Option<Self> {
        (width4.is_power_of_two() && height4.is_power_of_two()).then(|| Self {
            width_log2: width4.trailing_zeros() as u8 + 2,
            height_log2: height4.trailing_zeros() as u8 + 2,
        })
    }
    inline_const_fns! {
        pub(crate) fn width_log2(self) -> u32 => self.width_log2 as u32;
        pub(crate) fn height_log2(self) -> u32 => self.height_log2 as u32;
        pub fn width4(self) -> usize => 1usize << (self.width_log2 - 2);
        pub fn height4(self) -> usize => 1usize << (self.height_log2 - 2);
    }
    #[inline]
    pub(crate) fn rect_size(self) -> splot_recon::Result<splot_recon::IntraRectBlockSize> {
        splot_recon::IntraRectBlockSize::new(self.width_log2, self.height_log2)
    }
    #[inline]
    pub(crate) const fn subsampled(self, sub_x: u32, sub_y: u32) -> Self {
        let w = self.width_log2.saturating_sub(sub_x as u8);
        let h = self.height_log2.saturating_sub(sub_y as u8);
        Self {
            width_log2: if w < 2 { 2 } else { w },
            height_log2: if h < 2 { 2 } else { h },
        }
    }
}
impl PlaneBlock {
    inline_const_fns! {
        pub(crate) fn x(self) -> usize => self.x as usize;
        pub(crate) fn y(self) -> usize => self.y as usize;
        pub fn width4(self) -> usize => self.width4 as usize;
        pub fn height4(self) -> usize => self.height4 as usize;
        pub(crate) fn tx(self) -> TxShape => self.tx;
    }
}
impl NeighbourAvailability {
    inline_const_fns! {
        pub(crate) fn without_corners(self) -> Self => Self { num_above_right: 0, num_below_left: 0, ..self };
        pub(crate) fn new(has_above: bool, has_left: bool, num_above_right: usize, num_below_left: usize) -> Self => Self { has_above, has_left, num_above_right: num_above_right as u16, num_below_left: num_below_left as u16 };
        pub(crate) fn has_above(self) -> bool => self.has_above;
        pub(crate) fn has_left(self) -> bool => self.has_left;
        pub(crate) fn num_above_right(self) -> usize => self.num_above_right as usize;
        pub(crate) fn num_below_left(self) -> usize => self.num_below_left as usize;
    }
}
impl FrameTileCtx {
    inline_const_fns! {
        pub fn new(frame_mi_cols: usize, frame_mi_rows: usize, bit_depth: BitDepth, chroma: ChromaFormatIdc) -> Self => Self { frame_mi_cols: frame_mi_cols as u16, frame_mi_rows: frame_mi_rows as u16, tile_mi_col_start: 0, tile_mi_col_end: frame_mi_cols as u16, tile_mi_row_start: 0, bit_depth, chroma };
        pub(crate) fn bit_depth(self) -> BitDepth => self.bit_depth;
        pub fn frame_mi_cols(self) -> usize => self.frame_mi_cols as usize;
        pub fn frame_mi_rows(self) -> usize => self.frame_mi_rows as usize;
        pub(crate) fn chroma(self) -> ChromaFormatIdc => self.chroma;
    }
    #[must_use]
    #[inline]
    pub fn with_tile_bounds(mut self, row_start: usize, col_start: usize, col_end: usize) -> Self {
        let (rows, cols) = (self.frame_mi_rows(), self.frame_mi_cols());
        let col_start = col_start.min(cols);
        self.tile_mi_row_start = row_start.min(rows) as u16;
        self.tile_mi_col_start = col_start as u16;
        self.tile_mi_col_end = col_end.min(cols).max(col_start) as u16;
        self
    }
    #[inline]
    pub(crate) fn plane_block(self, block: BlockRect, tx: TxShape, plane: PlaneId) -> PlaneBlock {
        let (sub_x, sub_y) = plane_subsampling(self.chroma, plane);
        PlaneBlock {
            x: (u32::from(block.col4) * 4) >> sub_x,
            y: (u32::from(block.row4) * 4) >> sub_y,
            width4: (block.width4 >> sub_x).max(1),
            height4: (block.height4 >> sub_y).max(1),
            tx: tx.subsampled(sub_x, sub_y),
        }
    }
    #[inline]
    pub(crate) fn neighbours(
        self,
        block: BlockRect,
        plane_tx: TxShape,
        plane: PlaneId,
    ) -> NeighbourAvailability {
        let (sub_x, _) = plane_subsampling(self.chroma, plane);
        let width4 = (block.width4 >> sub_x).max(1) as usize;
        let above = (self.tile_mi_col_end.saturating_sub(block.col4) >> sub_x) as usize;
        let (ar, bl) = normalize_intra_corner_counts(
            plane,
            plane_tx.width_log2(),
            plane_tx.height_log2(),
            above.saturating_sub(width4).min(width4),
            0,
        );
        NeighbourAvailability::new(
            block.row4 > self.tile_mi_row_start,
            block.col4 > self.tile_mi_col_start,
            ar,
            bl,
        )
    }
    #[inline]
    pub(crate) fn neighbours_from_block_decoded(
        self,
        block: BlockRect,
        plane_tx: TxShape,
        plane: PlaneId,
        block_decoded: &crate::bitstream::tile_payload::TileBlockDecodedState,
    ) -> NeighbourAvailability {
        let (sub_x, sub_y) = plane_subsampling(self.chroma, plane);
        let sb_mask = block_decoded.sb_size4().saturating_sub(1);
        let (x4, y4) = (
            (block.col4() & sb_mask) >> sub_x,
            (block.row4() & sb_mask) >> sub_y,
        );
        let (w4, h4) = (
            (block.width4() >> sub_x).max(1),
            (block.height4() >> sub_y).max(1),
        );
        let (ar, bl) = normalize_intra_corner_counts(
            plane,
            plane_tx.width_log2(),
            plane_tx.height_log2(),
            block_decoded.count_top_right_avail(plane.index(), x4, y4, w4),
            block_decoded.count_bottom_left_avail(plane.index(), x4, y4, h4),
        );
        NeighbourAvailability::new(
            block.row4 > self.tile_mi_row_start,
            block.col4 > self.tile_mi_col_start,
            ar,
            bl,
        )
    }
}
impl BlockCtx {
    #[cfg(test)]
    pub(crate) const fn new(
        block: BlockRect,
        tx: TxShape,
        frame_mi_cols: usize,
        frame_mi_rows: usize,
        bit_depth: BitDepth,
        chroma: ChromaFormatIdc,
    ) -> Self {
        Self::from_frame(
            block,
            tx,
            FrameTileCtx::new(frame_mi_cols, frame_mi_rows, bit_depth, chroma),
        )
    }
    inline_const_fns! {
        pub(crate) fn from_frame(block: BlockRect, tx: TxShape, frame: FrameTileCtx) -> Self => Self { block, tx, chroma_ref: None, frame };
        pub(crate) fn block(self) -> BlockRect => self.block;
        pub fn frame(self) -> FrameTileCtx => self.frame;
        pub(crate) fn frame_mi_cols(self) -> usize => self.frame.frame_mi_cols();
        pub(crate) fn frame_mi_rows(self) -> usize => self.frame.frame_mi_rows();
        pub(crate) fn chroma(self) -> ChromaFormatIdc => self.frame.chroma;
        pub(crate) fn with_chroma_ref(self, block: BlockRect, tx: TxShape) -> Self => Self { chroma_ref: Some((block, tx)), ..self };
        pub(crate) fn chroma_ref(self) -> Option<(BlockRect, TxShape)> => self.chroma_ref;
    }
    #[cfg(test)]
    pub(crate) fn with_tile_bounds(
        mut self,
        row_start: usize,
        col_start: usize,
        col_end: usize,
    ) -> Self {
        self.frame = self.frame.with_tile_bounds(row_start, col_start, col_end);
        self
    }
    #[inline]
    pub fn plane_block(self, plane: PlaneId) -> PlaneBlock {
        let (block, tx) = self.plane_geometry(plane);
        self.frame.plane_block(block, tx, plane)
    }
    #[cfg(test)]
    pub(crate) fn neighbours(self, plane: PlaneId) -> NeighbourAvailability {
        let (block, _) = self.plane_geometry(plane);
        self.frame
            .neighbours(block, self.plane_block(plane).tx(), plane)
    }
    #[cfg(test)]
    pub(crate) fn neighbours_from_block_decoded(
        self,
        plane: PlaneId,
        block_decoded: &crate::bitstream::tile_payload::TileBlockDecodedState,
    ) -> NeighbourAvailability {
        let (block, _) = self.plane_geometry(plane);
        self.frame.neighbours_from_block_decoded(
            block,
            self.plane_block(plane).tx(),
            plane,
            block_decoded,
        )
    }
    #[inline]
    pub(crate) fn plane_geometry(self, plane: PlaneId) -> (BlockRect, TxShape) {
        match (plane, self.chroma_ref) {
            (PlaneId::Y, _) | (_, None) => (self.block, self.tx),
            (PlaneId::U | PlaneId::V, Some(chroma_ref)) => chroma_ref,
        }
    }
}
#[cfg(test)]
#[path = "block_context_tests.rs"]
mod tests;
