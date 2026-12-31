// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 metadata OBU syntax model (AV2 v1.0.0 § 5.17 / § 6.16).
#![expect(
    missing_docs,
    reason = "the names without a description are syntax elements of § 5.17 and metadata types of Table 6.17"
)]

use crate::bitio::BitReader;
use crate::error::{Error, MetadataErrorKind, Result};
use crate::syntax::{SyntaxDescriptor, SyntaxObserver, SyntaxReader, SyntaxValue};
use crate::types::ExtendedLayerId;
const LAYER_VALUES: u8 = 3;
/// `metadata_type` and the byte with `muh_header_size` (AV2 § 5.17.3).
const MIN_GROUP_UNIT_BYTES: usize = 2;
pub_enums! {
    /// AV2 `metadata_type` (AV2 § 6.16, Table 6.17).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum MetadataType {
        HdrCll, HdrMdcv, ItutT35, Timecode, DecodedFrameHash, BandingHints, IccProfile, ScanType,
        TemporalPointInfo, UserDataUnregistered,
        /// Value 0, or 11 and more, which Table 6.17 reserves.
        Reserved(u32),
    }
    /// Typed metadata payload (AV2 § 5.17.4-§ 5.17.13), selected by `metadata_type`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum MetadataPayload {
        HdrCll(MetadataHdrCll), HdrMdcv(MetadataHdrMdcv), ItutT35(MetadataItutT35),
        Timecode(MetadataTimecode), DecodedFrameHash(MetadataDecodedFrameHash),
        BandingHints(MetadataBandingHints), IccProfile(MetadataIccProfile),
        ScanType(MetadataScanType), TemporalPointInfo(MetadataTemporalPointInfo),
        UserDataUnregistered(MetadataUserDataUnregistered),
        /// Payload of a type without a parser.
        UnknownRaw(MetadataUnknownRaw),
    }
}
macro_rules! impl_metadata_type_table {
    ($(($val:literal, $variant:ident, $name:literal)),+ $(,)?) => {
        impl MetadataType {
            /// Classifies a raw `metadata_type` value (AV2 Table 6.17).
            pub const fn from_value(value: u32) -> Self {
                match value { $($val => Self::$variant,)+ _ => Self::Reserved(value) }
            }
            /// Returns the raw `metadata_type` value.
            pub const fn value(self) -> u32 {
                match self { $(Self::$variant => $val,)+ Self::Reserved(v) => v }
            }
            /// Returns the AV2 Table 6.17 name.
            pub const fn spec_name(self) -> &'static str {
                match self { $(Self::$variant => $name,)+ Self::Reserved(_) => "Reserved" }
            }
        }
        /// Checks whether `metadata_type` matches the variant of `payload`.
        pub const fn type_matches_payload(metadata_type: MetadataType, payload: &MetadataPayload) -> bool {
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
pub_structs! {
    /// `metadata_hdr_cll()` payload (AV2 § 5.17.5).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MetadataHdrCll { pub max_cll: u16, pub max_fall: u16 }
    /// `metadata_hdr_mdcv()` payload (AV2 § 5.17.6).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MetadataHdrMdcv {
        pub primary_chromaticity_x: [u16; 3], pub primary_chromaticity_y: [u16; 3],
        pub white_point_chromaticity_x: u16, pub white_point_chromaticity_y: u16,
        pub luminance_max: u32, pub luminance_min: u32,
    }
    /// `metadata_itut_t35()` payload (AV2 § 5.17.4).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MetadataItutT35 {
        pub itu_t_t35_country_code: u8, pub itu_t_t35_country_code_extension_byte: Option<u8>,
        /// Bytes after the country code, which are not kept.
        pub payload_len: usize,
    }
    /// `metadata_timecode()` payload (AV2 § 5.17.7).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MetadataTimecode {
        pub counting_type: u8, pub full_timestamp_flag: bool, pub discontinuity_flag: bool,
        pub cnt_dropped_flag: bool, pub n_frames: u16, pub seconds_value: Option<u8>,
        pub minutes_value: Option<u8>, pub hours_value: Option<u8>,
        pub time_offset_length: u8, pub time_offset_value: Option<u32>,
    }
    /// `metadata_scan_type()` payload (AV2 § 5.17.10).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MetadataScanType {
        pub mps_pic_struct_type: u8, pub mps_source_scan_type_idc: u8, pub mps_duplicate_flag: bool,
    }
    /// `metadata_temporal_point_info()` payload (AV2 § 5.17.11).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MetadataTemporalPointInfo { pub frame_presentation_time: u32 }
    /// `metadata_decoded_frame_hash()` payload (AV2 § 5.17.12).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MetadataDecodedFrameHash {
        pub hash_type: u8, pub per_plane: bool, pub has_grain: bool, pub is_monochrome: bool,
        pub reserved: u8,
        /// One hash for each plane; empty without `per_plane`.
        pub plane_hashes: Vec<[u8; 16]>,
        /// Hash of all planes together; `None` with `per_plane`.
        pub frame_hash: Option<[u8; 16]>,
    }
    /// `metadata_icc_profile()` payload (AV2 § 5.17.9).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MetadataIccProfile {
        /// Bytes of the profile, which are not kept.
        pub payload_len: usize,
    }
    /// `metadata_user_data_unregistered()` payload (AV2 § 5.17.13).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MetadataUserDataUnregistered {
        pub uuid_iso_iec_11578: [u8; 16],
        /// Bytes after the UUID, which are not kept.
        pub payload_len: usize,
    }
    /// Reserved / unknown / private metadata payload (§ 6.16.1 NOTE).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct MetadataUnknownRaw {
        /// Bytes of the payload, which are not kept.
        pub raw_len: usize,
    }
    /// Per-component banding entry inside `metadata_banding_hints()` (AV2 § 5.17.8).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct BandingComponent {
        pub banding_in_component_present_flag: bool,
        pub max_band_width_minus_4: Option<u8>, pub max_band_step_minus_1: Option<u8>,
    }
    /// `varying_size_band_units_flag` payload of `metadata_banding_hints()` (AV2 § 5.17.8).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct VaryingBandUnits {
        pub band_block_in_luma_samples: u8,
        pub vert_size_in_band_blocks_minus_1: Vec<u8>,
        pub horz_size_in_band_blocks_minus_1: Vec<u8>,
    }
    /// `band_units_information_present_flag` payload of `metadata_banding_hints()` (AV2 § 5.17.8).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct BandUnits {
        pub num_band_units_rows_minus_1: u8, pub num_band_units_cols_minus_1: u8,
        /// Size of each row and column; `None` without `varying_size_band_units_flag`.
        pub varying_size: Option<VaryingBandUnits>,
        /// One flag for each band unit, row by row.
        pub banding_in_band_unit_present: Vec<bool>,
    }
    /// `banding_hints_flag` payload of `metadata_banding_hints()` (AV2 § 5.17.8).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct BandingHintsDetail {
        pub three_color_components_flag: bool,
        /// One entry for luma, or three with `three_color_components_flag`.
        pub components: Vec<BandingComponent>,
        /// `None` without `band_units_information_present_flag`.
        pub band_units: Option<BandUnits>,
    }
    /// `metadata_banding_hints()` payload (AV2 § 5.17.8).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MetadataBandingHints {
        pub coding_banding_present_flag: bool, pub source_banding_present_flag: bool,
        /// `None` without `banding_hints_flag`.
        pub hints: Option<Box<BandingHintsDetail>>,
    }
    /// Parsed `metadata_unit(metadataPayloadSize)` (AV2 § 5.17.1).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MetadataUnit {
        pub metadata_type: MetadataType,
        /// `metadataPayloadSize` in bytes.
        pub payload_size: usize,
        /// Syntax that depends on `metadata_type`.
        pub payload: MetadataPayload,
    }
    /// Parsed `metadata_short_obu(obuPayloadSize)` (AV2 § 5.17.2).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MetadataShortObu {
        pub metadata_is_suffix: bool, pub muh_layer_idc: u8, pub muh_cancel_flag: bool,
        pub muh_persistence_idc: u8, pub metadata_type: MetadataType,
        /// Length of the `metadata_type` code in bytes.
        pub metadata_type_leb128_bytes: u8,
        /// `None` with `muh_cancel_flag`.
        pub unit: Option<MetadataUnit>,
    }
    /// Parsed metadata group unit header plus its `metadata_unit()` (AV2 § 5.17.3).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MetadataGroupUnit {
        pub metadata_type: MetadataType, pub muh_header_size: u8, pub muh_cancel_flag: bool,
        pub muh_payload_size: Option<u32>, pub muh_layer_idc: Option<u8>,
        pub muh_persistence_idc: Option<u8>, pub muh_priority: Option<u8>,
        pub muh_reserved_zero_2bits: Option<u8>, pub muh_xlayer_map: Option<u32>,
        /// One entry for each bit set in `muh_xlayer_map`, or one for a local OBU.
        pub muh_mlayer_maps: Vec<u8>,
        /// Bytes at the end of the unit header, which the parser skips.
        pub header_extension_len: usize,
        /// `None` with `muh_cancel_flag`.
        pub unit: Option<MetadataUnit>,
    }
    /// Parsed `metadata_group_obu()` (AV2 § 5.17.3).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MetadataGroupObu {
        pub metadata_is_suffix: bool, pub metadata_necessity_idc: u8,
        pub metadata_application_id: u8,
        /// Units in bitstream order.
        pub units: Vec<MetadataGroupUnit>,
    }
}
noop_parsers! {
    /// Parses `metadata_short_obu(obuPayloadSize)` (AV2 § 5.17.2).
    parse_metadata_short(obu_payload_size: usize) -> MetadataShortObu => parse_metadata_short_with_reader;
    /// Parses `metadata_group_obu()` (AV2 § 5.17.3).
    parse_metadata_group(obu_xlayer_id: ExtendedLayerId) -> MetadataGroupObu => parse_metadata_group_with_reader;
    /// Parses one `metadata_banding_hints()` payload (AV2 § 5.17.8).
    parse_metadata_banding_hints() -> MetadataBandingHints => parse_banding_hints;
}
fn read_leb128_bytes<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    name: &'static str,
) -> Result<(u32, u8)> {
    let before = sr.byte_offset().get();
    let value = sr.read_leb128(name)?;
    Ok((value, sr.byte_offset().get().saturating_sub(before) as u8))
}
fn metadata_error(reader: &BitReader<'_>, kind: MetadataErrorKind) -> Error {
    Error::InvalidMetadata {
        offset: reader.byte_offset(),
        bit_offset: reader.bit_offset(),
        kind,
    }
}
pub(crate) fn parse_metadata_short_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    obu_payload_size: usize,
) -> Result<MetadataShortObu> {
    sr.in_struct("metadata_short_obu", Some("5.17.2"), |sr| {
        sr_lets! { sr;
            flag metadata_is_suffix, u8(3) muh_layer_idc,
            flag muh_cancel_flag, u8(3) muh_persistence_idc,
        }
        let (type_val, metadata_type_leb128_bytes) = read_leb128_bytes(sr, "metadata_type")?;
        let metadata_type = MetadataType::from_value(type_val);
        let unit = sr.read_if(!muh_cancel_flag, |sr| {
            let sub_sz = obu_payload_size
                .checked_sub(2)
                .and_then(|v| v.checked_sub(usize::from(metadata_type_leb128_bytes)));
            let Some(size) = sub_sz else {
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
pub(crate) fn parse_metadata_group_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    obu_xlayer_id: ExtendedLayerId,
) -> Result<MetadataGroupObu> {
    sr.in_struct("metadata_group_obu", Some("5.17.3"), |sr| {
        sr_lets! { sr;
            flag metadata_is_suffix, u8(2) metadata_necessity_idc, u8(5) metadata_application_id,
        }
        let count_start = sr.rel_bit();
        let (cnt_m1, _) = read_leb128_bytes(sr, "metadata_unit_cnt_minus_1")?;
        if cnt_m1 >= 16383 {
            let err = metadata_error(sr.reader(), MetadataErrorKind::GroupUnitCountTooLarge);
            return sr.fail(count_start, Some("metadata_unit_cnt_minus_1"), err);
        }
        let count = (cnt_m1 + 1) as usize;
        let remaining = (sr.reader().remaining_bits() / 8) as usize;
        if count * MIN_GROUP_UNIT_BYTES > remaining {
            let err = Error::UnexpectedEof {
                offset: sr.byte_offset(),
                needed: count * MIN_GROUP_UNIT_BYTES - remaining,
            };
            return sr.fail(count_start, Some("metadata_unit_cnt_minus_1"), err);
        }
        let units = sr.read_loop_vec("unit", count, |sr, _| {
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
    let (type_val, _) = read_leb128_bytes(sr, "metadata_type")?;
    let metadata_type = MetadataType::from_value(type_val);
    sr_lets! { sr; u8(7) muh_header_size, flag muh_cancel_flag, }
    let mut rem = i32::from(muh_header_size);
    let (mut muh_payload_size, mut muh_layer_idc, mut muh_persistence_idc) = (None, None, None);
    let (mut muh_priority, mut muh_reserved_zero_2bits, mut muh_xlayer_map) = (None, None, None);
    let mut muh_mlayer_maps = Vec::new();
    if !muh_cancel_flag {
        let (psize, pbytes) = read_leb128_bytes(sr, "muh_payload_size")?;
        muh_payload_size = Some(psize);
        rem -= i32::from(pbytes) + 2;
        sr_lets! { sr;
            u8(3) layer_idc = "muh_layer_idc", u8(3) p_idc = "muh_persistence_idc",
            u8(8) prio = "muh_priority", u8(2) res2 = "muh_reserved_zero_2bits",
        }
        (
            muh_layer_idc,
            muh_persistence_idc,
            muh_priority,
            muh_reserved_zero_2bits,
        ) = (Some(layer_idc), Some(p_idc), Some(prio), Some(res2));
        if layer_idc == LAYER_VALUES {
            if obu_xlayer_id.is_global() {
                let xmap = sr.read_bits("muh_xlayer_map", 32)?;
                muh_xlayer_map = Some(xmap);
                muh_mlayer_maps = sr.read_mask_vec("xlayer", xmap, 31, |sr, _| {
                    sr.read_bits_u8("muh_mlayer_map", 8)
                })?;
                rem -= 4 + muh_mlayer_maps.len() as i32;
            } else {
                muh_mlayer_maps.push(sr.read_bits_u8("muh_mlayer_map", 8)?);
                rem -= 1;
            }
        }
    }
    if rem < 0 {
        let err = metadata_error(sr.reader(), MetadataErrorKind::GroupHeaderUnderflow);
        return sr.fail_here(Some("muh_header_size"), err);
    }
    let header_extension_len = rem as usize;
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
            Ok(p) => p,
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
    use MetadataPayload as P;
    Ok(match metadata_type {
        MetadataType::ItutT35 => P::ItutT35(parse_itut_t35(sr, payload_size)?),
        MetadataType::HdrCll => P::HdrCll(sr.in_struct("metadata_hdr_cll", Some("5.17.5"), |sr| {
            sr_lets! { sr; u16(16) max_cll, u16(16) max_fall, }
            Ok(MetadataHdrCll { max_cll, max_fall })
        })?),
        MetadataType::HdrMdcv => P::HdrMdcv(parse_hdr_mdcv(sr)?),
        MetadataType::Timecode => P::Timecode(parse_timecode(sr)?),
        MetadataType::BandingHints => P::BandingHints(parse_banding_hints(sr)?),
        MetadataType::IccProfile => P::IccProfile(sr.in_struct("metadata_icc_profile", Some("5.17.9"), |sr| {
            emit_opaque_bytes(sr, "icc_profile_data_payload_bytes", payload_size);
            Ok(MetadataIccProfile { payload_len: payload_size })
        })?),
        MetadataType::ScanType => P::ScanType(sr.in_struct("metadata_scan_type", Some("5.17.10"), |sr| {
            sr_lets! { sr; u8(5) mps_pic_struct_type, u8(2) mps_source_scan_type_idc, flag mps_duplicate_flag, }
            Ok(MetadataScanType { mps_pic_struct_type, mps_source_scan_type_idc, mps_duplicate_flag })
        })?),
        MetadataType::TemporalPointInfo => P::TemporalPointInfo(sr.in_struct("metadata_temporal_point_info", Some("5.17.11"), |sr| {
            Ok(MetadataTemporalPointInfo { frame_presentation_time: sr.read_leb128("frame_presentation_time")? })
        })?),
        MetadataType::DecodedFrameHash => P::DecodedFrameHash(parse_decoded_frame_hash(sr)?),
        MetadataType::UserDataUnregistered => P::UserDataUnregistered(
            sr.in_struct("metadata_user_data_unregistered", Some("5.17.13"), |sr| {
                let uuid_iso_iec_11578 = read_hash16(sr, "uuid_iso_iec_11578")?;
                let payload_len = payload_size.saturating_sub(16);
                emit_opaque_bytes(sr, "user_data_payload_byte", payload_len);
                Ok(MetadataUserDataUnregistered { uuid_iso_iec_11578, payload_len })
            })?,
        ),
        MetadataType::Reserved(_) => {
            emit_opaque_bytes(sr, "metadata_unit_remaining_bit", payload_size);
            P::UnknownRaw(MetadataUnknownRaw { raw_len: payload_size })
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
fn parse_hdr_mdcv<O: SyntaxObserver>(sr: &mut SyntaxReader<'_, '_, O>) -> Result<MetadataHdrMdcv> {
    sr.in_struct("metadata_hdr_mdcv", Some("5.17.6"), |sr| {
        let (mut primary_chromaticity_x, mut primary_chromaticity_y) = ([0u16; 3], [0u16; 3]);
        for i in 0..3 {
            sr.in_loop_item("i", i, |sr| {
                sr_lets! { sr; u16(16) x = "primary_chromaticity_x", u16(16) y = "primary_chromaticity_y", }
                (primary_chromaticity_x[i], primary_chromaticity_y[i]) = (x, y);
                Ok(())
            })?;
        }
        sr_lets! { sr;
            u16(16) white_point_chromaticity_x, u16(16) white_point_chromaticity_y,
            bits(32) luminance_max, bits(32) luminance_min,
        }
        Ok(MetadataHdrMdcv {
            primary_chromaticity_x, primary_chromaticity_y, white_point_chromaticity_x,
            white_point_chromaticity_y, luminance_max, luminance_min,
        })
    })
}
fn parse_itut_t35<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    payload_size: usize,
) -> Result<MetadataItutT35> {
    sr.in_struct("metadata_itut_t35", Some("5.17.4"), |sr| {
        let itu_t_t35_country_code = sr.read_bits_u8("itu_t_t35_country_code", 8)?;
        let ext = sr.read_opt_bits_u8(
            itu_t_t35_country_code == 0xFF,
            "itu_t_t35_country_code_extension_byte",
            8,
            "itu_t_t35_country_code != 0xFF",
        )?;
        let payload_len = payload_size.saturating_sub(1 + usize::from(ext.is_some()));
        emit_opaque_bytes(sr, "itu_t_t35_payload_bytes", payload_len);
        Ok(MetadataItutT35 {
            itu_t_t35_country_code,
            itu_t_t35_country_code_extension_byte: ext,
            payload_len,
        })
    })
}
fn parse_timecode<O: SyntaxObserver>(sr: &mut SyntaxReader<'_, '_, O>) -> Result<MetadataTimecode> {
    sr.in_struct("metadata_timecode", Some("5.17.7"), |sr| {
        sr_lets! { sr;
            u8(5) counting_type, flag full_timestamp_flag, flag discontinuity_flag,
            flag cnt_dropped_flag, u16(9) n_frames,
        }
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
fn parse_decoded_frame_hash<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<MetadataDecodedFrameHash> {
    sr.in_struct("metadata_decoded_frame_hash", Some("5.17.12"), |sr| {
        sr_lets! { sr;
            u8(4) hash_type, flag per_plane, flag has_grain, flag is_monochrome,
            u8(1) reserved,
        }
        let (plane_hashes, frame_hash) = if per_plane {
            let n = if is_monochrome { 1 } else { 3 };
            (
                sr.read_loop_vec("plane", n, |sr, _| read_hash16(sr, "plane_hash"))?,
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
fn parse_banding_hints<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<MetadataBandingHints> {
    sr.in_struct("metadata_banding_hints", Some("5.17.8"), |sr| {
        sr_lets! { sr; flag coding_banding_present_flag, flag source_banding_present_flag, }
        let has_hints = coding_banding_present_flag && sr.read_flag("banding_hints_flag")?;
        let hints = sr.read_if(has_hints, |sr| parse_banding_hints_detail(sr).map(Box::new))?;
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
    let three = sr.read_flag("three_color_components_flag")?;
    let components = sr.read_loop_vec("component", if three { 3 } else { 1 }, |sr, _| {
        let present = sr.read_flag("banding_in_component_present_flag")?;
        let (w, s) = if present {
            sr_lets! { sr; u8(6) w = "max_band_width_minus_4", u8(4) s = "max_band_step_minus_1", }
            (Some(w), Some(s))
        } else {
            sr.absents(
                "!banding_in_component_present_flag",
                &["max_band_width_minus_4", "max_band_step_minus_1"],
            );
            (None, None)
        };
        Ok(BandingComponent {
            banding_in_component_present_flag: present,
            max_band_width_minus_4: w,
            max_band_step_minus_1: s,
        })
    })?;
    let band_units_present = sr.read_flag("band_units_information_present_flag")?;
    let band_units = sr.read_if(band_units_present, parse_band_units)?;
    Ok(BandingHintsDetail {
        three_color_components_flag: three,
        components,
        band_units,
    })
}
fn parse_band_units<O: SyntaxObserver>(sr: &mut SyntaxReader<'_, '_, O>) -> Result<BandUnits> {
    sr_lets! { sr;
        u8(5) r_m1 = "num_band_units_rows_minus_1", u8(5) c_m1 = "num_band_units_cols_minus_1",
        flag varying = "varying_size_band_units_flag",
    }
    let (rows, cols) = (usize::from(r_m1) + 1, usize::from(c_m1) + 1);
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
    let mut present = Vec::with_capacity(rows * cols);
    for r in 0..rows {
        sr.in_loop_item("row", r, |sr| {
            for c in 0..cols {
                let flag = sr.in_loop_item("col", c, |sr| {
                    sr.read_flag("banding_in_band_unit_present_flag")
                })?;
                present.push(flag);
            }
            Ok(())
        })?;
    }
    Ok(BandUnits {
        num_band_units_rows_minus_1: r_m1,
        num_band_units_cols_minus_1: c_m1,
        varying_size,
        banding_in_band_unit_present: present,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_bits::{bits_bytes, reader_at_zero, tbits};
    use crate::types::GLOBAL_XLAYER_ID;
    fn parse_short(p: &[u8]) -> MetadataShortObu {
        parse_metadata_short(&mut reader_at_zero(p), p.len()).unwrap()
    }
    fn short_unit(ty: u8, unit: &[u8]) -> MetadataUnit {
        let mut p = vec![0x00, ty];
        p.extend_from_slice(unit);
        p.push(0x80);
        parse_short(&p).unit.unwrap()
    }
    #[test]
    fn short_metadata_payload_types_and_errors() {
        let hdr = parse_short(&[0b1010_1011, 0x04, 0x80]);
        assert_eq!(
            (
                hdr.metadata_is_suffix,
                hdr.muh_layer_idc,
                hdr.muh_cancel_flag,
                hdr.muh_persistence_idc,
                hdr.metadata_type,
                hdr.metadata_type_leb128_bytes,
                hdr.unit.is_none()
            ),
            (true, 2, true, 3, MetadataType::Timecode, 1, true),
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
        let mut mdcv_b: Vec<u8> = [10u16, 20, 30, 40, 50, 60, 70, 80]
            .into_iter()
            .flat_map(u16::to_be_bytes)
            .collect();
        mdcv_b.extend_from_slice(&1_000_000u32.to_be_bytes());
        mdcv_b.extend_from_slice(&5u32.to_be_bytes());
        let MetadataPayload::HdrMdcv(mdcv) = short_unit(2, &mdcv_b).payload else {
            panic!()
        };
        assert_eq!(
            (
                mdcv.primary_chromaticity_x,
                mdcv.primary_chromaticity_y,
                mdcv.white_point_chromaticity_x,
                mdcv.white_point_chromaticity_y,
                mdcv.luminance_max,
                mdcv.luminance_min
            ),
            ([10, 30, 50], [20, 40, 60], 70, 80, 1_000_000, 5)
        );
        for (raw, cc, ext, len) in [
            (&[0x01u8, 0xAA, 0xBB, 0xCC][..], 0x01, None, 3),
            (&[0xFF, 0x42, 0xAA, 0xBB][..], 0xFF, Some(0x42), 2),
        ] {
            let MetadataPayload::ItutT35(t35) = short_unit(3, raw).payload else {
                panic!()
            };
            assert_eq!(
                (
                    t35.itu_t_t35_country_code,
                    t35.itu_t_t35_country_code_extension_byte,
                    t35.payload_len
                ),
                (cc, ext, len)
            );
        }
        let tc_full = bits_bytes(
            |b| tbits! { b; f(0, 5), raw("100"), f(7, 9), f(59, 6), f(58, 6), f(23, 5), f(0, 5) },
        );
        let MetadataPayload::Timecode(tc1) = short_unit(4, &tc_full).payload else {
            panic!()
        };
        assert_eq!(
            (
                tc1.full_timestamp_flag,
                tc1.n_frames,
                tc1.seconds_value,
                tc1.minutes_value,
                tc1.hours_value,
                tc1.time_offset_length,
                tc1.time_offset_value
            ),
            (true, 7, Some(59), Some(58), Some(23), 0, None)
        );
        let tc_part = bits_bytes(
            |b| tbits! { b; f(1, 5), raw("000"), f(0, 9), bit(1), f(30, 6), bit(0), f(4, 5), f(0b1010, 4) },
        );
        let MetadataPayload::Timecode(tc2) = short_unit(4, &tc_part).payload else {
            panic!()
        };
        assert_eq!(
            (
                tc2.full_timestamp_flag,
                tc2.seconds_value,
                tc2.minutes_value,
                tc2.hours_value,
                tc2.time_offset_length,
                tc2.time_offset_value
            ),
            (false, Some(30), None, None, 4, Some(0b1010))
        );
        let MetadataPayload::ScanType(scan) = short_unit(8, &[0x63]).payload else {
            panic!()
        };
        assert_eq!(
            (
                scan.mps_pic_struct_type,
                scan.mps_source_scan_type_idc,
                scan.mps_duplicate_flag
            ),
            (12, 1, true)
        );
        let MetadataPayload::TemporalPointInfo(tpi) = short_unit(9, &[0xAC, 0x02, 0x00]).payload
        else {
            panic!()
        };
        assert_eq!(tpi.frame_presentation_time, 300);
        let mut per_plane = vec![0b0000_1000u8];
        for plane in 0..3u8 {
            per_plane.extend_from_slice(&[plane; 16]);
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
        let mut udu_b = vec![0u8; 16];
        udu_b.extend_from_slice(&[0xCD; 5]);
        let MetadataPayload::UserDataUnregistered(udu) = short_unit(10, &udu_b).payload else {
            panic!()
        };
        assert_eq!((udu.uuid_iso_iec_11578, udu.payload_len), ([0u8; 16], 5));
        let MetadataPayload::BandingHints(bh1) =
            short_unit(6, &bits_bytes(|b| b.raw("100"))).payload
        else {
            panic!()
        };
        assert_eq!(
            (
                bh1.coding_banding_present_flag,
                bh1.source_banding_present_flag,
                bh1.hints.is_none()
            ),
            (true, false, true)
        );
        let bh2_bits = bits_bytes(
            |b| tbits! { b; raw("10101"), f(5, 6), f(2, 4), bit(1), f(1, 5), f(0, 5), raw("010") },
        );
        let MetadataPayload::BandingHints(bh2) = short_unit(6, &bh2_bits).payload else {
            panic!()
        };
        let det = bh2.hints.unwrap();
        let bu = det.band_units.unwrap();
        assert_eq!(
            (
                det.components.len(),
                det.components[0].max_band_width_minus_4,
                bu.num_band_units_rows_minus_1,
                bu.num_band_units_cols_minus_1,
                bu.banding_in_band_unit_present
            ),
            (1, Some(5), 1, 0, vec![true, false])
        );
        for (ty, raw, len) in [(0, &[0xDEu8, 0xAD, 0xBE][..], 3), (100, &[0, 0][..], 2)] {
            let unit = short_unit(ty, raw);
            assert_eq!(
                (unit.metadata_type, unit.payload),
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
        for val in (0u32..=12).chain([1000]) {
            assert_eq!(MetadataType::from_value(val).value(), val);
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
            assert!(
                matches!(parse_metadata_group(&mut reader_at_zero(bad), ExtendedLayerId::from_bits(0)), Err(Error::InvalidMetadata { kind, .. }) if kind == exp)
            );
        }
        assert!(matches!(
            parse_metadata_group(&mut reader_at_zero(&[]), ExtendedLayerId::from_bits(0)),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            parse_metadata_group(
                &mut reader_at_zero(&[0x00, 0xFE, 0x7F, 4, 1, 0x80]),
                ExtendedLayerId::from_bits(0)
            ),
            Err(Error::UnexpectedEof { needed: 32_763, .. })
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
