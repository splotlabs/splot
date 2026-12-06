// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 metadata-OBU **writers** (`ENC-BITSTREAM-WRITER`) — the exact inverses of the
//! § 5.17 metadata parsers in [`crate::headers::metadata`]:

use crate::headers::metadata::{
    BandUnits, BandingComponent, BandingHintsDetail, MetadataBandingHints,
    MetadataDecodedFrameHash, MetadataGroupObu, MetadataGroupUnit, MetadataHdrMdcv,
    MetadataItutT35, MetadataPayload, MetadataScanType, MetadataShortObu, MetadataTimecode,
    MetadataType, MetadataUnit, VaryingBandUnits,
};
use crate::types::ExtendedLayerId;
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};

const LAYER_VALUES: u8 = 3;
const F3_MAX_PLUS_1: u8 = 8;
const F2_MAX_PLUS_1: u8 = 4;
const F5_MAX_PLUS_1: u8 = 32;
const MUH_HEADER_SIZE_MAX_PLUS_1: u8 = 128;
const METADATA_UNIT_CNT_MAX: u32 = 16383;

fn write_leb128_with_len(
    writer: &mut BitWriter,
    value: u32,
    len: usize,
    what: &'static str,
) -> WriteResult<()> {
    if len == 0 || len > 8 || len < minimal_leb_len(value) {
        return Err(WriteError::NonCanonicalMetadata { what });
    }
    for i in 0..len {
        let group = ((u64::from(value) >> (7 * i)) & 0x7f) as u8;
        let byte = if i < len - 1 { group | 0x80 } else { group };
        writer.write_bits_u8(byte, 8)?;
    }
    Ok(())
}

fn minimal_leb_len(value: u32) -> usize {
    let mut remaining = value;
    let mut len = 1usize;
    while remaining >= 0x80 {
        remaining >>= 7;
        len += 1;
    }
    len
}

fn check_canonical_metadata_type(metadata_type: MetadataType) -> WriteResult<()> {
    if MetadataType::from_value(metadata_type.value()) != metadata_type {
        return Err(WriteError::NonCanonicalMetadata {
            what: "metadata_type_canonical",
        });
    }
    Ok(())
}

/// Writes `metadata_short_obu()` (AV2 v1.0.0 § 5.17.2,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-17-2`), the inverse of
/// [`crate::headers::metadata::parse_metadata_short`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_metadata_short_obu(
    writer: &mut BitWriter,
    obu: &MetadataShortObu,
    passthrough: &[u8],
) -> WriteResult<()> {
    if !writer.is_byte_aligned() {
        return Err(WriteError::WriterNotByteAligned);
    }
    if obu.muh_layer_idc >= F3_MAX_PLUS_1 || obu.muh_persistence_idc >= F3_MAX_PLUS_1 {
        return Err(WriteError::NonCanonicalMetadata {
            what: "muh_field_domain",
        });
    }
    check_canonical_metadata_type(obu.metadata_type)?;
    if obu.muh_cancel_flag {
        if obu.unit.is_some() {
            return Err(WriteError::NonCanonicalMetadata {
                what: "short_cancel_unit",
            });
        }
        if !passthrough.is_empty() {
            return Err(WriteError::NonCanonicalMetadata {
                what: "passthrough_len",
            });
        }
    } else if obu.unit.is_none() {
        return Err(WriteError::NonCanonicalMetadata {
            what: "short_cancel_unit",
        });
    }

    let mut scratch = BitWriter::new();
    scratch.write_flag(obu.metadata_is_suffix)?;
    scratch.write_bits_u8(obu.muh_layer_idc, 3)?;
    scratch.write_flag(obu.muh_cancel_flag)?;
    scratch.write_bits_u8(obu.muh_persistence_idc, 3)?;
    write_leb128_with_len(
        &mut scratch,
        obu.metadata_type.value(),
        usize::from(obu.metadata_type_leb128_bytes),
        "metadata_type_leb_len",
    )?;
    if let Some(unit) = obu.unit.as_ref() {
        if unit.metadata_type != obu.metadata_type {
            return Err(WriteError::NonCanonicalMetadata {
                what: "type_payload_mismatch",
            });
        }
        write_metadata_unit(&mut scratch, unit, passthrough)?;
    }
    writer.append(&scratch)
}

/// Writes `metadata_group_obu()` (AV2 v1.0.0 § 5.17.3,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-17-3`), the inverse of
/// [`crate::headers::metadata::parse_metadata_group`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_metadata_group_obu(
    writer: &mut BitWriter,
    obu: &MetadataGroupObu,
    obu_xlayer_id: ExtendedLayerId,
    passthrough: &[&[u8]],
) -> WriteResult<()> {
    if !writer.is_byte_aligned() {
        return Err(WriteError::WriterNotByteAligned);
    }
    if passthrough.len() != obu.units.len() {
        return Err(WriteError::NonCanonicalMetadata {
            what: "group_passthrough_count",
        });
    }
    if obu.units.is_empty() {
        return Err(WriteError::NonCanonicalMetadata {
            what: "group_unit_count",
        });
    }
    let cnt_minus_1 = (obu.units.len() - 1) as u64;
    if cnt_minus_1 >= u64::from(METADATA_UNIT_CNT_MAX) {
        return Err(WriteError::NonCanonicalMetadata {
            what: "group_unit_count",
        });
    }
    if obu.metadata_necessity_idc >= F2_MAX_PLUS_1 || obu.metadata_application_id >= F5_MAX_PLUS_1 {
        return Err(WriteError::NonCanonicalMetadata {
            what: "group_header_domain",
        });
    }

    let mut scratch = BitWriter::new();
    scratch.write_flag(obu.metadata_is_suffix)?;
    scratch.write_bits_u8(obu.metadata_necessity_idc, 2)?;
    scratch.write_bits_u8(obu.metadata_application_id, 5)?;
    scratch.write_leb128(cnt_minus_1 as u32)?;
    for (unit, &unit_passthrough) in obu.units.iter().zip(passthrough.iter()) {
        write_metadata_group_unit(&mut scratch, unit, obu_xlayer_id, unit_passthrough)?;
    }
    writer.append(&scratch)
}

pub(crate) fn metadata_unit_passthrough_len(unit: &MetadataUnit) -> usize {
    match &unit.payload {
        MetadataPayload::ItutT35(p) => p.payload_len,
        MetadataPayload::IccProfile(p) => p.payload_len,
        MetadataPayload::UserDataUnregistered(p) => p.payload_len,
        MetadataPayload::UnknownRaw(p) => p.raw_len,
        _ => 0,
    }
}

pub(crate) fn metadata_group_unit_passthrough_len(unit: &MetadataGroupUnit) -> usize {
    if unit.muh_cancel_flag {
        return 0;
    }
    unit.unit.as_ref().map_or(0, metadata_unit_passthrough_len)
}

/// Writes a `metadata_group_obu()` (AV2 v1.0.0 § 5.17.3,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-17-3`) from a single flat `passthrough` holding
/// every unit's length-summarized blob bytes concatenated in unit order — the form the unified OBU
/// dispatch ([`crate::write::write_complete_obu`]) holds, where the per-unit split is not available.
/// Splits `passthrough` per unit by each unit's modeled blob length (the private
/// `metadata_group_unit_passthrough_len`) and delegates to [`write_metadata_group_obu`], so a
/// multi-unit group (cancelled, fully-modeled, and length-summarized units in any mix) round-trips
/// without the caller pre-splitting.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_metadata_group_obu_flat(
    writer: &mut BitWriter,
    obu: &MetadataGroupObu,
    obu_xlayer_id: ExtendedLayerId,
    passthrough: &[u8],
) -> WriteResult<()> {
    let mut slices: Vec<&[u8]> = Vec::with_capacity(obu.units.len());
    let mut remaining = passthrough;
    for unit in &obu.units {
        let len = metadata_group_unit_passthrough_len(unit);
        let (unit_bytes, rest) =
            remaining
                .split_at_checked(len)
                .ok_or(WriteError::NonCanonicalMetadata {
                    what: "group_passthrough_len",
                })?;
        slices.push(unit_bytes);
        remaining = rest;
    }
    if !remaining.is_empty() {
        return Err(WriteError::NonCanonicalMetadata {
            what: "group_passthrough_len",
        });
    }
    write_metadata_group_obu(writer, obu, obu_xlayer_id, &slices)
}

fn write_metadata_group_unit(
    writer: &mut BitWriter,
    unit: &MetadataGroupUnit,
    obu_xlayer_id: ExtendedLayerId,
    passthrough: &[u8],
) -> WriteResult<()> {
    if unit.muh_header_size >= MUH_HEADER_SIZE_MAX_PLUS_1 {
        return Err(WriteError::NonCanonicalMetadata {
            what: "muh_header_size_domain",
        });
    }
    check_canonical_metadata_type(unit.metadata_type)?;

    writer.write_leb128(unit.metadata_type.value())?;
    writer.write_bits_u8(unit.muh_header_size, 7)?;
    writer.write_flag(unit.muh_cancel_flag)?;

    if unit.muh_cancel_flag {
        if !passthrough.is_empty() {
            return Err(WriteError::NonCanonicalMetadata {
                what: "passthrough_len",
            });
        }
        write_group_unit_cancel(writer, unit)?;
    } else {
        write_group_unit_body(writer, unit, obu_xlayer_id, passthrough)?;
    }
    Ok(())
}

fn write_group_unit_cancel(scratch: &mut BitWriter, unit: &MetadataGroupUnit) -> WriteResult<()> {
    if unit.muh_payload_size.is_some()
        || unit.muh_layer_idc.is_some()
        || unit.muh_persistence_idc.is_some()
        || unit.muh_priority.is_some()
        || unit.muh_reserved_zero_2bits.is_some()
        || unit.muh_xlayer_map.is_some()
        || !unit.muh_mlayer_maps.is_empty()
        || unit.unit.is_some()
    {
        return Err(WriteError::NonCanonicalMetadata {
            what: "group_cancel_fields",
        });
    }
    if unit.header_extension_len != usize::from(unit.muh_header_size) {
        return Err(WriteError::NonCanonicalMetadata {
            what: "muh_header_size",
        });
    }
    scratch.write_zero_bits((unit.header_extension_len as u64).saturating_mul(8));
    Ok(())
}

fn write_group_unit_body(
    scratch: &mut BitWriter,
    unit: &MetadataGroupUnit,
    obu_xlayer_id: ExtendedLayerId,
    passthrough: &[u8],
) -> WriteResult<()> {
    let (
        Some(muh_payload_size),
        Some(muh_layer_idc),
        Some(muh_persistence_idc),
        Some(muh_priority),
        Some(muh_reserved_zero_2bits),
        Some(metadata_unit),
    ) = (
        unit.muh_payload_size,
        unit.muh_layer_idc,
        unit.muh_persistence_idc,
        unit.muh_priority,
        unit.muh_reserved_zero_2bits,
        unit.unit.as_ref(),
    )
    else {
        return Err(WriteError::NonCanonicalMetadata {
            what: "group_noncancel_fields",
        });
    };
    if muh_layer_idc >= F3_MAX_PLUS_1
        || muh_persistence_idc >= F3_MAX_PLUS_1
        || muh_reserved_zero_2bits >= F2_MAX_PLUS_1
    {
        return Err(WriteError::NonCanonicalMetadata {
            what: "muh_field_domain",
        });
    }

    let layer_map_bytes = check_layer_maps(unit, muh_layer_idc, obu_xlayer_id)?;

    let fixed = 2usize
        .checked_add(layer_map_bytes)
        .and_then(|v| v.checked_add(unit.header_extension_len));
    let payload_size_bytes = fixed
        .and_then(|f| usize::from(unit.muh_header_size).checked_sub(f))
        .ok_or(WriteError::NonCanonicalMetadata {
            what: "muh_header_size",
        })?;
    if !(1..=8).contains(&payload_size_bytes)
        || payload_size_bytes < minimal_leb_len(muh_payload_size)
    {
        return Err(WriteError::NonCanonicalMetadata {
            what: "muh_payload_size_leb_len",
        });
    }
    if metadata_unit.payload_size != muh_payload_size as usize {
        return Err(WriteError::NonCanonicalMetadata {
            what: "muh_payload_size",
        });
    }
    if metadata_unit.metadata_type != unit.metadata_type {
        return Err(WriteError::NonCanonicalMetadata {
            what: "type_payload_mismatch",
        });
    }

    write_leb128_with_len(
        scratch,
        muh_payload_size,
        payload_size_bytes,
        "muh_payload_size_leb_len",
    )?;
    scratch.write_bits_u8(muh_layer_idc, 3)?;
    scratch.write_bits_u8(muh_persistence_idc, 3)?;
    scratch.write_bits_u8(muh_priority, 8)?;
    scratch.write_bits_u8(muh_reserved_zero_2bits, 2)?;
    write_layer_maps(scratch, unit, muh_layer_idc, obu_xlayer_id)?;
    scratch.write_zero_bits((unit.header_extension_len as u64).saturating_mul(8));
    write_metadata_unit(scratch, metadata_unit, passthrough)
}

fn check_layer_maps(
    unit: &MetadataGroupUnit,
    muh_layer_idc: u8,
    obu_xlayer_id: ExtendedLayerId,
) -> WriteResult<usize> {
    if muh_layer_idc == LAYER_VALUES {
        if obu_xlayer_id.is_global() {
            let Some(xlayer_map) = unit.muh_xlayer_map else {
                return Err(WriteError::NonCanonicalMetadata {
                    what: "layer_map_presence",
                });
            };
            let set_bits = (xlayer_map & 0x7fff_ffff).count_ones() as usize;
            if unit.muh_mlayer_maps.len() != set_bits {
                return Err(WriteError::NonCanonicalMetadata {
                    what: "layer_map_count",
                });
            }
            Ok(4 + set_bits)
        } else {
            if unit.muh_xlayer_map.is_some() || unit.muh_mlayer_maps.len() != 1 {
                return Err(WriteError::NonCanonicalMetadata {
                    what: "layer_map_count",
                });
            }
            Ok(1)
        }
    } else {
        if unit.muh_xlayer_map.is_some() || !unit.muh_mlayer_maps.is_empty() {
            return Err(WriteError::NonCanonicalMetadata {
                what: "layer_map_count",
            });
        }
        Ok(0)
    }
}

fn write_layer_maps(
    scratch: &mut BitWriter,
    unit: &MetadataGroupUnit,
    muh_layer_idc: u8,
    obu_xlayer_id: ExtendedLayerId,
) -> WriteResult<()> {
    if muh_layer_idc != LAYER_VALUES {
        return Ok(());
    }
    if obu_xlayer_id.is_global() {
        scratch.write_bits(unit.muh_xlayer_map.unwrap_or(0), 32)?;
    }
    scratch.write_le(&unit.muh_mlayer_maps)
}

/// Writes `metadata_unit(metadataPayloadSize)` (AV2 v1.0.0 § 5.17.1,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-17-1`) plus the § 6.16.1
/// `metadata_unit_remaining_bit` zero padding to the declared `payload_size`, the inverse of
/// `parse_metadata_unit`.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_metadata_unit(
    writer: &mut BitWriter,
    unit: &MetadataUnit,
    passthrough: &[u8],
) -> WriteResult<()> {
    check_unit_type_and_size(unit)?;

    let mut scratch = BitWriter::new();
    write_metadata_payload(&mut scratch, &unit.payload, passthrough)?;
    let typed_bits = scratch.bit_len();
    let target_bits = (unit.payload_size as u64).saturating_mul(8);
    if typed_bits > target_bits {
        return Err(WriteError::NonCanonicalMetadata {
            what: "payload_overflows_size",
        });
    }
    writer.append(&scratch)?;
    writer.write_zero_bits(target_bits - typed_bits);
    Ok(())
}

fn check_unit_type_and_size(unit: &MetadataUnit) -> WriteResult<()> {
    check_canonical_metadata_type(unit.metadata_type)?;
    if !type_matches_payload(unit.metadata_type, &unit.payload) {
        return Err(WriteError::NonCanonicalMetadata {
            what: "type_payload_mismatch",
        });
    }
    if unit.payload_size as u64 > u64::from(u32::MAX) {
        return Err(WriteError::NonCanonicalMetadata {
            what: "unit_payload_size",
        });
    }
    let consistent = match &unit.payload {
        MetadataPayload::IccProfile(p) => unit.payload_size == p.payload_len,
        MetadataPayload::UnknownRaw(p) => unit.payload_size == p.raw_len,
        MetadataPayload::UserDataUnregistered(p) => {
            unit.payload_size == 16usize.saturating_add(p.payload_len)
        }
        MetadataPayload::ItutT35(p) => {
            let ext = usize::from(p.itu_t_t35_country_code_extension_byte.is_some());
            unit.payload_size == 1usize.saturating_add(ext).saturating_add(p.payload_len)
        }
        _ => true,
    };
    if !consistent {
        return Err(WriteError::NonCanonicalMetadata {
            what: "unit_payload_size",
        });
    }
    Ok(())
}

/// Returns `true` if `metadata_type` selects `payload`'s variant (AV2 § 6.16, Table 6.17).
pub use crate::headers::metadata::type_matches_payload;

/// Writes the typed metadata payload (AV2 v1.0.0 § 5.17.4 – § 5.17.13,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-17-4`), the inverse of
/// `parse_metadata_payload`.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_metadata_payload(
    writer: &mut BitWriter,
    payload: &MetadataPayload,
    passthrough: &[u8],
) -> WriteResult<()> {
    match payload {
        MetadataPayload::HdrCll(p) => {
            require_empty_passthrough(passthrough)?;
            writer.write_bits(u32::from(p.max_cll), 16)?;
            writer.write_bits(u32::from(p.max_fall), 16)
        }
        MetadataPayload::HdrMdcv(p) => {
            require_empty_passthrough(passthrough)?;
            write_hdr_mdcv(writer, p)
        }
        MetadataPayload::ItutT35(p) => write_itut_t35(writer, p, passthrough),
        MetadataPayload::Timecode(p) => {
            require_empty_passthrough(passthrough)?;
            write_timecode(writer, p)
        }
        MetadataPayload::DecodedFrameHash(p) => {
            require_empty_passthrough(passthrough)?;
            write_decoded_frame_hash(writer, p)
        }
        MetadataPayload::BandingHints(p) => {
            require_empty_passthrough(passthrough)?;
            write_banding_hints(writer, p)
        }
        MetadataPayload::IccProfile(p) => {
            require_passthrough_len(passthrough, p.payload_len)?;
            writer.write_le(passthrough)
        }
        MetadataPayload::ScanType(p) => {
            require_empty_passthrough(passthrough)?;
            write_scan_type(writer, *p)
        }
        MetadataPayload::TemporalPointInfo(p) => {
            require_empty_passthrough(passthrough)?;
            writer.write_leb128(p.frame_presentation_time)
        }
        MetadataPayload::UserDataUnregistered(p) => {
            require_passthrough_len(passthrough, p.payload_len)?;
            writer.write_le(&p.uuid_iso_iec_11578)?;
            writer.write_le(passthrough)
        }
        MetadataPayload::UnknownRaw(p) => {
            require_passthrough_len(passthrough, p.raw_len)?;
            writer.write_le(passthrough)
        }
    }
}

fn require_empty_passthrough(passthrough: &[u8]) -> WriteResult<()> {
    if passthrough.is_empty() {
        Ok(())
    } else {
        Err(WriteError::NonCanonicalMetadata {
            what: "passthrough_len",
        })
    }
}

fn require_passthrough_len(passthrough: &[u8], expected: usize) -> WriteResult<()> {
    if passthrough.len() == expected {
        Ok(())
    } else {
        Err(WriteError::NonCanonicalMetadata {
            what: "passthrough_len",
        })
    }
}

fn write_hdr_mdcv(writer: &mut BitWriter, p: &MetadataHdrMdcv) -> WriteResult<()> {
    for i in 0..3 {
        writer.write_bits(u32::from(p.primary_chromaticity_x[i]), 16)?;
        writer.write_bits(u32::from(p.primary_chromaticity_y[i]), 16)?;
    }
    writer.write_bits(u32::from(p.white_point_chromaticity_x), 16)?;
    writer.write_bits(u32::from(p.white_point_chromaticity_y), 16)?;
    writer.write_bits(p.luminance_max, 32)?;
    writer.write_bits(p.luminance_min, 32)
}

fn write_itut_t35(
    writer: &mut BitWriter,
    p: &MetadataItutT35,
    passthrough: &[u8],
) -> WriteResult<()> {
    let ext_present = p.itu_t_t35_country_code == 0xFF;
    if ext_present != p.itu_t_t35_country_code_extension_byte.is_some() {
        return Err(WriteError::NonCanonicalMetadata {
            what: "itut_t35_extension",
        });
    }
    require_passthrough_len(passthrough, p.payload_len)?;
    writer.write_bits_u8(p.itu_t_t35_country_code, 8)?;
    if let Some(ext) = p.itu_t_t35_country_code_extension_byte {
        writer.write_bits_u8(ext, 8)?;
    }
    writer.write_le(passthrough)
}

fn write_timecode(writer: &mut BitWriter, p: &MetadataTimecode) -> WriteResult<()> {
    check_timecode_encodable(p)?;

    writer.write_bits_u8(p.counting_type, 5)?;
    writer.write_flag(p.full_timestamp_flag)?;
    writer.write_flag(p.discontinuity_flag)?;
    writer.write_flag(p.cnt_dropped_flag)?;
    writer.write_bits(u32::from(p.n_frames), 9)?;

    if p.full_timestamp_flag {
        writer.write_bits_u8(p.seconds_value.unwrap_or(0), 6)?;
        writer.write_bits_u8(p.minutes_value.unwrap_or(0), 6)?;
        writer.write_bits_u8(p.hours_value.unwrap_or(0), 5)?;
    } else {
        writer.write_flag(p.seconds_value.is_some())?;
        if let Some(seconds) = p.seconds_value {
            writer.write_bits_u8(seconds, 6)?;
            writer.write_flag(p.minutes_value.is_some())?;
            if let Some(minutes) = p.minutes_value {
                writer.write_bits_u8(minutes, 6)?;
                writer.write_flag(p.hours_value.is_some())?;
                if let Some(hours) = p.hours_value {
                    writer.write_bits_u8(hours, 5)?;
                }
            }
        }
    }

    writer.write_bits_u8(p.time_offset_length, 5)?;
    if let Some(offset) = p.time_offset_value {
        writer.write_bits(offset, u32::from(p.time_offset_length))?;
    }
    Ok(())
}

fn check_timecode_encodable(p: &MetadataTimecode) -> WriteResult<()> {
    if p.counting_type >= 32
        || p.n_frames >= 512
        || p.seconds_value.is_some_and(|v| v >= 64)
        || p.minutes_value.is_some_and(|v| v >= 64)
        || p.hours_value.is_some_and(|v| v >= 32)
        || p.time_offset_length >= 32
    {
        return Err(WriteError::NonCanonicalMetadata {
            what: "timecode_domain",
        });
    }
    if p.full_timestamp_flag {
        if p.seconds_value.is_none() || p.minutes_value.is_none() || p.hours_value.is_none() {
            return Err(WriteError::NonCanonicalMetadata {
                what: "timecode_presence",
            });
        }
    } else if (p.minutes_value.is_some() && p.seconds_value.is_none())
        || (p.hours_value.is_some() && p.minutes_value.is_none())
    {
        return Err(WriteError::NonCanonicalMetadata {
            what: "timecode_presence",
        });
    }
    if (p.time_offset_length > 0) != p.time_offset_value.is_some() {
        return Err(WriteError::NonCanonicalMetadata {
            what: "timecode_presence",
        });
    }
    if let Some(offset) = p.time_offset_value {
        let length = u32::from(p.time_offset_length);
        if length < 32 && offset >= (1u32 << length) {
            return Err(WriteError::NonCanonicalMetadata {
                what: "timecode_domain",
            });
        }
    }
    Ok(())
}

fn write_scan_type(writer: &mut BitWriter, p: MetadataScanType) -> WriteResult<()> {
    if p.mps_pic_struct_type >= 32 || p.mps_source_scan_type_idc >= 4 {
        return Err(WriteError::NonCanonicalMetadata {
            what: "scan_type_domain",
        });
    }
    writer.write_bits_u8(p.mps_pic_struct_type, 5)?;
    writer.write_bits_u8(p.mps_source_scan_type_idc, 2)?;
    writer.write_flag(p.mps_duplicate_flag)
}

fn write_decoded_frame_hash(
    writer: &mut BitWriter,
    p: &MetadataDecodedFrameHash,
) -> WriteResult<()> {
    if p.hash_type >= 16 || p.reserved >= 2 {
        return Err(WriteError::NonCanonicalMetadata {
            what: "frame_hash_domain",
        });
    }
    if p.per_plane {
        let expected = if p.is_monochrome { 1 } else { 3 };
        if p.plane_hashes.len() != expected || p.frame_hash.is_some() {
            return Err(WriteError::NonCanonicalMetadata {
                what: "frame_hash_presence",
            });
        }
    } else if !p.plane_hashes.is_empty() || p.frame_hash.is_none() {
        return Err(WriteError::NonCanonicalMetadata {
            what: "frame_hash_presence",
        });
    }

    writer.write_bits_u8(p.hash_type, 4)?;
    writer.write_flag(p.per_plane)?;
    writer.write_flag(p.has_grain)?;
    writer.write_flag(p.is_monochrome)?;
    writer.write_bits_u8(p.reserved, 1)?;
    if p.per_plane {
        for hash in &p.plane_hashes {
            writer.write_le(hash)?;
        }
    } else if let Some(hash) = p.frame_hash.as_ref() {
        writer.write_le(hash)?;
    }
    Ok(())
}

fn write_banding_hints(writer: &mut BitWriter, p: &MetadataBandingHints) -> WriteResult<()> {
    if !p.coding_banding_present_flag && p.hints.is_some() {
        return Err(WriteError::NonCanonicalMetadata {
            what: "banding_hints_presence",
        });
    }
    if let Some(detail) = p.hints.as_ref() {
        check_banding_detail_encodable(detail)?;
    }

    writer.write_flag(p.coding_banding_present_flag)?;
    writer.write_flag(p.source_banding_present_flag)?;
    if p.coding_banding_present_flag {
        writer.write_flag(p.hints.is_some())?;
        if let Some(detail) = p.hints.as_ref() {
            write_banding_detail(writer, detail)?;
        }
    }
    Ok(())
}

fn check_banding_detail_encodable(detail: &BandingHintsDetail) -> WriteResult<()> {
    let expected_components = if detail.three_color_components_flag {
        3
    } else {
        1
    };
    if detail.components.len() != expected_components {
        return Err(WriteError::NonCanonicalMetadata {
            what: "banding_component_count",
        });
    }
    for component in &detail.components {
        if component.banding_in_component_present_flag {
            let (Some(width), Some(step)) = (
                component.max_band_width_minus_4,
                component.max_band_step_minus_1,
            ) else {
                return Err(WriteError::NonCanonicalMetadata {
                    what: "banding_component_fields",
                });
            };
            if width >= 64 || step >= 16 {
                return Err(WriteError::NonCanonicalMetadata {
                    what: "banding_component_domain",
                });
            }
        } else if component.max_band_width_minus_4.is_some()
            || component.max_band_step_minus_1.is_some()
        {
            return Err(WriteError::NonCanonicalMetadata {
                what: "banding_component_fields",
            });
        }
    }
    if let Some(band_units) = detail.band_units.as_ref() {
        check_band_units_encodable(band_units)?;
    }
    Ok(())
}

fn check_band_units_encodable(band_units: &BandUnits) -> WriteResult<()> {
    if band_units.num_band_units_rows_minus_1 >= 32 || band_units.num_band_units_cols_minus_1 >= 32
    {
        return Err(WriteError::NonCanonicalMetadata {
            what: "band_units_domain",
        });
    }
    let rows = usize::from(band_units.num_band_units_rows_minus_1) + 1;
    let cols = usize::from(band_units.num_band_units_cols_minus_1) + 1;
    if let Some(varying) = band_units.varying_size.as_ref()
        && (varying.band_block_in_luma_samples >= 8
            || varying.vert_size_in_band_blocks_minus_1.len() != rows
            || varying.horz_size_in_band_blocks_minus_1.len() != cols
            || varying
                .vert_size_in_band_blocks_minus_1
                .iter()
                .any(|&v| v >= 32)
            || varying
                .horz_size_in_band_blocks_minus_1
                .iter()
                .any(|&v| v >= 32))
    {
        return Err(WriteError::NonCanonicalMetadata {
            what: "band_units_varying",
        });
    }
    if band_units.banding_in_band_unit_present.len() != rows.saturating_mul(cols) {
        return Err(WriteError::NonCanonicalMetadata {
            what: "band_units_present_count",
        });
    }
    Ok(())
}

fn write_banding_detail(writer: &mut BitWriter, detail: &BandingHintsDetail) -> WriteResult<()> {
    writer.write_flag(detail.three_color_components_flag)?;
    for component in &detail.components {
        write_banding_component(writer, *component)?;
    }
    writer.write_flag(detail.band_units.is_some())?;
    if let Some(band_units) = detail.band_units.as_ref() {
        write_band_units(writer, band_units)?;
    }
    Ok(())
}

fn write_banding_component(writer: &mut BitWriter, component: BandingComponent) -> WriteResult<()> {
    writer.write_flag(component.banding_in_component_present_flag)?;
    if let (Some(width), Some(step)) = (
        component.max_band_width_minus_4,
        component.max_band_step_minus_1,
    ) {
        writer.write_bits_u8(width, 6)?;
        writer.write_bits_u8(step, 4)?;
    }
    Ok(())
}

fn write_band_units(writer: &mut BitWriter, band_units: &BandUnits) -> WriteResult<()> {
    writer.write_bits_u8(band_units.num_band_units_rows_minus_1, 5)?;
    writer.write_bits_u8(band_units.num_band_units_cols_minus_1, 5)?;
    writer.write_flag(band_units.varying_size.is_some())?;
    if let Some(varying) = band_units.varying_size.as_ref() {
        write_varying_band_units(writer, varying)?;
    }
    for &present in &band_units.banding_in_band_unit_present {
        writer.write_flag(present)?;
    }
    Ok(())
}

fn write_varying_band_units(writer: &mut BitWriter, varying: &VaryingBandUnits) -> WriteResult<()> {
    writer.write_bits_u8(varying.band_block_in_luma_samples, 3)?;
    for &vert in &varying.vert_size_in_band_blocks_minus_1 {
        writer.write_bits_u8(vert, 5)?;
    }
    for &horz in &varying.horz_size_in_band_blocks_minus_1 {
        writer.write_bits_u8(horz, 5)?;
    }
    Ok(())
}

#[cfg(test)]
fn reparse_short(bytes: &[u8]) -> crate::error::Result<MetadataShortObu> {
    let mut reader = crate::bitio::BitReader::new(bytes, crate::span::ByteOffset::new(0));
    crate::headers::metadata::parse_metadata_short(&mut reader, bytes.len() + 1)
}

/// Reparses a `metadata_group_obu()` payload, used by the tests.
#[cfg(test)]
fn reparse_group(
    bytes: &[u8],
    obu_xlayer_id: ExtendedLayerId,
) -> crate::error::Result<MetadataGroupObu> {
    let mut reader = crate::bitio::BitReader::new(bytes, crate::span::ByteOffset::new(0));
    crate::headers::metadata::parse_metadata_group(&mut reader, obu_xlayer_id)
}

#[cfg(test)]
include!("metadata_tests.rs");
#[cfg(test)]
include!("metadata_proptests.rs");
