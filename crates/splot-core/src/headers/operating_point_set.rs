// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 operating point set OBU syntax model (AV2 v1.0.0 § 5.10, § 5.11, § 5.11.1-§ 5.11.5).

use crate::bitio::BitReader;
use crate::error::Result;
use crate::headers::sequence::ProfileIdc;
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::types::ExtendedLayerId;

const OPS_ID_BITS: u32 = 4;
const OPS_COUNT_BITS: u32 = 3;
const OPS_PRIORITY_BITS: u32 = 4;
const OPS_INTENT_BITS: u32 = 7;
const OPS_RESERVED_2BITS: u32 = 2;
const OPS_MLAYER_INFO_IDC_RESERVED: u8 = 3;
const OPS_XLAYER_MAP_BITS: u32 = 31;
const OPS_MLAYER_MAP_BITS: u32 = 8;
const OPS_TLAYER_MAP_BITS: u32 = 4;
const OPS_EMBEDDED_OPS_ID_BITS: u32 = 4;
const OPS_EMBEDDED_OP_INDEX_BITS: u32 = 3;
const OPS_INITIAL_DISPLAY_DELAY_BITS: u32 = 4;

/// Parsed `operating_point_set_obu()` syntax (AV2 v1.0.0 § 5.10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatingPointSet {
    /// `obu_xlayer_id` of the OBU carrying this OPS.
    pub xlayer_id: ExtendedLayerId,
    /// `ops_reset_flag` (`f(1)`): with `ops_cnt`, selects reset/update behavior.
    pub reset_flag: bool,
    /// `ops_id` (`f(4)`): OPS identifier within the extended layer (0..15).
    pub ops_id: u8,
    /// `ops_cnt` (`f(3)`): number of operating points (0 = reset, else 1..7).
    pub ops_cnt: u8,
    /// `ops_priority` (`f(4)`): present only when `ops_cnt > 0`.
    pub priority: Option<u8>,
    /// `ops_intent` (`f(7)`): present only when `ops_cnt > 0`.
    pub intent: Option<u8>,
    /// `ops_intent_present_flag` (`f(1)`): whether each payload carries `ops_op_intent`.
    pub intent_present: bool,
    /// `ops_ptl_present_flag` (`f(1)`): whether profile/tier/level info is present.
    pub ptl_present: bool,
    /// `ops_color_info_present_flag` (`f(1)`): whether each payload carries `ops_color_info()`.
    pub color_info_present: bool,
    /// `ops_mlayer_info_idc` (`f(2)`): present only for a global OPS with `ops_cnt > 0`.
    pub mlayer_info_idc: Option<u8>,
    /// `ops_reserved_2bits` (`f(2)`): present only for a local OPS with `ops_cnt > 0`.
    pub local_reserved_2bits: Option<u8>,
    /// The `ops_cnt` parsed `operating_point_payload()` structures (§ 5.11).
    pub payloads: Vec<OperatingPointPayload>,
}

impl OperatingPointSet {
    /// Returns `true` if this OPS is carried by a global (`GLOBAL_XLAYER_ID`) OBU.
    #[must_use]
    pub fn is_global(&self) -> bool {
        self.xlayer_id.is_global()
    }

    /// Returns `true` if a local OPS carries a nonzero `ops_reserved_2bits` (a § 6.10.2 conformance violation).
    #[must_use]
    pub fn has_nonzero_local_reserved_bits(&self) -> bool {
        matches!(self.local_reserved_2bits, Some(bits) if bits != 0)
    }

    /// Returns `true` if a global OPS carries the reserved `ops_mlayer_info_idc == 3` (a § 6.10.2 conformance violation).
    #[must_use]
    pub fn has_reserved_mlayer_info_idc(&self) -> bool {
        self.mlayer_info_idc == Some(OPS_MLAYER_INFO_IDC_RESERVED)
    }
}

/// Parsed `operating_point_payload()` syntax (AV2 v1.0.0 § 5.11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatingPointPayload {
    /// Operating point index `i` within the OPS (0..`ops_cnt - 1`).
    pub index: u8,
    /// `ops_data_size` (`leb128()`): the declared payload size in bytes.
    pub declared_size_bytes: u32,
    /// `opsBytes`: the byte count actually parsed for this payload, measured from after `ops_data_size` through the closing `byte_alignment()`. Conformance requires it to equal [`OperatingPointPayload::declared_size_bytes`] (§ 6.10.2).
    pub computed_size_bytes: u32,
    /// `ops_op_intent` (`f(7)`): present when `ops_intent_present_flag` is set.
    pub op_intent: Option<u8>,
    /// `ops_aggregate_info()` (§ 5.11.1): present for a global OPS payload when `ops_ptl_present_flag` is set.
    pub aggregate_info: Option<OpsAggregateInfo>,
    /// `ops_color_info()` (§ 5.11.4): present when `ops_color_info_present_flag` is set.
    pub color_info: Option<OpsColorInfo>,
    /// `ops_decoder_model_info()` (§ 5.11.3): present when `ops_decoder_model_info_for_this_op_present_flag` is set.
    pub decoder_model_info: Option<OpsDecoderModelInfo>,
    /// `ops_initial_display_delay_minus_1` (`f(4)`): present when `ops_initial_display_delay_present_flag` is set.
    pub initial_display_delay_minus_1: Option<u8>,
    /// `ops_xlayer_map` (`f(31)`): present only for a global OPS payload.
    pub xlayer_map: Option<u32>,
    /// One entry per included extended layer (`OpsxLayerId`): the global xlayer-map bits in ascending order, or the single local layer.
    pub xlayer_entries: Vec<OpsXlayerEntry>,
}

impl OperatingPointPayload {
    /// Returns `true` if the computed `opsBytes` differs from the declared `ops_data_size` (a § 6.10.2 conformance violation).
    #[must_use]
    pub fn has_size_mismatch(&self) -> bool {
        self.declared_size_bytes != self.computed_size_bytes
    }
}

/// One included extended layer within an `operating_point_payload()` (§ 5.11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpsXlayerEntry {
    /// `OpsxLayerId`: the included extended layer (a global xlayer-map bit `j`, or the local OBU's own `obu_xlayer_id`).
    pub xlayer_id: ExtendedLayerId,
    /// `ops_seq_profile_tier_level_info()` (§ 5.11.2): present when `ops_ptl_present_flag` is set.
    pub ptl_info: Option<OpsSeqProfileTierLevelInfo>,
    /// The embedded/temporal layer information source for this extended layer.
    pub mlayer: OpsMlayerSource,
}

/// How an extended layer's `ops_mlayer_info()` is provided (§ 5.11, § 5.11.5).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum OpsMlayerSource {
    /// No mlayer info is coded for this layer (global `ops_mlayer_info_idc == 0`, or the reserved value `3` whose syntax codes nothing).
    Absent,
    /// `ops_mlayer_info()` is explicitly coded (every local OPS layer; a global layer when `ops_mlayer_info_idc == 1`, or `== 2` with the explicit flag set).
    Explicit(OpsMlayerInfo),
    /// The embedded/temporal layer structure is inherited from another operating point (`ops_mlayer_info_idc == 2` with the explicit flag clear).
    Inherited {
        /// `ops_embedded_ops_id` (`f(4)`): the OPS the configuration is inherited from.
        embedded_ops_id: u8,
        /// `ops_embedded_op_index` (`f(3)`): the operating point index within the referenced OPS.
        embedded_op_index: u8,
    },
}

/// Parsed `ops_aggregate_info()` syntax (AV2 v1.0.0 § 5.11.1).
pub type OpsAggregateInfo = crate::headers::AggregateInfo;

/// Parsed `ops_seq_profile_tier_level_info()` syntax (AV2 v1.0.0 § 5.11.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpsSeqProfileTierLevelInfo {
    /// The extended layer this PTL info targets (`xId` locally, `j` globally).
    pub target_xlayer_id: ExtendedLayerId,
    /// `ops_seq_profile_idc` (`f(5)`; Annex A Table A.1 value space).
    pub seq_profile_idc: ProfileIdc,
    /// `ops_level_idx` (`f(5)`).
    pub level_idx: u8,
    /// `ops_tier_flag` (`f(1)`).
    pub tier_flag: bool,
    /// `ops_mlayer_count` (`f(3)`).
    pub mlayer_count: u8,
    /// `ops_ptl_reserved_2bits` (`f(2)`): conformance requires it to be zero (§ 6.10.4).
    pub reserved_2bits: u8,
}

/// Parsed `ops_decoder_model_info()` syntax (AV2 v1.0.0 § 5.11.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpsDecoderModelInfo {
    /// `ops_decoder_buffer_delay` (`uvlc()`).
    pub decoder_buffer_delay: u32,
    /// `ops_encoder_buffer_delay` (`uvlc()`).
    pub encoder_buffer_delay: u32,
    /// `ops_low_delay_mode_flag` (`f(1)`).
    pub low_delay_mode_flag: bool,
}

/// Parsed `ops_color_info()` syntax (AV2 v1.0.0 § 5.11.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpsColorInfo {
    /// `ops_color_description_idc` (`rg(2)`).
    pub color_description_idc: u32,
    /// `ops_color_primaries` (`f(8)`): present when `color_description_idc == 0`.
    pub color_primaries: Option<u8>,
    /// `ops_transfer_characteristics` (`f(8)`): present when `color_description_idc == 0`.
    pub transfer_characteristics: Option<u8>,
    /// `ops_matrix_coefficients` (`f(8)`): present when `color_description_idc == 0`.
    pub matrix_coefficients: Option<u8>,
    /// `ops_full_range_flag` (`f(1)`).
    pub full_range_flag: bool,
}

/// Parsed `ops_mlayer_info()` syntax (AV2 v1.0.0 § 5.11.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpsMlayerInfo {
    /// `ops_mlayer_map` (`f(8)`): bit `j` selects embedded layer `j`.
    pub mlayer_map: u8,
    /// `(embedded layer index, ops_tlayer_map)` pairs (`f(4)` each), one per set bit of `mlayer_map` in ascending order.
    pub tlayer_maps: Vec<(u8, u8)>,
}

/// Parses an `operating_point_set_obu()` (AV2 v1.0.0 § 5.10).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) and the other descriptor errors from [`BitReader`] when the input is truncated or a variable-length code is malformed. Reserved-nonzero values are preserved for the validator and are not parse errors.
pub fn parse_operating_point_set(
    reader: &mut BitReader<'_>,
    xlayer_id: ExtendedLayerId,
) -> Result<OperatingPointSet> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_operating_point_set_with_reader(sr, xlayer_id)
    })
}

pub(crate) fn parse_operating_point_set_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    xlayer_id: ExtendedLayerId,
) -> Result<OperatingPointSet> {
    sr.in_struct("operating_point_set_obu", Some("5.10"), |sr| {
        let reset_flag = sr.read_flag("ops_reset_flag")?;
        let ops_id = sr.read_bits_u8("ops_id", OPS_ID_BITS)?;
        let ops_cnt = sr.read_bits_u8("ops_cnt", OPS_COUNT_BITS)?;
        let is_global = xlayer_id.is_global();
        let mut priority = None;
        let mut intent = None;
        let mut intent_present = false;
        let mut ptl_present = false;
        let mut color_info_present = false;
        let mut mlayer_info_idc = None;
        let mut local_reserved_2bits = None;
        let mut payloads = Vec::new();
        if ops_cnt > 0 {
            priority = Some(sr.read_bits_u8("ops_priority", OPS_PRIORITY_BITS)?);
            intent = Some(sr.read_bits_u8("ops_intent", OPS_INTENT_BITS)?);
            intent_present = sr.read_flag("ops_intent_present_flag")?;
            ptl_present = sr.read_flag("ops_ptl_present_flag")?;
            color_info_present = sr.read_flag("ops_color_info_present_flag")?;
            if is_global {
                mlayer_info_idc = Some(sr.read_bits_u8("ops_mlayer_info_idc", OPS_RESERVED_2BITS)?);
            } else {
                local_reserved_2bits =
                    Some(sr.read_bits_u8("ops_reserved_2bits", OPS_RESERVED_2BITS)?);
            }
            let header = OpsPayloadFlags {
                intent_present,
                ptl_present,
                color_info_present,
                mlayer_info_idc,
            };
            payloads = sr.read_loop_vec("i", usize::from(ops_cnt), |sr, index| {
                parse_operating_point_payload(sr, xlayer_id, index as u8, &header)
            })?;
        } else {
            sr.absents("ops_cnt == 0", &["ops_priority", "ops_intent"]);
            sr.inferred_bools(
                "ops_cnt == 0",
                &[
                    ("ops_intent_present_flag", false),
                    ("ops_ptl_present_flag", false),
                    ("ops_color_info_present_flag", false),
                ],
            );
        }
        Ok(OperatingPointSet {
            xlayer_id,
            reset_flag,
            ops_id,
            ops_cnt,
            priority,
            intent,
            intent_present,
            ptl_present,
            color_info_present,
            mlayer_info_idc,
            local_reserved_2bits,
            payloads,
        })
    })
}

struct OpsPayloadFlags {
    intent_present: bool,
    ptl_present: bool,
    color_info_present: bool,
    mlayer_info_idc: Option<u8>,
}

fn parse_operating_point_payload<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    xlayer_id: ExtendedLayerId,
    index: u8,
    flags: &OpsPayloadFlags,
) -> Result<OperatingPointPayload> {
    sr.in_struct("operating_point_payload", Some("5.11"), |sr| {
        let declared_size_bytes = sr.read_leb128("ops_data_size")?;
        let start_bits = sr.consumed_bits();
        let is_global = xlayer_id.is_global();
        let op_intent = sr.read_opt_bits_u8(
            flags.intent_present,
            "ops_op_intent",
            OPS_INTENT_BITS,
            "!ops_intent_present_flag",
        )?;
        let (aggregate_info, local_ptl_info) = match (flags.ptl_present, is_global) {
            (true, true) => (Some(parse_ops_aggregate_info(sr)?), None),
            (true, false) => (
                None,
                Some(parse_ops_seq_profile_tier_level_info(sr, xlayer_id)?),
            ),
            (false, _) => (None, None),
        };
        let color_info = sr.read_if(flags.color_info_present, parse_ops_color_info)?;
        let decoder_model_present =
            sr.read_flag("ops_decoder_model_info_for_this_op_present_flag")?;
        let decoder_model_info = sr.read_if(decoder_model_present, parse_ops_decoder_model_info)?;
        let initial_display_delay_present =
            sr.read_flag("ops_initial_display_delay_present_flag")?;
        let initial_display_delay_minus_1 = sr.read_opt_bits_u8(
            initial_display_delay_present,
            "ops_initial_display_delay_minus_1",
            OPS_INITIAL_DISPLAY_DELAY_BITS,
            "!ops_initial_display_delay_present_flag",
        )?;
        let (xlayer_map, xlayer_entries) = if is_global {
            let map = sr.read_bits("ops_xlayer_map", OPS_XLAYER_MAP_BITS)?;
            let entries = sr.read_mask_vec("xlayer", map, 31, |sr, j| {
                let entry_xlayer = ExtendedLayerId::from_bits(j);
                Ok(OpsXlayerEntry {
                    xlayer_id: entry_xlayer,
                    ptl_info: sr.read_if(flags.ptl_present, |sr| {
                        parse_ops_seq_profile_tier_level_info(sr, entry_xlayer)
                    })?,
                    mlayer: parse_global_mlayer_source(sr, flags.mlayer_info_idc)?,
                })
            })?;
            (Some(map), entries)
        } else {
            let mlayer = OpsMlayerSource::Explicit(parse_ops_mlayer_info(sr)?);
            (
                None,
                vec![OpsXlayerEntry {
                    xlayer_id,
                    ptl_info: local_ptl_info,
                    mlayer,
                }],
            )
        };
        sr.byte_align_zero()?;
        let consumed = sr.consumed_bits().saturating_sub(start_bits);
        let computed_size_bytes = u32::try_from(consumed / 8).unwrap_or(0);
        Ok(OperatingPointPayload {
            index,
            declared_size_bytes,
            computed_size_bytes,
            op_intent,
            aggregate_info,
            color_info,
            decoder_model_info,
            initial_display_delay_minus_1,
            xlayer_map,
            xlayer_entries,
        })
    })
}

fn parse_global_mlayer_source<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    mlayer_info_idc: Option<u8>,
) -> Result<OpsMlayerSource> {
    match mlayer_info_idc {
        Some(1) => Ok(OpsMlayerSource::Explicit(parse_ops_mlayer_info(sr)?)),
        Some(2) => {
            let explicit = sr.read_flag("ops_explicit_mlayer_info_flag")?;
            if explicit {
                Ok(OpsMlayerSource::Explicit(parse_ops_mlayer_info(sr)?))
            } else {
                let embedded_ops_id =
                    sr.read_bits_u8("ops_embedded_ops_id", OPS_EMBEDDED_OPS_ID_BITS)?;
                let embedded_op_index =
                    sr.read_bits_u8("ops_embedded_op_index", OPS_EMBEDDED_OP_INDEX_BITS)?;
                Ok(OpsMlayerSource::Inherited {
                    embedded_ops_id,
                    embedded_op_index,
                })
            }
        }
        _ => Ok(OpsMlayerSource::Absent),
    }
}

const OPS_AGG_FIELDS: [&str; 4] = [
    "ops_config_idc",
    "ops_aggregate_level_idx",
    "ops_max_tier_flag",
    "ops_max_interop",
];

const OPS_PTL_FIELDS: [&str; 5] = [
    "ops_seq_profile_idc",
    "ops_level_idx",
    "ops_tier_flag",
    "ops_mlayer_count",
    "ops_ptl_reserved_2bits",
];

fn parse_ops_aggregate_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<OpsAggregateInfo> {
    crate::headers::parse_aggregate_info_fields(sr, "ops_aggregate_info", "5.11.1", OPS_AGG_FIELDS)
}

fn parse_ops_seq_profile_tier_level_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    target_xlayer_id: ExtendedLayerId,
) -> Result<OpsSeqProfileTierLevelInfo> {
    let crate::headers::RawSeqPtl {
        seq_profile_idc,
        level_idx,
        tier_flag,
        mlayer_count,
        reserved_2bits,
    } = crate::headers::parse_seq_ptl_fields(
        sr,
        "ops_seq_profile_tier_level_info",
        "5.11.2",
        OPS_PTL_FIELDS,
    )?;
    Ok(OpsSeqProfileTierLevelInfo {
        target_xlayer_id,
        seq_profile_idc,
        level_idx,
        tier_flag,
        mlayer_count,
        reserved_2bits,
    })
}

fn parse_ops_decoder_model_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<OpsDecoderModelInfo> {
    sr.in_struct("ops_decoder_model_info", Some("5.11.3"), |sr| {
        Ok(OpsDecoderModelInfo {
            decoder_buffer_delay: sr.read_uvlc("ops_decoder_buffer_delay")?,
            encoder_buffer_delay: sr.read_uvlc("ops_encoder_buffer_delay")?,
            low_delay_mode_flag: sr.read_flag("ops_low_delay_mode_flag")?,
        })
    })
}

fn parse_ops_color_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<OpsColorInfo> {
    sr.in_struct("ops_color_info", Some("5.11.4"), |sr| {
        let color_description_idc = sr.read_rg("ops_color_description_idc", 2)?;
        let primaries = sr.read_rgb_u8(
            color_description_idc == 0,
            "ops_color_description_idc != 0",
            [
                "ops_color_primaries",
                "ops_transfer_characteristics",
                "ops_matrix_coefficients",
            ],
        )?;
        let full_range_flag = sr.read_flag("ops_full_range_flag")?;
        Ok(OpsColorInfo {
            color_description_idc,
            color_primaries: primaries.map(|p| p.0),
            transfer_characteristics: primaries.map(|p| p.1),
            matrix_coefficients: primaries.map(|p| p.2),
            full_range_flag,
        })
    })
}

fn parse_ops_mlayer_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<OpsMlayerInfo> {
    sr.in_struct("ops_mlayer_info", Some("5.11.5"), |sr| {
        let mlayer_map = sr.read_bits_u8("ops_mlayer_map", OPS_MLAYER_MAP_BITS)?;
        let tlayer_maps = sr.read_mask_vec("mlayer", u32::from(mlayer_map), 8, |sr, j| {
            Ok((j, sr.read_bits_u8("ops_tlayer_map", OPS_TLAYER_MAP_BITS)?))
        })?;
        Ok(OpsMlayerInfo {
            mlayer_map,
            tlayer_maps,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_bits::{Bits, bits_bytes, reader_at_zero, tbits};
    use crate::types::{ExtendedLayerId, GLOBAL_XLAYER_ID};

    fn parse_ops(xlayer: ExtendedLayerId, f: impl FnOnce(&mut Bits)) -> Result<OperatingPointSet> {
        parse_operating_point_set(&mut reader_at_zero(&bits_bytes(f)), xlayer)
    }

    fn with_one_payload(
        ops_id: u32,
        flags: &str,
        tail2: u32,
        size_delta: u32,
        body_fn: impl FnOnce(&mut Bits),
    ) -> Bits {
        let mut body = Bits::default();
        body_fn(&mut body);
        let len = (body.bit_len() / 8) as u32 + size_delta;
        let mut b = Bits::default();
        tbits! { b; bit(0), f(ops_id, 4), f(1, 3), f(0, 4), f(0, 7), raw(flags), f(tail2, 2), f(len, 8) }
        b.append(&body);
        b
    }

    #[test]
    fn ops_global_local_payload_and_error_cases() {
        let ops = parse_ops(ExtendedLayerId::from_bits(2), |b| {
            tbits! { b; bit(0), f(3, 4), f(0, 3) }
        })
        .unwrap();
        assert_eq!(
            (ops.reset_flag, ops.ops_id, ops.ops_cnt, ops.is_global()),
            (false, 3, 0, false)
        );
        assert!(
            ops.payloads.is_empty() && ops.priority.is_none() && ops.local_reserved_2bits.is_none()
        );

        let g_min = with_one_payload(0, "000", 0, 0, |p| {
            tbits! { p; raw("00"), f(0b1, 31), align() }
        });
        let ops =
            parse_operating_point_set(&mut reader_at_zero(&g_min.into_bytes()), GLOBAL_XLAYER_ID)
                .unwrap();
        let p0 = &ops.payloads[0];
        assert_eq!(
            (
                ops.is_global(),
                ops.ops_cnt,
                ops.mlayer_info_idc,
                p0.xlayer_map,
                p0.xlayer_entries.len(),
                p0.has_size_mismatch()
            ),
            (true, 1, Some(0), Some(0b1), 1, false)
        );
        assert_eq!(
            p0.xlayer_entries[0].xlayer_id,
            ExtendedLayerId::from_bits(0)
        );
        assert!(matches!(
            p0.xlayer_entries[0].mlayer,
            OpsMlayerSource::Absent
        ));

        let loc_res = with_one_payload(1, "000", 0b10, 0, |p| {
            tbits! { p; raw("00"), f(0, 8), align() }
        });
        let ops = parse_operating_point_set(
            &mut reader_at_zero(&loc_res.into_bytes()),
            ExtendedLayerId::from_bits(4),
        )
        .unwrap();
        assert_eq!(
            (
                ops.local_reserved_2bits,
                ops.has_nonzero_local_reserved_bits(),
                ops.has_reserved_mlayer_info_idc()
            ),
            (Some(0b10), true, false)
        );

        let g_res = with_one_payload(0, "000", 3, 0, |p| {
            tbits! { p; raw("00"), f(0b1, 31), align() }
        });
        let ops =
            parse_operating_point_set(&mut reader_at_zero(&g_res.into_bytes()), GLOBAL_XLAYER_ID)
                .unwrap();
        assert_eq!(
            (ops.mlayer_info_idc, ops.has_reserved_mlayer_info_idc()),
            (Some(3), true)
        );
        assert!(matches!(
            ops.payloads[0].xlayer_entries[0].mlayer,
            OpsMlayerSource::Absent
        ));

        let mismatch = with_one_payload(0, "000", 0, 1, |p| {
            tbits! { p; raw("00"), f(0, 8), align() }
        });
        let ops = parse_operating_point_set(
            &mut reader_at_zero(&mismatch.into_bytes()),
            ExtendedLayerId::from_bits(1),
        )
        .unwrap();
        let pm = &ops.payloads[0];
        assert_eq!(
            (
                pm.declared_size_bytes,
                pm.computed_size_bytes,
                pm.has_size_mismatch()
            ),
            (pm.computed_size_bytes + 1, pm.computed_size_bytes, true)
        );

        let ptl_res = with_one_payload(0, "010", 0, 0, |p| {
            tbits! { p; f(0, 5), f(0, 5), bit(0), f(0, 3), f(0b01, 2), raw("00"), f(0, 8), align() }
        });
        let ops = parse_operating_point_set(
            &mut reader_at_zero(&ptl_res.into_bytes()),
            ExtendedLayerId::from_bits(2),
        )
        .unwrap();
        let ptl = ops.payloads[0].xlayer_entries[0].ptl_info.as_ref().unwrap();
        assert_eq!(
            (ptl.reserved_2bits, ptl.target_xlayer_id),
            (0b01, ExtendedLayerId::from_bits(2))
        );

        let inherited = with_one_payload(0, "000", 2, 0, |p| {
            tbits! { p; raw("00"), f(0b11, 31), bit(1), f(0, 8), bit(0), f(0, 4), f(5, 3), align() }
        });
        let ops = parse_operating_point_set(
            &mut reader_at_zero(&inherited.into_bytes()),
            GLOBAL_XLAYER_ID,
        )
        .unwrap();
        let es = &ops.payloads[0].xlayer_entries;
        assert!(es.len() == 2 && matches!(es[0].mlayer, OpsMlayerSource::Explicit(_)));
        assert!(
            matches!(es[1].mlayer, OpsMlayerSource::Inherited { embedded_ops_id: 0, embedded_op_index: 5 } if 5 >= ops.ops_cnt)
        );

        let rich = with_one_payload(2, "001", 0, 0, |p| {
            tbits! { p; rg(0, 2), f(1, 8), f(13, 8), f(6, 8), raw("11"), uvlc(10), uvlc(20), raw("11"), f(3, 4), f(0b1, 8), f(0b101, 4), align() }
        });
        let ops = parse_operating_point_set(
            &mut reader_at_zero(&rich.into_bytes()),
            ExtendedLayerId::from_bits(1),
        )
        .unwrap();
        let pr = &ops.payloads[0];
        let c = pr.color_info.as_ref().unwrap();
        let dm = pr.decoder_model_info.as_ref().unwrap();
        assert_eq!(
            (
                pr.has_size_mismatch(),
                c.color_description_idc,
                c.color_primaries,
                c.transfer_characteristics,
                c.matrix_coefficients,
                c.full_range_flag
            ),
            (false, 0, Some(1), Some(13), Some(6), true)
        );
        assert_eq!(
            (
                dm.decoder_buffer_delay,
                dm.encoder_buffer_delay,
                dm.low_delay_mode_flag,
                pr.initial_display_delay_minus_1
            ),
            (10, 20, true, Some(3))
        );
        let OpsMlayerSource::Explicit(ml) = &pr.xlayer_entries[0].mlayer else {
            panic!("explicit")
        };
        assert_eq!(
            (ml.mlayer_map, ml.tlayer_maps.as_slice()),
            (1, &[(0, 0b101)][..])
        );

        assert!(
            parse_ops(ExtendedLayerId::from_bits(0), |b| {
                tbits! { b; bit(0), f(0, 4), f(1, 3) }
            })
            .is_err()
        );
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
        fn operating_point_set_parser_never_panics(data in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = parse_operating_point_set(&mut reader_at_zero(&data), GLOBAL_XLAYER_ID);
            let _ = parse_operating_point_set(&mut reader_at_zero(&data), ExtendedLayerId::from_bits(2));
        }
    }
}
