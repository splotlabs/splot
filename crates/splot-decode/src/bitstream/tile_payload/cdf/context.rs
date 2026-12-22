// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 8.3.2 partition-entry CDF context derivation.

#[cfg(test)]
use splot_core::tables::conversion::{MI_WIDTH_LOG2, NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE};

use super::super::partition_size::BlockSize;
use super::TileCdfSelector;
#[cfg(test)]
use super::{DO_SPLIT_PLANE_CONTEXTS, TileCdfArray, TileCdfError, checked_plane};

#[cfg(test)]
const BLOCK_SIZES: usize = MI_WIDTH_LOG2.len();
const BLOCK_256X256_INDEX: usize = 18;

#[rustfmt::skip]
const PARTITION_SIZE_ADJUST: [u8; 32] = [
    0, 0, 0, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 0, 0, 0, 0, 0, 0, 0,
];
#[rustfmt::skip]
const PARTITION_SIZE_ADJUST_RECT_TYPE: [u8; 32] = [
    0, 0, 0, 0, 1, 2, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 13, 14, 13, 14, 0, 0, 0, 0, 0, 0, 0,
];

pub_enums! {
    /// § 5.20.3.2 `rect_type` direction.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum RectPartitionType { Horz, Vert }
}
pub_structs! {
    /// § 8.3.2 partition contexts of one block from `LeftMiSizes` / `AboveMiSizes`.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct PartitionContextInput {
        b_size: BlockSize, plane_start: u8, left: [u8; 2], above: [u8; 2],
    }
    /// § 8.3.2 `do_square_split` context from luma `AboveMiSizes` / `LeftMiSizes`.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct SquareSplitContextInput { b_size: BlockSize, above: u8, left: u8 }
}

impl PartitionContextInput {
    crate_getters! {
        pub(crate) const fn from_neighbours(b_size: BlockSize, plane_start: usize, left: [u8; 2], above: [u8; 2]) -> Self => Self { b_size, plane_start: plane_start as u8, left, above };
        pub(crate) fn do_split_selector(self) -> TileCdfSelector => TileCdfSelector::DoSplit { plane_start: self.plane_start.into(), ctx: split_context(self.b_size, self.b_size.entry(&PARTITION_SIZE_ADJUST), self.left[0], self.above[0]) };
        pub(crate) fn rect_type_selector(self) -> TileCdfSelector => TileCdfSelector::RectType { plane_start: self.plane_start.into(), ctx: split_context(self.b_size, self.b_size.entry(&PARTITION_SIZE_ADJUST_RECT_TYPE), self.left[0], self.above[0]) };
        pub(crate) fn do_ext_partition_selector(self, rt: RectPartitionType) -> TileCdfSelector => TileCdfSelector::DoExtPartition { plane_start: self.plane_start.into(), ctx: self.extended_context(rt) };
        pub(crate) fn do_uneven_4way_partition_selector(self, rt: RectPartitionType) -> TileCdfSelector => TileCdfSelector::DoUneven4WayPartition { plane_start: self.plane_start.into(), ctx: self.extended_context(rt) };
    }
    #[cfg(test)]
    pub(crate) fn new(
        b_size: usize,
        plane_start: usize,
        r: usize,
        c: usize,
        left_mi_sizes: [&[u8]; DO_SPLIT_PLANE_CONTEXTS],
        above_mi_sizes: [&[u8]; DO_SPLIT_PLANE_CONTEXTS],
    ) -> Result<Self, TileCdfError> {
        let b_size = checked_block_size(b_size)?;
        let plane_start = checked_plane(TileCdfArray::DoSplit, plane_start)?;
        let half_h = NUM_4X4_BLOCKS_HIGH[b_size.index()] as usize >> 1;
        let half_w = NUM_4X4_BLOCKS_WIDE[b_size.index()] as usize >> 1;
        let (left, above) = (left_mi_sizes[plane_start], above_mi_sizes[plane_start]);
        Ok(Self {
            b_size,
            plane_start: plane_start as u8,
            left: [
                neighbour(false, left, plane_start, r)?,
                neighbour(false, left, plane_start, r + half_h)?,
            ],
            above: [
                neighbour(true, above, plane_start, c)?,
                neighbour(true, above, plane_start, c + half_w)?,
            ],
        })
    }
    fn extended_context(self, rt: RectPartitionType) -> usize {
        let (line, log2) = match rt {
            RectPartitionType::Horz => (self.left, self.b_size.mi_height_log2()),
            RectPartitionType::Vert => (self.above, self.b_size.mi_width_log2()),
        };
        let thr = log2.saturating_sub(1);
        partition_context(
            self.b_size.entry(&PARTITION_SIZE_ADJUST),
            smaller(line[0], thr),
            smaller(line[1], thr),
        )
    }
}

impl SquareSplitContextInput {
    crate_getters! {
        pub(crate) const fn from_neighbours(b_size: BlockSize, above: Option<u8>, left: Option<u8>) -> Self => Self { b_size, above: match above { Some(v) => v, None => 0 }, left: match left { Some(v) => v, None => 0 } };
    }
    #[cfg_attr(
        not(debug_assertions),
        expect(clippy::inline_always, reason = "runs for each partition node"),
        inline(always)
    )]
    pub(crate) fn do_square_split_selector(self) -> TileCdfSelector {
        let adj = usize::from(self.b_size.index() == BLOCK_256X256_INDEX);
        TileCdfSelector::DoSquareSplit {
            plane_start: 0,
            ctx: split_context(self.b_size, adj, self.left, self.above),
        }
    }
    #[cfg(test)]
    pub fn new(b_size: usize, above: Option<u8>, left: Option<u8>) -> Result<Self, TileCdfError> {
        Ok(Self::from_neighbours(
            checked_block_size(b_size)?,
            above,
            left,
        ))
    }
}

#[cfg(test)]
fn checked_block_size(b_size: usize) -> Result<BlockSize, TileCdfError> {
    BlockSize::new(b_size).map_err(|_| TileCdfError::BlockSizeOutOfRange {
        b_size: u32::try_from(b_size).unwrap_or(u32::MAX),
        max_exclusive: BLOCK_SIZES as u32,
    })
}
#[cfg(test)]
fn neighbour(
    is_above: bool,
    line: &[u8],
    plane_start: usize,
    index: usize,
) -> Result<u8, TileCdfError> {
    line.get(index)
        .copied()
        .ok_or(TileCdfError::PartitionNeighborOutOfRange {
            is_above,
            plane_start: u8::try_from(plane_start).unwrap_or(u8::MAX),
            index: u32::try_from(index).unwrap_or(u32::MAX),
            len: u32::try_from(line.len()).unwrap_or(u32::MAX),
        })
}
#[cfg_attr(
    not(debug_assertions),
    expect(clippy::inline_always, reason = "runs for each partition node"),
    inline(always)
)]
fn split_context(b_size: BlockSize, adj: usize, left: u8, above: u8) -> usize {
    partition_context(
        adj,
        smaller(left, b_size.mi_height_log2()),
        smaller(above, b_size.mi_width_log2()),
    )
}

crate_getters! {
    /// Whether the neighbour with context byte `ctx` is smaller than `Max(log2, 1)`.
    const fn smaller(ctx: u8, log2: usize) -> usize => (ctx >> log2.saturating_sub(1) & 1) as usize;
    const fn partition_context(adj: usize, c1: usize, c2: usize) -> usize => adj * 4 + c1 * 2 + c2;
}

#[cfg(test)]
#[path = "context_tests.rs"]
mod tests;
