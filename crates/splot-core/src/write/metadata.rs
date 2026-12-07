// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 metadata-OBU **writers** (`ENC-BITSTREAM-WRITER`) — the exact inverses of the § 5.17 metadata parsers in [`crate::headers::metadata`]:

#[cfg(test)]
use crate::headers::metadata::{BandUnits, BandingComponent, BandingHintsDetail, VaryingBandUnits};
use crate::headers::metadata::{
    MetadataBandingHints, MetadataDecodedFrameHash, MetadataGroupObu, MetadataGroupUnit,
    MetadataHdrMdcv, MetadataItutT35, MetadataPayload, MetadataScanType, MetadataShortObu,
    MetadataTimecode, MetadataType, MetadataUnit,
};
use crate::types::ExtendedLayerId;
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult, ensure_meta};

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
    ensure_meta(len != 0 && len <= 8 && len >= minimal_leb_len(value), what)?;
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
    ensure_meta(
        MetadataType::from_value(metadata_type.value()) == metadata_type,
        "metadata_type_canonical",
    )
}

/// Writes `metadata_short_obu()` (AV2 v1.0.0 § 5.17.2, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-17-2`), the inverse of [`crate::headers::metadata::parse_metadata_short`].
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
    ensure_meta(
        obu.muh_layer_idc < F3_MAX_PLUS_1 && obu.muh_persistence_idc < F3_MAX_PLUS_1,
        "muh_field_domain",
    )?;
    check_canonical_metadata_type(obu.metadata_type)?;
    ensure_meta(
        obu.muh_cancel_flag != obu.unit.is_some(),
        "short_cancel_unit",
    )?;
    if obu.muh_cancel_flag {
        ensure_meta(passthrough.is_empty(), "passthrough_len")?;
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
        ensure_meta(
            unit.metadata_type == obu.metadata_type,
            "type_payload_mismatch",
        )?;
        write_metadata_unit(&mut scratch, unit, passthrough)?;
    }
    writer.append(&scratch)
}

/// Writes `metadata_group_obu()` (AV2 v1.0.0 § 5.17.3, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-17-3`), the inverse of [`crate::headers::metadata::parse_metadata_group`].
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
    ensure_meta(
        passthrough.len() == obu.units.len(),
        "group_passthrough_count",
    )?;
    ensure_meta(!obu.units.is_empty(), "group_unit_count")?;
    let cnt_minus_1 = (obu.units.len() - 1) as u64;
    ensure_meta(
        cnt_minus_1 < u64::from(METADATA_UNIT_CNT_MAX),
        "group_unit_count",
    )?;
    ensure_meta(
        obu.metadata_necessity_idc < F2_MAX_PLUS_1 && obu.metadata_application_id < F5_MAX_PLUS_1,
        "group_header_domain",
    )?;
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

/// Writes a `metadata_group_obu()` (AV2 v1.0.0 § 5.17.3, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-17-3`) from a single flat `passthrough` holding every unit's length-summarized blob bytes concatenated in unit order — the form the unified OBU dispatch ([`crate::write::write_complete_obu`]) holds, where the per-unit split is not available. Splits `passthrough` per unit by each unit's modeled blob length (the private `metadata_group_unit_passthrough_len`) and delegates to [`write_metadata_group_obu`], so a multi-unit group (cancelled, fully-modeled, and length-summarized units in any mix) round-trips without the caller pre-splitting.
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
    ensure_meta(remaining.is_empty(), "group_passthrough_len")?;
    write_metadata_group_obu(writer, obu, obu_xlayer_id, &slices)
}

fn write_metadata_group_unit(
    writer: &mut BitWriter,
    unit: &MetadataGroupUnit,
    obu_xlayer_id: ExtendedLayerId,
    passthrough: &[u8],
) -> WriteResult<()> {
    ensure_meta(
        unit.muh_header_size < MUH_HEADER_SIZE_MAX_PLUS_1,
        "muh_header_size_domain",
    )?;
    check_canonical_metadata_type(unit.metadata_type)?;
    writer.write_leb128(unit.metadata_type.value())?;
    writer.write_bits_u8(unit.muh_header_size, 7)?;
    writer.write_flag(unit.muh_cancel_flag)?;
    if unit.muh_cancel_flag {
        ensure_meta(passthrough.is_empty(), "passthrough_len")?;
        write_group_unit_cancel(writer, unit)?;
    } else {
        write_group_unit_body(writer, unit, obu_xlayer_id, passthrough)?;
    }
    Ok(())
}

fn write_group_unit_cancel(scratch: &mut BitWriter, unit: &MetadataGroupUnit) -> WriteResult<()> {
    ensure_meta(
        unit.muh_payload_size.is_none()
            && unit.muh_layer_idc.is_none()
            && unit.muh_persistence_idc.is_none()
            && unit.muh_priority.is_none()
            && unit.muh_reserved_zero_2bits.is_none()
            && unit.muh_xlayer_map.is_none()
            && unit.muh_mlayer_maps.is_empty()
            && unit.unit.is_none(),
        "group_cancel_fields",
    )?;
    ensure_meta(
        unit.header_extension_len == usize::from(unit.muh_header_size),
        "muh_header_size",
    )?;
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
        return ensure_meta(false, "group_noncancel_fields").map(|()| unreachable!());
    };
    ensure_meta(
        muh_layer_idc < F3_MAX_PLUS_1
            && muh_persistence_idc < F3_MAX_PLUS_1
            && muh_reserved_zero_2bits < F2_MAX_PLUS_1,
        "muh_field_domain",
    )?;
    let layer_map_bytes = check_layer_maps(unit, muh_layer_idc, obu_xlayer_id)?;
    let fixed = 2usize
        .checked_add(layer_map_bytes)
        .and_then(|v| v.checked_add(unit.header_extension_len));
    let payload_size_bytes = fixed
        .and_then(|f| usize::from(unit.muh_header_size).checked_sub(f))
        .ok_or(WriteError::NonCanonicalMetadata {
            what: "muh_header_size",
        })?;
    ensure_meta(
        (1..=8).contains(&payload_size_bytes)
            && payload_size_bytes >= minimal_leb_len(muh_payload_size),
        "muh_payload_size_leb_len",
    )?;
    ensure_meta(
        metadata_unit.payload_size == muh_payload_size as usize,
        "muh_payload_size",
    )?;
    ensure_meta(
        metadata_unit.metadata_type == unit.metadata_type,
        "type_payload_mismatch",
    )?;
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
            let xlayer_map = unit
                .muh_xlayer_map
                .ok_or(WriteError::NonCanonicalMetadata {
                    what: "layer_map_presence",
                })?;
            let set_bits = (xlayer_map & 0x7fff_ffff).count_ones() as usize;
            ensure_meta(unit.muh_mlayer_maps.len() == set_bits, "layer_map_count")?;
            Ok(4 + set_bits)
        } else {
            ensure_meta(
                unit.muh_xlayer_map.is_none() && unit.muh_mlayer_maps.len() == 1,
                "layer_map_count",
            )?;
            Ok(1)
        }
    } else {
        ensure_meta(
            unit.muh_xlayer_map.is_none() && unit.muh_mlayer_maps.is_empty(),
            "layer_map_count",
        )?;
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

/// Writes `metadata_unit(metadataPayloadSize)` (AV2 v1.0.0 § 5.17.1, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-17-1`) plus the § 6.16.1 `metadata_unit_remaining_bit` zero padding to the declared `payload_size`, the inverse of `parse_metadata_unit`.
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
    ensure_meta(typed_bits <= target_bits, "payload_overflows_size")?;
    writer.append(&scratch)?;
    writer.write_zero_bits(target_bits - typed_bits);
    Ok(())
}

fn check_unit_type_and_size(unit: &MetadataUnit) -> WriteResult<()> {
    check_canonical_metadata_type(unit.metadata_type)?;
    ensure_meta(
        type_matches_payload(unit.metadata_type, &unit.payload),
        "type_payload_mismatch",
    )?;
    ensure_meta(
        u32::try_from(unit.payload_size).is_ok(),
        "unit_payload_size",
    )?;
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
    ensure_meta(consistent, "unit_payload_size")
}

/// Returns `true` if `metadata_type` selects `payload`'s variant (AV2 § 6.16, Table 6.17).
pub use crate::headers::metadata::type_matches_payload;

/// Writes the typed metadata payload (AV2 v1.0.0 § 5.17.4 – § 5.17.13, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-17-4`), the inverse of `parse_metadata_payload`.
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
    ensure_meta(passthrough.is_empty(), "passthrough_len")
}

fn require_passthrough_len(passthrough: &[u8], expected: usize) -> WriteResult<()> {
    ensure_meta(passthrough.len() == expected, "passthrough_len")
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
    ensure_meta(
        (p.itu_t_t35_country_code == 0xFF) == p.itu_t_t35_country_code_extension_byte.is_some(),
        "itut_t35_extension",
    )?;
    require_passthrough_len(passthrough, p.payload_len)?;
    writer.write_bits_u8(p.itu_t_t35_country_code, 8)?;
    if let Some(ext) = p.itu_t_t35_country_code_extension_byte {
        writer.write_bits_u8(ext, 8)?;
    }
    writer.write_le(passthrough)
}

fn write_timecode(writer: &mut BitWriter, p: &MetadataTimecode) -> WriteResult<()> {
    writer.draft(|writer| {
        ensure_meta(
            p.counting_type < 32
                && p.n_frames < 512
                && p.seconds_value.is_none_or(|v| v < 64)
                && p.minutes_value.is_none_or(|v| v < 64)
                && p.hours_value.is_none_or(|v| v < 32)
                && p.time_offset_length < 32,
            "timecode_domain",
        )?;
        writer.write_bits_u8(p.counting_type, 5)?;
        writer.write_flag(p.full_timestamp_flag)?;
        writer.write_flag(p.discontinuity_flag)?;
        writer.write_flag(p.cnt_dropped_flag)?;
        writer.write_bits(u32::from(p.n_frames), 9)?;
        if p.full_timestamp_flag {
            let (Some(s), Some(m), Some(h)) = (p.seconds_value, p.minutes_value, p.hours_value)
            else {
                return Err(WriteError::NonCanonicalMetadata {
                    what: "timecode_presence",
                });
            };
            writer.write_bits_u8(s, 6)?;
            writer.write_bits_u8(m, 6)?;
            writer.write_bits_u8(h, 5)?;
        } else {
            ensure_meta(
                (p.minutes_value.is_none() || p.seconds_value.is_some())
                    && (p.hours_value.is_none() || p.minutes_value.is_some()),
                "timecode_presence",
            )?;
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
        ensure_meta(
            (p.time_offset_length > 0) == p.time_offset_value.is_some(),
            "timecode_presence",
        )?;
        writer.write_bits_u8(p.time_offset_length, 5)?;
        if let Some(offset) = p.time_offset_value {
            let len = u32::from(p.time_offset_length);
            ensure_meta(len >= 32 || offset < (1u32 << len), "timecode_domain")?;
            writer.write_bits(offset, len)?;
        }
        Ok(())
    })
}

fn write_scan_type(writer: &mut BitWriter, p: MetadataScanType) -> WriteResult<()> {
    ensure_meta(
        p.mps_pic_struct_type < 32 && p.mps_source_scan_type_idc < 4,
        "scan_type_domain",
    )?;
    writer.write_bits_u8(p.mps_pic_struct_type, 5)?;
    writer.write_bits_u8(p.mps_source_scan_type_idc, 2)?;
    writer.write_flag(p.mps_duplicate_flag)
}

fn write_decoded_frame_hash(
    writer: &mut BitWriter,
    p: &MetadataDecodedFrameHash,
) -> WriteResult<()> {
    ensure_meta(p.hash_type < 16 && p.reserved < 2, "frame_hash_domain")?;
    let expected = if p.is_monochrome { 1 } else { 3 };
    ensure_meta(
        if p.per_plane {
            p.plane_hashes.len() == expected && p.frame_hash.is_none()
        } else {
            p.plane_hashes.is_empty() && p.frame_hash.is_some()
        },
        "frame_hash_presence",
    )?;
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
    writer.draft(|writer| {
        ensure_meta(
            p.coding_banding_present_flag || p.hints.is_none(),
            "banding_hints_presence",
        )?;
        writer.write_flag(p.coding_banding_present_flag)?;
        writer.write_flag(p.source_banding_present_flag)?;
        if p.coding_banding_present_flag {
            writer.write_flag(p.hints.is_some())?;
            if let Some(detail) = p.hints.as_ref() {
                let expected = if detail.three_color_components_flag {
                    3
                } else {
                    1
                };
                ensure_meta(
                    detail.components.len() == expected,
                    "banding_component_count",
                )?;
                writer.write_flag(detail.three_color_components_flag)?;
                for &c in &detail.components {
                    writer.write_flag(c.banding_in_component_present_flag)?;
                    if c.banding_in_component_present_flag {
                        let (Some(w), Some(s)) =
                            (c.max_band_width_minus_4, c.max_band_step_minus_1)
                        else {
                            return Err(WriteError::NonCanonicalMetadata {
                                what: "banding_component_fields",
                            });
                        };
                        ensure_meta(w < 64 && s < 16, "banding_component_domain")?;
                        writer.write_bits_u8(w, 6)?;
                        writer.write_bits_u8(s, 4)?;
                    } else {
                        ensure_meta(
                            c.max_band_width_minus_4.is_none() && c.max_band_step_minus_1.is_none(),
                            "banding_component_fields",
                        )?;
                    }
                }
                writer.write_flag(detail.band_units.is_some())?;
                if let Some(bu) = detail.band_units.as_ref() {
                    ensure_meta(
                        bu.num_band_units_rows_minus_1 < 32 && bu.num_band_units_cols_minus_1 < 32,
                        "band_units_domain",
                    )?;
                    let (rows, cols) = (
                        usize::from(bu.num_band_units_rows_minus_1) + 1,
                        usize::from(bu.num_band_units_cols_minus_1) + 1,
                    );
                    ensure_meta(
                        bu.banding_in_band_unit_present.len() == rows.saturating_mul(cols),
                        "band_units_present_count",
                    )?;
                    writer.write_bits_u8(bu.num_band_units_rows_minus_1, 5)?;
                    writer.write_bits_u8(bu.num_band_units_cols_minus_1, 5)?;
                    writer.write_flag(bu.varying_size.is_some())?;
                    if let Some(v) = bu.varying_size.as_ref() {
                        ensure_meta(
                            v.band_block_in_luma_samples < 8
                                && v.vert_size_in_band_blocks_minus_1.len() == rows
                                && v.horz_size_in_band_blocks_minus_1.len() == cols
                                && v.vert_size_in_band_blocks_minus_1.iter().all(|&x| x < 32)
                                && v.horz_size_in_band_blocks_minus_1.iter().all(|&x| x < 32),
                            "band_units_varying",
                        )?;
                        writer.write_bits_u8(v.band_block_in_luma_samples, 3)?;
                        for &vert in &v.vert_size_in_band_blocks_minus_1 {
                            writer.write_bits_u8(vert, 5)?;
                        }
                        for &horz in &v.horz_size_in_band_blocks_minus_1 {
                            writer.write_bits_u8(horz, 5)?;
                        }
                    }
                    for &present in &bu.banding_in_band_unit_present {
                        writer.write_flag(present)?;
                    }
                }
            }
        }
        Ok(())
    })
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
