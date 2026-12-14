// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 tile-group prefixes, structural framing, and frame-header copies (§ 5.19).

use crate::bitio::BitReader;
use crate::error::{Error, Result};
use crate::headers::frame::{FrameHeaderPrefix, TileInfo, parse_frame_header_prefix_with_reader};
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::types::ObuType;

/// A prefix-only parse of `tile_group_obu()` (AV2 v1.0.0 § 5.19).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TileGroupHeaderPrefix {
    /// `is_first_tile_group`.
    pub is_first_tile_group: bool,
    /// `frame_header_present_flag` (inferred `1` when `is_first_tile_group`).
    pub frame_header_present_flag: bool,
    /// The parsed frame-header prefix, present only for the first tile group (a non-first tile group carries `frame_header_copy()`, which is not parsed here).
    pub frame_header: Option<FrameHeaderPrefix>,
    /// Bits consumed by this prefix parse (not the whole tile group).
    pub consumed_bits: u64,
}

/// Parses the `tile_group_obu()` prefix (AV2 v1.0.0 § 5.19).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] or a descriptor error if the payload ends or is malformed before the prefix fields can be read.
pub fn parse_tile_group_prefix(
    reader: &mut BitReader<'_>,
    obu_type: ObuType,
    first_picture_in_tu: Option<bool>,
) -> Result<TileGroupHeaderPrefix> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_tile_group_prefix_with_reader(sr, obu_type, first_picture_in_tu)
    })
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
            Some(parse_frame_header_prefix_with_reader(
                sr,
                obu_type,
                first_picture_in_tu,
            )?)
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

/// The frame's tile layout supplied to [`parse_tile_group_structure`], derived from the coded frame's first tile group's parsed `tile_info()` (AV2 v1.0.0 § 5.18.7.2): every tile group of one coded frame shares the same `NumTiles` / `TileColsLog2` / `TileRowsLog2`, because `frame_header(isFirst==0)` is a bit-copy of the first header (§ 5.18.1). A non-first tile group therefore takes this layout from the coded frame's first tile group (the validator/inspector hold that paired first header's core).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TileGroupLayout {
    /// `NumTiles = TileCols * TileRows` (AV2 § 5.19, mirror :8465).
    pub num_tiles: u32,
    /// `TileColsLog2` (AV2 § 5.18.7.2), used to size `tg_start`/`tg_end`.
    pub tile_cols_log2: u8,
    /// `TileRowsLog2` (AV2 § 5.18.7.2), used to size `tg_start`/`tg_end`.
    pub tile_rows_log2: u8,
}

impl From<&TileInfo> for TileGroupLayout {
    fn from(info: &TileInfo) -> Self {
        Self::new(
            info.tile_cols,
            info.tile_rows,
            info.tile_cols_log2,
            info.tile_rows_log2,
        )
    }
}

impl TileGroupLayout {
    /// Builds a layout from the parsed tile counts and log2 sizes.
    #[must_use]
    pub fn new(tile_cols: u32, tile_rows: u32, tile_cols_log2: u8, tile_rows_log2: u8) -> Self {
        Self {
            num_tiles: tile_cols.saturating_mul(tile_rows),
            tile_cols_log2,
            tile_rows_log2,
        }
    }

    /// `tileBits = TileColsLog2 + TileRowsLog2` (AV2 § 5.19, mirror :8483): the width of the `tg_start` / `tg_end` `f(tileBits)` reads.
    #[must_use]
    pub fn tile_bits(self) -> u32 {
        (u32::from(self.tile_cols_log2) + u32::from(self.tile_rows_log2)).min(32)
    }
}

/// A parse of the `tile_group_obu()` § 5.19 structure *after* the optional `frame_header()` (AV2 v1.0.0 § 5.19, mirror :8465-8527), on the intra path where `use_bru` / `bru_inactive` are the derived constants `0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileGroupStructure {
    /// `tile_start_and_end_present_flag` (inferred `0` when `NumTiles == 1`, mirror :8467-8473).
    pub tile_start_and_end_present_flag: bool,
    /// `tg_start`: the zero-based index of the first tile in this tile group (mirror :8477 / :8485).
    pub tg_start: u32,
    /// `tg_end`: the zero-based index of the last tile in this tile group (mirror :8479 / :8491).
    pub tg_end: u32,
    /// Where the parse stopped relative to the modeled structure.
    pub outcome: TileGroupStructureOutcome,
    /// `headerBytes = (endBitPos - startBitPos) / 8` over the WHOLE `tile_group_obu()` header (from the first bit of `tile_group_obu()` through `byte_alignment()`, mirror :8523), or `None` when the parse stopped before `byte_alignment()` completed (a truncation). `tile_group_payload(sz)` then runs over the remaining `sz - headerBytes` bytes.
    pub header_bytes: Option<u64>,
    /// `sz - headerBytes`: the byte length of the unparsed § 5.20 `tile_group_payload()` region (mirror :8525-8527), or `None` when `header_bytes` is unknown. The payload bytes themselves are not parsed here (named residual: `AV2-5.20-TILE-GROUP-PAYLOAD`).
    pub payload_size: Option<u64>,
}

impl TileGroupStructure {
    /// Builds a single-tile first-group structure (§ 5.19).
    #[must_use]
    pub fn single_tile_first_group() -> Self {
        Self::whole_frame(1)
    }

    /// Builds the structure of one tile group that carries all `num_tiles` tiles of the frame (§ 5.19), with `tile_start_and_end_present_flag = 0`.
    #[must_use]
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
}

/// How far [`parse_tile_group_structure`] reached through the § 5.19 modeled region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TileGroupStructureOutcome {
    /// The whole modeled structure parsed: the tile-group range (`tg_start`/`tg_end`), `byte_alignment()`, and the `headerBytes` payload boundary are all known. The § 5.20 payload region (`payload_size` bytes) stays unparsed by design.
    Complete,
    /// The OBU payload ran out **inside** the modeled § 5.19 region (the `tile_start_and_end_present_flag` / `tg_start` / `tg_end` reads, or the `byte_alignment()` pad). The fields read before the EOF are preserved on the returned [`TileGroupStructure`]; the unreached fields keep their inferred / default values and `header_bytes` / `payload_size` stay `None`. Like the frame-header truncation precedent, this is a payload-bounds condition surfaced as a status, not a hard parse error.
    Truncated,
}

impl TileGroupStructureOutcome {
    /// Returns a stable snake-case label for tools and JSON output.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Truncated => "truncated",
        }
    }
}

/// Parses the `tile_group_obu()` § 5.19 structure that follows the optional `frame_header()`, on the intra path (AV2 v1.0.0 § 5.19, mirror :8465-8527).
///
/// # Errors
/// Never returns an error for a payload-bounds (EOF) condition — a truncation inside the modeled region is reported via [`TileGroupStructureOutcome::Truncated`] with the facts read so far preserved (the established EOF-preserves-facts pattern).
pub fn parse_tile_group_structure(
    reader: &mut BitReader<'_>,
    layout: TileGroupLayout,
    sz: u64,
) -> Result<TileGroupStructure> {
    parse_tile_group_structure_with_bru(reader, layout, sz, None)
}

/// [`parse_tile_group_structure`] for a frame with `use_bru == 1` and `bru_inactive == 0` when `bru_tile_active` is `Some`.
///
/// # Errors
/// As [`parse_tile_group_structure`].
pub fn parse_tile_group_structure_with_bru(
    reader: &mut BitReader<'_>,
    layout: TileGroupLayout,
    sz: u64,
    bru_tile_active: Option<&mut Vec<bool>>,
) -> Result<TileGroupStructure> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_tile_group_structure_with_reader(sr, layout, sz, bru_tile_active)
    })
}

pub(crate) fn parse_tile_group_structure_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    layout: TileGroupLayout,
    sz: u64,
    bru_tile_active: Option<&mut Vec<bool>>,
) -> Result<TileGroupStructure> {
    sr.in_struct("tile_group_header", Some("5.19"), |sr| {
        let num_tiles = layout.num_tiles;
        let mut structure = TileGroupStructure::whole_frame(num_tiles);
        let result = (|| -> Result<()> {
            structure.tile_start_and_end_present_flag = sr.read_flag_or(
                num_tiles > 1,
                "tile_start_and_end_present_flag",
                "NumTiles <= 1",
                false,
            )?;
            if num_tiles > 1 && structure.tile_start_and_end_present_flag {
                let tile_bits = layout.tile_bits();
                structure.tg_start = sr.read_bits("tg_start", tile_bits)?;
                structure.tg_end = sr.read_bits("tg_end", tile_bits)?;
            } else {
                sr.inferred_u64("tg_start", "!tile_start_and_end_present_flag", 0);
                sr.inferred_u64(
                    "tg_end",
                    "!tile_start_and_end_present_flag",
                    u64::from(structure.tg_end),
                );
            }
            if let Some(actives) = bru_tile_active {
                actives.clear();
                for tile_num in structure.tg_start..=structure.tg_end {
                    let active = if num_tiles > 1 {
                        sr.in_loop_item("tile", tile_num as usize, |sr| {
                            sr.read_flag("bru_tile_active")
                        })?
                    } else {
                        sr.inferred_bool("bru_tile_active", "NumTiles <= 1", true);
                        true
                    };
                    actives.push(active);
                }
            }
            sr.byte_align_zero()
        })();
        match result {
            Ok(()) => {
                let header_bytes = sr.consumed_bits() / 8;
                structure.header_bytes = Some(header_bytes);
                structure.payload_size = Some(sz.saturating_sub(header_bytes));
                Ok(structure)
            }
            Err(Error::UnexpectedEof { .. }) => {
                structure.outcome = TileGroupStructureOutcome::Truncated;
                Ok(structure)
            }
            Err(other) => Err(other),
        }
    })
}

/// The byte framing of one tile inside `tile_group_payload()` (AV2 v1.0.0 § 5.20.1, mirror :8553-8640): where its `tile_size_minus_1 le(TileSizeBytes)` length field (if any) and its `tileSize`-byte coded-tile region sit relative to the start of the `tile_group_payload()` region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileFraming {
    /// `TileNum` (AV2 § 5.20.1, mirror :8553): the zero-based tile index within the frame.
    pub tile_num: u32,
    /// Byte offset of this tile's `tile_size_minus_1 le(TileSizeBytes)` length field within the `tile_group_payload()` region, or `None` for the last tile and for every tile of a bridge frame (neither reads a size field, mirror :8559-8571).
    pub size_field_offset: Option<u64>,
    /// Byte offset of this tile's `tileSize`-byte coded-tile region within the `tile_group_payload()` region (right after the size field, or at the region cursor for the last/bridge tiles).
    pub tile_data_offset: u64,
    /// `tileSize` (AV2 § 5.20.1, mirror :8557 / :8569): the coded-tile byte length. For the last tile this is the remaining `sz` (mirror :8557); otherwise it is `tile_size_minus_1 + 1` (mirror :8569).
    pub tile_size: u64,
}

/// A provable § 5.20.1 tile-framing defect: a point where the per-tile bookkeeping (mirror :8559-8571) cannot be satisfied by the bytes the `tile_group_payload()` region actually contains. Both arms are decidable from the framing alone (no symbol decode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TileFramingDefect {
    /// The `tile_size_minus_1 le(TileSizeBytes)` length field of a non-last, non-bridge tile runs past the end of the `tile_group_payload()` region — the size field itself is truncated (AV2 § 4.11.5 `le(n)` reads exactly `n` bytes; § 6.2.1 requires the OBU payload to contain every mandatory syntax element).
    SizeFieldTruncated {
        /// `TileNum` of the tile whose size field is truncated.
        tile_num: u32,
        /// Byte offset of the truncated size field within the `tile_group_payload()` region.
        size_field_offset: u64,
        /// Bytes that were available for the `TileSizeBytes`-byte size field before the region ended (`< TileSizeBytes`).
        available: u64,
    },
    /// A non-bridge tile's `tileSize` is zero, which can never satisfy the arithmetic exit requirement: `init_symbol(tileSize)` sets `SymbolMaxBits = 8 * sz - 15` (§ 8.2.2, mirror `08-parsing-process.md`:87), the counter only ever decreases during decoding (:327), and § 8.2.4 (:342) requires `SymbolMaxBits >= -14` at `exit_symbol()` — a zero-size tile starts at `-15`, below the floor, so the defect is decidable from framing alone. Bridge tiles run no `init_symbol` (§ 5.20.1 gates it on `!IsBridge`), so they are exempt.
    ZeroSizeTile {
        /// `TileNum` of the zero-size tile.
        tile_num: u32,
        /// Byte offset of the tile's (empty) data region within the payload region.
        tile_data_offset: u64,
    },
    /// A non-last tile's `tileSize + TileSizeBytes` exceeds the remaining `sz`, so the § 5.20.1 bookkeeping `sz -= tileSize + TileSizeBytes` (mirror :8571) would go negative: the coded-tile region the size field claims runs past the bytes the payload region still holds.
    TileSizeOverflowsPayload {
        /// `TileNum` of the overflowing tile.
        tile_num: u32,
        /// Byte offset of this tile's size field within the `tile_group_payload()` region.
        size_field_offset: u64,
        /// The coded `tileSize` (`tile_size_minus_1 + 1`).
        tile_size: u64,
        /// `TileSizeBytes` (the size-field width, included in the bookkeeping subtraction).
        tile_size_bytes: u64,
        /// The `sz` (remaining payload bytes) available when this tile was framed.
        remaining: u64,
    },
}

impl TileFramingDefect {
    /// `TileNum` of the offending tile, for anchoring a diagnostic.
    #[must_use]
    pub const fn tile_num(self) -> u32 {
        match self {
            Self::SizeFieldTruncated { tile_num, .. }
            | Self::TileSizeOverflowsPayload { tile_num, .. }
            | Self::ZeroSizeTile { tile_num, .. } => tile_num,
        }
    }

    /// Byte offset (within the `tile_group_payload()` region) of the offending tile's size field, for anchoring a diagnostic at the defect site.
    #[must_use]
    pub const fn size_field_offset(self) -> u64 {
        match self {
            Self::SizeFieldTruncated {
                size_field_offset, ..
            }
            | Self::TileSizeOverflowsPayload {
                size_field_offset, ..
            } => size_field_offset,
            Self::ZeroSizeTile {
                tile_data_offset, ..
            } => tile_data_offset,
        }
    }

    /// A stable snake-case label for tools and JSON output.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::SizeFieldTruncated { .. } => "size-field-truncated",
            Self::TileSizeOverflowsPayload { .. } => "tile-size-overflows-payload",
            Self::ZeroSizeTile { .. } => "zero-size-tile",
        }
    }
}

/// The result of parsing the § 5.20.1 per-tile framing over a `tile_group_payload()` region (AV2 v1.0.0 § 5.20.1, mirror :8553-8640).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileGroupFraming {
    /// Per-tile framing records, in `TileNum` order from `tg_start`.
    pub tiles: Vec<TileFraming>,
    /// The provable § 5.20.1 framing defect, or `None` for a conformant framing.
    pub defect: Option<TileFramingDefect>,
}

impl TileGroupFraming {
    /// Empty reusable storage for [`parse_tile_group_framing_into`].
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            tiles: Vec::new(),
            defect: None,
        }
    }

    /// Builds the framing for one tile occupying the whole payload (§ 5.20.1).
    #[must_use]
    pub fn single_tile(tile_size: u64) -> Self {
        Self::tiles(&[tile_size], 1)
    }

    /// Builds the framing of tiles of `tile_sizes` bytes laid out in order, each but the last after a `TileSizeBytes`-byte size field (§ 5.20.1). The first zero-length tile has [`TileFramingDefect::ZeroSizeTile`], matching the parser.
    #[must_use]
    pub fn tiles(tile_sizes: &[u64], tile_size_bytes: u32) -> Self {
        let mut offset = 0u64;
        let mut defect = None;
        let last = tile_sizes.len().saturating_sub(1);
        let tiles = tile_sizes
            .iter()
            .enumerate()
            .map(|(index, &tile_size)| {
                let size_field_offset = (index != last).then_some(offset);
                if index != last {
                    offset += u64::from(tile_size_bytes);
                }
                let tile_num = index as u32;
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

/// Parses the § 5.20.1 per-tile framing of a `tile_group_payload()` region (AV2 v1.0.0 § 5.20.1, mirror :8553-8640).
#[must_use]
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
    let Some(clamped_end) = clamped_tile_group_end(tg_start, tg_end) else {
        return;
    };
    framing
        .tiles
        .try_reserve_exact(usize::try_from(clamped_end.saturating_sub(tg_start)).unwrap_or(0) + 1)
        .ok();
    framing.defect = walk_tile_group_framing(
        payload,
        tg_start,
        clamped_end,
        tile_size_bytes,
        is_bridge,
        |tile| framing.tiles.push(tile),
    );
}

/// Validates tile framing without allocating a per-tile span table.
#[must_use]
pub fn check_tile_group_framing(
    payload: &[u8],
    tg_start: u32,
    tg_end: u32,
    tile_size_bytes: u32,
    is_bridge: bool,
) -> Option<TileFramingDefect> {
    let clamped_end = clamped_tile_group_end(tg_start, tg_end)?;
    walk_tile_group_framing(
        payload,
        tg_start,
        clamped_end,
        tile_size_bytes,
        is_bridge,
        |_| (),
    )
}

fn walk_tile_group_framing(
    payload: &[u8],
    tg_start: u32,
    tg_end: u32,
    tile_size_bytes: u32,
    is_bridge: bool,
    mut on_tile: impl FnMut(TileFraming),
) -> Option<TileFramingDefect> {
    let region_len = payload.len() as u64;
    let tsb = u64::from(tile_size_bytes.clamp(1, 4));
    let mut pos = 0u64;
    let mut sz = region_len;
    for tile_num in tg_start..=tg_end {
        let last_tile = tile_num == tg_end;
        if last_tile {
            on_tile(TileFraming {
                tile_num,
                size_field_offset: None,
                tile_data_offset: pos,
                tile_size: sz,
            });
            if sz == 0 && !is_bridge {
                return Some(TileFramingDefect::ZeroSizeTile {
                    tile_num,
                    tile_data_offset: pos,
                });
            }
            break;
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
            let byte = payload[(pos + i) as usize];
            tile_size_minus_1 |= u64::from(byte) << (i * 8);
        }
        let tile_size = tile_size_minus_1 + 1; // §5.20.1 (:8569): tileSize = +1.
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

/// `NumFrameHeaderBits` plus the exact bits of a completed first frame header, recorded so a non-first tile group's `frame_header_copy()` can be checked bit-for-bit against it (AV2 v1.0.0 § 5.18.1, mirror :3924 / :3973-3981; § 6.17.1).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecordedFrameHeaderBits {
    /// `NumFrameHeaderBits`: the bit length of the recorded first `frame_header()`.
    num_frame_header_bits: u64,
    /// The recorded bits, MSB-first within each byte; only the first `num_frame_header_bits` bits are meaningful (a trailing partial byte is zero-padded).
    bits: Vec<u8>,
}

impl RecordedFrameHeaderBits {
    /// Keeps the header prefix that the encoder parsed from the start of `bits`.
    pub fn from_parsed_prefix(mut bits: Vec<u8>, num_frame_header_bits: u64) -> Self {
        let num_frame_header_bits =
            num_frame_header_bits.min((bits.len() as u64).saturating_mul(8));
        bits.truncate(num_frame_header_bits.div_ceil(8) as usize);
        let tail = num_frame_header_bits % 8;
        if tail != 0
            && let Some(byte) = bits.last_mut()
        {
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
    /// Returns [`Error::UnexpectedEof`] if fewer than `num_frame_header_bits` bits remain. The remaining-bits check runs **before** the backing buffer is allocated, so a caller-supplied count larger than the reader's payload returns the structured error rather than attempting a `ceil(n/8)`-byte allocation (which would abort the process for a huge count — a no-panic violation).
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
            let needed_bits = num_frame_header_bits.saturating_sub(reader.remaining_bits());
            return Err(crate::error::Error::UnexpectedEof {
                offset: reader.byte_offset(),
                needed: usize::try_from(needed_bits.div_ceil(8)).unwrap_or(usize::MAX),
            });
        }
        let byte_len = usize::try_from(num_frame_header_bits.div_ceil(8)).unwrap_or(usize::MAX);
        self.bits.clear();
        self.bits.reserve(byte_len);
        let full_bytes = num_frame_header_bits / 8;
        for _ in 0..full_bytes {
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
    #[must_use]
    pub const fn num_frame_header_bits(&self) -> u64 {
        self.num_frame_header_bits
    }

    /// The recorded bit at offset `index` (MSB-first), or `None` when `index` is at or beyond [`Self::num_frame_header_bits`]. Used by the § 6.17.1 copy check and by the non-first tile-group writer to re-emit `frame_header_copy()` verbatim.
    #[must_use]
    pub fn bit(&self, index: u64) -> Option<bool> {
        if index >= self.num_frame_header_bits {
            return None;
        }
        let byte = (index / 8) as usize;
        let shift = 7 - (index % 8) as u32;
        self.bits.get(byte).map(|b| (b >> shift) & 1 != 0)
    }

    /// Writes all recorded header bits MSB-first into `writer`.
    #[cfg(any(test, feature = "bitstream-writer"))]
    #[doc(hidden)]
    pub fn write_to(&self, writer: &mut crate::write::BitWriter) -> crate::write::WriteResult<()> {
        let full_bytes = (self.num_frame_header_bits / 8) as usize;
        let rem_bits = (self.num_frame_header_bits % 8) as u32;
        if let Some(prefix) = self.bits.get(..full_bytes) {
            writer.write_le(prefix)?;
        }
        if rem_bits != 0
            && let Some(&last) = self.bits.get(full_bytes)
        {
            writer.write_bits(u32::from(last >> (8 - rem_bits)), rem_bits)?;
        }
        Ok(())
    }
}

/// The outcome of parsing a non-first tile group's `frame_header_copy()` region against a recorded first header (AV2 v1.0.0 § 5.18.1 mirror :3973-3981; § 6.17.1 mirror :4296-4300).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameHeaderCopyOutcome {
    /// All `NumFrameHeaderBits` copy bits were present and bit-identical to the first header (§ 6.17.1: `header_bit[ i ]` is equal to the value of the bit at offset `i`).
    Matches,
    /// All `NumFrameHeaderBits` copy bits were present, but `header_bit[ mismatch_bit ]` differs from the first header's bit at that offset — a § 6.17.1 conformance defect. `mismatch_bit` is the **first** differing bit offset (zero-based from the start of the copy region), so the diagnostic can anchor precisely.
    Mismatch {
        /// The first bit offset (zero-based) at which the copy differs from the first header.
        mismatch_bit: u64,
    },
    /// The payload ended before `NumFrameHeaderBits` copy bits could be read (`available_bits < NumFrameHeaderBits`) — a § 5.18.1 / § 6.2.1 truncation. The copy bits read so far all matched (a mismatch within the available prefix is reported as [`Self::Mismatch`] instead, since a differing bit is decidable even when truncated).
    Truncated {
        /// The number of copy bits that were available before the payload ended.
        available_bits: u64,
    },
}

impl FrameHeaderCopyOutcome {
    /// Returns a stable snake-case label for tools and JSON output.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Matches => "matches",
            Self::Mismatch { .. } => "mismatch",
            Self::Truncated { .. } => "truncated",
        }
    }
}

/// Parses the non-first tile group's `frame_header_copy()` region and compares it bit-for-bit against a recorded first header (AV2 v1.0.0 § 5.18.1 / § 6.17.1).
#[must_use]
pub fn parse_frame_header_copy(
    reader: &mut BitReader<'_>,
    recorded: &RecordedFrameHeaderBits,
) -> FrameHeaderCopyOutcome {
    let total = recorded.num_frame_header_bits();
    let mut index = 0u64;
    let full_bytes = (total / 8) as usize;
    for &expected_byte in recorded.bits.iter().take(full_bytes) {
        if reader.remaining_bits() < 8 {
            break;
        }
        let Ok(actual_byte) = reader.read_bits(8) else {
            break;
        };
        let diff = (actual_byte as u8) ^ expected_byte;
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
        let expected = recorded.bit(index).unwrap_or(actual);
        if actual != expected {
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

    fn record_bits(bits: &str) -> (RecordedFrameHeaderBits, Vec<u8>) {
        let data = bits_bytes(|b| b.raw(bits));
        let rec =
            RecordedFrameHeaderBits::record(&mut reader_at_zero(&data), bits.len() as u64).unwrap();
        (rec, data)
    }

    fn run_structure(
        prefix_bits: usize,
        body: impl FnOnce(&mut Bits),
        resize_to: Option<usize>,
        layout: TileGroupLayout,
        sz: u64,
    ) -> Result<TileGroupStructure> {
        let mut data = bits_bytes(|b| {
            for _ in 0..prefix_bits {
                b.bit(1);
            }
            body(b);
        });
        if let Some(n) = resize_to {
            data.resize(n, 0);
        }
        let mut r = reader_at_zero(&data);
        for _ in 0..prefix_bits {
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
        for (raw, expected_present, expected_bits) in [("00", false, 2), ("01", true, 2)] {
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
                (false, expected_present, None, expected_bits)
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
        for count in 0..=24 {
            assert_eq!(
                RecordedFrameHeaderBits::from_parsed_prefix(bytes.to_vec(), count),
                RecordedFrameHeaderBits::record(&mut reader_at_zero(&bytes), count).unwrap()
            );
        }
        let (rec, data) = record_bits("10110010110");
        assert_eq!(rec.num_frame_header_bits(), 11);
        let mut r = reader_at_zero(&data);
        assert_eq!(
            parse_frame_header_copy(&mut r, &rec),
            FrameHeaderCopyOutcome::Matches
        );
        assert_eq!(r.consumed_bits(), 11);
        for (buf, count) in [
            (&[0b1010_0000u8][..], 16u64),
            (&[][..], u64::MAX),
            (&[0xFF; 4][..], 1u64 << 40),
        ] {
            assert!(matches!(
                RecordedFrameHeaderBits::record(&mut reader_at_zero(buf), count),
                Err(Error::UnexpectedEof { .. })
            ));
        }
    }

    #[test]
    fn frame_header_copy_reports_first_mismatch_bit() {
        let (rec, _) = record_bits("101100101");
        let copy = bits_bytes(|b| b.raw("101101101"));
        assert_eq!(
            parse_frame_header_copy(&mut reader_at_zero(&copy), &rec),
            FrameHeaderCopyOutcome::Mismatch { mismatch_bit: 5 }
        );
    }

    #[test]
    fn frame_header_copy_reports_truncation_when_payload_short() {
        let (r10, _) = record_bits("1011001011");
        assert_eq!(
            parse_frame_header_copy(&mut reader_at_zero(&bits_bytes(|b| b.raw("101100"))), &r10),
            FrameHeaderCopyOutcome::Mismatch { mismatch_bit: 6 }
        );
        let (r20, _) = record_bits("10110010110100111010");
        assert_eq!(
            parse_frame_header_copy(
                &mut reader_at_zero(&bits_bytes(|b| b.raw("101100101101"))),
                &r20
            ),
            FrameHeaderCopyOutcome::Mismatch { mismatch_bit: 14 }
        );
        assert_eq!(
            parse_frame_header_copy(
                &mut reader_at_zero(&bits_bytes(|b| b.raw("10110010"))),
                &r20
            ),
            FrameHeaderCopyOutcome::Truncated { available_bits: 8 }
        );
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
            (
                false,
                0,
                0,
                TileGroupStructureOutcome::Complete,
                Some(1),
                Some(3)
            )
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
            (
                true,
                1,
                3,
                TileGroupStructureOutcome::Complete,
                Some(1),
                Some(7)
            )
        );
    }

    #[test]
    fn structure_multi_tile_flag_zero_infers_full_range() {
        for (resize, sz, payload) in [(Some(4), 4, 3), (None, 1, 0)] {
            let s = run_structure(
                1,
                |b| {
                    b.bit(0);
                },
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
                (
                    false,
                    0,
                    3,
                    TileGroupStructureOutcome::Complete,
                    Some(1),
                    Some(payload)
                )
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
            (true, TileGroupStructureOutcome::Truncated, None, None)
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
            (false, 0, 3, TileGroupStructureOutcome::Truncated)
        );
    }

    #[test]
    fn structure_nonzero_byte_alignment_pad_is_invalid() {
        assert!(matches!(
            run_structure(
                1,
                |b| {
                    b.bit(1);
                },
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
        assert_eq!((f.defect, f.tiles.len()), (None, 1));
        let t = f.tiles[0];
        assert_eq!(
            (
                t.tile_num,
                t.size_field_offset,
                t.tile_data_offset,
                t.tile_size
            ),
            (0, None, 0, 5)
        );

        let mut reuse = TileGroupFraming::empty();
        parse_tile_group_framing_into(&mut reuse, &[], 0, 0, 1, false);
        assert!(matches!(
            reuse.defect,
            Some(TileFramingDefect::ZeroSizeTile { .. })
        ));
        let cap = reuse.tiles.capacity();
        parse_tile_group_framing_into(&mut reuse, &[0x80], 0, 0, 1, false);
        assert!(reuse.defect.is_none() && reuse.tiles.len() == 1 && reuse.tiles.capacity() >= cap);
        parse_tile_group_framing_into(&mut reuse, &[], 0, 1, 1, false);
        assert!(
            matches!(
                reuse.defect,
                Some(TileFramingDefect::SizeFieldTruncated { .. })
            ) && reuse.tiles.is_empty()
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
            Some(TileFramingDefect::ZeroSizeTile { tile_num: 0, .. })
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
            (false, 0, 0, TileGroupStructureOutcome::Complete, None, None)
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
        assert_eq!((f.defect, f.tiles.len()), (None, 3));
        assert_eq!(
            (
                f.tiles[0].size_field_offset,
                f.tiles[0].tile_size,
                f.tiles[1].size_field_offset,
                f.tiles[2].size_field_offset,
                f.tiles[2].tile_size
            ),
            (None, 0, None, None, 8)
        );
    }

    #[test]
    fn framing_flags_size_field_truncated() {
        let f = parse_tile_group_framing(&[0x01, 0x02], 0, 1, 3, false);
        assert!(f.tiles.is_empty());
        assert_eq!(
            f.defect,
            Some(TileFramingDefect::SizeFieldTruncated {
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
            Some(TileFramingDefect::TileSizeOverflowsPayload {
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
            Some(TileFramingDefect::ZeroSizeTile { tile_num: 1, .. })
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
            (s.outcome, s.tg_start, s.tg_end, s.header_bytes),
            (TileGroupStructureOutcome::Complete, 1, 3, Some(1))
        );
        assert_eq!(actives, [true, false, true]);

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
                TileGroupStructureOutcome::Truncated,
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
        fn parse_tile_group_prefix_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..64),
            raw_type in 0u8..=31,
            first_picture in any::<Option<bool>>(),
        ) {
            let _ = parse_tile_group_prefix(&mut reader_at_zero(&data), ObuType::from_raw(raw_type), first_picture);
        }
        #[test]
        fn frame_header_copy_never_panics(
            rec_data in proptest::collection::vec(any::<u8>(), 0..32),
            copy_data in proptest::collection::vec(any::<u8>(), 0..32),
            num_bits in 0u64..=200,
        ) {
            if let Ok(rec) = RecordedFrameHeaderBits::record(&mut reader_at_zero(&rec_data), num_bits) {
                prop_assert_eq!(rec.num_frame_header_bits(), num_bits);
                let mut r = reader_at_zero(&copy_data);
                let out = parse_frame_header_copy(&mut r, &rec);
                prop_assert!(r.consumed_bits() <= num_bits && r.consumed_bits() <= (copy_data.len() as u64) * 8);
                if let FrameHeaderCopyOutcome::Truncated { available_bits } = out {
                    prop_assert!(available_bits < num_bits);
                }
            }
            let eof_res = RecordedFrameHeaderBits::record(
                &mut reader_at_zero(&rec_data[..rec_data.len().min(16)]),
                num_bits | (1u64 << 40),
            );
            let is_eof = matches!(eof_res, Err(crate::error::Error::UnexpectedEof { .. }));
            prop_assert!(is_eof);
        }
        #[test]
        fn parse_tile_group_structure_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..64),
            tc in 0u32..=64, tr in 0u32..=64, cl in 0u8..=8, rl in 0u8..=8, sz in 0u64..=256,
        ) {
            let mut r = reader_at_zero(&data);
            match parse_tile_group_structure(&mut r, TileGroupLayout::new(tc, tr, cl, rl), sz) {
                Ok(s) => {
                    prop_assert!(r.consumed_bits() <= (data.len() as u64) * 8);
                    if s.outcome == TileGroupStructureOutcome::Complete {
                        prop_assert!(s.header_bytes.is_some() && s.payload_size.is_some());
                    }
                }
                Err(crate::error::Error::InvalidByteAlignment { .. }) => {}
                Err(other) => prop_assert!(false, "unexpected error: {other:?}"),
            }
        }
        #[test]
        fn parse_tile_group_framing_never_panics(
            payload in proptest::collection::vec(any::<u8>(), 0..128),
            tg_start in 0u32..=8, tg_end in 0u32..=8, tile_size_bytes in any::<u32>(), is_bridge in any::<bool>(),
        ) {
            let f = parse_tile_group_framing(&payload, tg_start, tg_end, tile_size_bytes, is_bridge);
            let len = payload.len() as u64;
            for t in &f.tiles {
                prop_assert!(t.size_field_offset.is_none_or(|sf| sf <= len));
                prop_assert!(t.tile_data_offset <= len && t.tile_size <= len && t.tile_data_offset.saturating_add(t.tile_size) <= len);
            }
            if let Some(d) = f.defect {
                prop_assert!(d.size_field_offset() <= len);
            }
        }
    }
}
