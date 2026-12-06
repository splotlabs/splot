// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 metadata OBU syntax model (AV2 v1.0.0 § 5.17 / § 6.16).
//!
//! Two OBU types carry metadata: `OBU_METADATA_SHORT` (`metadata_short_obu()`, § 5.17.2)
//! provides a compact 1-byte header, and `OBU_METADATA_GROUP` (`metadata_group_obu()`,
//! § 5.17.3) carries multiple metadata units with per-unit headers, layer targeting, and
//! priority. Both share `metadata_unit()` (§ 5.17.1), which dispatches on `metadata_type`
//! to the typed § 5.17.4-§ 5.17.13 child payloads.
//!
//! Every `metadata_unit()` is bounded to exactly its declared `metadataPayloadSize`
//! bytes (via [`BitReader::take_bytes`]), so child syntax cannot overread its declared
//! size and the `metadata_unit_remaining_bit` padding (§ 6.16.1, "can take any value") is
//! skipped. Reserved / unknown / private `metadata_type` values are preserved as
//! [`MetadataPayload::UnknownRaw`] rather than returning [`Error::Unimplemented`].
//! Variable-length blob payloads (ITU-T T.35, ICC, user data) retain only their byte
//! length so callers never dump unbounded raw bytes.

use crate::bitio::BitReader;
use crate::error::{Error, MetadataErrorKind, Result};
use crate::syntax::{NoopObserver, SyntaxDescriptor, SyntaxObserver, SyntaxReader, SyntaxValue};
use crate::types::ExtendedLayerId;

/// `muh_layer_idc` value `LAYER_VALUES` (AV2 § 6.16.3): the metadata applies to an
/// explicitly signaled set of layer values, so the `muh_xlayer_map` / `muh_mlayer_map`
/// maps are present.
const LAYER_VALUES: u8 = 3;

/// AV2 `metadata_type` (AV2 v1.0.0 § 6.16, Table 6.17).
///
/// Values `0` and `11` and greater are reserved for AOMedia use and are preserved as
/// [`MetadataType::Reserved`] so the raw value round-trips.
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

impl MetadataType {
    /// Classifies a raw `metadata_type` value (AV2 § 6.16, Table 6.17).
    #[must_use]
    pub const fn from_value(value: u32) -> Self {
        const KNOWN: [MetadataType; 10] = [
            MetadataType::HdrCll,
            MetadataType::HdrMdcv,
            MetadataType::ItutT35,
            MetadataType::Timecode,
            MetadataType::DecodedFrameHash,
            MetadataType::BandingHints,
            MetadataType::IccProfile,
            MetadataType::ScanType,
            MetadataType::TemporalPointInfo,
            MetadataType::UserDataUnregistered,
        ];
        if value >= 1 && (value as usize) <= KNOWN.len() {
            KNOWN[(value - 1) as usize]
        } else {
            Self::Reserved(value)
        }
    }

    /// Returns the raw `metadata_type` value.
    #[must_use]
    pub const fn value(self) -> u32 {
        match self {
            Self::HdrCll => 1,
            Self::HdrMdcv => 2,
            Self::ItutT35 => 3,
            Self::Timecode => 4,
            Self::DecodedFrameHash => 5,
            Self::BandingHints => 6,
            Self::IccProfile => 7,
            Self::ScanType => 8,
            Self::TemporalPointInfo => 9,
            Self::UserDataUnregistered => 10,
            Self::Reserved(value) => value,
        }
    }

    /// Returns the AV2 Table 6.17 name (e.g. `"METADATA_TYPE_HDR_CLL"`), or `"Reserved"`
    /// for a reserved value.
    #[must_use]
    pub const fn spec_name(self) -> &'static str {
        match self {
            Self::HdrCll => "METADATA_TYPE_HDR_CLL",
            Self::HdrMdcv => "METADATA_TYPE_HDR_MDCV",
            Self::ItutT35 => "METADATA_TYPE_ITUT_T35",
            Self::Timecode => "METADATA_TYPE_TIMECODE",
            Self::DecodedFrameHash => "METADATA_TYPE_DECODED_FRAME_HASH",
            Self::BandingHints => "METADATA_TYPE_BANDING_HINTS",
            Self::IccProfile => "METADATA_TYPE_ICC_PROFILE",
            Self::ScanType => "METADATA_TYPE_SCAN_TYPE",
            Self::TemporalPointInfo => "METADATA_TYPE_TEMPORAL_POINT_INFO",
            Self::UserDataUnregistered => "METADATA_TYPE_USER_DATA_UNREGISTERED",
            Self::Reserved(_) => "Reserved",
        }
    }
}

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

/// `metadata_itut_t35()` payload (AV2 v1.0.0 § 5.17.4). The registered payload bytes are
/// summarized by length so the inspector never dumps unbounded raw data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataItutT35 {
    /// `itu_t_t35_country_code` (`f(8)`).
    pub itu_t_t35_country_code: u8,
    /// `itu_t_t35_country_code_extension_byte`, present only when the country code is
    /// `0xFF`.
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
    /// `plane_hash[i]` (`le(16)`), present when `per_plane` is set (1 plane if
    /// `is_monochrome`, else 3).
    pub plane_hashes: Vec<[u8; 16]>,
    /// `frame_hash` (`le(16)`), present when `per_plane` is clear.
    pub frame_hash: Option<[u8; 16]>,
}

/// `metadata_icc_profile()` payload (AV2 v1.0.0 § 5.17.9). The profile bytes are
/// summarized by length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataIccProfile {
    /// Number of `icc_profile_data_payload_bytes` (`metadataPayloadSize`).
    pub payload_len: usize,
}

/// `metadata_user_data_unregistered()` payload (AV2 v1.0.0 § 5.17.13). The user data
/// bytes are summarized by length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetadataUserDataUnregistered {
    /// `uuid_iso_iec_11578` (`f(128)`).
    pub uuid_iso_iec_11578: [u8; 16],
    /// Number of `user_data_payload_byte` values (`metadataPayloadSize - 16`).
    pub payload_len: usize,
}

/// A reserved / unknown / private metadata payload (AV2 § 6.16.1 NOTE): the raw bytes are
/// preserved by length only and child parsing is skipped.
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

/// `band_units_information_present_flag` payload of `metadata_banding_hints()`
/// (AV2 § 5.17.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BandUnits {
    /// `num_band_units_rows_minus_1` (`f(5)`).
    pub num_band_units_rows_minus_1: u8,
    /// `num_band_units_cols_minus_1` (`f(5)`).
    pub num_band_units_cols_minus_1: u8,
    /// Varying-size band-unit info, present when `varying_size_band_units_flag` is set.
    pub varying_size: Option<VaryingBandUnits>,
    /// `banding_in_band_unit_present_flag[r][c]` (`f(1)`), row-major over
    /// `(rows + 1) * (cols + 1)` band units.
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
    /// Banding-hint detail, present when `coding_banding_present_flag` and
    /// `banding_hints_flag` are both set.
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
    /// `muh_reserved_zero_2bits` (`f(2)`), absent when `muh_cancel_flag` is set. AV2
    /// § 6.16.3 requires this to be zero.
    pub muh_reserved_zero_2bits: Option<u8>,
    /// `muh_xlayer_map` (`f(32)`), present only when `muh_layer_idc == LAYER_VALUES` and
    /// the OBU is global. AV2 § 6.16.3 requires bit 31 to be zero.
    pub muh_xlayer_map: Option<u32>,
    /// The `muh_mlayer_map` (`f(8)`) bytes: one per set `muh_xlayer_map` bit when global,
    /// a single byte when local. AV2 § 6.16.3 requires bit `m` to be zero for `m` less
    /// than `obu_mlayer_id`.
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

/// Reads a `leb128()` value and the number of bytes it occupied (`Leb128Bytes`).
///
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
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_metadata_short_with_reader(&mut sr, obu_payload_size)
}

/// Parses `metadata_short_obu(obuPayloadSize)` (AV2 v1.0.0 § 5.17.2) while
/// reporting syntax fields and bit spans to `observer`.
///
/// # Errors
/// Returns [`Error::InvalidMetadata`], descriptor errors, or [`Error::UnexpectedEof`].
pub fn parse_metadata_short_observed(
    reader: &mut BitReader<'_>,
    obu_payload_size: usize,
    observer: &mut dyn SyntaxObserver,
) -> Result<MetadataShortObu> {
    let mut observer = observer;
    let mut sr = SyntaxReader::new(reader, &mut observer);
    parse_metadata_short_with_reader(&mut sr, obu_payload_size)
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

        let unit = if muh_cancel_flag {
            None
        } else {
            let Some(metadata_payload_size) = obu_payload_size
                .checked_sub(2)
                .and_then(|value| value.checked_sub(usize::from(metadata_type_leb128_bytes)))
            else {
                let err = metadata_error(sr.reader(), MetadataErrorKind::UnitPayloadUnderflow);
                return sr.fail(sr.rel_bit(), None, err);
            };
            let origin = sr.origin_abs_bit();
            let mut unit_reader = sr.take_bytes_sub(metadata_payload_size, "metadata_unit")?;
            let mut sub = SyntaxReader::with_origin(&mut unit_reader, origin, sr.observer_mut());
            Some(parse_metadata_unit(
                &mut sub,
                metadata_payload_size,
                metadata_type,
            )?)
        };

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
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_metadata_group_with_reader(&mut sr, obu_xlayer_id)
}

/// Parses `metadata_group_obu()` (AV2 v1.0.0 § 5.17.3) while reporting syntax
/// fields and bit spans to `observer`.
///
/// # Errors
/// Returns [`Error::InvalidMetadata`], descriptor errors, or [`Error::UnexpectedEof`].
pub fn parse_metadata_group_observed(
    reader: &mut BitReader<'_>,
    obu_xlayer_id: ExtendedLayerId,
    observer: &mut dyn SyntaxObserver,
) -> Result<MetadataGroupObu> {
    let mut observer = observer;
    let mut sr = SyntaxReader::new(reader, &mut observer);
    parse_metadata_group_with_reader(&mut sr, obu_xlayer_id)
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

        let unit_count = metadata_unit_cnt_minus_1 + 1;
        let mut units = Vec::new();
        for i in 0..unit_count {
            let unit = sr.in_loop_item("unit", i as usize, |sr| {
                parse_metadata_group_unit(sr, obu_xlayer_id)
            })?;
            units.push(unit);
        }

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
                header_remaining -= 4;
                for n in 0..31u32 {
                    if xlayer_map & (1 << n) != 0 {
                        let m = sr.in_loop_item("xlayer", n as usize, |sr| {
                            sr.read_bits_u8("muh_mlayer_map", 8)
                        })?;
                        muh_mlayer_maps.push(m);
                        header_remaining -= 1;
                    }
                }
            } else {
                muh_mlayer_maps.push(sr.read_bits_u8("muh_mlayer_map", 8)?);
                header_remaining -= 1;
            }
        }
    }

    if header_remaining < 0 {
        let err = metadata_error(sr.reader(), MetadataErrorKind::GroupHeaderUnderflow);
        return sr.fail(sr.rel_bit(), Some("muh_header_size"), err);
    }

    let header_extension_len = header_remaining as usize;
    if header_extension_len > 0 {
        sr.read_raw_bytes("muh_header_extension_byte", header_extension_len, |_, _| {})?;
    }

    let unit = match muh_payload_size {
        Some(payload_size) => {
            let payload_size = payload_size as usize;
            let origin = sr.origin_abs_bit();
            let mut unit_reader = sr.take_bytes_sub(payload_size, "metadata_unit")?;
            let mut sub = SyntaxReader::with_origin(&mut unit_reader, origin, sr.observer_mut());
            Some(parse_metadata_unit(&mut sub, payload_size, metadata_type)?)
        }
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
        let mut consumed = 1usize;
        let itu_t_t35_country_code_extension_byte = if itu_t_t35_country_code == 0xFF {
            let byte = sr.read_bits_u8("itu_t_t35_country_code_extension_byte", 8)?;
            consumed += 1;
            Some(byte)
        } else {
            sr.absent(
                "itu_t_t35_country_code_extension_byte",
                "itu_t_t35_country_code != 0xFF",
            );
            None
        };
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

        let mut seconds_value = None;
        let mut minutes_value = None;
        let mut hours_value = None;
        if full_timestamp_flag {
            seconds_value = Some(sr.read_bits_u8("seconds_value", 6)?);
            minutes_value = Some(sr.read_bits_u8("minutes_value", 6)?);
            hours_value = Some(sr.read_bits_u8("hours_value", 5)?);
        } else {
            let seconds_flag = sr.read_flag("seconds_flag")?;
            if seconds_flag {
                seconds_value = Some(sr.read_bits_u8("seconds_value", 6)?);
                let minutes_flag = sr.read_flag("minutes_flag")?;
                if minutes_flag {
                    minutes_value = Some(sr.read_bits_u8("minutes_value", 6)?);
                    let hours_flag = sr.read_flag("hours_flag")?;
                    if hours_flag {
                        hours_value = Some(sr.read_bits_u8("hours_value", 5)?);
                    }
                }
            }
        }

        let time_offset_length = sr.read_bits_u8("time_offset_length", 5)?;
        let time_offset_value = if time_offset_length > 0 {
            Some(sr.read_bits("time_offset_value", u32::from(time_offset_length))?)
        } else {
            sr.absent("time_offset_value", "time_offset_length == 0");
            None
        };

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

        let mut plane_hashes = Vec::new();
        let mut frame_hash = None;
        if per_plane {
            let num_planes = if is_monochrome { 1 } else { 3 };
            for plane in 0..num_planes {
                let hash = sr.in_loop_item("plane", plane, |sr| read_hash16(sr, "plane_hash"))?;
                plane_hashes.push(hash);
            }
        } else {
            frame_hash = Some(read_hash16(sr, "frame_hash")?);
        }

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
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_banding_hints(&mut sr)
}

fn parse_banding_hints<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<MetadataBandingHints> {
    sr.in_struct("metadata_banding_hints", Some("5.17.1"), |sr| {
        let coding_banding_present_flag = sr.read_flag("coding_banding_present_flag")?;
        let source_banding_present_flag = sr.read_flag("source_banding_present_flag")?;
        let hints = if coding_banding_present_flag {
            let banding_hints_flag = sr.read_flag("banding_hints_flag")?;
            if banding_hints_flag {
                Some(parse_banding_hints_detail(sr)?)
            } else {
                None
            }
        } else {
            None
        };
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
    let mut components = Vec::with_capacity(num_components);
    for c in 0..num_components {
        let comp = sr.in_loop_item("component", c, |sr| {
            let banding_in_component_present_flag =
                sr.read_flag("banding_in_component_present_flag")?;
            let (max_band_width_minus_4, max_band_step_minus_1) =
                if banding_in_component_present_flag {
                    (
                        Some(sr.read_bits_u8("max_band_width_minus_4", 6)?),
                        Some(sr.read_bits_u8("max_band_step_minus_1", 4)?),
                    )
                } else {
                    sr.absent(
                        "max_band_width_minus_4",
                        "!banding_in_component_present_flag",
                    );
                    sr.absent(
                        "max_band_step_minus_1",
                        "!banding_in_component_present_flag",
                    );
                    (None, None)
                };
            Ok(BandingComponent {
                banding_in_component_present_flag,
                max_band_width_minus_4,
                max_band_step_minus_1,
            })
        })?;
        components.push(comp);
    }

    let band_units_information_present_flag =
        sr.read_flag("band_units_information_present_flag")?;
    let band_units = if band_units_information_present_flag {
        Some(parse_band_units(sr)?)
    } else {
        None
    };

    Ok(BandingHintsDetail {
        three_color_components_flag,
        components,
        band_units,
    })
}

fn parse_band_units<O: SyntaxObserver>(sr: &mut SyntaxReader<'_, '_, O>) -> Result<BandUnits> {
    let num_band_units_rows_minus_1 = sr.read_bits_u8("num_band_units_rows_minus_1", 5)?;
    let num_band_units_cols_minus_1 = sr.read_bits_u8("num_band_units_cols_minus_1", 5)?;
    let varying_size_band_units_flag = sr.read_flag("varying_size_band_units_flag")?;

    let varying_size = if varying_size_band_units_flag {
        let band_block_in_luma_samples = sr.read_bits_u8("band_block_in_luma_samples", 3)?;
        let mut vert_size_in_band_blocks_minus_1 =
            Vec::with_capacity(usize::from(num_band_units_rows_minus_1) + 1);
        for r in 0..=num_band_units_rows_minus_1 {
            let v = sr.in_loop_item("row", usize::from(r), |sr| {
                sr.read_bits_u8("vert_size_in_band_blocks_minus_1", 5)
            })?;
            vert_size_in_band_blocks_minus_1.push(v);
        }
        let mut horz_size_in_band_blocks_minus_1 =
            Vec::with_capacity(usize::from(num_band_units_cols_minus_1) + 1);
        for c in 0..=num_band_units_cols_minus_1 {
            let h = sr.in_loop_item("col", usize::from(c), |sr| {
                sr.read_bits_u8("horz_size_in_band_blocks_minus_1", 5)
            })?;
            horz_size_in_band_blocks_minus_1.push(h);
        }
        Some(VaryingBandUnits {
            band_block_in_luma_samples,
            vert_size_in_band_blocks_minus_1,
            horz_size_in_band_blocks_minus_1,
        })
    } else {
        None
    };

    let mut banding_in_band_unit_present = Vec::new();
    for r in 0..=num_band_units_rows_minus_1 {
        sr.in_loop_item("row", usize::from(r), |sr| {
            for c in 0..=num_band_units_cols_minus_1 {
                let flag = sr.in_loop_item("col", usize::from(c), |sr| {
                    sr.read_flag("banding_in_band_unit_present")
                })?;
                banding_in_band_unit_present.push(flag);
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

/// Checks whether `metadata_type` matches the variant of `payload`.
#[must_use]
pub const fn type_matches_payload(metadata_type: MetadataType, payload: &MetadataPayload) -> bool {
    matches!(
        (metadata_type, payload),
        (MetadataType::HdrCll, MetadataPayload::HdrCll(_))
            | (MetadataType::HdrMdcv, MetadataPayload::HdrMdcv(_))
            | (MetadataType::ItutT35, MetadataPayload::ItutT35(_))
            | (MetadataType::Timecode, MetadataPayload::Timecode(_))
            | (
                MetadataType::DecodedFrameHash,
                MetadataPayload::DecodedFrameHash(_)
            )
            | (MetadataType::BandingHints, MetadataPayload::BandingHints(_))
            | (MetadataType::IccProfile, MetadataPayload::IccProfile(_))
            | (MetadataType::ScanType, MetadataPayload::ScanType(_))
            | (
                MetadataType::TemporalPointInfo,
                MetadataPayload::TemporalPointInfo(_)
            )
            | (
                MetadataType::UserDataUnregistered,
                MetadataPayload::UserDataUnregistered(_)
            )
            | (MetadataType::Reserved(_), MetadataPayload::UnknownRaw(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ByteOffset;
    use crate::types::GLOBAL_XLAYER_ID;

    use crate::test_bits::Bits;

    fn short_reader(payload: &[u8]) -> MetadataShortObu {
        let mut reader = BitReader::new(payload, ByteOffset::new(0));
        parse_metadata_short(&mut reader, payload.len()).unwrap()
    }

    /// Builds a `metadata_short_obu()` payload: the 1-byte header, a 1-byte
    /// `metadata_type` (`< 128`), the metadata unit bytes, and one OBU trailing byte.
    fn short_payload(first: u8, metadata_type: u8, unit: &[u8]) -> Vec<u8> {
        let mut payload = vec![first, metadata_type];
        payload.extend_from_slice(unit);
        payload.push(0x80);
        payload
    }

    const SHORT_HEADER: u8 = 0x00; // is_suffix=0, layer_idc=0, cancel=0, persistence=0

    #[test]
    fn short_header_fields_decode() {
        let payload = [0b1010_1011u8, 0x04, 0x80];
        let parsed = short_reader(&payload);
        assert!(parsed.metadata_is_suffix);
        assert_eq!(parsed.muh_layer_idc, 2);
        assert!(parsed.muh_cancel_flag);
        assert_eq!(parsed.muh_persistence_idc, 3);
        assert_eq!(parsed.metadata_type, MetadataType::Timecode);
        assert_eq!(parsed.metadata_type_leb128_bytes, 1);
        assert!(parsed.unit.is_none());
    }

    #[test]
    fn short_hdr_cll_parses() {
        let unit = [0x12, 0x34, 0x56, 0x78];
        let payload = short_payload(SHORT_HEADER, 1, &unit);
        let parsed = short_reader(&payload);
        let unit = parsed.unit.unwrap();
        assert_eq!(unit.payload_size, 4);
        assert_eq!(
            unit.payload,
            MetadataPayload::HdrCll(MetadataHdrCll {
                max_cll: 0x1234,
                max_fall: 0x5678,
            })
        );
    }

    #[test]
    fn short_hdr_mdcv_parses() {
        let mut unit = Vec::new();
        for v in [10u16, 20, 30, 40, 50, 60, 70, 80] {
            unit.extend_from_slice(&v.to_be_bytes());
        }
        unit.extend_from_slice(&1_000_000u32.to_be_bytes());
        unit.extend_from_slice(&5u32.to_be_bytes());
        let payload = short_payload(SHORT_HEADER, 2, &unit);
        let parsed = short_reader(&payload);
        let MetadataPayload::HdrMdcv(mdcv) = parsed.unit.unwrap().payload else {
            panic!("expected HdrMdcv");
        };
        assert_eq!(mdcv.primary_chromaticity_x, [10, 30, 50]);
        assert_eq!(mdcv.primary_chromaticity_y, [20, 40, 60]);
        assert_eq!(mdcv.white_point_chromaticity_x, 70);
        assert_eq!(mdcv.white_point_chromaticity_y, 80);
        assert_eq!(mdcv.luminance_max, 1_000_000);
        assert_eq!(mdcv.luminance_min, 5);
    }

    #[test]
    fn short_itut_t35_without_extension() {
        let unit = [0x01, 0xAA, 0xBB, 0xCC];
        let payload = short_payload(SHORT_HEADER, 3, &unit);
        let parsed = short_reader(&payload);
        let MetadataPayload::ItutT35(t35) = parsed.unit.unwrap().payload else {
            panic!("expected ItutT35");
        };
        assert_eq!(t35.itu_t_t35_country_code, 0x01);
        assert_eq!(t35.itu_t_t35_country_code_extension_byte, None);
        assert_eq!(t35.payload_len, 3);
    }

    #[test]
    fn short_itut_t35_with_extension_byte() {
        let unit = [0xFF, 0x42, 0xAA, 0xBB];
        let payload = short_payload(SHORT_HEADER, 3, &unit);
        let parsed = short_reader(&payload);
        let MetadataPayload::ItutT35(t35) = parsed.unit.unwrap().payload else {
            panic!("expected ItutT35");
        };
        assert_eq!(t35.itu_t_t35_country_code, 0xFF);
        assert_eq!(t35.itu_t_t35_country_code_extension_byte, Some(0x42));
        assert_eq!(t35.payload_len, 2);
    }

    #[test]
    fn short_itut_t35_too_small_is_underflow() {
        let payload = short_payload(SHORT_HEADER, 3, &[]);
        let mut reader = BitReader::new(&payload, ByteOffset::new(0));
        assert!(matches!(
            parse_metadata_short(&mut reader, payload.len()),
            Err(Error::InvalidMetadata {
                kind: MetadataErrorKind::UnitPayloadUnderflow,
                ..
            })
        ));
    }

    #[test]
    fn short_timecode_full_timestamp() {
        let mut bits = Bits::default();
        bits.f(0, 5); // counting_type
        bits.bit(1); // full_timestamp_flag
        bits.bit(0); // discontinuity_flag
        bits.bit(0); // cnt_dropped_flag
        bits.f(7, 9); // n_frames
        bits.f(59, 6); // seconds_value
        bits.f(58, 6); // minutes_value
        bits.f(23, 5); // hours_value
        bits.f(0, 5); // time_offset_length == 0
        let unit = bits.into_bytes();
        let payload = short_payload(SHORT_HEADER, 4, &unit);
        let parsed = short_reader(&payload);
        let MetadataPayload::Timecode(tc) = parsed.unit.unwrap().payload else {
            panic!("expected Timecode");
        };
        assert!(tc.full_timestamp_flag);
        assert_eq!(tc.n_frames, 7);
        assert_eq!(tc.seconds_value, Some(59));
        assert_eq!(tc.minutes_value, Some(58));
        assert_eq!(tc.hours_value, Some(23));
        assert_eq!(tc.time_offset_length, 0);
        assert_eq!(tc.time_offset_value, None);
    }

    #[test]
    fn short_timecode_partial_with_time_offset() {
        let mut bits = Bits::default();
        bits.f(1, 5); // counting_type
        bits.bit(0); // full_timestamp_flag
        bits.bit(0); // discontinuity_flag
        bits.bit(0); // cnt_dropped_flag
        bits.f(0, 9); // n_frames
        bits.bit(1); // seconds_flag
        bits.f(30, 6); // seconds_value
        bits.bit(0); // minutes_flag -> no minutes/hours
        bits.f(4, 5); // time_offset_length = 4
        bits.f(0b1010, 4); // time_offset_value
        let unit = bits.into_bytes();
        let payload = short_payload(SHORT_HEADER, 4, &unit);
        let parsed = short_reader(&payload);
        let MetadataPayload::Timecode(tc) = parsed.unit.unwrap().payload else {
            panic!("expected Timecode");
        };
        assert!(!tc.full_timestamp_flag);
        assert_eq!(tc.seconds_value, Some(30));
        assert_eq!(tc.minutes_value, None);
        assert_eq!(tc.hours_value, None);
        assert_eq!(tc.time_offset_length, 4);
        assert_eq!(tc.time_offset_value, Some(0b1010));
    }

    #[test]
    fn short_scan_type_parses() {
        let payload = short_payload(SHORT_HEADER, 8, &[0x63]);
        let parsed = short_reader(&payload);
        let MetadataPayload::ScanType(scan) = parsed.unit.unwrap().payload else {
            panic!("expected ScanType");
        };
        assert_eq!(scan.mps_pic_struct_type, 12);
        assert_eq!(scan.mps_source_scan_type_idc, 1);
        assert!(scan.mps_duplicate_flag);
    }

    #[test]
    fn short_temporal_point_info_parses() {
        let payload = short_payload(SHORT_HEADER, 9, &[0xAC, 0x02, 0x00]);
        let parsed = short_reader(&payload);
        let MetadataPayload::TemporalPointInfo(tpi) = parsed.unit.unwrap().payload else {
            panic!("expected TemporalPointInfo");
        };
        assert_eq!(tpi.frame_presentation_time, 300);
    }

    #[test]
    fn short_decoded_frame_hash_per_plane() {
        let mut unit = vec![0b0000_1000u8];
        for plane in 0..3u8 {
            unit.extend_from_slice(&[plane; 16]);
        }
        let payload = short_payload(SHORT_HEADER, 5, &unit);
        let parsed = short_reader(&payload);
        let MetadataPayload::DecodedFrameHash(hash) = parsed.unit.unwrap().payload else {
            panic!("expected DecodedFrameHash");
        };
        assert!(hash.per_plane);
        assert_eq!(hash.plane_hashes.len(), 3);
        assert_eq!(hash.plane_hashes[1], [1u8; 16]);
        assert_eq!(hash.frame_hash, None);
    }

    #[test]
    fn short_decoded_frame_hash_single() {
        let mut unit = vec![0b0000_0000u8];
        let expected = *b"0123456789abcdef";
        unit.extend_from_slice(&expected);
        let payload = short_payload(SHORT_HEADER, 5, &unit);
        let parsed = short_reader(&payload);
        let MetadataPayload::DecodedFrameHash(hash) = parsed.unit.unwrap().payload else {
            panic!("expected DecodedFrameHash");
        };
        assert!(!hash.per_plane);
        assert!(hash.plane_hashes.is_empty());
        assert_eq!(hash.frame_hash, Some(expected));
    }

    #[test]
    fn short_icc_profile_summarizes_length() {
        let payload = short_payload(SHORT_HEADER, 7, &[0u8; 12]);
        let parsed = short_reader(&payload);
        assert_eq!(
            parsed.unit.unwrap().payload,
            MetadataPayload::IccProfile(MetadataIccProfile { payload_len: 12 })
        );
    }

    #[test]
    fn short_user_data_unregistered_summarizes_length() {
        let mut unit = vec![0u8; 16]; // uuid
        unit.extend_from_slice(&[0xCD; 5]); // 5 user data bytes
        let payload = short_payload(SHORT_HEADER, 10, &unit);
        let parsed = short_reader(&payload);
        let MetadataPayload::UserDataUnregistered(udu) = parsed.unit.unwrap().payload else {
            panic!("expected UserDataUnregistered");
        };
        assert_eq!(udu.uuid_iso_iec_11578, [0u8; 16]);
        assert_eq!(udu.payload_len, 5);
    }

    #[test]
    fn short_user_data_too_small_for_uuid_is_underflow() {
        let payload = short_payload(SHORT_HEADER, 10, &[0u8; 8]);
        let mut reader = BitReader::new(&payload, ByteOffset::new(0));
        assert!(matches!(
            parse_metadata_short(&mut reader, payload.len()),
            Err(Error::InvalidMetadata {
                kind: MetadataErrorKind::UnitPayloadUnderflow,
                ..
            })
        ));
    }

    #[test]
    fn short_banding_hints_basic() {
        let mut bits = Bits::default();
        bits.bit(1); // coding_banding_present_flag
        bits.bit(0); // source_banding_present_flag
        bits.bit(0); // banding_hints_flag = 0 -> no detail
        let unit = bits.into_bytes();
        let payload = short_payload(SHORT_HEADER, 6, &unit);
        let parsed = short_reader(&payload);
        let MetadataPayload::BandingHints(banding) = parsed.unit.unwrap().payload else {
            panic!("expected BandingHints");
        };
        assert!(banding.coding_banding_present_flag);
        assert!(!banding.source_banding_present_flag);
        assert!(banding.hints.is_none());
    }

    #[test]
    fn short_banding_hints_with_band_units() {
        let mut bits = Bits::default();
        bits.bit(1); // coding_banding_present_flag
        bits.bit(0); // source_banding_present_flag
        bits.bit(1); // banding_hints_flag
        bits.bit(0); // three_color_components_flag = 0 -> 1 component
        bits.bit(1); // banding_in_component_present_flag
        bits.f(5, 6); // max_band_width_minus_4
        bits.f(2, 4); // max_band_step_minus_1
        bits.bit(1); // band_units_information_present_flag
        bits.f(1, 5); // num_band_units_rows_minus_1 = 1 -> 2 rows
        bits.f(0, 5); // num_band_units_cols_minus_1 = 0 -> 1 col
        bits.bit(0); // varying_size_band_units_flag = 0
        bits.bit(1); // banding_in_band_unit_present[0][0]
        bits.bit(0); // banding_in_band_unit_present[1][0]
        let unit = bits.into_bytes();
        let payload = short_payload(SHORT_HEADER, 6, &unit);
        let parsed = short_reader(&payload);
        let MetadataPayload::BandingHints(banding) = parsed.unit.unwrap().payload else {
            panic!("expected BandingHints");
        };
        let detail = banding.hints.unwrap();
        assert_eq!(detail.components.len(), 1);
        assert_eq!(detail.components[0].max_band_width_minus_4, Some(5));
        let band_units = detail.band_units.unwrap();
        assert_eq!(band_units.num_band_units_rows_minus_1, 1);
        assert_eq!(band_units.num_band_units_cols_minus_1, 0);
        assert_eq!(band_units.banding_in_band_unit_present, vec![true, false]);
    }

    #[test]
    fn short_unknown_metadata_type_is_raw() {
        let payload = short_payload(SHORT_HEADER, 0, &[0xDE, 0xAD, 0xBE]);
        let parsed = short_reader(&payload);
        assert_eq!(parsed.metadata_type, MetadataType::Reserved(0));
        assert_eq!(
            parsed.unit.unwrap().payload,
            MetadataPayload::UnknownRaw(MetadataUnknownRaw { raw_len: 3 })
        );
    }

    #[test]
    fn short_high_reserved_metadata_type_is_raw() {
        let payload = short_payload(SHORT_HEADER, 100, &[0x00, 0x00]);
        let parsed = short_reader(&payload);
        assert_eq!(parsed.metadata_type, MetadataType::Reserved(100));
        assert!(matches!(
            parsed.unit.unwrap().payload,
            MetadataPayload::UnknownRaw(_)
        ));
    }

    #[test]
    fn short_payload_underflow_when_obu_too_small() {
        let payload = [SHORT_HEADER, 0x01];
        let mut reader = BitReader::new(&payload, ByteOffset::new(0));
        assert!(matches!(
            parse_metadata_short(&mut reader, payload.len()),
            Err(Error::InvalidMetadata {
                kind: MetadataErrorKind::UnitPayloadUnderflow,
                ..
            })
        ));
    }

    #[test]
    fn short_truncated_header_is_eof() {
        let mut reader = BitReader::new(&[], ByteOffset::new(0));
        assert!(matches!(
            parse_metadata_short(&mut reader, 0),
            Err(Error::UnexpectedEof { .. })
        ));
    }

    fn group_reader(payload: &[u8], xlayer: ExtendedLayerId) -> MetadataGroupObu {
        let mut reader = BitReader::new(payload, ByteOffset::new(0));
        parse_metadata_group(&mut reader, xlayer).unwrap()
    }

    #[test]
    fn group_single_cancelled_unit() {
        let payload = [0x00, 0x00, 0x04, 0x01, 0x80];
        let group = group_reader(&payload, ExtendedLayerId::from_bits(0));
        assert_eq!(group.units.len(), 1);
        let unit = &group.units[0];
        assert!(unit.muh_cancel_flag);
        assert_eq!(unit.metadata_type, MetadataType::Timecode);
        assert!(unit.unit.is_none());
    }

    #[test]
    fn group_single_hdr_cll_unit() {
        let payload = [
            0x00, // is_suffix=0, necessity=0, app_id=0
            0x00, // metadata_unit_cnt_minus_1 = 0
            0x01, // metadata_type = HdrCll
            0x06, // muh_header_size=3, cancel=0
            0x04, // muh_payload_size = 4
            0x00, 0x00, // layer_idc=0, persistence=0, priority=0, reserved=0
            0x12, 0x34, 0x56, 0x78, // hdr_cll
            0x80, // OBU trailing byte
        ];
        let group = group_reader(&payload, ExtendedLayerId::from_bits(0));
        assert_eq!(group.units.len(), 1);
        let unit = &group.units[0];
        assert!(!unit.muh_cancel_flag);
        assert_eq!(unit.muh_payload_size, Some(4));
        assert_eq!(unit.muh_reserved_zero_2bits, Some(0));
        assert_eq!(unit.header_extension_len, 0);
        let metadata_unit = unit.unit.as_ref().unwrap();
        assert_eq!(
            metadata_unit.payload,
            MetadataPayload::HdrCll(MetadataHdrCll {
                max_cll: 0x1234,
                max_fall: 0x5678,
            })
        );
    }

    #[test]
    fn group_local_mlayer_map_is_parsed() {
        let mut middle = Bits::default();
        middle.f(3, 3); // muh_layer_idc = LAYER_VALUES
        middle.f(0, 3); // muh_persistence_idc
        middle.f(0, 8); // muh_priority
        middle.f(0, 2); // muh_reserved_zero_2bits
        let middle = middle.into_bytes(); // 2 bytes
        let mut payload = vec![0x00, 0x00, 0x00, 0x08, 0x00];
        payload.extend_from_slice(&middle);
        payload.push(0b0000_0110); // muh_mlayer_map (bits 1 and 2 set)
        payload.push(0x80); // OBU trailing byte
        let group = group_reader(&payload, ExtendedLayerId::from_bits(2));
        let unit = &group.units[0];
        assert_eq!(unit.muh_layer_idc, Some(LAYER_VALUES));
        assert_eq!(unit.muh_xlayer_map, None);
        assert_eq!(unit.muh_mlayer_maps, vec![0b0000_0110]);
    }

    #[test]
    fn group_global_xlayer_map_is_parsed() {
        let mut middle = Bits::default();
        middle.f(3, 3); // muh_layer_idc = LAYER_VALUES
        middle.f(0, 3);
        middle.f(0, 8);
        middle.f(0, 2);
        let middle = middle.into_bytes();
        let mut payload = vec![0x00, 0x00, 0x00, 0x10, 0x00];
        payload.extend_from_slice(&middle);
        payload.extend_from_slice(&1u32.to_be_bytes()); // muh_xlayer_map = bit 0 set
        payload.push(0xAA); // one muh_mlayer_map
        payload.push(0x80);
        let group = group_reader(&payload, GLOBAL_XLAYER_ID);
        let unit = &group.units[0];
        assert_eq!(unit.muh_xlayer_map, Some(1));
        assert_eq!(unit.muh_mlayer_maps, vec![0xAA]);
    }

    #[test]
    fn group_two_units() {
        let payload = [0x00, 0x01, 0x04, 0x01, 0x05, 0x01, 0x80];
        let group = group_reader(&payload, ExtendedLayerId::from_bits(0));
        assert_eq!(group.units.len(), 2);
        assert_eq!(group.units[0].metadata_type, MetadataType::Timecode);
        assert_eq!(group.units[1].metadata_type, MetadataType::DecodedFrameHash);
    }

    #[test]
    fn group_unit_count_too_large_is_rejected() {
        let payload = [0x00, 0xFF, 0x7F, 0x80];
        let mut reader = BitReader::new(&payload, ByteOffset::new(0));
        assert!(matches!(
            parse_metadata_group(&mut reader, ExtendedLayerId::from_bits(0),),
            Err(Error::InvalidMetadata {
                kind: MetadataErrorKind::GroupUnitCountTooLarge,
                ..
            })
        ));
    }

    #[test]
    fn group_header_underflow_is_rejected() {
        let payload = [0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x80];
        let mut reader = BitReader::new(&payload, ByteOffset::new(0));
        assert!(matches!(
            parse_metadata_group(&mut reader, ExtendedLayerId::from_bits(0),),
            Err(Error::InvalidMetadata {
                kind: MetadataErrorKind::GroupHeaderUnderflow,
                ..
            })
        ));
    }

    #[test]
    fn group_header_extension_bytes_are_consumed() {
        let payload = [
            0x00, 0x00, // group header + cnt
            0x00, // metadata_type = 0 (Reserved -> UnknownRaw, no unit bytes)
            0x08, // muh_header_size = 4, cancel = 0
            0x00, // muh_payload_size = 0
            0x00, 0x00, // fixed 16 bits (layer_idc=0)
            0xEE, // 1 muh_header_extension_byte
            0x80, // OBU trailing byte
        ];
        let group = group_reader(&payload, ExtendedLayerId::from_bits(0));
        let unit = &group.units[0];
        assert_eq!(unit.header_extension_len, 1);
        assert_eq!(unit.muh_payload_size, Some(0));
    }

    #[test]
    fn group_truncated_is_eof() {
        let mut reader = BitReader::new(&[], ByteOffset::new(0));
        assert!(matches!(
            parse_metadata_group(&mut reader, ExtendedLayerId::from_bits(0),),
            Err(Error::UnexpectedEof { .. })
        ));
    }

    #[test]
    fn metadata_type_round_trips() {
        for value in 0u32..=12 {
            assert_eq!(MetadataType::from_value(value).value(), value);
        }
        assert_eq!(MetadataType::from_value(1000).value(), 1000);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::span::ByteOffset;
    use crate::types::GLOBAL_XLAYER_ID;
    use proptest::prelude::*;

    proptest! {
        /// The metadata parsers must never panic on arbitrary input.
        #[test]
        fn metadata_parsers_never_panic(data in proptest::collection::vec(any::<u8>(), 0..256)) {
            let mut short = BitReader::new(&data, ByteOffset::new(0));
            let _ = parse_metadata_short(&mut short, data.len());

            let mut group = BitReader::new(&data, ByteOffset::new(0));
            let _ = parse_metadata_group(
                &mut group,
                ExtendedLayerId::from_bits(0),
            );

            let mut global_group = BitReader::new(&data, ByteOffset::new(0));
            let _ = parse_metadata_group(
                &mut global_group,
                GLOBAL_XLAYER_ID,
            );
        }
    }
}
