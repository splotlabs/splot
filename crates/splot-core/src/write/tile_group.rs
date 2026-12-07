// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 tile-group **structure / payload / OBU writers** (`ENC-BITSTREAM-WRITER`) — the exact
//! inverses of the § 5.19 `tile_group_obu()` structure parser and the § 5.20.1
//! `tile_group_payload()` framing parser in [`crate::headers::tile_group`], plus the composing
//! `tile_group_obu()` writer that sequences them:

use crate::headers::frame::FrameHeaderCore;
use crate::headers::sequence::SequenceHeader;
use crate::headers::tile_group::{
    RecordedFrameHeaderBits, TileGroupFraming, TileGroupLayout, TileGroupStructure,
    TileGroupStructureOutcome,
};
use crate::hls::MultiFrameHeaderRecord;
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};
use crate::write::frame_header_core::write_frame_header_core;

/// Writes the § 5.19 `tile_group_obu()` structure (AV2 v1.0.0 § 5.19, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-19`), the exact inverse of [`crate::headers::tile_group::parse_tile_group_structure`] on the intra path.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_tile_group_structure(
    writer: &mut BitWriter,
    structure: &TileGroupStructure,
    layout: TileGroupLayout,
) -> WriteResult<()> {
    write_tile_group_structure_with_bru(writer, structure, layout, None)
}

/// Writes the § 5.19 `tile_group_obu()` structure, emitting per-tile `bru_tile_active` flags before `byte_alignment()` when `bru_tile_active` is `Some` (`use_bru == 1`).
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_tile_group_structure_with_bru(
    writer: &mut BitWriter,
    structure: &TileGroupStructure,
    layout: TileGroupLayout,
    bru_tile_active: Option<&[bool]>,
) -> WriteResult<()> {
    check_tile_group_structure_encodable(structure, layout)?;
    if let Some(actives) = bru_tile_active {
        let expected = (structure.tg_end - structure.tg_start + 1) as usize;
        if actives.len() != expected {
            return Err(WriteError::NonCanonicalTileGroup {
                what: "bru_tile_active_len",
            });
        }
        if layout.num_tiles == 1 && actives != [true] {
            return Err(WriteError::NonCanonicalTileGroup {
                what: "bru_tile_active_single_tile",
            });
        }
    }

    if layout.num_tiles > 1 {
        writer.write_flag(structure.tile_start_and_end_present_flag)?;
    }

    if layout.num_tiles > 1 && structure.tile_start_and_end_present_flag {
        let tile_bits = layout.tile_bits();
        writer.write_bits(structure.tg_start, tile_bits)?;
        writer.write_bits(structure.tg_end, tile_bits)?;
    }

    if layout.num_tiles > 1
        && let Some(actives) = bru_tile_active
    {
        for &active in actives {
            writer.write_flag(active)?;
        }
    }

    writer.align_to_byte();
    Ok(())
}

fn check_tile_group_structure_encodable(
    structure: &TileGroupStructure,
    layout: TileGroupLayout,
) -> WriteResult<()> {
    if structure.outcome != TileGroupStructureOutcome::Complete {
        return Err(WriteError::NonCanonicalTileGroup {
            what: "incomplete_structure",
        });
    }

    if layout.num_tiles == 0 {
        return Err(WriteError::NonCanonicalTileGroup {
            what: "degenerate_layout",
        });
    }

    let range_written = layout.num_tiles > 1 && structure.tile_start_and_end_present_flag;

    if !range_written {
        if layout.num_tiles == 1 && structure.tile_start_and_end_present_flag {
            return Err(WriteError::NonCanonicalTileGroup {
                what: "flag_without_multi_tile",
            });
        }
        let inferred_end = layout.num_tiles.saturating_sub(1);
        if structure.tg_start != 0 || structure.tg_end != inferred_end {
            return Err(WriteError::NonCanonicalTileGroup {
                what: "inferred_range_mismatch",
            });
        }
    } else {
        let tile_bits = layout.tile_bits();
        if structure.tg_end < structure.tg_start {
            return Err(WriteError::NonCanonicalTileGroup { what: "tg_range" });
        }
        let bound = 1u64 << tile_bits;
        if u64::from(structure.tg_start) >= bound || u64::from(structure.tg_end) >= bound {
            return Err(WriteError::NonCanonicalTileGroup { what: "tg_range" });
        }
        if structure.tg_end >= layout.num_tiles {
            return Err(WriteError::NonCanonicalTileGroup {
                what: "tg_out_of_range",
            });
        }
    }

    Ok(())
}

/// Writes the § 5.20.1 `tile_group_payload()` per-tile framing (AV2 v1.0.0 § 5.20.1, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-20-1`), the exact inverse of [`crate::headers::tile_group::parse_tile_group_framing`] on the intra (non-bridge) path.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_tile_group_payload(
    writer: &mut BitWriter,
    framing: &TileGroupFraming,
    tile_data: &[&[u8]],
    tile_size_bytes: u32,
    is_bridge: bool,
) -> WriteResult<()> {
    if !writer.is_byte_aligned() {
        return Err(WriteError::WriterNotByteAligned);
    }
    check_tile_group_payload_encodable(framing, tile_data, tile_size_bytes, is_bridge)?;

    let last_index = framing.tiles.len() - 1; // non-empty: guaranteed by the encodable check.
    for (i, tile) in framing.tiles.iter().enumerate() {
        if i != last_index {
            writer.write_le_u64(tile.tile_size - 1, tile_size_bytes)?;
        }
        writer.write_le(tile_data[i])?;
    }
    Ok(())
}

fn check_tile_group_payload_encodable(
    framing: &TileGroupFraming,
    tile_data: &[&[u8]],
    tile_size_bytes: u32,
    is_bridge: bool,
) -> WriteResult<()> {
    if framing.defect.is_some() {
        return Err(WriteError::NonCanonicalTileGroup {
            what: "framing_defect",
        });
    }

    if is_bridge {
        return Err(WriteError::NonCanonicalTileGroup {
            what: "bridge_unframeable",
        });
    }

    if framing.tiles.is_empty() {
        return Err(WriteError::NonCanonicalTileGroup {
            what: "empty_framing",
        });
    }

    if tile_data.len() != framing.tiles.len() {
        return Err(WriteError::NonCanonicalTileGroup {
            what: "tile_data_count",
        });
    }

    if !(1..=4).contains(&tile_size_bytes) {
        return Err(WriteError::NonCanonicalTileGroup {
            what: "tile_size_bytes_domain",
        });
    }

    let last_index = framing.tiles.len() - 1; // non-empty (checked above).
    for (i, tile) in framing.tiles.iter().enumerate() {
        if tile.tile_size == 0 {
            return Err(WriteError::NonCanonicalTileGroup {
                what: "zero_size_tile",
            });
        }

        if tile_data[i].len() as u64 != tile.tile_size {
            return Err(WriteError::NonCanonicalTileGroup {
                what: "tile_data_len",
            });
        }

        if i != last_index && (tile.tile_size - 1) >= (1u64 << (8 * tile_size_bytes)) {
            return Err(WriteError::NonCanonicalTileGroup {
                what: "tile_size_field_overflow",
            });
        }
    }

    Ok(())
}

/// Writes a whole **first-tile-group** `tile_group_obu()` payload (AV2 v1.0.0 § 5.19, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-19`), the inverse of the sequence [`parse_tile_group_prefix`](crate::headers::tile_group::parse_tile_group_prefix), `frame_header()`, [`parse_tile_group_structure`](crate::headers::tile_group::parse_tile_group_structure), and [`parse_tile_group_framing`](crate::headers::tile_group::parse_tile_group_framing) for `is_first_tile_group == 1`.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
#[expect(clippy::too_many_arguments)]
pub fn write_tile_group_obu(
    writer: &mut BitWriter,
    core: &FrameHeaderCore,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    first_picture_in_tu: bool,
    structure: &TileGroupStructure,
    framing: &TileGroupFraming,
    tile_data: &[&[u8]],
    is_first_tile_group: bool,
) -> WriteResult<()> {
    if !writer.is_byte_aligned() {
        return Err(WriteError::WriterNotByteAligned);
    }
    if !is_first_tile_group {
        return Err(WriteError::NonCanonicalTileGroup {
            what: "continuation_unsupported",
        });
    }
    if !core.obu_type.is_tile_group() {
        return Err(WriteError::NonCanonicalTileGroup {
            what: "not_tile_group_obu",
        });
    }
    if structure.tg_start != 0 {
        return Err(WriteError::NonCanonicalTileGroup {
            what: "first_tg_start_not_zero",
        });
    }
    let expected_tiles = u64::from(structure.tg_end).saturating_add(1);
    if framing.tiles.len() as u64 != expected_tiles {
        return Err(WriteError::NonCanonicalTileGroup {
            what: "framing_range_mismatch",
        });
    }
    let tile_info = core
        .tile_info
        .as_ref()
        .ok_or(WriteError::NonCanonicalTileGroup {
            what: "missing_tile_info",
        })?;
    let layout = TileGroupLayout::from(tile_info);
    let tile_size_bytes = tile_info.tile_size_bytes.unwrap_or(1);

    let mut scratch = BitWriter::new();

    scratch.write_bit(1)?;

    write_frame_header_core(&mut scratch, core, seq, mfh, first_picture_in_tu)?;

    write_tile_group_structure(&mut scratch, structure, layout)?;

    write_tile_group_payload(&mut scratch, framing, tile_data, tile_size_bytes, false)?;

    writer.append(&scratch)
}

/// Writes a whole **non-first-tile-group** (continuation) `tile_group_obu()` payload (AV2 v1.0.0 § 5.19, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-19`), the inverse of [`parse_tile_group_prefix`](crate::headers::tile_group::parse_tile_group_prefix) on the `is_first_tile_group == 0` path, the `frame_header_copy()` region (§ 5.18.1, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-1`), [`parse_tile_group_structure`](crate::headers::tile_group::parse_tile_group_structure), and [`parse_tile_group_framing`](crate::headers::tile_group::parse_tile_group_framing).
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
#[expect(clippy::too_many_arguments)]
pub fn write_tile_group_continuation_obu(
    writer: &mut BitWriter,
    recorded: Option<&RecordedFrameHeaderBits>,
    frame_header_present_flag: bool,
    layout: TileGroupLayout,
    tile_size_bytes: u32,
    structure: &TileGroupStructure,
    framing: &TileGroupFraming,
    tile_data: &[&[u8]],
    is_bridge: bool,
) -> WriteResult<()> {
    if !writer.is_byte_aligned() {
        return Err(WriteError::WriterNotByteAligned);
    }
    if frame_header_present_flag != recorded.is_some() {
        return Err(WriteError::NonCanonicalTileGroup {
            what: "frame_header_copy_gate",
        });
    }
    if let Some(recorded) = recorded
        && recorded.num_frame_header_bits() == 0
    {
        return Err(WriteError::NonCanonicalTileGroup {
            what: "empty_frame_header_copy",
        });
    }
    if structure.tg_start == 0 {
        return Err(WriteError::NonCanonicalTileGroup {
            what: "continuation_tg_start_zero",
        });
    }
    let expected_tiles = u64::from(structure.tg_end)
        .saturating_sub(u64::from(structure.tg_start))
        .saturating_add(1);
    if framing.tiles.len() as u64 != expected_tiles {
        return Err(WriteError::NonCanonicalTileGroup {
            what: "framing_range_mismatch",
        });
    }
    for (k, tile) in framing.tiles.iter().enumerate() {
        let expected_tile_num = structure
            .tg_start
            .saturating_add(u32::try_from(k).unwrap_or(u32::MAX));
        if tile.tile_num != expected_tile_num {
            return Err(WriteError::NonCanonicalTileGroup {
                what: "framing_tile_number",
            });
        }
    }

    let mut scratch = BitWriter::new();

    // 1. is_first_tile_group f(1) = 0 (the continuation form).
    scratch.write_bit(0)?;
    // 2. frame_header_present_flag f(1) (explicit for a non-first group).
    scratch.write_flag(frame_header_present_flag)?;

    if let Some(recorded) = recorded {
        recorded.write_to(&mut scratch)?;
    }

    write_tile_group_structure(&mut scratch, structure, layout)?;

    write_tile_group_payload(&mut scratch, framing, tile_data, tile_size_bytes, is_bridge)?;

    writer.append(&scratch)
}

#[cfg(test)]
include!("tile_group_tests.rs");
#[cfg(test)]
include!("tile_group_proptests.rs");
#[cfg(test)]
include!("tile_group_obu_tests.rs");
#[cfg(test)]
include!("tile_group_continuation_tests.rs");
