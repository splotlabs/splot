// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 tile-group structure/payload/OBU writers (§ 5.19 / § 5.20.1, `ENC-BITSTREAM-WRITER`).

use crate::write::frame_header_core::write_frame_header_core;
use crate::write::guard::{WriteError, WriteResult, reject_tg};
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_core::headers::tile_group::{
    RecordedFrameHeaderBits, TileGroupFraming, TileGroupLayout, TileGroupStructure,
    TileGroupStructureOutcome,
};
use splot_core::hls::MultiFrameHeaderRecord;
use splot_core::write::BitWriter;

/// Writes the § 5.19 `tile_group_obu()` structure, the inverse of [`splot_core::headers::tile_group::parse_tile_group_structure`].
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

/// Writes the § 5.19 `tile_group_obu()` structure, emitting per-tile `bru_tile_active` flags when `Some`.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_tile_group_structure_with_bru(
    writer: &mut BitWriter,
    structure: &TileGroupStructure,
    layout: TileGroupLayout,
    bru_tile_active: Option<&[bool]>,
) -> WriteResult<()> {
    writer.draft(|w| {
        reject_tg(
            structure.outcome != TileGroupStructureOutcome::Complete,
            "incomplete_structure",
        )?;
        reject_tg(layout.num_tiles == 0, "degenerate_layout")?;
        if layout.num_tiles > 1 && structure.tile_start_and_end_present_flag {
            let tile_bits = layout.tile_bits();
            let bound = 1u64 << tile_bits;
            reject_tg(
                structure.tg_end < structure.tg_start
                    || u64::from(structure.tg_start) >= bound
                    || u64::from(structure.tg_end) >= bound,
                "tg_range",
            )?;
            reject_tg(structure.tg_end >= layout.num_tiles, "tg_out_of_range")?;
            w.write_flag(true)?;
            w.write_bits(structure.tg_start, tile_bits)?;
            w.write_bits(structure.tg_end, tile_bits)?;
        } else {
            reject_tg(
                layout.num_tiles == 1 && structure.tile_start_and_end_present_flag,
                "flag_without_multi_tile",
            )?;
            reject_tg(
                structure.tg_start != 0 || structure.tg_end != layout.num_tiles.saturating_sub(1),
                "inferred_range_mismatch",
            )?;
            if layout.num_tiles > 1 {
                w.write_flag(false)?;
            }
        }
        if let Some(actives) = bru_tile_active {
            reject_tg(
                actives.len() != (structure.tg_end - structure.tg_start + 1) as usize,
                "bru_tile_active_len",
            )?;
            reject_tg(
                layout.num_tiles == 1 && actives != [true],
                "bru_tile_active_single_tile",
            )?;
            if layout.num_tiles > 1 {
                for &active in actives {
                    w.write_flag(active)?;
                }
            }
        }
        Ok(())
    })?;
    writer.align_to_byte();
    Ok(())
}

/// Writes the § 5.20.1 `tile_group_payload()` per-tile framing, the inverse of [`splot_core::headers::tile_group::parse_tile_group_framing`].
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
    writer.draft_aligned(|w| {
        reject_tg(framing.defect.is_some(), "framing_defect")?;
        reject_tg(is_bridge, "bridge_unframeable")?;
        reject_tg(framing.tiles.is_empty(), "empty_framing")?;
        reject_tg(tile_data.len() != framing.tiles.len(), "tile_data_count")?;
        reject_tg(
            !(1..=4).contains(&tile_size_bytes),
            "tile_size_bytes_domain",
        )?;
        let last_index = framing.tiles.len() - 1;
        for (i, tile) in framing.tiles.iter().enumerate() {
            reject_tg(tile.tile_size == 0, "zero_size_tile")?;
            reject_tg(tile_data[i].len() as u64 != tile.tile_size, "tile_data_len")?;
            if i != last_index {
                reject_tg(
                    (tile.tile_size - 1) >= (1u64 << (8 * tile_size_bytes)),
                    "tile_size_field_overflow",
                )?;
                w.write_le_u64(tile.tile_size - 1, tile_size_bytes)?;
            }
            w.write_le(tile_data[i])?;
        }
        Ok(())
    })
}

/// Writes a whole first-tile-group `tile_group_obu()` payload (AV2 v1.0.0 § 5.19).
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
#[expect(clippy::too_many_arguments, reason = "the inputs of the AV2 syntax")]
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
    writer.draft_aligned(|w| {
        reject_tg(!is_first_tile_group, "continuation_unsupported")?;
        reject_tg(!core.obu_type.is_tile_group(), "not_tile_group_obu")?;
        reject_tg(structure.tg_start != 0, "first_tg_start_not_zero")?;
        reject_tg(
            framing.tiles.len() as u64 != u64::from(structure.tg_end).saturating_add(1),
            "framing_range_mismatch",
        )?;
        let tile_info = core
            .tile_info
            .as_ref()
            .ok_or(WriteError::NonCanonicalTileGroup {
                what: "missing_tile_info",
            })?;
        w.write_bit(1)?;
        write_frame_header_core(w, core, seq, mfh, first_picture_in_tu)?;
        write_tile_group_structure(w, structure, TileGroupLayout::from(tile_info))?;
        write_tile_group_payload(
            w,
            framing,
            tile_data,
            tile_info.tile_size_bytes.unwrap_or(1),
            false,
        )
    })
}

/// Writes a whole non-first-tile-group (continuation) `tile_group_obu()` payload (AV2 v1.0.0 § 5.19).
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
#[expect(clippy::too_many_arguments, reason = "the inputs of the AV2 syntax")]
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
    writer.draft_aligned(|w| {
        reject_tg(
            frame_header_present_flag != recorded.is_some(),
            "frame_header_copy_gate",
        )?;
        reject_tg(
            recorded.is_some_and(|r| r.num_frame_header_bits() == 0),
            "empty_frame_header_copy",
        )?;
        reject_tg(structure.tg_start == 0, "continuation_tg_start_zero")?;
        let expected_tiles = u64::from(structure.tg_end)
            .saturating_sub(u64::from(structure.tg_start))
            .saturating_add(1);
        reject_tg(
            framing.tiles.len() as u64 != expected_tiles,
            "framing_range_mismatch",
        )?;
        for (k, tile) in framing.tiles.iter().enumerate() {
            reject_tg(
                tile.tile_num
                    != structure
                        .tg_start
                        .saturating_add(u32::try_from(k).unwrap_or(u32::MAX)),
                "framing_tile_number",
            )?;
        }
        w.write_bit(0)?;
        w.write_flag(frame_header_present_flag)?;
        if let Some(recorded) = recorded {
            recorded.write_to(w)?;
        }
        write_tile_group_structure(w, structure, layout)?;
        write_tile_group_payload(w, framing, tile_data, tile_size_bytes, is_bridge)
    })
}

#[cfg(test)]
#[path = "tile_group_continuation_tests.rs"]
mod continuation_tests;
#[cfg(test)]
#[path = "tile_group_obu_tests.rs"]
mod obu_tests;
#[cfg(test)]
#[path = "tile_group_proptests.rs"]
mod proptests;
#[cfg(test)]
#[path = "tile_group_tests.rs"]
mod tests;
