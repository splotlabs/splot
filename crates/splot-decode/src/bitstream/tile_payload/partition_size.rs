// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 9.2 partition subsize table boundary.

use splot_core::tables::conversion::{
    H_PARTITION_MIDSIZE, MI_HEIGHT_LOG2, MI_WIDTH_LOG2, NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE,
    PARTITION_SUBSIZE,
};

use super::partition::PartitionType;

const BLOCK_SIZES: usize = 29;
const MAX_LOG2_4X4: usize = 6;

const BLOCK_SIZE_BY_LOG2_4X4: [[u8; MAX_LOG2_4X4 + 1]; MAX_LOG2_4X4 + 1] = {
    let mut table = [[BLOCK_SIZES as u8; MAX_LOG2_4X4 + 1]; MAX_LOG2_4X4 + 1];
    let mut i = BLOCK_SIZES;
    while i > 0 {
        i -= 1;
        let (w, h) = (NUM_4X4_BLOCKS_WIDE[i] as u32, NUM_4X4_BLOCKS_HIGH[i] as u32);
        table[w.trailing_zeros() as usize][h.trailing_zeros() as usize] = i as u8;
    }
    table
};

const fn padded_u8_table(values: &[i32; BLOCK_SIZES]) -> [u8; 32] {
    let mut table = [0; 32];
    let mut i = 0;
    while i < BLOCK_SIZES {
        table[i] = values[i] as u8;
        i += 1;
    }
    table
}

const NUM_4X4: [[u8; 2]; 32] = {
    let (h, w, mut table, mut i) = (
        padded_u8_table(&NUM_4X4_BLOCKS_HIGH),
        padded_u8_table(&NUM_4X4_BLOCKS_WIDE),
        [[0; 2]; 32],
        0,
    );
    while i < 32 {
        table[i] = [h[i], w[i]];
        i += 1;
    }
    table
};
const MI_WIDTH_LOG2_U8: [u8; 32] = padded_u8_table(&MI_WIDTH_LOG2);
const MI_HEIGHT_LOG2_U8: [u8; 32] = padded_u8_table(&MI_HEIGHT_LOG2);
const PARTITION_SUBSIZE_U8: [[u8; 32]; PARTITION_SUBSIZE.len()] = {
    let (mut table, mut p) = ([[0; 32]; PARTITION_SUBSIZE.len()], 0);
    while p < PARTITION_SUBSIZE.len() {
        table[p] = padded_u8_table(&PARTITION_SUBSIZE[p]);
        p += 1;
    }
    table
};
const H_PARTITION_MIDSIZE_U8: [u8; 32] = padded_u8_table(&H_PARTITION_MIDSIZE);

const _: () = {
    let mut s = 0;
    while s < BLOCK_SIZES {
        assert!(PARTITION_SUBSIZE[PartitionType::None.index()][s] == s as i32);
        s += 1;
    }
};

/// A valid `bSize` below `BLOCK_SIZES`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockSize(u8);

impl BlockSize {
    pub(crate) fn new(index: usize) -> Result<Self, PartitionSizeError> {
        (index < BLOCK_SIZES).then_some(Self(index as u8)).ok_or(
            PartitionSizeError::BlockSizeOutOfRange {
                table: "bSize",
                b_size: index,
                max_exclusive: BLOCK_SIZES,
            },
        )
    }
    crate_getters! {
        /// Block size index.
        #[must_use] pub const fn index(self) -> usize => self.0 as usize;
        /// 4x4 block width.
        #[must_use] pub const fn num_4x4_wide(self) -> usize => self.num_4x4()[1];
        /// 4x4 block height.
        #[must_use] pub const fn num_4x4_high(self) -> usize => self.num_4x4()[0];
        /// `[Num_4x4_Blocks_High, Num_4x4_Blocks_Wide]`.
        #[must_use] pub const fn num_4x4(self) -> [usize; 2] { let [h, w] = NUM_4X4[self.0 as usize & 31]; [h as usize, w as usize] }
        /// Width in luma samples.
        #[must_use] pub const fn width_samples(self) -> usize => self.num_4x4_wide() * 4;
        /// Height in luma samples.
        #[must_use] pub const fn height_samples(self) -> usize => self.num_4x4_high() * 4;
        pub(crate) const fn entry(self, table: &[u8; 32]) -> usize => table[self.0 as usize & 31] as usize;
        pub(crate) const fn mi_width_log2(self) -> usize => self.entry(&MI_WIDTH_LOG2_U8);
        pub(crate) const fn mi_height_log2(self) -> usize => self.entry(&MI_HEIGHT_LOG2_U8);
        pub(crate) fn from_4x4_dimensions(w4: usize, h4: usize) -> Option<Self> {
            if !w4.is_power_of_two() || !h4.is_power_of_two() { return None; }
            let idx = *BLOCK_SIZE_BY_LOG2_4X4.get(w4.trailing_zeros() as usize)?.get(h4.trailing_zeros() as usize)?;
            (usize::from(idx) < BLOCK_SIZES).then_some(Self(idx))
        }
    }
}

pub_enums! {
    #[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
    pub enum PartitionSizeError {
        #[error("{table} block-size index {b_size} is outside 0..{max_exclusive}")]
        BlockSizeOutOfRange { table: &'static str, b_size: usize, max_exclusive: usize },
    }
}

crate_getters! {
    pub(crate) const fn partition_subsize(part: PartitionType, b_size: BlockSize) -> Option<BlockSize> => table_value(b_size.entry(&PARTITION_SUBSIZE_U8[part.index()]));
    pub(crate) const fn h_partition_midsize(b_size: BlockSize) -> Option<BlockSize> => table_value(b_size.entry(&H_PARTITION_MIDSIZE_U8));
    const fn table_value(value: usize) -> Option<BlockSize> => if value < BLOCK_SIZES { Some(BlockSize(value as u8)) } else { None };
}

#[cfg(test)]
#[path = "partition_size_tests.rs"]
mod tests;
