// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 tile-partitioning helpers and `tile_params()` syntax (§ 5.18.7.3–7).

use crate::error::{Error, Result, TileParamsErrorKind};
use crate::headers::sequence::{LevelIdx, SuperblockSize, Tier};
use crate::syntax::{SyntaxObserver, SyntaxReader};
/// `MAX_TILE_COLS` (AV2 § 3).
pub const MAX_TILE_COLS: u32 = 64;
/// `MAX_TILE_ROWS` (AV2 § 3).
pub const MAX_TILE_ROWS: u32 = 64;
/// `MAX_TILE_WIDTH` in luma samples (AV2 § 3).
pub const MAX_TILE_WIDTH: u32 = 4096;
/// `MAX_TILE_AREA` in luma samples (AV2 § 3).
pub const MAX_TILE_AREA: u32 = 4096 * 2304;
/// Entries a [`TileStarts`] holds.
pub const MAX_TILE_STARTS: usize = MAX_TILE_COLS as usize + 1;
const NO_LEVEL_IDX: u8 = 31;
/// `Num_4x4_Blocks_Wide[sbSize]` (AV2 § 9.3).
pub const fn num_4x4_blocks_wide(sb_size: SuperblockSize) -> u32 {
    match sb_size {
        SuperblockSize::Block64x64 => 16,
        SuperblockSize::Block128x128 => 32,
        SuperblockSize::Block256x256 => 64,
    }
}
/// `MI_SIZE_LOG2` (AV2 § 3).
pub const MI_SIZE_LOG2: u32 = 2;
/// `Mi_Width_Log2[sbSize]` (AV2 § 9.3).
pub const fn mi_width_log2(sb_size: SuperblockSize) -> u32 {
    match sb_size {
        SuperblockSize::Block64x64 => 4,
        SuperblockSize::Block128x128 => 5,
        SuperblockSize::Block256x256 => 6,
    }
}
const TILE_WIDTH_SCALING_FACTOR: [[u32; 31]; 2] = [
    [
        4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 8, 8, 8, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ],
    [
        4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 8, 8, 8, 8, 16, 16, 16, 16, 0, 0, 0, 0, 0, 0, 0,
        0, 0,
    ],
];
const TILE_AREA_SCALING_FACTOR: [[u32; 31]; 2] = [
    [
        4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 8, 8, 8, 8, 16, 16, 16, 16, 0, 0, 0, 0, 0, 0, 0,
        0, 0,
    ],
    [
        4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 16, 16, 16, 16, 32, 32, 32, 32, 0, 0, 0, 0, 0, 0,
        0, 0, 0,
    ],
];
#[doc(hidden)]
pub fn tile_scaling_factors(tier: Tier, level_idx: u8) -> Option<(u32, u32)> {
    let t = usize::from(matches!(tier, Tier::High));
    let w = *TILE_WIDTH_SCALING_FACTOR[t].get(level_idx as usize)?;
    let a = *TILE_AREA_SCALING_FACTOR[t].get(level_idx as usize)?;
    (w != 0 && a != 0).then_some((w, a))
}
/// `tile_log2(blkSize, target)` (§ 5.18.7.7): smallest `k` with `blkSize << k >= target`.
pub fn tile_log2(blk_size: u32, target: u32) -> u8 {
    let (mut k, mut scaled) = (0u32, blk_size);
    while k < 32 && scaled < target {
        scaled = scaled.saturating_mul(2);
        k += 1;
    }
    k as u8
}
/// A list with a fixed ceiling, held inline instead of on the heap.
#[derive(Clone, Copy, Debug, Eq)]
pub struct InlineVec<T, const N: usize> {
    values: [T; N],
    len: usize,
}
impl<T: Default, const N: usize> Default for InlineVec<T, N> {
    fn default() -> Self {
        Self {
            values: core::array::from_fn(|_| T::default()),
            len: 0,
        }
    }
}
impl<T: serde::Serialize, const N: usize> serde::Serialize for InlineVec<T, N> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> core::result::Result<S::Ok, S::Error> {
        s.collect_seq(&self.values[..self.len])
    }
}
impl<T: Default, const N: usize> InlineVec<T, N> {
    /// Collects `items`, or `None` when there are more than `N`.
    pub fn from_iter_checked(items: impl IntoIterator<Item = T>) -> Option<Self> {
        let mut built = Self::default();
        for item in items {
            built.push(item)?;
        }
        Some(built)
    }
}
impl<T: Copy, const N: usize> InlineVec<T, N> {
    /// Empty list for `const` contexts.
    pub const fn empty(fill: T) -> Self {
        Self {
            values: [fill; N],
            len: 0,
        }
    }
    /// Fixed-array constructor; panics at compile time if `M > N`.
    pub fn from_array<const M: usize>(fill: T, items: [T; M]) -> Self {
        const { assert!(M <= N, "more items than the InlineVec capacity") };
        let mut built = Self::empty(fill);
        built.values[..M].copy_from_slice(&items);
        built.len = M;
        built
    }
}
impl<T, const N: usize> InlineVec<T, N> {
    /// Appends one item, or `None` when full.
    #[must_use = "a full list drops the item"]
    pub fn push(&mut self, item: T) -> Option<()> {
        let slot = self.values.get_mut(self.len)?;
        *slot = item;
        self.len += 1;
        Some(())
    }
    /// Appends every item that fits, dropping excess items.
    pub fn extend_within(&mut self, items: impl IntoIterator<Item = T>) {
        for item in items {
            if self.push(item).is_none() {
                return;
            }
        }
    }
    /// Shortens the list to `len`.
    pub fn truncate(&mut self, len: usize) {
        self.len = self.len.min(len);
    }
    /// Backing array and live length for `const` readers.
    pub const fn as_array(&self) -> (&[T; N], usize) {
        (&self.values, self.len)
    }
}
impl<T, const N: usize> core::ops::Deref for InlineVec<T, N> {
    type Target = [T];
    fn deref(&self) -> &Self::Target {
        self.values.get(..self.len).unwrap_or(&[])
    }
}
impl<T, const N: usize> core::ops::DerefMut for InlineVec<T, N> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        let len = self.len;
        self.values.get_mut(..len).unwrap_or(&mut [])
    }
}
impl<'a, T, const N: usize> IntoIterator for &'a InlineVec<T, N> {
    type Item = &'a T;
    type IntoIter = core::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<'a, T, const N: usize> IntoIterator for &'a mut InlineVec<T, N> {
    type Item = &'a mut T;
    type IntoIter = core::slice::IterMut<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}
impl<T, const N: usize> AsRef<[T]> for InlineVec<T, N> {
    fn as_ref(&self) -> &[T] {
        self
    }
}
impl<T: PartialEq, const N: usize> PartialEq<[T]> for InlineVec<T, N> {
    fn eq(&self, other: &[T]) -> bool {
        self.as_ref() == other
    }
}
impl<T: PartialEq, const N: usize> PartialEq for InlineVec<T, N> {
    fn eq(&self, other: &Self) -> bool {
        self.as_ref() == other.as_ref()
    }
}
/// Tile start offsets: one per tile plus the trailing sentinel.
pub type TileStarts = InlineVec<u32, MAX_TILE_STARTS>;
pub_structs! {
    /// Superblock column/row starts produced by `uniform_spacing()` (§ 5.18.7.5).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TileSpacing {
        /// First superblock of each tile.
        pub starts: TileStarts,
        /// Number of tiles.
        pub count: u32,
    }
    /// Inputs to [`parse_tile_layout`] (§ 5.18.7.3).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct TileParamsInput {
        /// `FrameWidth` in luma samples.
        pub frame_width: u32,
        /// `FrameHeight` in luma samples.
        pub frame_height: u32,
        /// Superblock size for uniform spacing, which is that of the sequence.
        pub uniform_sb_size: SuperblockSize,
        /// Superblock size of the frame.
        pub sb_size: SuperblockSize,
        /// `IsBridge`: the spacing is uniform and no syntax element is read for it.
        pub is_bridge: bool,
        /// Tier for the tile size limits.
        pub seq_tier: Tier,
        /// Level for the tile size limits; 31 gives no limits.
        pub seq_level_idx: LevelIdx,
    }
    /// Parsed `tile_params()` result (§ 5.18.7.3).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct TileParams {
        /// Number of tile columns, 1 to [`MAX_TILE_COLS`].
        pub tile_cols: u32,
        /// Number of tile rows, 1 to [`MAX_TILE_ROWS`].
        pub tile_rows: u32,
        /// `TileColsLog2`, rounded up.
        pub tile_cols_log2: u8,
        /// `TileRowsLog2`, rounded up.
        pub tile_rows_log2: u8,
        /// Frame width in superblocks, rounded up.
        pub sb_cols: u32,
        /// Frame height in superblocks, rounded up.
        pub sb_rows: u32,
        /// `uniform_tile_spacing_flag`.
        pub uniform_spacing: bool,
        /// The last tile column ends exactly at the frame edge.
        pub covers_cols: bool,
        /// The last tile row ends exactly at the frame edge.
        pub covers_rows: bool,
    }
    /// Full `tile_params()` result with superblock start arrays (§ 5.18.7.3).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TileLayout {
        /// Counts and sizes.
        pub params: TileParams,
        /// First superblock column of each tile column.
        pub sb_col_starts: TileStarts,
        /// First superblock row of each tile row.
        pub sb_row_starts: TileStarts,
        /// Shift from the units of the starts to units of 4x4 luma samples.
        pub sb_shift2: u32,
    }
    /// Inputs to [`reuse_tile_params`] (§ 5.18.7.4).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ReuseTileParamsInput<'a> {
        /// The sequence header uses uniform spacing, so only its log2 counts apply.
        pub uniform_spacing: bool,
        /// First superblock row of each tile row in the sequence header.
        pub seq_sb_row_starts: &'a [u32],
        /// Tile rows in the sequence header.
        pub seq_tile_rows: u32,
        /// Log2 of the tile rows in the sequence header, for uniform spacing.
        pub seq_tile_rows_log2: u8,
        /// First superblock column of each tile column in the sequence header.
        pub seq_sb_col_starts: &'a [u32],
        /// Tile columns in the sequence header.
        pub seq_tile_cols: u32,
        /// Log2 of the tile columns in the sequence header, for uniform spacing.
        pub seq_tile_cols_log2: u8,
        /// Superblock size of the sequence.
        pub seq_sb_size: SuperblockSize,
        /// Superblock size of the frame.
        pub sb_size: SuperblockSize,
        /// `MiCols`: frame width in units of 4x4 luma samples.
        pub mi_cols: u32,
        /// `MiRows`: frame height in units of 4x4 luma samples.
        pub mi_rows: u32,
    }
    /// Result of [`reuse_tile_params`] (§ 5.18.7.4).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ReuseTileParams {
        /// First superblock row of each tile row.
        pub sb_row_starts: TileStarts,
        /// Number of tile rows, 1 to [`MAX_TILE_ROWS`].
        pub tile_rows: u32,
        /// `TileRowsLog2`, rounded up.
        pub tile_rows_log2: u8,
        /// First superblock column of each tile column.
        pub sb_col_starts: TileStarts,
        /// Number of tile columns, 1 to [`MAX_TILE_COLS`].
        pub tile_cols: u32,
        /// `TileColsLog2`, rounded up.
        pub tile_cols_log2: u8,
        /// Shift from the units of the starts to units of 4x4 luma samples.
        pub sb_shift2: u32,
    }
}
/// `uniform_spacing(tileLog2, mis, sbSize)` (§ 5.18.7.5).
pub fn uniform_spacing(tile_log2: u8, mis: u32, sb_size: SuperblockSize) -> TileSpacing {
    let (sb4x4, sb_shift) = (num_4x4_blocks_wide(sb_size), mi_width_log2(sb_size));
    let (sbs, full_sbs) = (mis.saturating_add(sb4x4 - 1) >> sb_shift, mis >> sb_shift);
    let tl2 = u32::from(tile_log2).min(31);
    let tile_sb = full_sbs >> tl2;
    let extra_sbs = if tile_sb == 0 {
        sbs
    } else {
        full_sbs - (tile_sb << tl2)
    };
    let num_tiles = 1u32 << tl2;
    let (mut starts, mut start_sb, mut i) = (TileStarts::default(), 0u32, 0u32);
    while i < num_tiles && start_sb < sbs {
        if starts.push(start_sb).is_none() {
            break;
        }
        start_sb += tile_sb + u32::from(i < extra_sbs);
        i += 1;
    }
    TileSpacing { starts, count: i }
}
noop_parsers! {
    /// Parses `tile_params()` (AV2 § 5.18.7.3).
    parse_tile_layout(input: TileParamsInput) -> TileLayout => parse_tile_layout_with_reader;
}
pub(crate) fn parse_tile_layout_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    input: TileParamsInput,
) -> Result<TileLayout> {
    sr.in_struct("tile_params", Some("5.18.7.3"), |sr| {
        let (sb4x4, sb_shift) = (
            num_4x4_blocks_wide(input.sb_size),
            mi_width_log2(input.sb_size),
        );
        let (mi_cols, mi_rows) = (
            2 * (input.frame_width.saturating_add(7) >> 3),
            2 * (input.frame_height.saturating_add(7) >> 3),
        );
        let (sb_cols, sb_rows) = (
            mi_cols.saturating_add(sb4x4 - 1) >> sb_shift,
            mi_rows.saturating_add(sb4x4 - 1) >> sb_shift,
        );
        let level_idx = input.seq_level_idx.get();
        let (max_w_sb, max_a_sb) = if level_idx != NO_LEVEL_IDX {
            let (wsf, asf) =
                tile_scaling_factors(input.seq_tier, level_idx).ok_or(Error::Unimplemented {
                    feature: "AV2-5.18.7.3-TILE-PARAMS",
                })?;
            (
                (wsf * MAX_TILE_WIDTH) >> (sb_shift + 4),
                (asf * MAX_TILE_AREA) >> (2 * (sb_shift + 2) + 2),
            )
        } else {
            (sb_cols, sb_cols.saturating_mul(sb_rows))
        };
        let min_l2_cols = tile_log2(max_w_sb, sb_cols);
        let max_l2_cols = tile_log2(1, sb_cols.min(MAX_TILE_COLS));
        let max_l2_rows = tile_log2(1, sb_rows.min(MAX_TILE_ROWS));
        let min_l2_tiles = min_l2_cols.max(tile_log2(max_a_sb, sb_rows.saturating_mul(sb_cols)));
        let uniform = sr.read_flag_or(
            !input.is_bridge,
            "uniform_tile_spacing_flag",
            "IsBridge",
            true,
        )?;
        let (
            tile_cols,
            tile_cols_log2,
            tile_rows,
            sb_col_starts,
            sb_row_starts,
            covers_cols,
            covers_rows,
        ) = if uniform {
            let mut inc_log2 = |mut l2: u8, max: u8, item, field| -> Result<u8> {
                let mut step = 0;
                while !input.is_bridge && l2 < max {
                    let inc = sr.in_loop_item(item, step, |sr| sr.read_bit(field))?;
                    step += 1;
                    if inc == 1 {
                        l2 += 1;
                    } else {
                        break;
                    }
                }
                Ok(l2)
            };
            let cols = uniform_spacing(
                inc_log2(
                    min_l2_cols,
                    max_l2_cols,
                    "col_inc",
                    "increment_tile_cols_log2",
                )?,
                mi_cols,
                input.uniform_sb_size,
            );
            let cols_l2 = tile_log2(1, cols.count);
            let rows = uniform_spacing(
                inc_log2(
                    min_l2_tiles.saturating_sub(cols_l2),
                    max_l2_rows,
                    "row_inc",
                    "increment_tile_rows_log2",
                )?,
                mi_rows,
                input.uniform_sb_size,
            );
            (
                cols.count,
                cols_l2,
                rows.count,
                cols.starts,
                rows.starts,
                true,
                true,
            )
        } else {
            let mut read_starts = |total, max_sb, max_n, item, field, kind| -> Result<_> {
                let (mut widest, mut start_sb, mut count, mut starts) =
                    (1u32, 0u32, 0u32, TileStarts::default());
                while start_sb < total {
                    if count >= max_n || starts.push(start_sb).is_none() {
                        let err = Error::InvalidTileParams {
                            offset: sr.byte_offset(),
                            bit_offset: sr.bit_offset(),
                            kind,
                        };
                        return sr.fail_here(Some(field), err);
                    }
                    let size = sr.in_loop_item(item, count as usize, |sr| {
                        sr.read_ns(field, (total - start_sb).min(max_sb))
                    })? + 1;
                    widest = widest.max(size);
                    start_sb += size;
                    count += 1;
                }
                Ok((starts, count, widest, start_sb == total))
            };
            let (cs, tc, widest, cc) = read_starts(
                sb_cols,
                max_w_sb,
                MAX_TILE_COLS,
                "col",
                "width_in_sbs_minus_1",
                TileParamsErrorKind::TileColsOutOfRange,
            )?;
            let tc_l2 = tile_log2(1, tc);
            let area = sb_rows.saturating_mul(sb_cols)
                >> if min_l2_tiles > 0 {
                    u32::from(min_l2_tiles) + 1
                } else {
                    0
                };
            let (rs, tr, _, cr) = read_starts(
                sb_rows,
                (area / widest).max(1),
                MAX_TILE_ROWS,
                "row",
                "height_in_sbs_minus_1",
                TileParamsErrorKind::TileRowsOutOfRange,
            )?;
            (tc, tc_l2, tr, cs, rs, cc, cr)
        };
        let sb_shift2 = mi_width_log2(if uniform {
            input.uniform_sb_size
        } else {
            input.sb_size
        });
        Ok(TileLayout {
            params: TileParams {
                tile_cols,
                tile_rows,
                tile_cols_log2,
                tile_rows_log2: tile_log2(1, tile_rows),
                sb_cols,
                sb_rows,
                uniform_spacing: uniform,
                covers_cols,
                covers_rows,
            },
            sb_col_starts,
            sb_row_starts,
            sb_shift2,
        })
    })
}
/// `reuse_tile_params()` (AV2 § 5.18.7.4).
pub fn reuse_tile_params(input: ReuseTileParamsInput<'_>) -> ReuseTileParams {
    if input.uniform_spacing {
        let cols = uniform_spacing(input.seq_tile_cols_log2, input.mi_cols, input.seq_sb_size);
        let rows = uniform_spacing(input.seq_tile_rows_log2, input.mi_rows, input.seq_sb_size);
        ReuseTileParams {
            tile_rows_log2: tile_log2(1, rows.count),
            tile_cols_log2: tile_log2(1, cols.count),
            tile_rows: rows.count,
            tile_cols: cols.count,
            sb_row_starts: rows.starts,
            sb_col_starts: cols.starts,
            sb_shift2: mi_width_log2(input.seq_sb_size),
        }
    } else {
        ReuseTileParams {
            sb_row_starts: TileStarts::from_iter_checked(input.seq_sb_row_starts.iter().copied())
                .unwrap_or_default(),
            tile_rows: input.seq_tile_rows,
            tile_rows_log2: tile_log2(1, input.seq_tile_rows),
            sb_col_starts: TileStarts::from_iter_checked(input.seq_sb_col_starts.iter().copied())
                .unwrap_or_default(),
            tile_cols: input.seq_tile_cols,
            tile_cols_log2: tile_log2(1, input.seq_tile_cols),
            sb_shift2: mi_width_log2(input.sb_size),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::span::ByteOffset;
    use crate::test_bits::{Bits, bits_bytes};
    fn input(w: u32, h: u32, level: u8) -> TileParamsInput {
        TileParamsInput {
            frame_width: w,
            frame_height: h,
            uniform_sb_size: SuperblockSize::Block64x64,
            sb_size: SuperblockSize::Block64x64,
            is_bridge: false,
            seq_tier: Tier::Main,
            seq_level_idx: LevelIdx::from_bits(level),
        }
    }
    fn unit_tile_run(b: &mut Bits, mut rem: u32, count: u32) {
        for _ in 0..count {
            b.ns(0, rem);
            rem -= 1;
        }
    }
    fn parse_layout(tp: TileParamsInput, f: impl FnOnce(&mut Bits)) -> (Result<TileLayout>, u64) {
        let data = bits_bytes(f);
        let mut r = BitReader::new(&data, ByteOffset::new(0));
        (parse_tile_layout(&mut r, tp), r.consumed_bits())
    }
    #[test]
    fn inline_vec_tile_log2_and_uniform_spacing_cases() {
        let mut trunc = InlineVec::<u8, 3>::from_iter_checked([1, 2]).unwrap();
        trunc.truncate(1);
        assert!(
            trunc == InlineVec::<u8, 3>::from_iter_checked([1]).unwrap()
                && trunc != InlineVec::default()
        );
        let mut list = InlineVec::<(), 65536>::from_iter_checked([(); 65536]).unwrap();
        assert!(list.len() == 65536 && list.push(()).is_none());
        list.truncate(usize::MAX);
        assert_eq!(list.len(), 65536);
        list.truncate(0);
        assert!(list.is_empty());
        let mut partial = InlineVec::<u8, 3>::from_array(0, [1]);
        assert_eq!(
            InlineVec::<u8, 3>::from_array(0, [1, 2, 3]),
            InlineVec::from_iter_checked([1, 2, 3]).unwrap()
        );
        assert!(
            partial.push(2).is_some()
                && *partial == [1, 2]
                && InlineVec::<u8, 3>::from_array(0, []).is_empty()
        );
        for (sz, t, exp) in [
            (64, 1, 0),
            (1, 1, 0),
            (1, 2, 1),
            (1, 3, 2),
            (1, 64, 6),
            (2, 8, 2),
            (0, 5, 32),
        ] {
            assert_eq!(tile_log2(sz, t), exp);
        }
        for sz in [0, 1, 2, 3, 5, 16, 63, 128, u32::MAX] {
            for t in [0, 1, 2, 3, 5, 6, 7, 63, 64, 65, u32::MAX - 1, u32::MAX] {
                let k = tile_log2(sz, t);
                let cov = u64::from(sz) << k;
                assert!((cov >= u64::from(t) || k == 32) && (k == 0 || cov / 2 < u64::from(t)));
            }
        }
        let s1 = uniform_spacing(0, 4, SuperblockSize::Block64x64);
        assert_eq!((s1.count, s1.starts.as_ref()), (1, &[0u32][..]));
        let s2 = uniform_spacing(1, 32, SuperblockSize::Block64x64);
        assert_eq!((s2.count, s2.starts.as_ref()), (2, &[0u32, 1][..]));
        for sz in [
            SuperblockSize::Block64x64,
            SuperblockSize::Block128x128,
            SuperblockSize::Block256x256,
        ] {
            let mis = 5 * num_4x4_blocks_wide(sz) + 1;
            assert_eq!(uniform_spacing(2, mis, sz).starts.as_ref(), [0, 2, 3, 4]);
            assert_eq!(
                uniform_spacing(3, mis, sz).starts.as_ref(),
                [0, 1, 2, 3, 4, 5]
            );
            assert_eq!(
                uniform_spacing(31, u32::MAX, sz).starts.len(),
                MAX_TILE_STARTS
            );
        }
    }
    #[test]
    fn parse_tile_layout_reuse_and_error_cases() {
        let (res, used) = parse_layout(input(16, 8, 0), |b| b.bit(1));
        let p = res.unwrap().params;
        assert_eq!(
            (
                p.uniform_spacing,
                p.tile_cols,
                p.tile_rows,
                p.sb_cols,
                p.sb_rows,
                p.covers_cols,
                p.covers_rows,
                used
            ),
            (true, 1, 1, 1, 1, true, true, 1)
        );
        let p = parse_layout(input(16, 8, 0), |b| b.bit(0))
            .0
            .unwrap()
            .params;
        assert_eq!(
            (
                p.uniform_spacing,
                p.tile_cols,
                p.tile_rows,
                p.covers_cols,
                p.covers_rows
            ),
            (false, 1, 1, true, true)
        );
        let (res, used) = parse_layout(input(128, 8, 0), |b| b.raw("00"));
        let l = res.unwrap();
        assert_eq!(
            (
                l.params.uniform_spacing,
                l.params.sb_cols,
                l.params.tile_cols,
                l.params.tile_rows,
                l.sb_shift2,
                used
            ),
            (false, 2, 2, 1, 4, 2)
        );
        assert_eq!(
            (l.sb_col_starts.as_ref(), l.sb_row_starts.as_ref()),
            (&[0u32, 1][..], &[0u32][..])
        );
        let l = parse_layout(input(256, 8, 0), |b| b.raw("1100")).0.unwrap();
        assert_eq!(
            (
                l.params.tile_cols,
                l.params.tile_rows,
                l.sb_shift2,
                l.sb_col_starts.as_ref(),
                l.sb_row_starts.as_ref()
            ),
            (2, 1, 4, &[0u32, 2][..], &[0u32][..])
        );
        let p = parse_layout(input(16, 8, NO_LEVEL_IDX), |b| b.bit(1))
            .0
            .unwrap()
            .params;
        assert_eq!((p.tile_cols, p.tile_rows), (1, 1));
        let p = parse_layout(
            input(MAX_TILE_COLS * 64, MAX_TILE_ROWS * 64, NO_LEVEL_IDX),
            |b| {
                b.bit(0);
                unit_tile_run(b, MAX_TILE_COLS, MAX_TILE_COLS);
                unit_tile_run(b, MAX_TILE_ROWS, MAX_TILE_ROWS);
            },
        )
        .0
        .unwrap()
        .params;
        assert_eq!(
            (p.uniform_spacing, p.tile_cols, p.tile_rows),
            (false, MAX_TILE_COLS, MAX_TILE_ROWS)
        );
        let p = parse_layout(input((MAX_TILE_COLS + 1) * 64, 64, NO_LEVEL_IDX), |b| {
            b.bit(1);
            for _ in 0..tile_log2(1, MAX_TILE_COLS) {
                b.bit(1);
            }
        })
        .0
        .unwrap()
        .params;
        assert_eq!(
            (p.uniform_spacing, p.tile_cols, p.tile_rows),
            (true, MAX_TILE_COLS, 1)
        );
        let r_uni = reuse_tile_params(ReuseTileParamsInput {
            uniform_spacing: true,
            seq_sb_row_starts: &[],
            seq_tile_rows: 0,
            seq_tile_rows_log2: 1,
            seq_sb_col_starts: &[],
            seq_tile_cols: 0,
            seq_tile_cols_log2: 1,
            seq_sb_size: SuperblockSize::Block64x64,
            sb_size: SuperblockSize::Block64x64,
            mi_cols: 64,
            mi_rows: 64,
        });
        assert_eq!(
            (
                r_uni.tile_cols,
                r_uni.tile_rows,
                r_uni.tile_cols_log2,
                r_uni.tile_rows_log2,
                r_uni.sb_shift2,
                r_uni.sb_col_starts.as_ref(),
                r_uni.sb_row_starts.as_ref()
            ),
            (2, 2, 1, 1, 4, &[0u32, 2][..], &[0u32, 2][..])
        );
        let r_non = reuse_tile_params(ReuseTileParamsInput {
            uniform_spacing: false,
            seq_sb_row_starts: &[0, 3],
            seq_tile_rows: 2,
            seq_tile_rows_log2: 1,
            seq_sb_col_starts: &[0, 1, 2],
            seq_tile_cols: 3,
            seq_tile_cols_log2: 2,
            seq_sb_size: SuperblockSize::Block64x64,
            sb_size: SuperblockSize::Block128x128,
            mi_cols: 64,
            mi_rows: 64,
        });
        assert_eq!(
            (
                r_non.tile_cols,
                r_non.tile_rows,
                r_non.tile_cols_log2,
                r_non.tile_rows_log2,
                r_non.sb_shift2,
                r_non.sb_col_starts.as_ref(),
                r_non.sb_row_starts.as_ref()
            ),
            (3, 2, 2, 1, 5, &[0u32, 1, 2][..], &[0u32, 3][..])
        );
        assert!(matches!(
            parse_layout(input((MAX_TILE_COLS + 1) * 64, 64, NO_LEVEL_IDX), |b| {
                b.bit(0);
                unit_tile_run(b, MAX_TILE_COLS + 1, MAX_TILE_COLS);
            })
            .0,
            Err(Error::InvalidTileParams {
                kind: TileParamsErrorKind::TileColsOutOfRange,
                ..
            })
        ));
        assert!(matches!(
            parse_layout(input(64, (MAX_TILE_ROWS + 1) * 64, NO_LEVEL_IDX), |b| {
                b.bit(0);
                unit_tile_run(b, 1, 1);
                unit_tile_run(b, MAX_TILE_ROWS + 1, MAX_TILE_ROWS);
            })
            .0,
            Err(Error::InvalidTileParams {
                kind: TileParamsErrorKind::TileRowsOutOfRange,
                ..
            })
        ));
        assert!(matches!(
            parse_layout(input(MAX_TILE_COLS * 64, 64, NO_LEVEL_IDX), |b| b.bit(0)).0,
            Err(Error::UnexpectedEof { .. })
        ));
        let mut r = BitReader::new(&[0xFF], ByteOffset::new(0));
        assert!(
            matches!(
                parse_tile_layout(&mut r, input(16, 8, 22)),
                Err(Error::Unimplemented {
                    feature: "AV2-5.18.7.3-TILE-PARAMS"
                })
            ) && r.consumed_bits() == 0
        );
        for tp in [
            input(16, 8, 0),
            input(u32::MAX, u32::MAX, 0),
            input(u32::MAX, u32::MAX, NO_LEVEL_IDX),
        ] {
            assert!(matches!(
                parse_tile_layout(&mut BitReader::new(&[], ByteOffset::new(0)), tp),
                Err(Error::UnexpectedEof { .. })
            ));
        }
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::span::ByteOffset;
    use proptest::prelude::*;
    fn sb_size(idx: u8) -> SuperblockSize {
        [
            SuperblockSize::Block64x64,
            SuperblockSize::Block128x128,
            SuperblockSize::Block256x256,
        ][(idx % 3) as usize]
    }
    proptest! {
        #[test]
        fn parse_tile_params_and_helpers_never_panic(
            data in proptest::collection::vec(any::<u8>(), 0..64),
            p in (1u32..=65536, 1u32..=65536, any::<u8>(), 0u8..=31, any::<bool>(), any::<bool>()),
            h in (any::<u32>(), any::<u32>(), 0u8..=8, any::<u32>()),
        ) {
            let ((frame_width, frame_height, sb, level, tier_high, is_bridge), (blk, target, tl2, mis)) = (p, h);
            let _ = parse_tile_layout(&mut BitReader::new(&data, ByteOffset::new(0)), TileParamsInput {
                frame_width, frame_height, uniform_sb_size: sb_size(sb), sb_size: sb_size(sb), is_bridge,
                seq_tier: if tier_high { Tier::High } else { Tier::Main }, seq_level_idx: LevelIdx::from_bits(level),
            });
            let _ = (tile_log2(blk, target), uniform_spacing(tl2, mis, sb_size(sb)));
        }
    }
}
