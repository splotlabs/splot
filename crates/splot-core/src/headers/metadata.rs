// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 metadata OBU syntax model (AV2 v1.0.0 § 5.17 / § 6.16).

use crate::bitio::BitReader;
use crate::error::{Error, MetadataErrorKind, Result};
use crate::syntax::{SyntaxDescriptor, SyntaxObserver, SyntaxReader, SyntaxValue};
use crate::types::ExtendedLayerId;

const LAYER_VALUES: u8 = 3;

/// AV2 `metadata_type` (AV2 v1.0.0 § 6.16, Table 6.17).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataType {
    /// `1` — `METADATA_TYPE_HDR_CLL`.
    HdrCll,
    /// `2` — `METADATA_TYPE_HDR_MDCV`.
    HdrMdcv,
    /// `3` — `METADATA_TYPE_ITUT_T35`.
    ItutT35,
    /// `4` — `METADATA_TYPE_TIMECODE`.
    Timecode,
    /// `5` — `METADATA_TYPE_DECODED_FRAME_HASH`.
    DecodedFrameHash,
    /// `6` — `METADATA_TYPE_BANDING_HINTS`.
    BandingHints,
    /// `7` — `METADATA_TYPE_ICC_PROFILE`.
    IccProfile,
    /// `8` — `METADATA_TYPE_SCAN_TYPE`.
    ScanType,
    /// `9` — `METADATA_TYPE_TEMPORAL_POINT_INFO`.
    TemporalPointInfo,
    /// `10` — `METADATA_TYPE_USER_DATA_UNREGISTERED`.
    UserDataUnregistered,
    /// `0`, or `11` and greater — reserved for AOMedia use (preserves the raw value).
    Reserved(u32),
}

macro_rules! impl_metadata_type_table {
    ($(($val:literal, $variant:ident, $name:literal)),+ $(,)?) => {
        impl MetadataType {
            /// Classifies a raw `metadata_type` value (AV2 § 6.16, Table 6.17).
            #[must_use]
            pub const fn from_value(value: u32) -> Self {
                match value {
                    $($val => Self::$variant,)+
                    _ => Self::Reserved(value),
                }
            }

            /// Returns the raw `metadata_type` value.
            #[must_use]
            pub const fn value(self) -> u32 {
                match self {
                    $(Self::$variant => $val,)+
                    Self::Reserved(value) => value,
                }
            }

            /// Returns the AV2 Table 6.17 name (e.g.
            #[must_use]
            pub const fn spec_name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                    Self::Reserved(_) => "Reserved",
                }
            }
        }

        /// Checks whether `metadata_type` matches the variant of `payload`.
        #[must_use]
        pub const fn type_matches_payload(
            metadata_type: MetadataType,
            payload: &MetadataPayload,
        ) -> bool {
            matches!(
                (metadata_type, payload),
                $((MetadataType::$variant, MetadataPayload::$variant(_)) |)+
                (MetadataType::Reserved(_), MetadataPayload::UnknownRaw(_))
            )
        }
    };
}

impl_metadata_type_table!(
    (1, HdrCll, "METADATA_TYPE_HDR_CLL"),
    (2, HdrMdcv, "METADATA_TYPE_HDR_MDCV"),
    (3, ItutT35, "METADATA_TYPE_ITUT_T35"),
    (4, Timecode, "METADATA_TYPE_TIMECODE"),
    (5, DecodedFrameHash, "METADATA_TYPE_DECODED_FRAME_HASH"),
    (6, BandingHints, "METADATA_TYPE_BANDING_HINTS"),
    (7, IccProfile, "METADATA_TYPE_ICC_PROFILE"),
    (8, ScanType, "METADATA_TYPE_SCAN_TYPE"),
    (9, TemporalPointInfo, "METADATA_TYPE_TEMPORAL_POINT_INFO"),
    (
        10,
        UserDataUnregistered,
        "METADATA_TYPE_USER_DATA_UNREGISTERED"
    ),
);

/// `metadata_hdr_cll()` payload (AV2 v1.0.0 § 5.17.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataHdrCll {
    /// `max_cll` (`f(16)`).
    pub max_cll: u16,
    /// `max_fall` (`f(16)`).
    pub max_fall: u16,
}

/// `metadata_hdr_mdcv()` payload (AV2 v1.0.0 § 5.17.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataHdrMdcv {
    /// `primary_chromaticity_x[i]` (`f(16)`).
    pub primary_chromaticity_x: [u16; 3],
    /// `primary_chromaticity_y[i]` (`f(16)`).
    pub primary_chromaticity_y: [u16; 3],
    /// `white_point_chromaticity_x` (`f(16)`).
    pub white_point_chromaticity_x: u16,
    /// `white_point_chromaticity_y` (`f(16)`).
    pub white_point_chromaticity_y: u16,
    /// `luminance_max` (`f(32)`).
    pub luminance_max: u32,
    /// `luminance_min` (`f(32)`).
    pub luminance_min: u32,
}

/// `metadata_itut_t35()` payload (AV2 v1.0.0 § 5.17.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataItutT35 {
    /// `itu_t_t35_country_code` (`f(8)`).
    pub itu_t_t35_country_code: u8,
    /// `itu_t_t35_country_code_extension_byte`, present only when the country code is `0xFF`.
    pub itu_t_t35_country_code_extension_byte: Option<u8>,
    /// Number of `itu_t_t35_payload_bytes` (`t35PayloadSize`).
    pub payload_len: usize,
}

/// `metadata_timecode()` payload (AV2 v1.0.0 § 5.17.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataTimecode {
    /// `counting_type` (`f(5)`).
    pub counting_type: u8,
    /// `full_timestamp_flag` (`f(1)`).
    pub full_timestamp_flag: bool,
    /// `discontinuity_flag` (`f(1)`).
    pub discontinuity_flag: bool,
    /// `cnt_dropped_flag` (`f(1)`).
    pub cnt_dropped_flag: bool,
    /// `n_frames` (`f(9)`).
    pub n_frames: u16,
    /// `seconds_value` (`f(6)`), when present.
    pub seconds_value: Option<u8>,
    /// `minutes_value` (`f(6)`), when present.
    pub minutes_value: Option<u8>,
    /// `hours_value` (`f(5)`), when present.
    pub hours_value: Option<u8>,
    /// `time_offset_length` (`f(5)`).
    pub time_offset_length: u8,
    /// `time_offset_value` (`f(time_offset_length)`), present when the length is non-zero.
    pub time_offset_value: Option<u32>,
}

/// `metadata_scan_type()` payload (AV2 v1.0.0 § 5.17.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataScanType {
    /// `mps_pic_struct_type` (`f(5)`).
    pub mps_pic_struct_type: u8,
    /// `mps_source_scan_type_idc` (`f(2)`).
    pub mps_source_scan_type_idc: u8,
    /// `mps_duplicate_flag` (`f(1)`).
    pub mps_duplicate_flag: bool,
}

/// `metadata_temporal_point_info()` payload (AV2 v1.0.0 § 5.17.11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataTemporalPointInfo {
    /// `frame_presentation_time` (`leb128()`).
    pub frame_presentation_time: u32,
}

/// `metadata_decoded_frame_hash()` payload (AV2 v1.0.0 § 5.17.12).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataDecodedFrameHash {
    /// `hash_type` (`f(4)`).
    pub hash_type: u8,
    /// `per_plane` (`f(1)`).
    pub per_plane: bool,
    /// `has_grain` (`f(1)`).
    pub has_grain: bool,
    /// `is_monochrome` (`f(1)`).
    pub is_monochrome: bool,
    /// `reserved` (`f(1)`).
    pub reserved: u8,
    /// `plane_hash[i]` (`le(16)`), present when `per_plane` is set (1 plane if `is_monochrome`, else 3).
    pub plane_hashes: Vec<[u8; 16]>,
    /// `frame_hash` (`le(16)`), present when `per_plane` is clear.
    pub frame_hash: Option<[u8; 16]>,
}

/// `metadata_icc_profile()` payload (AV2 v1.0.0 § 5.17.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataIccProfile {
    /// Number of `icc_profile_data_payload_bytes` (`metadataPayloadSize`).
    pub payload_len: usize,
}

/// `metadata_user_data_unregistered()` payload (AV2 v1.0.0 § 5.17.13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataUserDataUnregistered {
    /// `uuid_iso_iec_11578` (`f(128)`).
    pub uuid_iso_iec_11578: [u8; 16],
    /// Number of `user_data_payload_byte` values (`metadataPayloadSize - 16`).
    pub payload_len: usize,
}

/// A reserved / unknown / private metadata payload (AV2 § 6.16.1 NOTE): the raw bytes are preserved by length only and child parsing is skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataUnknownRaw {
    /// Number of raw payload bytes (`metadataPayloadSize`).
    pub raw_len: usize,
}

/// One per-component banding entry inside `metadata_banding_hints()` (AV2 § 5.17.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BandingComponent {
    /// `banding_in_component_present_flag` (`f(1)`).
    pub banding_in_component_present_flag: bool,
    /// `max_band_width_minus_4` (`f(6)`), present when banding is present.
    pub max_band_width_minus_4: Option<u8>,
    /// `max_band_step_minus_1` (`f(4)`), present when banding is present.
    pub max_band_step_minus_1: Option<u8>,
}

/// `varying_size_band_units_flag` payload of `metadata_banding_hints()` (AV2 § 5.17.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaryingBandUnits {
    /// `band_block_in_luma_samples` (`f(3)`).
    pub band_block_in_luma_samples: u8,
    /// `vert_size_in_band_blocks_minus_1[r]` (`f(5)`), one per band-unit row.
    pub vert_size_in_band_blocks_minus_1: Vec<u8>,
    /// `horz_size_in_band_blocks_minus_1[c]` (`f(5)`), one per band-unit column.
    pub horz_size_in_band_blocks_minus_1: Vec<u8>,
}

/// `band_units_information_present_flag` payload of `metadata_banding_hints()` (AV2 § 5.17.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BandUnits {
    /// `num_band_units_rows_minus_1` (`f(5)`).
    pub num_band_units_rows_minus_1: u8,
    /// `num_band_units_cols_minus_1` (`f(5)`).
    pub num_band_units_cols_minus_1: u8,
    /// Varying-size band-unit info, present when `varying_size_band_units_flag` is set.
    pub varying_size: Option<VaryingBandUnits>,
    /// `banding_in_band_unit_present_flag[r][c]` (`f(1)`), row-major over `(rows + 1) * (cols + 1)` band units.
    pub banding_in_band_unit_present: Vec<bool>,
}

/// `banding_hints_flag` payload of `metadata_banding_hints()` (AV2 § 5.17.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BandingHintsDetail {
    /// `three_color_components_flag` (`f(1)`).
    pub three_color_components_flag: bool,
    /// One entry per signaled color component (3 if `three_color_components_flag`, else 1).
    pub components: Vec<BandingComponent>,
    /// Band-units info, present when `band_units_information_present_flag` is set.
    pub band_units: Option<BandUnits>,
}

/// `metadata_banding_hints()` payload (AV2 v1.0.0 § 5.17.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataBandingHints {
    /// `coding_banding_present_flag` (`f(1)`).
    pub coding_banding_present_flag: bool,
    /// `source_banding_present_flag` (`f(1)`).
    pub source_banding_present_flag: bool,
    /// Banding-hint detail, present when `coding_banding_present_flag` and `banding_hints_flag` are both set.
    pub hints: Option<BandingHintsDetail>,
}

/// A typed metadata payload (AV2 v1.0.0 § 5.17.4-§ 5.17.13), selected by `metadata_type`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MetadataPayload {
    /// `metadata_hdr_cll()` (§ 5.17.5).
    HdrCll(MetadataHdrCll),
    /// `metadata_hdr_mdcv()` (§ 5.17.6).
    HdrMdcv(MetadataHdrMdcv),
    /// `metadata_itut_t35()` (§ 5.17.4).
    ItutT35(MetadataItutT35),
    /// `metadata_timecode()` (§ 5.17.7).
    Timecode(MetadataTimecode),
    /// `metadata_decoded_frame_hash()` (§ 5.17.12).
    DecodedFrameHash(MetadataDecodedFrameHash),
    /// `metadata_banding_hints()` (§ 5.17.8).
    BandingHints(MetadataBandingHints),
    /// `metadata_icc_profile()` (§ 5.17.9).
    IccProfile(MetadataIccProfile),
    /// `metadata_scan_type()` (§ 5.17.10).
    ScanType(MetadataScanType),
    /// `metadata_temporal_point_info()` (§ 5.17.11).
    TemporalPointInfo(MetadataTemporalPointInfo),
    /// `metadata_user_data_unregistered()` (§ 5.17.13).
    UserDataUnregistered(MetadataUserDataUnregistered),
    /// A reserved / unknown / private metadata payload preserved as raw (§ 6.16.1 NOTE).
    UnknownRaw(MetadataUnknownRaw),
}

/// A parsed `metadata_unit(metadataPayloadSize)` (AV2 v1.0.0 § 5.17.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataUnit {
    /// The `metadata_type` that selected the payload.
    pub metadata_type: MetadataType,
    /// `metadataPayloadSize`: the declared payload size in bytes.
    pub payload_size: usize,
    /// The typed child payload.
    pub payload: MetadataPayload,
}

/// A parsed `metadata_short_obu(obuPayloadSize)` (AV2 v1.0.0 § 5.17.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataShortObu {
    /// `metadata_is_suffix` (`f(1)`).
    pub metadata_is_suffix: bool,
    /// `muh_layer_idc` (`f(3)`). AV2 § 6.16.2 requires this to be less than 3.
    pub muh_layer_idc: u8,
    /// `muh_cancel_flag` (`f(1)`).
    pub muh_cancel_flag: bool,
    /// `muh_persistence_idc` (`f(3)`).
    pub muh_persistence_idc: u8,
    /// `metadata_type` (`leb128()`).
    pub metadata_type: MetadataType,
    /// `Leb128Bytes` consumed by `metadata_type` (drives `metadataPayloadSize`).
    pub metadata_type_leb128_bytes: u8,
    /// The metadata unit, absent when `muh_cancel_flag` is set.
    pub unit: Option<MetadataUnit>,
}

/// A parsed metadata group unit header plus its `metadata_unit()` (AV2 v1.0.0 § 5.17.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataGroupUnit {
    /// `metadata_type` (`leb128()`).
    pub metadata_type: MetadataType,
    /// `muh_header_size` (`f(7)`).
    pub muh_header_size: u8,
    /// `muh_cancel_flag` (`f(1)`).
    pub muh_cancel_flag: bool,
    /// `muh_payload_size` (`leb128()`), absent when `muh_cancel_flag` is set.
    pub muh_payload_size: Option<u32>,
    /// `muh_layer_idc` (`f(3)`), absent when `muh_cancel_flag` is set.
    pub muh_layer_idc: Option<u8>,
    /// `muh_persistence_idc` (`f(3)`), absent when `muh_cancel_flag` is set.
    pub muh_persistence_idc: Option<u8>,
    /// `muh_priority` (`f(8)`), absent when `muh_cancel_flag` is set.
    pub muh_priority: Option<u8>,
    /// `muh_reserved_zero_2bits` (`f(2)`), absent when `muh_cancel_flag` is set.
    pub muh_reserved_zero_2bits: Option<u8>,
    /// `muh_xlayer_map` (`f(32)`), present only when `muh_layer_idc == LAYER_VALUES` and the OBU is global.
    pub muh_xlayer_map: Option<u32>,
    /// The `muh_mlayer_map` (`f(8)`) bytes: one per set `muh_xlayer_map` bit when global, a single byte when local. AV2 § 6.16.3 requires bit `m` to be zero for `m` less than `obu_mlayer_id`.
    pub muh_mlayer_maps: Vec<u8>,
    /// Number of `muh_header_extension_byte` values (consumed and ignored).
    pub header_extension_len: usize,
    /// The metadata unit, absent when `muh_cancel_flag` is set.
    pub unit: Option<MetadataUnit>,
}

/// A parsed `metadata_group_obu()` (AV2 v1.0.0 § 5.17.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataGroupObu {
    /// `metadata_is_suffix` (`f(1)`).
    pub metadata_is_suffix: bool,
    /// `metadata_necessity_idc` (`f(2)`).
    pub metadata_necessity_idc: u8,
    /// `metadata_application_id` (`f(5)`).
    pub metadata_application_id: u8,
    /// The metadata units (`metadata_unit_cnt_minus_1 + 1` entries).
    pub units: Vec<MetadataGroupUnit>,
}

fn read_leb128_bytes<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    name: &'static str,
) -> Result<(u32, u8)> {
    let before = sr.byte_offset().get();
    let value = sr.read_leb128(name)?;
    let after = sr.byte_offset().get();
    let bytes = after.saturating_sub(before) as u8;
    Ok((value, bytes))
}

fn metadata_error(reader: &BitReader<'_>, kind: MetadataErrorKind) -> Error {
    Error::InvalidMetadata {
        offset: reader.byte_offset(),
        bit_offset: reader.bit_offset(),
        kind,
    }
}

/// Parses `metadata_short_obu(obuPayloadSize)` (AV2 v1.0.0 § 5.17.2).
///
/// # Errors
/// Returns [`Error::InvalidMetadata`], descriptor errors, or [`Error::UnexpectedEof`].
pub fn parse_metadata_short(
    reader: &mut BitReader<'_>,
    obu_payload_size: usize,
) -> Result<MetadataShortObu> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_metadata_short_with_reader(sr, obu_payload_size)
    })
}

pub(crate) fn parse_metadata_short_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    obu_payload_size: usize,
) -> Result<MetadataShortObu> {
    sr.in_struct("metadata_short_obu", Some("5.17.2"), |sr| {
        let metadata_is_suffix = sr.read_flag("metadata_is_suffix")?;
        let muh_layer_idc = sr.read_bits_u8("muh_layer_idc", 3)?;
        let muh_cancel_flag = sr.read_flag("muh_cancel_flag")?;
        let muh_persistence_idc = sr.read_bits_u8("muh_persistence_idc", 3)?;
        let (metadata_type_value, metadata_type_leb128_bytes) =
            read_leb128_bytes(sr, "metadata_type")?;
        let metadata_type = MetadataType::from_value(metadata_type_value);
        let unit = sr.read_if(!muh_cancel_flag, |sr| {
            let Some(size) = obu_payload_size
                .checked_sub(2)
                .and_then(|v| v.checked_sub(usize::from(metadata_type_leb128_bytes)))
            else {
                let err = metadata_error(sr.reader(), MetadataErrorKind::UnitPayloadUnderflow);
                return sr.fail_here(None, err);
            };
            sr.with_sub_bytes(size, "metadata_unit", |sub| {
                parse_metadata_unit(sub, size, metadata_type)
            })
        })?;
        Ok(MetadataShortObu {
            metadata_is_suffix,
            muh_layer_idc,
            muh_cancel_flag,
            muh_persistence_idc,
            metadata_type,
            metadata_type_leb128_bytes,
            unit,
        })
    })
}

/// Parses `metadata_group_obu()` (AV2 v1.0.0 § 5.17.3).
///
/// # Errors
/// Returns [`Error::InvalidMetadata`], descriptor errors, or [`Error::UnexpectedEof`].
pub fn parse_metadata_group(
    reader: &mut BitReader<'_>,
    obu_xlayer_id: ExtendedLayerId,
) -> Result<MetadataGroupObu> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_metadata_group_with_reader(sr, obu_xlayer_id)
    })
}

pub(crate) fn parse_metadata_group_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    obu_xlayer_id: ExtendedLayerId,
) -> Result<MetadataGroupObu> {
    sr.in_struct("metadata_group_obu", Some("5.17.3"), |sr| {
        let metadata_is_suffix = sr.read_flag("metadata_is_suffix")?;
        let metadata_necessity_idc = sr.read_bits_u8("metadata_necessity_idc", 2)?;
        let metadata_application_id = sr.read_bits_u8("metadata_application_id", 5)?;
        let count_start = sr.rel_bit();
        let (metadata_unit_cnt_minus_1, _) = read_leb128_bytes(sr, "metadata_unit_cnt_minus_1")?;
        if metadata_unit_cnt_minus_1 >= 16383 {
            let err = metadata_error(sr.reader(), MetadataErrorKind::GroupUnitCountTooLarge);
            return sr.fail(count_start, Some("metadata_unit_cnt_minus_1"), err);
        }
        let units =
            sr.read_loop_vec("unit", (metadata_unit_cnt_minus_1 + 1) as usize, |sr, _| {
                parse_metadata_group_unit(sr, obu_xlayer_id)
            })?;
        Ok(MetadataGroupObu {
            metadata_is_suffix,
            metadata_necessity_idc,
            metadata_application_id,
            units,
        })
    })
}

fn parse_metadata_group_unit<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    obu_xlayer_id: ExtendedLayerId,
) -> Result<MetadataGroupUnit> {
    let (metadata_type_value, _) = read_leb128_bytes(sr, "metadata_type")?;
    let metadata_type = MetadataType::from_value(metadata_type_value);
    let muh_header_size = sr.read_bits_u8("muh_header_size", 7)?;
    let muh_cancel_flag = sr.read_flag("muh_cancel_flag")?;
    let mut header_remaining = i32::from(muh_header_size);
    let mut muh_payload_size = None;
    let mut muh_layer_idc = None;
    let mut muh_persistence_idc = None;
    let mut muh_priority = None;
    let mut muh_reserved_zero_2bits = None;
    let mut muh_xlayer_map = None;
    let mut muh_mlayer_maps = Vec::new();
    if !muh_cancel_flag {
        let (payload_size, payload_size_bytes) = read_leb128_bytes(sr, "muh_payload_size")?;
        muh_payload_size = Some(payload_size);
        header_remaining -= i32::from(payload_size_bytes);
        let layer_idc = sr.read_bits_u8("muh_layer_idc", 3)?;
        muh_persistence_idc = Some(sr.read_bits_u8("muh_persistence_idc", 3)?);
        muh_priority = Some(sr.read_bits_u8("muh_priority", 8)?);
        muh_reserved_zero_2bits = Some(sr.read_bits_u8("muh_reserved_zero_2bits", 2)?);
        muh_layer_idc = Some(layer_idc);
        header_remaining -= 2;
        if layer_idc == LAYER_VALUES {
            if obu_xlayer_id.is_global() {
                let xlayer_map = sr.read_bits("muh_xlayer_map", 32)?;
                muh_xlayer_map = Some(xlayer_map);
                muh_mlayer_maps = sr.read_mask_vec("xlayer", xlayer_map, 31, |sr, _| {
                    sr.read_bits_u8("muh_mlayer_map", 8)
                })?;
                header_remaining -= 4 + muh_mlayer_maps.len() as i32;
            } else {
                muh_mlayer_maps.push(sr.read_bits_u8("muh_mlayer_map", 8)?);
                header_remaining -= 1;
            }
        }
    }
    if header_remaining < 0 {
        let err = metadata_error(sr.reader(), MetadataErrorKind::GroupHeaderUnderflow);
        return sr.fail_here(Some("muh_header_size"), err);
    }
    let header_extension_len = header_remaining as usize;
    if header_extension_len > 0 {
        sr.read_raw_bytes("muh_header_extension_byte", header_extension_len, |_, _| {})?;
    }
    let unit = match muh_payload_size {
        Some(size) => Some(sr.with_sub_bytes(size as usize, "metadata_unit", |sub| {
            parse_metadata_unit(sub, size as usize, metadata_type)
        })?),
        None => None,
    };
    Ok(MetadataGroupUnit {
        metadata_type,
        muh_header_size,
        muh_cancel_flag,
        muh_payload_size,
        muh_layer_idc,
        muh_persistence_idc,
        muh_priority,
        muh_reserved_zero_2bits,
        muh_xlayer_map,
        muh_mlayer_maps,
        header_extension_len,
        unit,
    })
}

fn parse_metadata_unit<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    payload_size: usize,
    metadata_type: MetadataType,
) -> Result<MetadataUnit> {
    sr.in_struct("metadata_unit", Some("5.17.1"), |sr| {
        let payload = match parse_metadata_payload(sr, payload_size, metadata_type) {
            Ok(payload) => payload,
            Err(Error::UnexpectedEof { offset, .. }) => {
                return Err(Error::InvalidMetadata {
                    offset,
                    bit_offset: crate::span::BitOffset::from_bits(0),
                    kind: MetadataErrorKind::UnitPayloadUnderflow,
                });
            }
            Err(other) => return Err(other),
        };
        Ok(MetadataUnit {
            metadata_type,
            payload_size,
            payload,
        })
    })
}

fn parse_metadata_payload<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    payload_size: usize,
    metadata_type: MetadataType,
) -> Result<MetadataPayload> {
    Ok(match metadata_type {
        MetadataType::ItutT35 => MetadataPayload::ItutT35(parse_itut_t35(sr, payload_size)?),
        MetadataType::HdrCll => MetadataPayload::HdrCll(parse_hdr_cll(sr)?),
        MetadataType::HdrMdcv => MetadataPayload::HdrMdcv(parse_hdr_mdcv(sr)?),
        MetadataType::Timecode => MetadataPayload::Timecode(parse_timecode(sr)?),
        MetadataType::BandingHints => MetadataPayload::BandingHints(parse_banding_hints(sr)?),
        MetadataType::IccProfile => {
            emit_opaque_bytes(sr, "icc_profile_byte", payload_size);
            MetadataPayload::IccProfile(MetadataIccProfile {
                payload_len: payload_size,
            })
        }
        MetadataType::ScanType => MetadataPayload::ScanType(parse_scan_type(sr)?),
        MetadataType::TemporalPointInfo => {
            MetadataPayload::TemporalPointInfo(MetadataTemporalPointInfo {
                frame_presentation_time: sr.read_leb128("frame_presentation_time")?,
            })
        }
        MetadataType::DecodedFrameHash => {
            MetadataPayload::DecodedFrameHash(parse_decoded_frame_hash(sr)?)
        }
        MetadataType::UserDataUnregistered => {
            MetadataPayload::UserDataUnregistered(parse_user_data_unregistered(sr, payload_size)?)
        }
        MetadataType::Reserved(_) => {
            emit_opaque_bytes(sr, "metadata_unknown_payload", payload_size);
            MetadataPayload::UnknownRaw(MetadataUnknownRaw {
                raw_len: payload_size,
            })
        }
    })
}

fn emit_opaque_bytes<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    name: &'static str,
    len: usize,
) {
    if len == 0 || sr.observer_mut().is_noop() {
        return;
    }
    let start = sr.rel_bit();
    sr.observer_mut()
        .on_field_read(crate::syntax::SyntaxFieldRead {
            name,
            descriptor: SyntaxDescriptor::Bytes(len),
            value: SyntaxValue::Bytes { len },
            span: crate::span::BitSpan::new(start, (len as u64).saturating_mul(8)),
        });
}

fn parse_hdr_cll<O: SyntaxObserver>(sr: &mut SyntaxReader<'_, '_, O>) -> Result<MetadataHdrCll> {
    sr.in_struct("metadata_hdr_cll", Some("5.17.1"), |sr| {
        Ok(MetadataHdrCll {
            max_cll: sr.read_bits("max_cll", 16)? as u16,
            max_fall: sr.read_bits("max_fall", 16)? as u16,
        })
    })
}

fn parse_hdr_mdcv<O: SyntaxObserver>(sr: &mut SyntaxReader<'_, '_, O>) -> Result<MetadataHdrMdcv> {
    sr.in_struct("metadata_hdr_mdcv", Some("5.17.1"), |sr| {
        let mut primary_chromaticity_x = [0u16; 3];
        let mut primary_chromaticity_y = [0u16; 3];
        for i in 0..3 {
            sr.in_loop_item("i", i, |sr| {
                primary_chromaticity_x[i] = sr.read_bits("primary_chromaticity_x", 16)? as u16;
                primary_chromaticity_y[i] = sr.read_bits("primary_chromaticity_y", 16)? as u16;
                Ok(())
            })?;
        }
        Ok(MetadataHdrMdcv {
            primary_chromaticity_x,
            primary_chromaticity_y,
            white_point_chromaticity_x: sr.read_bits("white_point_chromaticity_x", 16)? as u16,
            white_point_chromaticity_y: sr.read_bits("white_point_chromaticity_y", 16)? as u16,
            luminance_max: sr.read_bits("luminance_max", 32)?,
            luminance_min: sr.read_bits("luminance_min", 32)?,
        })
    })
}

fn parse_itut_t35<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    payload_size: usize,
) -> Result<MetadataItutT35> {
    sr.in_struct("metadata_itut_t35", Some("5.17.1"), |sr| {
        let itu_t_t35_country_code = sr.read_bits_u8("itu_t_t35_country_code", 8)?;
        let itu_t_t35_country_code_extension_byte = sr.read_opt_bits_u8(
            itu_t_t35_country_code == 0xFF,
            "itu_t_t35_country_code_extension_byte",
            8,
            "itu_t_t35_country_code != 0xFF",
        )?;
        let consumed = 1 + usize::from(itu_t_t35_country_code_extension_byte.is_some());
        let payload_len = payload_size.saturating_sub(consumed);
        emit_opaque_bytes(sr, "itu_t_t35_payload_bytes", payload_len);
        Ok(MetadataItutT35 {
            itu_t_t35_country_code,
            itu_t_t35_country_code_extension_byte,
            payload_len,
        })
    })
}

fn parse_timecode<O: SyntaxObserver>(sr: &mut SyntaxReader<'_, '_, O>) -> Result<MetadataTimecode> {
    sr.in_struct("metadata_timecode", Some("5.17.1"), |sr| {
        let counting_type = sr.read_bits_u8("counting_type", 5)?;
        let full_timestamp_flag = sr.read_flag("full_timestamp_flag")?;
        let discontinuity_flag = sr.read_flag("discontinuity_flag")?;
        let cnt_dropped_flag = sr.read_flag("cnt_dropped_flag")?;
        let n_frames = sr.read_bits("n_frames", 9)? as u16;
        let (mut seconds_value, mut minutes_value, mut hours_value) = (None, None, None);
        if full_timestamp_flag || sr.read_flag("seconds_flag")? {
            seconds_value = Some(sr.read_bits_u8("seconds_value", 6)?);
            if full_timestamp_flag || sr.read_flag("minutes_flag")? {
                minutes_value = Some(sr.read_bits_u8("minutes_value", 6)?);
                if full_timestamp_flag || sr.read_flag("hours_flag")? {
                    hours_value = Some(sr.read_bits_u8("hours_value", 5)?);
                }
            }
        }
        let time_offset_length = sr.read_bits_u8("time_offset_length", 5)?;
        let time_offset_value = sr.read_opt_bits(
            time_offset_length > 0,
            "time_offset_value",
            u32::from(time_offset_length),
            "time_offset_length == 0",
        )?;
        Ok(MetadataTimecode {
            counting_type,
            full_timestamp_flag,
            discontinuity_flag,
            cnt_dropped_flag,
            n_frames,
            seconds_value,
            minutes_value,
            hours_value,
            time_offset_length,
            time_offset_value,
        })
    })
}

fn parse_scan_type<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<MetadataScanType> {
    sr.in_struct("metadata_scan_type", Some("5.17.1"), |sr| {
        Ok(MetadataScanType {
            mps_pic_struct_type: sr.read_bits_u8("mps_pic_struct_type", 5)?,
            mps_source_scan_type_idc: sr.read_bits_u8("mps_source_scan_type_idc", 2)?,
            mps_duplicate_flag: sr.read_flag("mps_duplicate_flag")?,
        })
    })
}

fn parse_decoded_frame_hash<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<MetadataDecodedFrameHash> {
    sr.in_struct("metadata_decoded_frame_hash", Some("5.17.1"), |sr| {
        let hash_type = sr.read_bits_u8("hash_type", 4)?;
        let per_plane = sr.read_flag("per_plane")?;
        let has_grain = sr.read_flag("has_grain")?;
        let is_monochrome = sr.read_flag("is_monochrome")?;
        let reserved = sr.read_bits_u8("reserved_zero_1bit", 1)?;
        let (plane_hashes, frame_hash) = if per_plane {
            let num_planes = if is_monochrome { 1 } else { 3 };
            (
                sr.read_loop_vec("plane", num_planes, |sr, _| read_hash16(sr, "plane_hash"))?,
                None,
            )
        } else {
            (Vec::new(), Some(read_hash16(sr, "frame_hash")?))
        };
        Ok(MetadataDecodedFrameHash {
            hash_type,
            per_plane,
            has_grain,
            is_monochrome,
            reserved,
            plane_hashes,
            frame_hash,
        })
    })
}

fn read_hash16<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    name: &'static str,
) -> Result<[u8; 16]> {
    let mut hash = [0u8; 16];
    sr.read_raw_bytes(name, hash.len(), |i, byte| hash[i] = byte)?;
    Ok(hash)
}

fn parse_user_data_unregistered<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    payload_size: usize,
) -> Result<MetadataUserDataUnregistered> {
    sr.in_struct("metadata_user_data_unregistered", Some("5.17.1"), |sr| {
        let uuid_iso_iec_11578 = read_hash16(sr, "uuid_iso_iec_11578")?;
        let payload_len = payload_size.saturating_sub(16);
        emit_opaque_bytes(sr, "user_data_payload_byte", payload_len);
        Ok(MetadataUserDataUnregistered {
            uuid_iso_iec_11578,
            payload_len,
        })
    })
}

/// Parses one `metadata_banding_hints()` payload (AV2 v1.0.0 § 5.17.8) from `reader`.
///
/// # Errors
/// Returns an error when the payload ends early.
pub fn parse_metadata_banding_hints(reader: &mut BitReader<'_>) -> Result<MetadataBandingHints> {
    SyntaxReader::with_noop(reader, |sr| parse_banding_hints(sr))
}

fn parse_banding_hints<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<MetadataBandingHints> {
    sr.in_struct("metadata_banding_hints", Some("5.17.1"), |sr| {
        let coding_banding_present_flag = sr.read_flag("coding_banding_present_flag")?;
        let source_banding_present_flag = sr.read_flag("source_banding_present_flag")?;
        let has_hints = coding_banding_present_flag && sr.read_flag("banding_hints_flag")?;
        let hints = sr.read_if(has_hints, parse_banding_hints_detail)?;
        Ok(MetadataBandingHints {
            coding_banding_present_flag,
            source_banding_present_flag,
            hints,
        })
    })
}

fn parse_banding_hints_detail<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<BandingHintsDetail> {
    let three_color_components_flag = sr.read_flag("three_color_components_flag")?;
    let num_components = if three_color_components_flag { 3 } else { 1 };
    let components = sr.read_loop_vec("component", num_components, |sr, _| {
        let banding_in_component_present_flag =
            sr.read_flag("banding_in_component_present_flag")?;
        let (max_band_width_minus_4, max_band_step_minus_1) = if banding_in_component_present_flag {
            (
                Some(sr.read_bits_u8("max_band_width_minus_4", 6)?),
                Some(sr.read_bits_u8("max_band_step_minus_1", 4)?),
            )
        } else {
            sr.absents(
                "!banding_in_component_present_flag",
                &["max_band_width_minus_4", "max_band_step_minus_1"],
            );
            (None, None)
        };
        Ok(BandingComponent {
            banding_in_component_present_flag,
            max_band_width_minus_4,
            max_band_step_minus_1,
        })
    })?;
    let band_units_present = sr.read_flag("band_units_information_present_flag")?;
    let band_units = sr.read_if(band_units_present, parse_band_units)?;
    Ok(BandingHintsDetail {
        three_color_components_flag,
        components,
        band_units,
    })
}

fn parse_band_units<O: SyntaxObserver>(sr: &mut SyntaxReader<'_, '_, O>) -> Result<BandUnits> {
    let num_band_units_rows_minus_1 = sr.read_bits_u8("num_band_units_rows_minus_1", 5)?;
    let num_band_units_cols_minus_1 = sr.read_bits_u8("num_band_units_cols_minus_1", 5)?;
    let (rows, cols) = (
        usize::from(num_band_units_rows_minus_1) + 1,
        usize::from(num_band_units_cols_minus_1) + 1,
    );
    let varying = sr.read_flag("varying_size_band_units_flag")?;
    let varying_size = sr.read_if(varying, |sr| {
        Ok(VaryingBandUnits {
            band_block_in_luma_samples: sr.read_bits_u8("band_block_in_luma_samples", 3)?,
            vert_size_in_band_blocks_minus_1: sr.read_loop_vec("row", rows, |sr, _| {
                sr.read_bits_u8("vert_size_in_band_blocks_minus_1", 5)
            })?,
            horz_size_in_band_blocks_minus_1: sr.read_loop_vec("col", cols, |sr, _| {
                sr.read_bits_u8("horz_size_in_band_blocks_minus_1", 5)
            })?,
        })
    })?;
    let mut banding_in_band_unit_present = Vec::with_capacity(rows * cols);
    for r in 0..rows {
        sr.in_loop_item("row", r, |sr| {
            for c in 0..cols {
                banding_in_band_unit_present.push(
                    sr.in_loop_item("col", c, |sr| sr.read_flag("banding_in_band_unit_present"))?,
                );
            }
            Ok(())
        })?;
    }
    Ok(BandUnits {
        num_band_units_rows_minus_1,
        num_band_units_cols_minus_1,
        varying_size,
        banding_in_band_unit_present,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_bits::{bits_bytes, reader_at_zero, tbits};
    use crate::types::GLOBAL_XLAYER_ID;

    fn parse_short(payload: &[u8]) -> MetadataShortObu {
        parse_metadata_short(&mut reader_at_zero(payload), payload.len()).unwrap()
    }

    fn short_unit(ty: u8, unit: &[u8]) -> MetadataUnit {
        let mut p = vec![0x00, ty];
        p.extend_from_slice(unit);
        p.push(0x80);
        parse_short(&p).unit.unwrap()
    }

    #[test]
    #[expect(clippy::many_single_char_names, reason = "compact test bindings")]
    fn short_metadata_payload_types_and_errors() {
        let h = parse_short(&[0b1010_1011, 0x04, 0x80]);
        assert_eq!(
            (
                h.metadata_is_suffix,
                h.muh_layer_idc,
                h.muh_cancel_flag,
                h.muh_persistence_idc,
                h.metadata_type,
                h.metadata_type_leb128_bytes,
                h.unit.is_none()
            ),
            (true, 2, true, 3, MetadataType::Timecode, 1, true)
        );

        let cll = short_unit(1, &[0x12, 0x34, 0x56, 0x78]);
        assert_eq!(
            (cll.payload_size, cll.payload),
            (
                4,
                MetadataPayload::HdrCll(MetadataHdrCll {
                    max_cll: 0x1234,
                    max_fall: 0x5678
                })
            )
        );

        let mut mdcv_bytes: Vec<u8> = [10u16, 20, 30, 40, 50, 60, 70, 80]
            .into_iter()
            .flat_map(u16::to_be_bytes)
            .collect();
        mdcv_bytes.extend_from_slice(&1_000_000u32.to_be_bytes());
        mdcv_bytes.extend_from_slice(&5u32.to_be_bytes());
        let MetadataPayload::HdrMdcv(m) = short_unit(2, &mdcv_bytes).payload else {
            panic!()
        };
        assert_eq!(
            (
                m.primary_chromaticity_x,
                m.primary_chromaticity_y,
                m.white_point_chromaticity_x,
                m.white_point_chromaticity_y,
                m.luminance_max,
                m.luminance_min
            ),
            ([10, 30, 50], [20, 40, 60], 70, 80, 1_000_000, 5)
        );

        for (raw, cc, ext, len) in [
            (&[0x01u8, 0xAA, 0xBB, 0xCC][..], 0x01, None, 3),
            (&[0xFF, 0x42, 0xAA, 0xBB][..], 0xFF, Some(0x42), 2),
        ] {
            let MetadataPayload::ItutT35(t) = short_unit(3, raw).payload else {
                panic!()
            };
            assert_eq!(
                (
                    t.itu_t_t35_country_code,
                    t.itu_t_t35_country_code_extension_byte,
                    t.payload_len
                ),
                (cc, ext, len)
            );
        }

        let tc_full = bits_bytes(
            |b| tbits! { b; f(0, 5), raw("100"), f(7, 9), f(59, 6), f(58, 6), f(23, 5), f(0, 5) },
        );
        let MetadataPayload::Timecode(t) = short_unit(4, &tc_full).payload else {
            panic!()
        };
        assert_eq!(
            (
                t.full_timestamp_flag,
                t.n_frames,
                t.seconds_value,
                t.minutes_value,
                t.hours_value,
                t.time_offset_length,
                t.time_offset_value
            ),
            (true, 7, Some(59), Some(58), Some(23), 0, None)
        );

        let tc_part = bits_bytes(
            |b| tbits! { b; f(1, 5), raw("000"), f(0, 9), bit(1), f(30, 6), bit(0), f(4, 5), f(0b1010, 4) },
        );
        let MetadataPayload::Timecode(t) = short_unit(4, &tc_part).payload else {
            panic!()
        };
        assert_eq!(
            (
                t.full_timestamp_flag,
                t.seconds_value,
                t.minutes_value,
                t.hours_value,
                t.time_offset_length,
                t.time_offset_value
            ),
            (false, Some(30), None, None, 4, Some(0b1010))
        );

        let MetadataPayload::ScanType(s) = short_unit(8, &[0x63]).payload else {
            panic!()
        };
        assert_eq!(
            (
                s.mps_pic_struct_type,
                s.mps_source_scan_type_idc,
                s.mps_duplicate_flag
            ),
            (12, 1, true)
        );

        let MetadataPayload::TemporalPointInfo(tpi) = short_unit(9, &[0xAC, 0x02, 0x00]).payload
        else {
            panic!()
        };
        assert_eq!(tpi.frame_presentation_time, 300);

        let mut per_plane = vec![0b0000_1000u8];
        for p in 0..3u8 {
            per_plane.extend_from_slice(&[p; 16]);
        }
        let MetadataPayload::DecodedFrameHash(h1) = short_unit(5, &per_plane).payload else {
            panic!()
        };
        assert_eq!(
            (
                h1.per_plane,
                h1.plane_hashes.len(),
                h1.plane_hashes[1],
                h1.frame_hash
            ),
            (true, 3, [1; 16], None)
        );

        let mut single = vec![0u8];
        single.extend_from_slice(b"0123456789abcdef");
        let MetadataPayload::DecodedFrameHash(h2) = short_unit(5, &single).payload else {
            panic!()
        };
        assert_eq!(
            (h2.per_plane, h2.plane_hashes.is_empty(), h2.frame_hash),
            (false, true, Some(*b"0123456789abcdef"))
        );

        assert_eq!(
            short_unit(7, &[0u8; 12]).payload,
            MetadataPayload::IccProfile(MetadataIccProfile { payload_len: 12 })
        );

        let mut udu = vec![0u8; 16];
        udu.extend_from_slice(&[0xCD; 5]);
        let MetadataPayload::UserDataUnregistered(u) = short_unit(10, &udu).payload else {
            panic!()
        };
        assert_eq!((u.uuid_iso_iec_11578, u.payload_len), ([0u8; 16], 5));

        let MetadataPayload::BandingHints(b1) =
            short_unit(6, &bits_bytes(|b| b.raw("100"))).payload
        else {
            panic!()
        };
        assert_eq!(
            (
                b1.coding_banding_present_flag,
                b1.source_banding_present_flag,
                b1.hints.is_none()
            ),
            (true, false, true)
        );

        let b2_bits = bits_bytes(
            |b| tbits! { b; raw("10101"), f(5, 6), f(2, 4), bit(1), f(1, 5), f(0, 5), raw("010") },
        );
        let MetadataPayload::BandingHints(b2) = short_unit(6, &b2_bits).payload else {
            panic!()
        };
        let d = b2.hints.unwrap();
        let bu = d.band_units.unwrap();
        assert_eq!(
            (
                d.components.len(),
                d.components[0].max_band_width_minus_4,
                bu.num_band_units_rows_minus_1,
                bu.num_band_units_cols_minus_1
            ),
            (1, Some(5), 1, 0)
        );
        assert_eq!(bu.banding_in_band_unit_present, vec![true, false]);

        for (ty, raw, len) in [(0, &[0xDEu8, 0xAD, 0xBE][..], 3), (100, &[0, 0][..], 2)] {
            let u = short_unit(ty, raw);
            assert_eq!(
                (u.metadata_type, u.payload),
                (
                    MetadataType::Reserved(u32::from(ty)),
                    MetadataPayload::UnknownRaw(MetadataUnknownRaw { raw_len: len })
                )
            );
        }

        for bad in [
            &[0x00u8, 0x03, 0x80][..],
            &[0x00, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0, 0x80][..],
            &[0x00, 0x01][..],
        ] {
            assert!(matches!(
                parse_metadata_short(&mut reader_at_zero(bad), bad.len()),
                Err(Error::InvalidMetadata {
                    kind: MetadataErrorKind::UnitPayloadUnderflow,
                    ..
                })
            ));
        }
        assert!(matches!(
            parse_metadata_short(&mut reader_at_zero(&[]), 0),
            Err(Error::UnexpectedEof { .. })
        ));
        for v in (0u32..=12).chain([1000]) {
            assert_eq!(MetadataType::from_value(v).value(), v);
        }
    }

    #[test]
    fn group_metadata_units_layer_maps_extensions_and_errors() {
        let g = parse_metadata_group(
            &mut reader_at_zero(&[0, 0, 4, 1, 0x80]),
            ExtendedLayerId::from_bits(0),
        )
        .unwrap();
        assert_eq!(
            (
                g.units.len(),
                g.units[0].muh_cancel_flag,
                g.units[0].metadata_type,
                g.units[0].unit.is_none()
            ),
            (1, true, MetadataType::Timecode, true)
        );

        let g = parse_metadata_group(
            &mut reader_at_zero(&[0, 0, 1, 6, 4, 0, 0, 0x12, 0x34, 0x56, 0x78, 0x80]),
            ExtendedLayerId::from_bits(0),
        )
        .unwrap();
        let u = &g.units[0];
        assert_eq!(
            (
                u.muh_cancel_flag,
                u.muh_payload_size,
                u.muh_reserved_zero_2bits,
                u.header_extension_len
            ),
            (false, Some(4), Some(0), 0)
        );
        assert_eq!(
            u.unit.as_ref().unwrap().payload,
            MetadataPayload::HdrCll(MetadataHdrCll {
                max_cll: 0x1234,
                max_fall: 0x5678
            })
        );

        let mid = bits_bytes(|b| tbits! { b; f(3, 3), f(0, 3), f(0, 8), f(0, 2) });
        let mut p_loc = vec![0, 0, 0, 8, 0];
        p_loc.extend_from_slice(&mid);
        p_loc.extend_from_slice(&[0b110, 0x80]);
        let u = &parse_metadata_group(&mut reader_at_zero(&p_loc), ExtendedLayerId::from_bits(2))
            .unwrap()
            .units[0];
        assert_eq!(
            (
                u.muh_layer_idc,
                u.muh_xlayer_map,
                u.muh_mlayer_maps.as_slice()
            ),
            (Some(LAYER_VALUES), None, &[0b110u8][..])
        );

        let mut p_glob = vec![0, 0, 0, 0x10, 0];
        p_glob.extend_from_slice(&mid);
        p_glob.extend_from_slice(&1u32.to_be_bytes());
        p_glob.extend_from_slice(&[0xAA, 0x80]);
        let u = &parse_metadata_group(&mut reader_at_zero(&p_glob), GLOBAL_XLAYER_ID)
            .unwrap()
            .units[0];
        assert_eq!(
            (u.muh_xlayer_map, u.muh_mlayer_maps.as_slice()),
            (Some(1), &[0xAAu8][..])
        );

        let g2 = parse_metadata_group(
            &mut reader_at_zero(&[0, 1, 4, 1, 5, 1, 0x80]),
            ExtendedLayerId::from_bits(0),
        )
        .unwrap();
        assert_eq!(
            (
                g2.units.len(),
                g2.units[0].metadata_type,
                g2.units[1].metadata_type
            ),
            (2, MetadataType::Timecode, MetadataType::DecodedFrameHash)
        );

        let g_ext = parse_metadata_group(
            &mut reader_at_zero(&[0, 0, 0, 8, 0, 0, 0, 0xEE, 0x80]),
            ExtendedLayerId::from_bits(0),
        )
        .unwrap();
        assert_eq!(
            (
                g_ext.units[0].header_extension_len,
                g_ext.units[0].muh_payload_size
            ),
            (1, Some(0))
        );

        for (bad, exp) in [
            (
                &[0x00u8, 0xFF, 0x7F, 0x80][..],
                MetadataErrorKind::GroupUnitCountTooLarge,
            ),
            (
                &[0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x80][..],
                MetadataErrorKind::GroupHeaderUnderflow,
            ),
        ] {
            assert!(matches!(
                parse_metadata_group(&mut reader_at_zero(bad), ExtendedLayerId::from_bits(0)),
                Err(Error::InvalidMetadata { kind, .. }) if kind == exp
            ));
        }
        assert!(matches!(
            parse_metadata_group(&mut reader_at_zero(&[]), ExtendedLayerId::from_bits(0)),
            Err(Error::UnexpectedEof { .. })
        ));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::test_bits::reader_at_zero;
    use crate::types::GLOBAL_XLAYER_ID;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn metadata_parsers_never_panic(data in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = parse_metadata_short(&mut reader_at_zero(&data), data.len());
            let _ = parse_metadata_group(&mut reader_at_zero(&data), ExtendedLayerId::from_bits(0));
            let _ = parse_metadata_group(&mut reader_at_zero(&data), GLOBAL_XLAYER_ID);
        }
    }
}
