// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 layer configuration record OBU syntax model (AV2 v1.0.0 § 5.8).

use crate::bitio::BitReader;
use crate::error::{Error, LayerConfigRecordErrorKind, Result};
use crate::headers::sequence::{CroppingWindow, ProfileIdc};
use crate::syntax::{SyntaxDescriptor, SyntaxObserver, SyntaxReader, SyntaxValue};
use crate::types::ExtendedLayerId;

const MAX_NUM_TLAYERS: u32 = 4;
const AUX_LAYER: u8 = 1;
const VIEW_EXPLICIT: u8 = 4;

/// Parsed `layer_config_record_obu()` syntax (AV2 v1.0.0 § 5.8): a global record (`obu_xlayer_id == GLOBAL_XLAYER_ID`) or a per-extended-layer local record.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LayerConfigurationRecord {
    /// `lcr_global_info()` (AV2 § 5.8.1), parsed when `obu_xlayer_id == GLOBAL_XLAYER_ID`.
    Global(LcrGlobalInfo),
    /// `lcr_local_info(obu_xlayer_id)` (AV2 § 5.8.2), parsed otherwise.
    Local(LcrLocalInfo),
}

impl LayerConfigurationRecord {
    /// Returns `true` if any reserved-zero field of the record carries a non-zero value (AV2 § 6.8: these `shall be equal to 0`, and decoders ignore the value).
    #[must_use]
    pub fn has_nonzero_reserved_bits(&self) -> bool {
        match self {
            Self::Global(info) => info.has_nonzero_reserved_bits(),
            Self::Local(info) => info.has_nonzero_reserved_bits(),
        }
    }
}

/// `lcr_global_info()` (AV2 v1.0.0 § 5.8.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LcrGlobalInfo {
    /// `lcr_global_config_record_id` (`f(3)`); the global LCR id (conformance: 1..7).
    pub global_config_record_id: u8,
    /// `lcr_xlayer_map` (`f(31)`): bitmap of extended layers associated with this global LCR.
    pub xlayer_map: u32,
    /// `lcr_aggregate_info_present_flag`.
    pub aggregate_info_present: bool,
    /// `lcr_seq_profile_tier_level_info_present_flag`.
    pub seq_ptl_info_present: bool,
    /// `lcr_global_payload_present_flag`.
    pub global_payload_present: bool,
    /// `lcr_dependent_xlayers_flag` (conformance: must be 0).
    pub dependent_xlayers_flag: bool,
    /// `lcr_global_atlas_id_present_flag`.
    pub global_atlas_id_present: bool,
    /// `lcr_global_purpose_id` (`f(7)`).
    pub global_purpose_id: u8,
    /// `lcr_doh_constraint_flag`.
    pub doh_constraint_flag: bool,
    /// `lcr_enforce_tile_alignment_flag`.
    pub enforce_tile_alignment_flag: bool,
    /// `lcr_global_atlas_id` (`f(3)`), present only when [`Self::global_atlas_id_present`].
    pub global_atlas_id: Option<u8>,
    /// `lcr_global_reserved_zero_3bits` (`f(3)`); `0` when an atlas id was coded instead.
    pub reserved_zero_3bits: u8,
    /// `lcr_global_reserved_zero_5bits` (`f(5)`).
    pub reserved_zero_5bits: u8,
    /// `lcr_aggregate_info()` (AV2 § 5.8.3), present when [`Self::aggregate_info_present`].
    pub aggregate_info: Option<crate::headers::AggregateInfo>,
    /// `lcr_seq_profile_tier_level_info()` per xlayer in [`Self::xlayer_map`], present when [`Self::seq_ptl_info_present`].
    pub seq_ptl_infos: Vec<LcrSeqProfileTierLevelInfo>,
    /// `lcr_global_payload()` per xlayer in [`Self::xlayer_map`], present when [`Self::global_payload_present`].
    pub payloads: Vec<LcrGlobalPayload>,
}

impl LcrGlobalInfo {
    /// Returns `true` if any reserved-zero field is non-zero (AV2 § 6.8.2 / § 6.8.5).
    #[must_use]
    pub fn has_nonzero_reserved_bits(&self) -> bool {
        self.reserved_zero_3bits != 0
            || self.reserved_zero_5bits != 0
            || self.seq_ptl_infos.iter().any(|p| p.reserved_2bits != 0)
    }
}

/// `lcr_local_info(xlayerId)` (AV2 v1.0.0 § 5.8.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LcrLocalInfo {
    /// `obu_xlayer_id` of the OBU carrying this local record.
    pub xlayer_id: u8,
    /// `lcr_global_id[xlayerId]` (`f(3)`): the global LCR id this local record refers to, or `0` for none.
    pub global_id: u8,
    /// `lcr_local_id[xlayerId]` (`f(3)`): the local LCR id (conformance: non-zero).
    pub local_id: u8,
    /// `lcr_profile_tier_level_info_present_flag[xlayerId]`.
    pub profile_tier_level_info_present: bool,
    /// `lcr_local_atlas_id_present_flag[xlayerId]`.
    pub local_atlas_id_present: bool,
    /// `lcr_seq_profile_tier_level_info(xlayerId)` (AV2 § 5.8.4), present when [`Self::profile_tier_level_info_present`].
    pub seq_ptl_info: Option<LcrSeqProfileTierLevelInfo>,
    /// `lcr_local_atlas_id[xlayerId]` (`f(3)`), present when [`Self::local_atlas_id_present`].
    pub local_atlas_id: Option<u8>,
    /// `lcr_local_reserved_zero_3bits[xlayerId]` (`f(3)`); `0` when an atlas id was coded instead.
    pub reserved_zero_3bits: u8,
    /// `lcr_local_reserved_zero_5bits[xlayerId]` (`f(5)`).
    pub reserved_zero_5bits: u8,
    /// `lcr_xlayer_info(0, xlayerId)` (AV2 § 5.8.6).
    pub xlayer_info: LcrXlayerInfo,
}

impl LcrLocalInfo {
    /// Returns `true` if any reserved-zero field is non-zero (AV2 § 6.8.3 / § 6.8.5).
    #[must_use]
    pub fn has_nonzero_reserved_bits(&self) -> bool {
        self.reserved_zero_3bits != 0
            || self.reserved_zero_5bits != 0
            || self
                .seq_ptl_info
                .as_ref()
                .is_some_and(|p| p.reserved_2bits != 0)
    }
}

/// `lcr_seq_profile_tier_level_info(i)` (AV2 v1.0.0 § 5.8.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LcrSeqProfileTierLevelInfo {
    /// The `i` / `xId` argument: which xlayer this PTL describes.
    pub xlayer_id: u8,
    /// `lcr_seq_profile_idc[i]` (`f(5)`; Annex A Table A.1 value space).
    pub seq_profile_idc: ProfileIdc,
    /// `lcr_max_level_idx[i]` (`f(5)`).
    pub max_level_idx: u8,
    /// `lcr_tier_flag[i]` (`f(1)`).
    pub tier_flag: bool,
    /// `lcr_max_mlayer_count[i]` (`f(3)`).
    pub max_mlayer_count: u8,
    /// `lsptli_reserved_2bits` (`f(2)`; conformance: must be 0).
    pub reserved_2bits: u8,
}

/// `lcr_global_payload(n, sz)` (AV2 v1.0.0 § 5.8.5).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LcrGlobalPayload {
    /// `n`: the xlayer id this payload describes.
    pub xlayer_id: u8,
    /// `sz`: `lcr_data_size[i]` (`leb128()`), the payload size in bytes.
    pub data_size: u32,
    /// `lcr_num_dependent_xlayer_map[n]` (`f(n)`), present only when `lcr_dependent_xlayers_flag && n > 0`.
    pub num_dependent_xlayer_map: Option<u32>,
    /// `lcr_xlayer_info(1, n)` (AV2 § 5.8.6).
    pub xlayer_info: LcrXlayerInfo,
    /// Number of trailing `lcr_remaining_payload_bit` bits consumed to fill `sz * 8`.
    pub remaining_payload_bits: u64,
}

/// `lcr_xlayer_info(isGlobal, xId)` (AV2 v1.0.0 § 5.8.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LcrXlayerInfo {
    /// `lcr_rep_info(isGlobal, xId)` (AV2 § 5.8.7), present when its flag is set.
    pub rep_info: Option<LcrRepInfo>,
    /// `lcr_xlayer_purpose_id[isGlobal][xId]` (`f(7)`), present when its flag is set.
    pub purpose_id: Option<u8>,
    /// `lcr_xlayer_color_info(isGlobal, xId)` (AV2 § 5.8.9), present when its flag is set.
    pub color_info: Option<LcrXlayerColorInfo>,
    /// `lcr_embedded_layer_info(isGlobal, xId)` (AV2 § 5.8.8), present when its flag is set.
    pub embedded_layer_info: Option<LcrEmbeddedLayerInfo>,
    /// The else-branch atlas reference, present only when `isGlobal && lcr_global_atlas_id_present_flag` and no embedded-layer info.
    pub xlayer_atlas: Option<LcrXlayerAtlasRef>,
}

/// `lcr_rep_info(isGlobal, xId)` (AV2 v1.0.0 § 5.8.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct LcrRepInfo {
    /// `lcr_max_pic_width[isGlobal][xId]` (`uvlc()`).
    pub max_pic_width: u32,
    /// `lcr_max_pic_height[isGlobal][xId]` (`uvlc()`).
    pub max_pic_height: u32,
    /// `lcr_bit_depth_idc` / `lcr_chroma_format_idc`, present when `lcr_format_info_present_flag`.
    pub format_info: Option<LcrFormatInfo>,
    /// `lcr_cropping_win_*_offset`, present when `lcr_cropping_window_present_flag`.
    pub cropping_window: Option<CroppingWindow>,
}

/// `lcr_format_info` fields of `lcr_rep_info()` (AV2 v1.0.0 § 5.8.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LcrFormatInfo {
    /// `lcr_bit_depth_idc[isGlobal][xId]` (`uvlc()`).
    pub bit_depth_idc: u32,
    /// `lcr_chroma_format_idc[isGlobal][xId]` (`uvlc()`).
    pub chroma_format_idc: u32,
}

/// `lcr_xlayer_color_info(isGlobal, xId)` (AV2 v1.0.0 § 5.8.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct LcrXlayerColorInfo {
    /// `layer_color_description_idc[isGlobal][xId]` (`rg(2)`).
    pub color_description_idc: u32,
    /// `(layer_color_primaries, layer_transfer_characteristics, layer_matrix_coefficients)` (`f(8)` each), present only when `layer_color_description_idc == 0`.
    pub primaries: Option<(u8, u8, u8)>,
    /// `layer_full_range_flag` (`f(1)`).
    pub full_range_flag: bool,
}

/// The else-branch atlas reference of `lcr_xlayer_info()` (AV2 v1.0.0 § 5.8.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LcrXlayerAtlasRef {
    /// `lcr_xlayer_atlas_segment_id[xId]` (`f(8)`).
    pub atlas_segment_id: u8,
    /// `lcr_xlayer_priority_order[xId]` (`f(8)`).
    pub priority_order: u8,
    /// `lcr_xlayer_rendering_method[xId]` (`f(8)`).
    pub rendering_method: u8,
}

/// `lcr_embedded_layer_info(isGlobal, xId)` (AV2 v1.0.0 § 5.8.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LcrEmbeddedLayerInfo {
    /// `lcr_mlayer_map[isGlobal][xId]` (`f(8)`): bitmap selecting the embedded layers.
    pub mlayer_map: u8,
    /// One [`LcrEmbeddedLayer`] per set bit of [`Self::mlayer_map`].
    pub layers: Vec<LcrEmbeddedLayer>,
}

/// One embedded layer (a set bit `j` of `lcr_mlayer_map`) of `lcr_embedded_layer_info()` (AV2 v1.0.0 § 5.8.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LcrEmbeddedLayer {
    /// The bit index `j` (the `obu_mlayer_id`) this layer describes.
    pub mlayer_index: u8,
    /// `lcr_tlayer_map[isGlobal][xId][j]` (`f(MAX_NUM_TLAYERS)`).
    pub tlayer_map: u8,
    /// `lcr_layer_atlas_segment_id[isGlobal][xId][j]` (`f(8)`), present when an atlas is associated.
    pub atlas_segment_id: Option<u8>,
    /// `lcr_priority_order[isGlobal][xId][j]` (`f(8)`), present with the atlas id.
    pub priority_order: Option<u8>,
    /// `lcr_rendering_method[isGlobal][xId][j]` (`f(8)`), present with the atlas id.
    pub rendering_method: Option<u8>,
    /// `lcr_layer_type[isGlobal][xId][j]` (`f(8)`).
    pub layer_type: u8,
    /// `lcr_auxiliary_type[isGlobal][xId][j]` (`f(8)`), present when `lcr_layer_type == AUX_LAYER`.
    pub auxiliary_type: Option<u8>,
    /// `lcr_view_type[isGlobal][xId][j]` (`f(8)`).
    pub view_type: u8,
    /// `lcr_view_id[isGlobal][xId][j]` (`f(8)`), present when `lcr_view_type == VIEW_EXPLICIT`.
    pub view_id: Option<u8>,
    /// `lcr_dependent_layer_map[isGlobal][xId][j]` (`f(j)`), present when `j > 0`.
    pub dependent_layer_map: Option<u32>,
    /// `lcr_same_sh_max_resolution_flag[isGlobal][xId][j]` (`f(1)`).
    pub same_sh_max_resolution_flag: bool,
    /// `lcr_max_expected_width[isGlobal][xId][j]` (`uvlc()`), present when the flag is clear.
    pub max_expected_width: Option<u32>,
    /// `lcr_max_expected_height[isGlobal][xId][j]` (`uvlc()`), present when the flag is clear.
    pub max_expected_height: Option<u32>,
}

/// Parses `layer_config_record_obu()` (AV2 v1.0.0 § 5.8) for an OBU whose header carries `xlayer_id`.
///
/// # Errors
/// Returns descriptor errors (`uvlc`/`rg`/`leb128`), [`Error::InvalidByteAlignment`] for non-zero alignment bits, [`Error::InvalidLayerConfigRecord`] if a global payload's parsed content exceeds its declared size, or [`Error::UnexpectedEof`] if the payload ends mid-field.
pub fn parse_layer_config_record(
    reader: &mut BitReader<'_>,
    xlayer_id: ExtendedLayerId,
) -> Result<LayerConfigurationRecord> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_layer_config_record_with_reader(sr, xlayer_id)
    })
}

pub(crate) fn parse_layer_config_record_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    xlayer_id: ExtendedLayerId,
) -> Result<LayerConfigurationRecord> {
    sr.in_struct("layer_config_record_obu", Some("5.8"), |sr| {
        if xlayer_id.is_global() {
            Ok(LayerConfigurationRecord::Global(parse_lcr_global_info(sr)?))
        } else {
            Ok(LayerConfigurationRecord::Local(parse_lcr_local_info(
                sr, xlayer_id,
            )?))
        }
    })
}

fn read_atlas_or_reserved_3bits<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    present: bool,
    atlas_name: &'static str,
    absent_reason: &'static str,
    reserved_name: &'static str,
) -> Result<(Option<u8>, u8)> {
    if present {
        Ok((Some(sr.read_bits_u8(atlas_name, 3)?), 0))
    } else {
        sr.absent(atlas_name, absent_reason);
        Ok((None, sr.read_bits_u8(reserved_name, 3)?))
    }
}

fn parse_lcr_global_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<LcrGlobalInfo> {
    sr.in_struct("lcr_global_info", Some("5.8.1"), |sr| {
        let global_config_record_id = sr.read_bits_u8("lcr_global_config_record_id", 3)?;
        let xlayer_map = sr.read_bits("lcr_xlayer_map", 31)?;
        let aggregate_info_present = sr.read_flag("lcr_aggregate_info_present_flag")?;
        let seq_ptl_info_present = sr.read_flag("lcr_seq_profile_tier_level_info_present_flag")?;
        let global_payload_present = sr.read_flag("lcr_global_payload_present_flag")?;
        let dependent_xlayers_flag = sr.read_flag("lcr_dependent_xlayers_flag")?;
        let global_atlas_id_present = sr.read_flag("lcr_global_atlas_id_present_flag")?;
        let global_purpose_id = sr.read_bits_u8("lcr_global_purpose_id", 7)?;
        let doh_constraint_flag = sr.read_flag("lcr_doh_constraint_flag")?;
        let enforce_tile_alignment_flag = sr.read_flag("lcr_enforce_tile_alignment_flag")?;
        let (global_atlas_id, reserved_zero_3bits) = read_atlas_or_reserved_3bits(
            sr,
            global_atlas_id_present,
            "lcr_global_atlas_id",
            "!lcr_global_atlas_id_present_flag",
            "lcr_global_reserved_zero_3bits",
        )?;
        let reserved_zero_5bits = sr.read_bits_u8("lcr_global_reserved_zero_5bits", 5)?;
        let aggregate_info = sr.read_if(aggregate_info_present, parse_lcr_aggregate_info)?;
        let seq_ptl_infos = if seq_ptl_info_present {
            sr.read_mask_vec(
                "xlayer",
                xlayer_map,
                31,
                parse_lcr_seq_profile_tier_level_info,
            )?
        } else {
            Vec::new()
        };
        let payloads = if global_payload_present {
            sr.read_mask_vec("xlayer", xlayer_map, 31, |sr, xlayer| {
                let data_size = sr.read_leb128("lcr_data_size")?;
                parse_lcr_global_payload(
                    sr,
                    xlayer,
                    data_size,
                    dependent_xlayers_flag,
                    global_atlas_id_present,
                )
            })?
        } else {
            Vec::new()
        };
        Ok(LcrGlobalInfo {
            global_config_record_id,
            xlayer_map,
            aggregate_info_present,
            seq_ptl_info_present,
            global_payload_present,
            dependent_xlayers_flag,
            global_atlas_id_present,
            global_purpose_id,
            doh_constraint_flag,
            enforce_tile_alignment_flag,
            global_atlas_id,
            reserved_zero_3bits,
            reserved_zero_5bits,
            aggregate_info,
            seq_ptl_infos,
            payloads,
        })
    })
}

fn parse_lcr_local_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    xlayer_id: ExtendedLayerId,
) -> Result<LcrLocalInfo> {
    sr.in_struct("lcr_local_info", Some("5.8.2"), |sr| {
        let global_id = sr.read_bits_u8("lcr_global_id", 3)?;
        let local_id = sr.read_bits_u8("lcr_local_id", 3)?;
        let profile_tier_level_info_present =
            sr.read_flag("lcr_profile_tier_level_info_present_flag")?;
        let local_atlas_id_present = sr.read_flag("lcr_local_atlas_id_present_flag")?;
        let seq_ptl_info = sr.read_if(profile_tier_level_info_present, |sr| {
            parse_lcr_seq_profile_tier_level_info(sr, xlayer_id.get())
        })?;
        let (local_atlas_id, reserved_zero_3bits) = read_atlas_or_reserved_3bits(
            sr,
            local_atlas_id_present,
            "lcr_local_atlas_id",
            "!lcr_local_atlas_id_present_flag",
            "lcr_local_reserved_zero_3bits",
        )?;
        let reserved_zero_5bits = sr.read_bits_u8("lcr_local_reserved_zero_5bits", 5)?;
        let xlayer_info = parse_lcr_xlayer_info(sr, false, local_atlas_id_present)?;
        Ok(LcrLocalInfo {
            xlayer_id: xlayer_id.get(),
            global_id,
            local_id,
            profile_tier_level_info_present,
            local_atlas_id_present,
            seq_ptl_info,
            local_atlas_id,
            reserved_zero_3bits,
            reserved_zero_5bits,
            xlayer_info,
        })
    })
}

const LCR_AGG_FIELDS: [&str; 4] = [
    "lcr_config_idc",
    "lcr_aggregate_level_idx",
    "lcr_max_tier_flag",
    "lcr_max_interop",
];

const LCR_PTL_FIELDS: [&str; 5] = [
    "lcr_seq_profile_idc",
    "lcr_max_level_idx",
    "lcr_tier_flag",
    "lcr_max_mlayer_count",
    "lcr_ptl_reserved_2bits",
];

fn parse_lcr_aggregate_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<crate::headers::AggregateInfo> {
    crate::headers::parse_aggregate_info_fields(sr, "lcr_aggregate_info", "5.8.3", LCR_AGG_FIELDS)
}

fn parse_lcr_seq_profile_tier_level_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    xlayer_id: u8,
) -> Result<LcrSeqProfileTierLevelInfo> {
    let ptl = crate::headers::parse_seq_ptl_fields(
        sr,
        "lcr_seq_profile_tier_level_info",
        "5.8.4",
        LCR_PTL_FIELDS,
    )?;
    Ok(LcrSeqProfileTierLevelInfo {
        xlayer_id,
        seq_profile_idc: ptl.seq_profile_idc,
        max_level_idx: ptl.level_idx,
        tier_flag: ptl.tier_flag,
        max_mlayer_count: ptl.mlayer_count,
        reserved_2bits: ptl.reserved_2bits,
    })
}

fn parse_lcr_global_payload<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    xlayer_id: u8,
    data_size: u32,
    dependent_xlayers_flag: bool,
    global_atlas_id_present: bool,
) -> Result<LcrGlobalPayload> {
    sr.in_struct("lcr_global_payload", Some("5.8.5"), |sr| {
        let start_bits = sr.consumed_bits();
        let num_dependent_xlayer_map = sr
            .read_if(dependent_xlayers_flag && xlayer_id > 0, |sr| {
                sr.read_bits("lcr_num_dependent_xlayer_map", u32::from(xlayer_id))
            })?;
        let xlayer_info = parse_lcr_xlayer_info(sr, true, global_atlas_id_present)?;
        let parsed_bits = sr.consumed_bits().saturating_sub(start_bits);
        let total_bits = u64::from(data_size).saturating_mul(8);
        if parsed_bits > total_bits {
            let err = Error::InvalidLayerConfigRecord {
                offset: sr.byte_offset(),
                bit_offset: sr.bit_offset(),
                kind: LayerConfigRecordErrorKind::PayloadSizeOverflow,
            };
            return sr.fail_here(None, err);
        }
        let remaining_payload_bits = total_bits - parsed_bits;
        if remaining_payload_bits > sr.remaining_bits() {
            let deficit = remaining_payload_bits - sr.remaining_bits();
            let err = Error::UnexpectedEof {
                offset: sr.byte_offset(),
                needed: usize::try_from(deficit.div_ceil(8)).unwrap_or(usize::MAX),
            };
            return sr.fail_here(Some("lcr_remaining_payload_bit"), err);
        }
        if remaining_payload_bits > 0 {
            let rem_start = sr.rel_bit();
            let mut left = remaining_payload_bits;
            while left > 0 {
                let step = u32::try_from(left.min(32)).unwrap_or(32);
                sr.reader_mut().read_bits(step)?;
                left -= u64::from(step);
            }
            sr.emit_read(
                "lcr_remaining_payload_bit",
                SyntaxDescriptor::F(u32::try_from(remaining_payload_bits).unwrap_or(u32::MAX)),
                SyntaxValue::Unsigned(0),
                rem_start,
            );
        }
        Ok(LcrGlobalPayload {
            xlayer_id,
            data_size,
            num_dependent_xlayer_map,
            xlayer_info,
            remaining_payload_bits,
        })
    })
}

fn parse_lcr_xlayer_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    is_global: bool,
    atlas_segment_present: bool,
) -> Result<LcrXlayerInfo> {
    sr.in_struct("lcr_xlayer_info", Some("5.8.6"), |sr| {
        let rep_info_present = sr.read_flag("lcr_rep_info_present_flag")?;
        let xlayer_purpose_present = sr.read_flag("lcr_xlayer_purpose_present_flag")?;
        let xlayer_color_info_present = sr.read_flag("lcr_xlayer_color_info_present_flag")?;
        let embedded_layer_info_present = sr.read_flag("lcr_embedded_layer_info_present_flag")?;
        let rep_info = sr.read_if(rep_info_present, parse_lcr_rep_info)?;
        let purpose_id = sr.read_opt_bits_u8(
            xlayer_purpose_present,
            "lcr_purpose_id",
            7,
            "!lcr_xlayer_purpose_present_flag",
        )?;
        let color_info = sr.read_if(xlayer_color_info_present, parse_lcr_xlayer_color_info)?;
        sr.byte_align_zero()?;
        let (embedded_layer_info, xlayer_atlas) = if embedded_layer_info_present {
            (
                Some(parse_lcr_embedded_layer_info(sr, atlas_segment_present)?),
                None,
            )
        } else if is_global && atlas_segment_present {
            let atlas = LcrXlayerAtlasRef {
                atlas_segment_id: sr.read_bits_u8("lcr_atlas_segment_id", 8)?,
                priority_order: sr.read_bits_u8("lcr_priority_order", 8)?,
                rendering_method: sr.read_bits_u8("lcr_rendering_method", 8)?,
            };
            (None, Some(atlas))
        } else {
            (None, None)
        };
        Ok(LcrXlayerInfo {
            rep_info,
            purpose_id,
            color_info,
            embedded_layer_info,
            xlayer_atlas,
        })
    })
}

fn parse_lcr_rep_info<O: SyntaxObserver>(sr: &mut SyntaxReader<'_, '_, O>) -> Result<LcrRepInfo> {
    sr.in_struct("lcr_rep_info", Some("5.8.7"), |sr| {
        let max_pic_width = sr.read_uvlc("lcr_max_pic_width")?;
        let max_pic_height = sr.read_uvlc("lcr_max_pic_height")?;
        let format_info_present = sr.read_flag("lcr_format_info_present_flag")?;
        let cropping_window_present = sr.read_flag("lcr_cropping_window_present_flag")?;
        let format_info = if format_info_present {
            Some(LcrFormatInfo {
                bit_depth_idc: sr.read_uvlc("lcr_bit_depth_idc")?,
                chroma_format_idc: sr.read_uvlc("lcr_chroma_format_idc")?,
            })
        } else {
            sr.absents(
                "!lcr_format_info_present_flag",
                &["lcr_bit_depth_idc", "lcr_chroma_format_idc"],
            );
            None
        };
        let cropping_window = if cropping_window_present {
            Some(CroppingWindow {
                left: sr.read_uvlc("lcr_cropping_win_left_offset")?,
                right: sr.read_uvlc("lcr_cropping_win_right_offset")?,
                top: sr.read_uvlc("lcr_cropping_win_top_offset")?,
                bottom: sr.read_uvlc("lcr_cropping_win_bottom_offset")?,
            })
        } else {
            sr.absent(
                "lcr_cropping_win_left_offset",
                "!lcr_cropping_window_present_flag",
            );
            None
        };
        Ok(LcrRepInfo {
            max_pic_width,
            max_pic_height,
            format_info,
            cropping_window,
        })
    })
}

fn parse_lcr_xlayer_color_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<LcrXlayerColorInfo> {
    sr.in_struct("lcr_xlayer_color_info", Some("5.8.9"), |sr| {
        let color_description_idc = sr.read_rg("lcr_color_description_idc", 2)?;
        let primaries = sr.read_rgb_u8(
            color_description_idc == 0,
            "lcr_color_description_idc != 0",
            [
                "lcr_color_primaries",
                "lcr_transfer_characteristics",
                "lcr_matrix_coefficients",
            ],
        )?;
        let full_range_flag = sr.read_flag("lcr_full_range_flag")?;
        Ok(LcrXlayerColorInfo {
            color_description_idc,
            primaries,
            full_range_flag,
        })
    })
}

fn parse_lcr_embedded_layer_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    atlas_segment_present: bool,
) -> Result<LcrEmbeddedLayerInfo> {
    sr.in_struct("lcr_embedded_layer_info", Some("5.8.8"), |sr| {
        let mlayer_map = sr.read_bits_u8("lcr_mlayer_map", 8)?;
        let layers = sr.read_mask_vec("mlayer", u32::from(mlayer_map), 8, |sr, j| {
            let tlayer_map = sr.read_bits_u8("lcr_tlayer_map", MAX_NUM_TLAYERS)?;
            let (atlas_segment_id, priority_order, rendering_method) = if atlas_segment_present {
                (
                    Some(sr.read_bits_u8("lcr_atlas_segment_id", 8)?),
                    Some(sr.read_bits_u8("lcr_priority_order", 8)?),
                    Some(sr.read_bits_u8("lcr_rendering_method", 8)?),
                )
            } else {
                (None, None, None)
            };
            let layer_type = sr.read_bits_u8("lcr_layer_type", 8)?;
            let auxiliary_type = sr.read_opt_bits_u8(
                layer_type == AUX_LAYER,
                "lcr_auxiliary_type",
                8,
                "lcr_layer_type != AUX_LAYER",
            )?;
            let view_type = sr.read_bits_u8("lcr_view_type", 8)?;
            let view_id = sr.read_opt_bits_u8(
                view_type == VIEW_EXPLICIT,
                "lcr_view_id",
                8,
                "lcr_view_type != VIEW_EXPLICIT",
            )?;
            let dependent_layer_map =
                sr.read_opt_bits(j > 0, "lcr_dependent_layer_map", u32::from(j), "j == 0")?;
            let same_sh_max_resolution_flag = sr.read_flag("lcr_same_sh_max_resolution_flag")?;
            let (max_expected_width, max_expected_height) = if same_sh_max_resolution_flag {
                sr.absents(
                    "lcr_same_sh_max_resolution_flag",
                    &["lcr_max_expected_width", "lcr_max_expected_height"],
                );
                (None, None)
            } else {
                (
                    Some(sr.read_uvlc("lcr_max_expected_width")?),
                    Some(sr.read_uvlc("lcr_max_expected_height")?),
                )
            };
            sr.byte_align_zero()?;
            Ok(LcrEmbeddedLayer {
                mlayer_index: j,
                tlayer_map,
                atlas_segment_id,
                priority_order,
                rendering_method,
                layer_type,
                auxiliary_type,
                view_type,
                view_id,
                dependent_layer_map,
                same_sh_max_resolution_flag,
                max_expected_width,
                max_expected_height,
            })
        })?;
        Ok(LcrEmbeddedLayerInfo { mlayer_map, layers })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_bits::{Bits, bits_bytes, reader_at_zero, tbits};
    use crate::types::GLOBAL_XLAYER_ID;

    fn global_prefix(
        global_id: u32,
        xlayer_map: u32,
        agg: bool,
        payload: bool,
        atlas: bool,
        res5: u32,
    ) -> Bits {
        let mut b = Bits::default();
        tbits! { b; f(global_id, 3), f(xlayer_map, 31), bit(u8::from(agg)), bit(0), bit(u8::from(payload)), bit(0), bit(u8::from(atlas)), f(0, 7), raw("00"), f(if atlas { 5 } else { 0 }, 3), f(res5, 5) }
        b
    }

    fn minimal_xlayer_info() -> Bits {
        let mut b = Bits::default();
        tbits! { b; raw("0000"), align() }
        b
    }

    fn parse(bytes: &[u8], xlayer: ExtendedLayerId) -> Result<LayerConfigurationRecord> {
        parse_layer_config_record(&mut reader_at_zero(bytes), xlayer)
    }

    #[test]
    fn global_payload_too_small_size_is_overflow() {
        let mut b = global_prefix(2, 0b1, false, true, false, 0);
        b.leb128_byte(0);
        b.bits.extend(minimal_xlayer_info().bits);
        assert!(matches!(
            parse(&b.into_bytes(), GLOBAL_XLAYER_ID),
            Err(Error::InvalidLayerConfigRecord {
                kind: LayerConfigRecordErrorKind::PayloadSizeOverflow,
                ..
            })
        ));
    }

    #[test]
    fn lcr_global_local_embedded_and_error_cases() {
        let LayerConfigurationRecord::Global(g) = parse(
            &global_prefix(1, 0b1, false, false, false, 0).into_bytes(),
            GLOBAL_XLAYER_ID,
        )
        .unwrap() else {
            panic!("global")
        };
        assert_eq!(
            (
                g.global_config_record_id,
                g.xlayer_map,
                g.global_atlas_id_present,
                g.global_atlas_id,
                g.has_nonzero_reserved_bits()
            ),
            (1, 0b1, false, None, false)
        );
        assert!(g.aggregate_info.is_none() && g.seq_ptl_infos.is_empty() && g.payloads.is_empty());

        let mut b = global_prefix(7, 0b101, true, false, false, 0);
        tbits! { b; f(0b10_1010, 6), f(0b1_0101, 5), bit(1), f(0b1001, 4) }
        let LayerConfigurationRecord::Global(g) = parse(&b.into_bytes(), GLOBAL_XLAYER_ID).unwrap()
        else {
            panic!("global")
        };
        let agg = g.aggregate_info.unwrap();
        assert_eq!(
            (
                agg.config_idc,
                agg.aggregate_level_idx,
                agg.max_tier_flag,
                agg.max_interop
            ),
            (0b10_1010, 0b1_0101, true, 0b1001)
        );

        for (size, extra_bits, rem) in [(2u8, true, 8u64), (1, false, 0)] {
            let mut b = global_prefix(2, 0b1, false, true, false, 0);
            b.leb128_byte(u32::from(size));
            b.bits.extend(minimal_xlayer_info().bits);
            if extra_bits {
                b.f(0, 8);
            }
            let LayerConfigurationRecord::Global(g) =
                parse(&b.into_bytes(), GLOBAL_XLAYER_ID).unwrap()
            else {
                panic!("global")
            };
            assert_eq!(
                (
                    g.payloads.len(),
                    g.payloads[0].xlayer_id,
                    g.payloads[0].data_size,
                    g.payloads[0].num_dependent_xlayer_map,
                    g.payloads[0].remaining_payload_bits
                ),
                (1, 0, u32::from(size), None, rem)
            );
        }

        let LayerConfigurationRecord::Global(g) = parse(
            &global_prefix(3, 0b1, false, false, true, 0).into_bytes(),
            GLOBAL_XLAYER_ID,
        )
        .unwrap() else {
            panic!("global")
        };
        assert_eq!(
            (
                g.global_atlas_id_present,
                g.global_atlas_id,
                g.reserved_zero_3bits
            ),
            (true, Some(5), 0)
        );
        assert!(
            parse(
                &global_prefix(1, 0b1, false, false, false, 0b1_0001).into_bytes(),
                GLOBAL_XLAYER_ID
            )
            .unwrap()
            .has_nonzero_reserved_bits()
        );

        let local_min = bits_bytes(|b| {
            tbits! { b; f(3, 3), f(1, 3), raw("00"), f(0, 3), f(0, 5) }
            b.bits.extend(minimal_xlayer_info().bits);
        });
        let LayerConfigurationRecord::Local(l) =
            parse(&local_min, ExtendedLayerId::from_bits(2)).unwrap()
        else {
            panic!("local")
        };
        assert_eq!(
            (
                l.xlayer_id,
                l.global_id,
                l.local_id,
                l.local_atlas_id,
                l.has_nonzero_reserved_bits()
            ),
            (2, 3, 1, None, false)
        );

        let local_atlas = bits_bytes(|b| {
            tbits! { b; f(0, 3), f(2, 3), raw("01"), f(4, 3), f(0, 5) }
            b.bits.extend(minimal_xlayer_info().bits);
        });
        let LayerConfigurationRecord::Local(l) =
            parse(&local_atlas, ExtendedLayerId::from_bits(1)).unwrap()
        else {
            panic!("local")
        };
        assert_eq!(
            (l.local_atlas_id_present, l.local_atlas_id, l.global_id),
            (true, Some(4), 0)
        );

        let local_emb = bits_bytes(|b| {
            tbits! { b; f(0, 3), f(1, 3), raw("01"), f(1, 3), f(0, 5), raw("0011"), rg(0, 2), f(1, 8), f(13, 8), f(6, 8), bit(1), align(), f(0b0000_0001, 8), f(0b0101, MAX_NUM_TLAYERS), f(7, 8), f(2, 8), f(0, 8), f(u32::from(AUX_LAYER), 8), f(9, 8), f(u32::from(VIEW_EXPLICIT), 8), f(3, 8), bit(0), uvlc(1920), uvlc(1080), align() }
        });
        let LayerConfigurationRecord::Local(l) =
            parse(&local_emb, ExtendedLayerId::from_bits(1)).unwrap()
        else {
            panic!("local")
        };
        let color = l.xlayer_info.color_info.unwrap();
        assert_eq!(
            (color.primaries, color.full_range_flag),
            (Some((1, 13, 6)), true)
        );
        let emb = l.xlayer_info.embedded_layer_info.unwrap();
        let layer = emb.layers[0];
        assert_eq!(
            (
                emb.mlayer_map,
                emb.layers.len(),
                layer.mlayer_index,
                layer.tlayer_map,
                layer.atlas_segment_id
            ),
            (1, 1, 0, 0b0101, Some(7))
        );
        assert_eq!(
            (
                layer.layer_type,
                layer.auxiliary_type,
                layer.view_type,
                layer.view_id,
                layer.max_expected_width,
                layer.max_expected_height
            ),
            (
                AUX_LAYER,
                Some(9),
                VIEW_EXPLICIT,
                Some(3),
                Some(1920),
                Some(1080)
            )
        );

        assert!(matches!(
            parse(&[0x00], GLOBAL_XLAYER_ID),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            parse(&[0x00], ExtendedLayerId::from_bits(1)),
            Err(Error::UnexpectedEof { .. })
        ));
        let bad_align = bits_bytes(|b| {
            tbits! { b; f(0, 3), f(1, 3), raw("00"), f(0, 3), f(0, 5), raw("00001"), f(0, 3) }
        });
        assert!(matches!(
            parse(&bad_align, ExtendedLayerId::from_bits(1)),
            Err(Error::InvalidByteAlignment { .. })
        ));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::test_bits::reader_at_zero;
    use crate::types::{ExtendedLayerId, GLOBAL_XLAYER_ID};
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn layer_config_record_parser_never_panics(data in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = parse_layer_config_record(&mut reader_at_zero(&data), GLOBAL_XLAYER_ID);
            let _ = parse_layer_config_record(&mut reader_at_zero(&data), ExtendedLayerId::from_bits(1));
        }
    }
}
