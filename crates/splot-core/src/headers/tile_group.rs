// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 tile-group prefixes, structural framing, and frame-header copies (§ 5.19).

use crate::bitio::BitReader;
use crate::error::{Error, Result};
use crate::headers::frame::{FrameHeaderPrefix, TileInfo, parse_frame_header_prefix_with_reader};
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::types::ObuType;
pub_structs! {
    /// Prefix-only parse of `tile_group_obu()` (AV2 § 5.19).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct TileGroupHeaderPrefix {
        /// `is_first_tile_group`: the first tile group of the frame.
        pub is_first_tile_group: bool,
        /// A frame header, or a copy of it, is in this tile group.
        pub frame_header_present_flag: bool,
        /// Prefix of the first frame header; `None` in later tile groups.
        pub frame_header: Option<FrameHeaderPrefix>,
        /// Payload bits before the end of the prefix.
        pub consumed_bits: u64,
    }
    /// Frame tile layout supplied to [`parse_tile_group_structure`] (AV2 § 5.18.7.2).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct TileGroupLayout {
        /// `TileCols * TileRows`.
        pub num_tiles: u32,
        /// `TileColsLog2`: with `tile_rows_log2`, the length of `tg_start` and `tg_end` in bits.
        pub tile_cols_log2: u8,
        /// `TileRowsLog2`: see `tile_cols_log2`.
        pub tile_rows_log2: u8,
    }
    /// Parse of `tile_group_obu()` § 5.19 structure after optional `frame_header()`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct TileGroupStructure {
        /// The tile group signals its first and last tile.
        pub tile_start_and_end_present_flag: bool,
        /// `TileNum` of the first tile in the group.
        pub tg_start: u32,
        /// `TileNum` of the last tile in the group.
        pub tg_end: u32,
        /// Whether the parser reached the tile data.
        pub outcome: TileGroupStructureOutcome,
        /// Payload bytes before the tile data; `None` when the header is truncated.
        pub header_bytes: Option<u64>,
        /// Bytes of tile data; `None` when the header is truncated.
        pub payload_size: Option<u64>,
    }
    /// Byte framing of one tile inside `tile_group_payload()` (AV2 § 5.20.1).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct TileFraming {
        /// Index of the tile in the frame, row by row.
        pub tile_num: u32,
        /// Position of the size field in the tile data; `None` when the tile has no such field.
        pub size_field_offset: Option<u64>,
        /// Position of the first coded byte in the tile data.
        pub tile_data_offset: u64,
        /// Coded size in bytes, without the size field.
        pub tile_size: u64,
    }
    /// Result of parsing § 5.20.1 per-tile framing over `tile_group_payload()`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TileGroupFraming {
        /// Tiles before the first defect.
        pub tiles: Vec<TileFraming>,
        /// Defect that stopped the parse, if any.
        pub defect: Option<TileFramingDefect>,
    }
}
pub_enums! {
    /// How far [`parse_tile_group_structure`] reached through the § 5.19 modeled region.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum TileGroupStructureOutcome {
        /// The header is complete.
        Complete,
        /// The OBU ends in the header.
        Truncated,
    }
    /// Provable § 5.20.1 tile-framing defect decidable from framing alone.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum TileFramingDefect {
        /// The tile data ends in a size field.
        SizeFieldTruncated {
            /// Index of the tile in the frame, row by row.
            tile_num: u32,
            /// Position of the size field in the tile data.
            size_field_offset: u64,
            /// Bytes from that position to the end.
            available: u64,
        },
        /// No bytes are left for the last tile.
        ZeroSizeTile {
            /// Index of the tile in the frame, row by row.
            tile_num: u32,
            /// Position in the tile data where the tile must start.
            tile_data_offset: u64,
        },
        /// A size field gives more bytes than the tile data has.
        TileSizeOverflowsPayload {
            /// Index of the tile in the frame, row by row.
            tile_num: u32,
            /// Position of the size field in the tile data.
            size_field_offset: u64,
            /// Coded size in bytes from the size field.
            tile_size: u64,
            /// Length of the size field.
            tile_size_bytes: u64,
            /// Bytes from the start of the size field to the end.
            remaining: u64,
        },
    }
    /// Outcome of comparing `frame_header_copy()` against a recorded first header (§ 5.18.1).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum FrameHeaderCopyOutcome {
        /// All bits are equal.
        Matches,
        /// A bit is different.
        Mismatch {
            /// Index of the first different bit.
            mismatch_bit: u64,
        },
        /// The payload ends before the copy is complete.
        Truncated {
            /// Bits of the copy that are available.
            available_bits: u64,
        },
    }
}
enum_labels! {
    /// Returns a stable snake-case label for tools and JSON output.
    TileGroupStructureOutcome.label { Self::Complete => "complete", Self::Truncated => "truncated" }
    /// Stable snake-case label for tools and JSON output.
    TileFramingDefect.label {
        Self::SizeFieldTruncated { .. } => "size-field-truncated",
        Self::TileSizeOverflowsPayload { .. } => "tile-size-overflows-payload",
        Self::ZeroSizeTile { .. } => "zero-size-tile",
    }
    /// Returns a stable snake-case label for tools and JSON output.
    FrameHeaderCopyOutcome.label {
        Self::Matches => "matches", Self::Mismatch { .. } => "mismatch",
        Self::Truncated { .. } => "truncated",
    }
}
noop_parsers! {
    /// Parses the `tile_group_obu()` prefix (AV2 § 5.19).
    parse_tile_group_prefix(obu_type: ObuType, first_picture_in_tu: Option<bool>) -> TileGroupHeaderPrefix => parse_tile_group_prefix_with_reader;
}
pub(crate) fn parse_tile_group_prefix_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    obu_type: ObuType,
    first_picture_in_tu: Option<bool>,
) -> Result<TileGroupHeaderPrefix> {
    sr.in_struct("tile_group_obu", Some("5.19"), |sr| {
        let start_bits = sr.consumed_bits();
        let is_first_tile_group = sr.read_flag("is_first_tile_group")?;
        let frame_header_present_flag = sr.read_flag_or(
            !is_first_tile_group,
            "frame_header_present_flag",
            "is_first_tile_group",
            true,
        )?;
        let frame_header = if frame_header_present_flag && is_first_tile_group {
            Some(sr.in_struct("frame_header_info", Some("5.18.2"), |sr| {
                parse_frame_header_prefix_with_reader(sr, obu_type, first_picture_in_tu)
            })?)
        } else {
            None
        };
        Ok(TileGroupHeaderPrefix {
            is_first_tile_group,
            frame_header_present_flag,
            frame_header,
            consumed_bits: sr.consumed_bits().saturating_sub(start_bits),
        })
    })
}
impl From<&TileInfo> for TileGroupLayout {
    fn from(i: &TileInfo) -> Self {
        Self::new(i.tile_cols, i.tile_rows, i.tile_cols_log2, i.tile_rows_log2)
    }
}
impl TileGroupLayout {
    /// Builds a layout from parsed tile counts and log2 sizes.
    pub fn new(tile_cols: u32, tile_rows: u32, tile_cols_log2: u8, tile_rows_log2: u8) -> Self {
        Self {
            num_tiles: tile_cols.saturating_mul(tile_rows),
            tile_cols_log2,
            tile_rows_log2,
        }
    }
    /// `tileBits = TileColsLog2 + TileRowsLog2` (AV2 § 5.19).
    pub fn tile_bits(self) -> u32 {
        (u32::from(self.tile_cols_log2) + u32::from(self.tile_rows_log2)).min(32)
    }
}
impl TileGroupStructure {
    #[cfg(test)]
    pub(crate) fn single_tile_first_group() -> Self {
        Self::whole_frame(1)
    }
    /// Builds the structure of one tile group carrying all `num_tiles` tiles (§ 5.19).
    pub fn whole_frame(num_tiles: u32) -> Self {
        Self {
            tile_start_and_end_present_flag: false,
            tg_start: 0,
            tg_end: num_tiles.saturating_sub(1),
            outcome: TileGroupStructureOutcome::Complete,
            header_bytes: None,
            payload_size: None,
        }
    }
    /// Returns the `tile_group_payload()` slice and effective `TileSizeBytes` (§ 5.20.1).
    pub fn payload_region<'a>(
        &self,
        obu_payload: &'a [u8],
        tile_size_bytes: Option<u32>,
    ) -> Option<(&'a [u8], u32)> {
        let (hb, ps) = self
            .header_bytes
            .zip(self.payload_size)
            .filter(|_| self.tg_end >= self.tg_start)?;
        let tsb = tile_size_bytes
            .filter(|t| (1..=4).contains(t))
            .or_else(|| (self.tg_end == self.tg_start).then_some(1))?;
        let start = usize::try_from(hb).ok()?;
        let end = usize::try_from(hb.saturating_add(ps))
            .unwrap_or(usize::MAX)
            .min(obu_payload.len());
        Some((obu_payload.get(start..end)?, tsb))
    }
}
/// Parses `tile_group_obu()` § 5.19 structure following `frame_header()`.
///
/// # Errors
/// Returns [`Error::InvalidByteAlignment`] on non-zero alignment bits; EOF is reported as [`TileGroupStructureOutcome::Truncated`].
pub fn parse_tile_group_structure(
    reader: &mut BitReader<'_>,
    layout: TileGroupLayout,
    sz: u64,
) -> Result<TileGroupStructure> {
    parse_tile_group_structure_inner(reader, layout, sz, false, None)
}
/// [`parse_tile_group_structure`] with optional BRU per-tile active flags.
///
/// # Errors
/// As [`parse_tile_group_structure`].
pub fn parse_tile_group_structure_with_bru(
    reader: &mut BitReader<'_>,
    layout: TileGroupLayout,
    sz: u64,
    bru_tile_active: Option<&mut Vec<bool>>,
) -> Result<TileGroupStructure> {
    let use_bru = bru_tile_active.is_some();
    parse_tile_group_structure_inner(reader, layout, sz, use_bru, bru_tile_active)
}
/// [`parse_tile_group_structure`] skipping BRU active flags when `use_bru` is set.
///
/// # Errors
/// As [`parse_tile_group_structure`].
pub fn parse_tile_group_structure_bru(
    reader: &mut BitReader<'_>,
    layout: TileGroupLayout,
    sz: u64,
    use_bru: bool,
) -> Result<TileGroupStructure> {
    parse_tile_group_structure_inner(reader, layout, sz, use_bru, None)
}
fn parse_tile_group_structure_inner(
    reader: &mut BitReader<'_>,
    layout: TileGroupLayout,
    sz: u64,
    use_bru: bool,
    mut bru_tile_active: Option<&mut Vec<bool>>,
) -> Result<TileGroupStructure> {
    let num_tiles = layout.num_tiles;
    let mut s = TileGroupStructure::whole_frame(num_tiles);
    let result = (|| -> Result<()> {
        if num_tiles > 1 && reader.read_flag()? {
            s.tile_start_and_end_present_flag = true;
            let bits = layout.tile_bits();
            s.tg_start = reader.read_bits(bits)?;
            s.tg_end = reader.read_bits(bits)?;
        }
        if use_bru {
            let count = if s.tg_end >= s.tg_start {
                u64::from(s.tg_end - s.tg_start) + 1
            } else {
                0
            };
            if let Some(actives) = bru_tile_active.as_deref_mut() {
                actives.clear();
                for _ in 0..count {
                    actives.push(num_tiles <= 1 || reader.read_flag()?);
                }
            } else if num_tiles > 1 {
                reader.skip_bits(count)?;
            }
        }
        reader.byte_align_zero()
    })();
    match result {
        Ok(()) => {
            let hb = reader.consumed_bits() / 8;
            (s.header_bytes, s.payload_size) = (Some(hb), Some(sz.saturating_sub(hb)));
            Ok(s)
        }
        Err(Error::UnexpectedEof { .. }) => {
            s.outcome = TileGroupStructureOutcome::Truncated;
            Ok(s)
        }
        Err(other) => Err(other),
    }
}
impl TileFramingDefect {
    /// `TileNum` of the offending tile.
    pub const fn tile_num(self) -> u32 {
        match self {
            Self::SizeFieldTruncated { tile_num, .. }
            | Self::TileSizeOverflowsPayload { tile_num, .. }
            | Self::ZeroSizeTile { tile_num, .. } => tile_num,
        }
    }
    /// Byte offset of the offending tile's size field or data region.
    pub const fn size_field_offset(self) -> u64 {
        match self {
            Self::SizeFieldTruncated {
                size_field_offset: o,
                ..
            }
            | Self::TileSizeOverflowsPayload {
                size_field_offset: o,
                ..
            }
            | Self::ZeroSizeTile {
                tile_data_offset: o,
                ..
            } => o,
        }
    }
}
impl TileGroupFraming {
    /// Empty reusable storage for [`parse_tile_group_framing_into`].
    pub const fn empty() -> Self {
        Self {
            tiles: Vec::new(),
            defect: None,
        }
    }
    /// Builds framing for one tile occupying the whole payload (§ 5.20.1).
    pub fn single_tile(tile_size: u64) -> Self {
        Self::tiles(&[tile_size], 1)
    }
    /// Builds framing of tiles of `tile_sizes` bytes with `tile_size_bytes` headers (§ 5.20.1).
    pub fn tiles(tile_sizes: &[u64], tile_size_bytes: u32) -> Self {
        let (mut offset, mut defect, last) = (0u64, None, tile_sizes.len().saturating_sub(1));
        let tiles = tile_sizes
            .iter()
            .enumerate()
            .map(|(i, &tile_size)| {
                let size_field_offset = (i != last).then_some(offset);
                if i != last {
                    offset += u64::from(tile_size_bytes);
                }
                let tile_num = i as u32;
                if tile_size == 0 && defect.is_none() {
                    defect = Some(TileFramingDefect::ZeroSizeTile {
                        tile_num,
                        tile_data_offset: offset,
                    });
                }
                let tile = TileFraming {
                    tile_num,
                    size_field_offset,
                    tile_data_offset: offset,
                    tile_size,
                };
                offset += tile_size;
                tile
            })
            .collect();
        Self { tiles, defect }
    }
}
/// Parses § 5.20.1 per-tile framing of a `tile_group_payload()` region.
pub fn parse_tile_group_framing(
    payload: &[u8],
    tg_start: u32,
    tg_end: u32,
    tile_size_bytes: u32,
    is_bridge: bool,
) -> TileGroupFraming {
    let mut framing = TileGroupFraming::empty();
    parse_tile_group_framing_into(
        &mut framing,
        payload,
        tg_start,
        tg_end,
        tile_size_bytes,
        is_bridge,
    );
    framing
}
fn clamped_tile_group_end(tg_start: u32, tg_end: u32) -> Option<u32> {
    let max_tiles = crate::tile::MAX_TILE_COLS * crate::tile::MAX_TILE_ROWS;
    let clamped = tg_end.min(tg_start.saturating_add(max_tiles - 1));
    (clamped >= tg_start).then_some(clamped)
}
/// Parses tile framing into storage retained by the caller.
pub fn parse_tile_group_framing_into(
    framing: &mut TileGroupFraming,
    payload: &[u8],
    tg_start: u32,
    tg_end: u32,
    tile_size_bytes: u32,
    is_bridge: bool,
) {
    framing.tiles.clear();
    framing.defect = None;
    let Some(end) = clamped_tile_group_end(tg_start, tg_end) else {
        return;
    };
    framing
        .tiles
        .try_reserve_exact(usize::try_from(end.saturating_sub(tg_start)).unwrap_or(0) + 1)
        .ok();
    framing.defect =
        walk_tile_group_framing(payload, tg_start, end, tile_size_bytes, is_bridge, |t| {
            framing.tiles.push(t);
        });
}
/// Validates tile framing without allocating a per-tile span table.
pub fn check_tile_group_framing(
    payload: &[u8],
    tg_start: u32,
    tg_end: u32,
    tile_size_bytes: u32,
    is_bridge: bool,
) -> Option<TileFramingDefect> {
    let end = clamped_tile_group_end(tg_start, tg_end)?;
    walk_tile_group_framing(payload, tg_start, end, tile_size_bytes, is_bridge, |_| ())
}
fn walk_tile_group_framing(
    payload: &[u8],
    tg_start: u32,
    tg_end: u32,
    tile_size_bytes: u32,
    is_bridge: bool,
    mut on_tile: impl FnMut(TileFraming),
) -> Option<TileFramingDefect> {
    let (region_len, tsb) = (payload.len() as u64, u64::from(tile_size_bytes.clamp(1, 4)));
    let (mut pos, mut sz) = (0u64, region_len);
    for tile_num in tg_start..=tg_end {
        if tile_num == tg_end {
            on_tile(TileFraming {
                tile_num,
                size_field_offset: None,
                tile_data_offset: pos,
                tile_size: sz,
            });
            return (sz == 0 && !is_bridge).then_some(TileFramingDefect::ZeroSizeTile {
                tile_num,
                tile_data_offset: pos,
            });
        }
        if is_bridge {
            on_tile(TileFraming {
                tile_num,
                size_field_offset: None,
                tile_data_offset: pos,
                tile_size: 0,
            });
            continue;
        }
        let size_field_offset = pos;
        if pos.saturating_add(tsb) > region_len {
            return Some(TileFramingDefect::SizeFieldTruncated {
                tile_num,
                size_field_offset,
                available: region_len.saturating_sub(pos),
            });
        }
        let mut tile_size_minus_1 = 0u64;
        for i in 0..tsb {
            tile_size_minus_1 |= u64::from(payload[(pos + i) as usize]) << (i * 8);
        }
        let tile_size = tile_size_minus_1 + 1;
        let claimed = tile_size.saturating_add(tsb);
        if claimed > sz {
            return Some(TileFramingDefect::TileSizeOverflowsPayload {
                tile_num,
                size_field_offset,
                tile_size,
                tile_size_bytes: tsb,
                remaining: sz,
            });
        }
        on_tile(TileFraming {
            tile_num,
            size_field_offset: Some(size_field_offset),
            tile_data_offset: pos + tsb,
            tile_size,
        });
        pos += claimed;
        sz -= claimed;
    }
    None
}
/// `NumFrameHeaderBits` plus recorded bits of a completed first frame header (§ 5.18.1).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecordedFrameHeaderBits {
    num_frame_header_bits: u64,
    bits: Vec<u8>,
}
impl RecordedFrameHeaderBits {
    /// Keeps the header prefix parsed from the start of `bits`.
    pub fn from_parsed_prefix(mut bits: Vec<u8>, num_frame_header_bits: u64) -> Self {
        let num_frame_header_bits =
            num_frame_header_bits.min((bits.len() as u64).saturating_mul(8));
        bits.truncate(num_frame_header_bits.div_ceil(8) as usize);
        let tail = num_frame_header_bits % 8;
        if let Some(byte) = bits.last_mut().filter(|_| tail != 0) {
            *byte &= u8::MAX << (8 - tail);
        }
        Self {
            num_frame_header_bits,
            bits,
        }
    }
    /// Records `num_frame_header_bits` bits starting at `reader`'s current position.
    ///
    /// # Errors
    /// Returns [`Error::UnexpectedEof`] if fewer than `num_frame_header_bits` bits remain.
    pub fn record(reader: &mut BitReader<'_>, num_frame_header_bits: u64) -> Result<Self> {
        let mut recorded = Self {
            num_frame_header_bits: 0,
            bits: Vec::new(),
        };
        recorded.record_into(reader, num_frame_header_bits)?;
        Ok(recorded)
    }
    /// Records `num_frame_header_bits` bits from `reader`, reusing `self`'s backing buffer.
    ///
    /// # Errors
    /// Returns [`Error::UnexpectedEof`] if fewer than `num_frame_header_bits` bits remain.
    pub fn record_into(
        &mut self,
        reader: &mut BitReader<'_>,
        num_frame_header_bits: u64,
    ) -> Result<()> {
        if reader.remaining_bits() < num_frame_header_bits {
            let needed = num_frame_header_bits.saturating_sub(reader.remaining_bits());
            return Err(Error::UnexpectedEof {
                offset: reader.byte_offset(),
                needed: usize::try_from(needed.div_ceil(8)).unwrap_or(usize::MAX),
            });
        }
        self.bits.clear();
        self.bits
            .reserve(usize::try_from(num_frame_header_bits.div_ceil(8)).unwrap_or(usize::MAX));
        for _ in 0..(num_frame_header_bits / 8) {
            self.bits.push(reader.read_bits(8)? as u8);
        }
        let rem = (num_frame_header_bits % 8) as u32;
        if rem != 0 {
            self.bits.push((reader.read_bits(rem)? << (8 - rem)) as u8);
        }
        self.num_frame_header_bits = num_frame_header_bits;
        Ok(())
    }
    /// `NumFrameHeaderBits`: the recorded first header's exact bit length.
    pub const fn num_frame_header_bits(&self) -> u64 {
        self.num_frame_header_bits
    }
    /// Recorded bit at offset `index` (MSB-first), or `None` past the end.
    pub fn bit(&self, index: u64) -> Option<bool> {
        if index >= self.num_frame_header_bits {
            return None;
        }
        self.bits
            .get((index / 8) as usize)
            .map(|b| (b >> (7 - (index % 8) as u32)) & 1 != 0)
    }
    /// Writes all recorded header bits MSB-first into `writer`.
    ///
    /// # Errors
    /// Returns any underlying writer error.
    #[cfg(any(test, feature = "bitstream-writer"))]
    #[doc(hidden)]
    pub fn write_to(&self, writer: &mut crate::write::BitWriter) -> crate::write::WriteResult<()> {
        let (full, rem) = (
            (self.num_frame_header_bits / 8) as usize,
            (self.num_frame_header_bits % 8) as u32,
        );
        if let Some(prefix) = self.bits.get(..full) {
            writer.write_le(prefix)?;
        }
        if rem != 0
            && let Some(&last) = self.bits.get(full)
        {
            writer.write_bits(u32::from(last >> (8 - rem)), rem)?;
        }
        Ok(())
    }
}
/// Parses `frame_header_copy()` and compares bit-for-bit against `recorded` (§ 5.18.1 / § 6.17.1).
pub fn parse_frame_header_copy(
    reader: &mut BitReader<'_>,
    recorded: &RecordedFrameHeaderBits,
) -> FrameHeaderCopyOutcome {
    let (total, mut index) = (recorded.num_frame_header_bits(), 0u64);
    for &expected in recorded.bits.iter().take((total / 8) as usize) {
        if reader.remaining_bits() < 8 {
            break;
        }
        let Ok(actual) = reader.read_bits(8) else {
            break;
        };
        let diff = (actual as u8) ^ expected;
        if diff != 0 {
            return FrameHeaderCopyOutcome::Mismatch {
                mismatch_bit: index + u64::from(diff.leading_zeros()),
            };
        }
        index += 8;
    }
    while index < total {
        let Ok(actual) = reader.read_bit() else {
            return FrameHeaderCopyOutcome::Truncated {
                available_bits: index,
            };
        };
        let actual = actual != 0;
        if actual != recorded.bit(index).unwrap_or(actual) {
            return FrameHeaderCopyOutcome::Mismatch {
                mismatch_bit: index,
            };
        }
        index += 1;
    }
    FrameHeaderCopyOutcome::Matches
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::test_bits::{Bits, bits_bytes, parse_bits, reader_at_zero, tbits};
    use FrameHeaderCopyOutcome as CopyOut;
    use TileFramingDefect as Defect;
    use TileGroupStructureOutcome as StructOut;
    fn record_bits(bits: &str) -> (RecordedFrameHeaderBits, Vec<u8>) {
        let data = bits_bytes(|b| b.raw(bits));
        (
            RecordedFrameHeaderBits::record(&mut reader_at_zero(&data), bits.len() as u64).unwrap(),
            data,
        )
    }
    fn run_structure(
        prefix: usize,
        body: impl FnOnce(&mut Bits),
        resize: Option<usize>,
        layout: TileGroupLayout,
        sz: u64,
    ) -> Result<TileGroupStructure> {
        let mut data = bits_bytes(|b| {
            for _ in 0..prefix {
                b.bit(1);
            }
            body(b);
        });
        if let Some(n) = resize {
            data.resize(n, 0);
        }
        let mut r = reader_at_zero(&data);
        for _ in 0..prefix {
            r.read_bit().unwrap();
        }
        parse_tile_group_structure(&mut r, layout, sz)
    }
    fn le_size(v: u64, n: u32) -> Vec<u8> {
        (0..n).map(|i| ((v >> (i * 8)) & 0xFF) as u8).collect()
    }
    #[test]
    fn tile_group_prefix_reads_first_tile_group_and_frame_header() {
        let p = parse_bits(
            |b| tbits! { b; bit(1), uvlc(0), uvlc(2) },
            |r| parse_tile_group_prefix(r, ObuType::ClosedLoopKey, Some(true)),
        )
        .unwrap();
        let fh = p.frame_header.unwrap();
        assert_eq!(
            (
                p.is_first_tile_group,
                p.frame_header_present_flag,
                fh.cur_mfh_id.is_zero(),
                fh.seq_header_id_in_frame_header,
                fh.starts_cvs
            ),
            (true, true, true, Some(2), Some(true))
        );
        for (raw, present) in [("00", false), ("01", true)] {
            let p = parse_bits(
                |b| b.raw(raw),
                |r| parse_tile_group_prefix(r, ObuType::RegularTileGroup, Some(false)),
            )
            .unwrap();
            assert_eq!(
                (
                    p.is_first_tile_group,
                    p.frame_header_present_flag,
                    p.frame_header,
                    p.consumed_bits
                ),
                (false, present, None, 2)
            );
        }
        assert!(matches!(
            parse_tile_group_prefix(&mut reader_at_zero(&[]), ObuType::ClosedLoopKey, Some(true)),
            Err(Error::UnexpectedEof { .. })
        ));
    }
    #[test]
    fn recorded_frame_header_bits_round_trips_through_copy() {
        let bytes = [0x93, 0x7d, 0xff];
        for n in 0..=24 {
            assert_eq!(
                RecordedFrameHeaderBits::from_parsed_prefix(bytes.to_vec(), n),
                RecordedFrameHeaderBits::record(&mut reader_at_zero(&bytes), n).unwrap()
            );
        }
        let (rec, data) = record_bits("10110010110");
        let mut r = reader_at_zero(&data);
        assert_eq!(
            (
                rec.num_frame_header_bits(),
                parse_frame_header_copy(&mut r, &rec),
                r.consumed_bits()
            ),
            (11, CopyOut::Matches, 11)
        );
        for (buf, n) in [
            (&[0b1010_0000u8][..], 16u64),
            (&[][..], u64::MAX),
            (&[0xFF; 4][..], 1u64 << 40),
        ] {
            assert!(matches!(
                RecordedFrameHeaderBits::record(&mut reader_at_zero(buf), n),
                Err(Error::UnexpectedEof { .. })
            ));
        }
    }
    #[test]
    fn frame_header_copy_reports_mismatch_and_truncation() {
        for (recorded, probe, expected) in [
            (
                "101100101",
                "101101101",
                CopyOut::Mismatch { mismatch_bit: 5 },
            ),
            (
                "1011001011",
                "101100",
                CopyOut::Mismatch { mismatch_bit: 6 },
            ),
            (
                "10110010110100111010",
                "101100101101",
                CopyOut::Mismatch { mismatch_bit: 14 },
            ),
            (
                "10110010110100111010",
                "10110010",
                CopyOut::Truncated { available_bits: 8 },
            ),
        ] {
            let (rec, _) = record_bits(recorded);
            assert_eq!(
                parse_frame_header_copy(&mut reader_at_zero(&bits_bytes(|b| b.raw(probe))), &rec),
                expected
            );
        }
    }
    #[test]
    fn structure_single_tile_infers_range_and_payload_boundary() {
        for (c, r, cl, rl, bits, tiles) in [
            (2, 1, 1, 0, 1, 2),
            (4, 4, 2, 2, 4, 16),
            (64, 64, 6, 6, 12, 4096),
            (0, 0, 200, 200, 32, 0),
        ] {
            let l = TileGroupLayout::new(c, r, cl, rl);
            assert_eq!((l.tile_bits(), l.num_tiles), (bits, tiles));
        }
        let s = run_structure(1, |_| {}, Some(4), TileGroupLayout::new(1, 1, 0, 0), 4).unwrap();
        assert_eq!(
            (
                s.tile_start_and_end_present_flag,
                s.tg_start,
                s.tg_end,
                s.outcome,
                s.header_bytes,
                s.payload_size
            ),
            (false, 0, 0, StructOut::Complete, Some(1), Some(3))
        );
    }
    #[test]
    fn structure_multi_tile_reads_flag_and_explicit_range() {
        let s = run_structure(
            1,
            |b| tbits! { b; bit(1), f(1, 2), f(3, 2) },
            Some(8),
            TileGroupLayout::new(2, 2, 1, 1),
            8,
        )
        .unwrap();
        assert_eq!(
            (
                s.tile_start_and_end_present_flag,
                s.tg_start,
                s.tg_end,
                s.outcome,
                s.header_bytes,
                s.payload_size
            ),
            (true, 1, 3, StructOut::Complete, Some(1), Some(7))
        );
    }
    #[test]
    fn structure_multi_tile_flag_zero_infers_full_range() {
        for (resize, sz, payload) in [(Some(4), 4, 3), (None, 1, 0)] {
            let s = run_structure(
                1,
                |b| b.bit(0),
                resize,
                TileGroupLayout::new(2, 2, 1, 1),
                sz,
            )
            .unwrap();
            assert_eq!(
                (
                    s.tile_start_and_end_present_flag,
                    s.tg_start,
                    s.tg_end,
                    s.outcome,
                    s.header_bytes,
                    s.payload_size
                ),
                (false, 0, 3, StructOut::Complete, Some(1), Some(payload))
            );
        }
    }
    #[test]
    fn structure_eof_inside_range_is_truncation_preserving_facts() {
        let s = run_structure(
            6,
            |b| b.raw("10"),
            Some(1),
            TileGroupLayout::new(2, 2, 1, 1),
            1,
        )
        .unwrap();
        assert_eq!(
            (
                s.tile_start_and_end_present_flag,
                s.outcome,
                s.header_bytes,
                s.payload_size
            ),
            (true, StructOut::Truncated, None, None)
        );
    }
    #[test]
    fn structure_eof_before_flag_is_truncation() {
        let s = run_structure(8, |_| {}, Some(1), TileGroupLayout::new(2, 2, 1, 1), 1).unwrap();
        assert_eq!(
            (
                s.tile_start_and_end_present_flag,
                s.tg_start,
                s.tg_end,
                s.outcome
            ),
            (false, 0, 3, StructOut::Truncated)
        );
    }
    #[test]
    fn structure_nonzero_byte_alignment_pad_is_invalid() {
        assert!(matches!(
            run_structure(
                1,
                |b| b.bit(1),
                Some(4),
                TileGroupLayout::new(1, 1, 0, 0),
                4
            ),
            Err(Error::InvalidByteAlignment { .. })
        ));
    }
    #[test]
    fn framing_single_tile_takes_whole_region_no_size_field() {
        let f = parse_tile_group_framing(&[0xAA; 5], 0, 0, 1, false);
        assert_eq!(
            (
                f.defect,
                f.tiles.len(),
                f.tiles[0].tile_num,
                f.tiles[0].size_field_offset,
                f.tiles[0].tile_data_offset,
                f.tiles[0].tile_size
            ),
            (None, 1, 0, None, 0, 5)
        );
        let mut reuse = TileGroupFraming::empty();
        parse_tile_group_framing_into(&mut reuse, &[], 0, 0, 1, false);
        assert!(matches!(reuse.defect, Some(Defect::ZeroSizeTile { .. })));
        let cap = reuse.tiles.capacity();
        parse_tile_group_framing_into(&mut reuse, &[0x80], 0, 0, 1, false);
        assert!(reuse.defect.is_none() && reuse.tiles.len() == 1 && reuse.tiles.capacity() >= cap);
        parse_tile_group_framing_into(&mut reuse, &[], 0, 1, 1, false);
        assert!(
            matches!(reuse.defect, Some(Defect::SizeFieldTruncated { .. }))
                && reuse.tiles.is_empty()
        );
        let bounded = parse_tile_group_framing(&[], 0, u32::MAX, 1, true);
        assert!(bounded.tiles.len() <= 4096 && bounded.tiles.capacity() <= 4096);
        let empty = parse_tile_group_framing(&[0u8; 4], 2, 1, 1, false);
        assert!(empty.tiles.is_empty() && empty.defect.is_none());
    }
    #[test]
    fn single_tile_constructor_matches_parser() {
        assert_eq!(
            TileGroupFraming::single_tile(5),
            parse_tile_group_framing(&[0xAA; 5], 0, 0, 1, false)
        );
    }
    #[test]
    fn single_tile_constructor_matches_parser_for_zero_size() {
        let parsed = parse_tile_group_framing(&[], 0, 0, 1, false);
        assert!(matches!(
            parsed.defect,
            Some(Defect::ZeroSizeTile { tile_num: 0, .. })
        ));
        assert_eq!(TileGroupFraming::single_tile(0), parsed);
    }
    #[test]
    fn single_tile_first_group_structure_has_canonical_fields() {
        let s = TileGroupStructure::single_tile_first_group();
        assert_eq!(
            (
                s.tile_start_and_end_present_flag,
                s.tg_start,
                s.tg_end,
                s.outcome,
                s.header_bytes,
                s.payload_size
            ),
            (false, 0, 0, StructOut::Complete, None, None)
        );
    }
    #[test]
    fn single_tile_framing_write_then_reparse_round_trips() {
        let mut w = crate::write::BitWriter::new();
        w.write_le(&[0xDE, 0xAD, 0xBE, 0xEF]).unwrap();
        let bytes = w.into_bytes();
        assert_eq!(
            parse_tile_group_framing(&bytes, 0, 0, 1, false),
            TileGroupFraming::single_tile(bytes.len() as u64)
        );
    }
    #[test]
    fn single_tile_first_group_structure_round_trips() {
        let mut w = crate::write::BitWriter::new();
        w.write_flag(true).unwrap();
        w.align_to_byte();
        w.write_le(&[0x11, 0x22]).unwrap();
        let bytes = w.into_bytes();
        let mut r = reader_at_zero(&bytes);
        assert!(r.read_flag().unwrap());
        let s = parse_tile_group_structure(
            &mut r,
            TileGroupLayout::new(1, 1, 0, 0),
            bytes.len() as u64,
        )
        .unwrap();
        assert_eq!(
            (
                s.tile_start_and_end_present_flag,
                s.tg_start,
                s.tg_end,
                s.outcome,
                s.header_bytes,
                s.payload_size
            ),
            (false, 0, 0, StructOut::Complete, Some(1), Some(2))
        );
    }
    #[test]
    fn framing_multi_tile_records_sizes_and_offsets() {
        let mut r = Vec::new();
        r.extend(le_size(2, 2));
        r.extend([0x10, 0x11, 0x12]);
        r.extend(le_size(1, 2));
        r.extend([0x20, 0x21, 0x30, 0x31, 0x32, 0x33, 0x34]);
        let f = parse_tile_group_framing(&r, 0, 2, 2, false);
        assert_eq!((f.defect, f.tiles.len()), (None, 3));
        for (i, exp) in [(Some(0), 2, 3), (Some(5), 7, 2), (None, 9, 5)]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                (
                    f.tiles[i].size_field_offset,
                    f.tiles[i].tile_data_offset,
                    f.tiles[i].tile_size
                ),
                exp
            );
        }
    }
    #[test]
    fn framing_bridge_tiles_read_no_size_field() {
        let f = parse_tile_group_framing(&[0xCC; 8], 0, 2, 2, true);
        assert_eq!(
            (
                f.defect,
                f.tiles.len(),
                f.tiles[0].size_field_offset,
                f.tiles[0].tile_size,
                f.tiles[1].size_field_offset,
                f.tiles[2].size_field_offset,
                f.tiles[2].tile_size
            ),
            (None, 3, None, 0, None, None, 8)
        );
    }
    #[test]
    fn framing_flags_size_field_truncated() {
        let f = parse_tile_group_framing(&[0x01, 0x02], 0, 1, 3, false);
        assert!(f.tiles.is_empty());
        assert_eq!(
            f.defect,
            Some(Defect::SizeFieldTruncated {
                tile_num: 0,
                size_field_offset: 0,
                available: 2
            })
        );
    }
    #[test]
    fn framing_flags_tile_size_overflows_payload() {
        let f = parse_tile_group_framing(&[250, 0, 0, 0, 0, 0], 0, 1, 1, false);
        assert!(f.tiles.is_empty());
        assert_eq!(
            f.defect,
            Some(Defect::TileSizeOverflowsPayload {
                tile_num: 0,
                size_field_offset: 0,
                tile_size: 251,
                tile_size_bytes: 1,
                remaining: 6
            })
        );
    }
    #[test]
    fn framing_exact_fit_two_tiles_is_conformant() {
        let f = parse_tile_group_framing(&[1, 0xA0, 0xA1, 0xB0], 0, 1, 1, false);
        assert_eq!(
            (f.defect, f.tiles.len(), f.tiles[1].tile_size),
            (None, 2, 1)
        );
    }
    #[test]
    fn framing_zero_size_last_tile_is_a_defect() {
        let f = parse_tile_group_framing(&[1, 0xA0, 0xA1], 0, 1, 1, false);
        assert!(matches!(
            f.defect,
            Some(Defect::ZeroSizeTile { tile_num: 1, .. })
        ));
        assert_eq!(f.tiles[1].tile_size, 0);
    }
    #[test]
    fn framing_zero_size_last_bridge_tile_is_exempt() {
        let f = parse_tile_group_framing(&[], 0, 0, 1, true);
        assert_eq!((f.defect, f.tiles[0].tile_size), (None, 0));
    }
    #[test]
    fn bru_tile_group_active_flags_cases() {
        let d = bits_bytes(|b| tbits! { b; bit(1), f(1, 2), f(3, 2), raw("101") });
        let mut actives = vec![false; 9];
        let s = parse_tile_group_structure_with_bru(
            &mut reader_at_zero(&d),
            TileGroupLayout::new(2, 2, 1, 1),
            8,
            Some(&mut actives),
        )
        .unwrap();
        assert_eq!(
            (
                s.outcome,
                s.tg_start,
                s.tg_end,
                s.header_bytes,
                actives.as_slice()
            ),
            (StructOut::Complete, 1, 3, Some(1), &[true, false, true][..])
        );
        let mut a1 = Vec::new();
        let s1 = parse_tile_group_structure_with_bru(
            &mut reader_at_zero(&[0]),
            TileGroupLayout::new(1, 1, 0, 0),
            1,
            Some(&mut a1),
        )
        .unwrap();
        assert_eq!((a1.as_slice(), s1.header_bytes), (&[true][..], Some(0)));
        let mut a2 = Vec::new();
        let s2 = parse_tile_group_structure_with_bru(
            &mut reader_at_zero(&[0b0110_0000]),
            TileGroupLayout::new(16, 1, 4, 0),
            1,
            Some(&mut a2),
        )
        .unwrap();
        assert_eq!(
            (s2.outcome, a2.as_slice()),
            (
                StructOut::Truncated,
                &[true, true, false, false, false, false, false][..]
            )
        );
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use crate::test_bits::reader_at_zero;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn parse_tile_group_prefix_never_panics(data in proptest::collection::vec(any::<u8>(), 0..64), raw_type in 0u8..=31, first_picture in any::<Option<bool>>()) {
            let _ = parse_tile_group_prefix(&mut reader_at_zero(&data), ObuType::from_raw(raw_type), first_picture);
        }
        #[test]
        fn frame_header_copy_never_panics(rec_data in proptest::collection::vec(any::<u8>(), 0..32), copy_data in proptest::collection::vec(any::<u8>(), 0..32), num_bits in 0u64..=200) {
            if let Ok(rec) = RecordedFrameHeaderBits::record(&mut reader_at_zero(&rec_data), num_bits) {
                prop_assert_eq!(rec.num_frame_header_bits(), num_bits);
                let mut r = reader_at_zero(&copy_data);
                let out = parse_frame_header_copy(&mut r, &rec);
                prop_assert!(r.consumed_bits() <= num_bits && r.consumed_bits() <= (copy_data.len() as u64) * 8);
                if let FrameHeaderCopyOutcome::Truncated { available_bits } = out { prop_assert!(available_bits < num_bits); }
            }
            let eof_res = RecordedFrameHeaderBits::record(&mut reader_at_zero(&rec_data[..rec_data.len().min(16)]), num_bits | (1u64 << 40));
            let is_eof = matches!(eof_res, Err(Error::UnexpectedEof { .. }));
            prop_assert!(is_eof);
        }
        #[test]
        fn parse_tile_group_structure_never_panics(data in proptest::collection::vec(any::<u8>(), 0..64), tc in 0u32..=64, tr in 0u32..=64, cl in 0u8..=8, rl in 0u8..=8, sz in 0u64..=256) {
            let mut r = reader_at_zero(&data);
            match parse_tile_group_structure(&mut r, TileGroupLayout::new(tc, tr, cl, rl), sz) {
                Ok(s) => {
                    prop_assert!(r.consumed_bits() <= (data.len() as u64) * 8);
                    if s.outcome == TileGroupStructureOutcome::Complete { prop_assert!(s.header_bytes.is_some() && s.payload_size.is_some()); }
                }
                Err(Error::InvalidByteAlignment { .. }) => {}
                Err(other) => prop_assert!(false, "unexpected error: {other:?}"),
            }
        }
        #[test]
        fn parse_tile_group_framing_never_panics(payload in proptest::collection::vec(any::<u8>(), 0..128), tg_start in 0u32..=8, tg_end in 0u32..=8, tile_size_bytes in any::<u32>(), is_bridge in any::<bool>()) {
            let f = parse_tile_group_framing(&payload, tg_start, tg_end, tile_size_bytes, is_bridge);
            let len = payload.len() as u64;
            for t in &f.tiles {
                prop_assert!(t.size_field_offset.is_none_or(|sf| sf <= len));
                prop_assert!(t.tile_data_offset <= len && t.tile_size <= len && t.tile_data_offset.saturating_add(t.tile_size) <= len);
            }
            if let Some(d) = f.defect { prop_assert!(d.size_field_offset() <= len); }
        }
    }
}
