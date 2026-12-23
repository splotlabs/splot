// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 operating point set OBU syntax model (AV2 v1.0.0 § 5.10, § 5.11).
#![expect(
    missing_docs,
    reason = "the names without a description are the `ops_*` syntax elements of §§ 5.10 and 5.11"
)]

use crate::error::Result;
use crate::headers::sequence::ProfileIdc;
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::types::ExtendedLayerId;
const OPS_MLAYER_INFO_IDC_RESERVED: u8 = 3;
/// Parsed `ops_aggregate_info()` syntax (AV2 § 5.11.1).
pub type OpsAggregateInfo = crate::headers::AggregateInfo;
pub_enums! {
    /// How an extended layer's `ops_mlayer_info()` is provided (§ 5.11, § 5.11.5).
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum OpsMlayerSource {
        /// The set has no data for embedded layers.
        Absent,
        /// The operating point contains the data.
        Explicit(OpsMlayerInfo),
        /// The data is that of another operating point.
        Inherited {
            /// `ops_id` of the set that contains the other operating point.
            embedded_ops_id: u8,
            /// Index of the other operating point in that set.
            embedded_op_index: u8,
        },
    }
}
pub_structs! {
    /// Parsed `operating_point_set_obu()` syntax (AV2 § 5.10).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct OperatingPointSet {
        /// `obu_xlayer_id` of the OBU; 31 for a global set.
        pub xlayer_id: ExtendedLayerId,
        pub reset_flag: bool, pub ops_id: u8, pub ops_cnt: u8, pub priority: Option<u8>,
        pub intent: Option<u8>, pub intent_present: bool, pub ptl_present: bool,
        pub color_info_present: bool,
        /// `None` for a set of one extended layer.
        pub mlayer_info_idc: Option<u8>,
        /// `ops_reserved_2bits`; `None` for a global set.
        pub local_reserved_2bits: Option<u8>,
        /// One entry for each operating point.
        pub payloads: Vec<OperatingPointPayload>,
    }
    /// Parsed `operating_point_payload()` syntax (AV2 § 5.11).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct OperatingPointPayload {
        /// Index of the operating point in the set.
        pub index: u8,
        /// `ops_data_size`.
        pub declared_size_bytes: u32,
        /// Bytes that the parsed syntax uses.
        pub computed_size_bytes: u32,
        pub op_intent: Option<u8>, pub aggregate_info: Option<OpsAggregateInfo>,
        pub color_info: Option<OpsColorInfo>, pub decoder_model_info: Option<OpsDecoderModelInfo>,
        pub initial_display_delay_minus_1: Option<u8>,
        /// `None` for a set of one extended layer.
        pub xlayer_map: Option<u32>,
        /// One entry for each extended layer of the operating point.
        pub xlayer_entries: Vec<OpsXlayerEntry>,
    }
    /// One included extended layer within an `operating_point_payload()` (§ 5.11).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct OpsXlayerEntry {
        /// Extended layer that the entry is for.
        pub xlayer_id: ExtendedLayerId,
        pub ptl_info: Option<OpsSeqProfileTierLevelInfo>,
        /// Embedded and temporal layers.
        pub mlayer: OpsMlayerSource,
    }
    /// Parsed `ops_seq_profile_tier_level_info()` syntax (AV2 § 5.11.2).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct OpsSeqProfileTierLevelInfo {
        /// Extended layer that the entry is for.
        pub target_xlayer_id: ExtendedLayerId,
        pub seq_profile_idc: ProfileIdc, pub level_idx: u8, pub tier_flag: bool,
        pub mlayer_count: u8, pub reserved_2bits: u8,
    }
    /// Parsed `ops_color_info()` syntax (AV2 § 5.11.4).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct OpsColorInfo {
        pub color_description_idc: u32, pub color_primaries: Option<u8>,
        pub transfer_characteristics: Option<u8>, pub matrix_coefficients: Option<u8>,
        pub full_range_flag: bool,
    }
    /// Parsed `ops_mlayer_info()` syntax (AV2 § 5.11.5).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct OpsMlayerInfo {
        pub mlayer_map: u8,
        /// `obu_mlayer_id` and its `ops_tlayer_map` for each bit set in `mlayer_map`.
        pub tlayer_maps: Vec<(u8, u8)>,
    }
}
impl OperatingPointSet {
    /// Returns `true` if carried by a global OBU.
    pub fn is_global(&self) -> bool {
        self.xlayer_id.is_global()
    }
    /// Returns `true` if a local OPS carries nonzero `ops_reserved_2bits` (§ 6.10.2).
    pub fn has_nonzero_local_reserved_bits(&self) -> bool {
        matches!(self.local_reserved_2bits, Some(bits) if bits != 0)
    }
    /// Returns `true` if a global OPS carries reserved `ops_mlayer_info_idc == 3` (§ 6.10.2).
    pub fn has_reserved_mlayer_info_idc(&self) -> bool {
        self.mlayer_info_idc == Some(OPS_MLAYER_INFO_IDC_RESERVED)
    }
}
impl OperatingPointPayload {
    /// Returns `true` if computed `opsBytes` differs from declared `ops_data_size` (§ 6.10.2).
    pub fn has_size_mismatch(&self) -> bool {
        self.declared_size_bytes != self.computed_size_bytes
    }
}
noop_parsers! {
    /// Parses an `operating_point_set_obu()` (AV2 § 5.10).
    parse_operating_point_set(xlayer_id: ExtendedLayerId) -> OperatingPointSet => parse_operating_point_set_with_reader;
}
pub(crate) fn parse_operating_point_set_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    xlayer_id: ExtendedLayerId,
) -> Result<OperatingPointSet> {
    sr.in_struct("operating_point_set_obu", Some("5.10"), |sr| {
        sr_lets! { sr; flag reset_flag = "ops_reset_flag", u8(4) ops_id, u8(3) ops_cnt, }
        let (mut priority, mut intent, mut mlayer_info_idc, mut local_reserved_2bits) =
            (None, None, None, None);
        let (mut intent_present, mut ptl_present, mut color_info_present) = (false, false, false);
        let mut payloads = Vec::new();
        if ops_cnt > 0 {
            sr_lets! { sr;
                u8(4) prio = "ops_priority", u8(7) int = "ops_intent",
                flag ip = "ops_intent_present_flag", flag pp = "ops_ptl_present_flag",
                flag cp = "ops_color_info_present_flag",
            }
            (
                priority,
                intent,
                intent_present,
                ptl_present,
                color_info_present,
            ) = (Some(prio), Some(int), ip, pp, cp);
            if xlayer_id.is_global() {
                mlayer_info_idc = Some(sr.read_bits_u8("ops_mlayer_info_idc", 2)?);
            } else {
                local_reserved_2bits = Some(sr.read_bits_u8("ops_reserved_2bits", 2)?);
            }
            payloads = sr.read_loop_vec("i", usize::from(ops_cnt), |sr, idx| {
                parse_operating_point_payload(
                    sr,
                    xlayer_id,
                    idx as u8,
                    (ip, pp, cp, mlayer_info_idc),
                )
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
fn parse_operating_point_payload<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    xlayer_id: ExtendedLayerId,
    index: u8,
    (intent_present, ptl_present, color_info_present, mlayer_info_idc): (
        bool,
        bool,
        bool,
        Option<u8>,
    ),
) -> Result<OperatingPointPayload> {
    sr.in_struct("operating_point_payload", Some("5.11"), |sr| {
        let declared_size_bytes = sr.read_leb128("ops_data_size")?;
        let start_bits = sr.consumed_bits();
        let is_global = xlayer_id.is_global();
        let op_intent = sr.read_opt_bits_u8(
            intent_present,
            "ops_op_intent",
            7,
            "!ops_intent_present_flag",
        )?;
        let (aggregate_info, local_ptl) = match (ptl_present, is_global) {
            (true, true) => (
                Some(crate::headers::parse_aggregate_info_fields(
                    sr,
                    "ops_aggregate_info",
                    "5.11.1",
                    OPS_AGG_FIELDS,
                )?),
                None,
            ),
            (true, false) => (None, Some(parse_ops_seq_ptl(sr, xlayer_id)?)),
            (false, _) => (None, None),
        };
        let color_info = sr.read_if(color_info_present, parse_ops_color_info)?;
        let dm_present = sr.read_flag("ops_decoder_model_info_for_this_op_present_flag")?;
        let decoder_model_info = sr.read_if(dm_present, |sr| {
            crate::headers::parse_decoder_model_info(
                sr,
                "ops_decoder_model_info",
                "5.11.3",
                [
                    "ops_decoder_buffer_delay",
                    "ops_encoder_buffer_delay",
                    "ops_low_delay_mode_flag",
                ],
            )
        })?;
        let delay_present = sr.read_flag("ops_initial_display_delay_present_flag")?;
        let initial_display_delay_minus_1 = sr.read_opt_bits_u8(
            delay_present,
            "ops_initial_display_delay_minus_1",
            4,
            "!ops_initial_display_delay_present_flag",
        )?;
        let (xlayer_map, xlayer_entries) = if is_global {
            let map = sr.read_bits("ops_xlayer_map", 31)?;
            let entries = sr.read_mask_vec("xlayer", map, 31, |sr, j| {
                let xid = ExtendedLayerId::from_bits(j);
                Ok(OpsXlayerEntry {
                    xlayer_id: xid,
                    ptl_info: sr.read_if(ptl_present, |sr| parse_ops_seq_ptl(sr, xid))?,
                    mlayer: parse_global_mlayer_source(sr, mlayer_info_idc)?,
                })
            })?;
            (Some(map), entries)
        } else {
            (
                None,
                vec![OpsXlayerEntry {
                    xlayer_id,
                    ptl_info: local_ptl,
                    mlayer: OpsMlayerSource::Explicit(parse_ops_mlayer_info(sr)?),
                }],
            )
        };
        sr.byte_align_zero()?;
        let computed_size_bytes =
            u32::try_from(sr.consumed_bits().saturating_sub(start_bits) / 8).unwrap_or(0);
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
        Some(2) if sr.read_flag("ops_mlayer_explicit_info_flag")? => {
            Ok(OpsMlayerSource::Explicit(parse_ops_mlayer_info(sr)?))
        }
        Some(2) => Ok(OpsMlayerSource::Inherited {
            embedded_ops_id: sr.read_bits_u8("ops_embedded_ops_id", 4)?,
            embedded_op_index: sr.read_bits_u8("ops_embedded_op_index", 3)?,
        }),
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
fn parse_ops_seq_ptl<O: SyntaxObserver>(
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
/// Parsed `ops_decoder_model_info()` syntax (AV2 § 5.11.3).
pub type OpsDecoderModelInfo = crate::headers::DecoderModelInfo;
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
        Ok(OpsColorInfo {
            color_description_idc,
            color_primaries: primaries.map(|p| p.0),
            transfer_characteristics: primaries.map(|p| p.1),
            matrix_coefficients: primaries.map(|p| p.2),
            full_range_flag: sr.read_flag("ops_full_range_flag")?,
        })
    })
}
fn parse_ops_mlayer_info<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<OpsMlayerInfo> {
    sr.in_struct("ops_mlayer_info", Some("5.11.5"), |sr| {
        let mlayer_map = sr.read_bits_u8("ops_mlayer_map", 8)?;
        let tlayer_maps = sr.read_mask_vec("mlayer", u32::from(mlayer_map), 8, |sr, j| {
            Ok((j, sr.read_bits_u8("ops_tlayer_map", 4)?))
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
    fn one_payload(
        ops_id: u32,
        flags: &str,
        tail2: u32,
        delta: u32,
        body_fn: impl FnOnce(&mut Bits),
    ) -> Vec<u8> {
        let mut body = Bits::default();
        body_fn(&mut body);
        let len = (body.bit_len() / 8) as u32 + delta;
        let mut b = Bits::default();
        tbits! { b; bit(0), f(ops_id, 4), f(1, 3), f(0, 4), f(0, 7), raw(flags), f(tail2, 2), f(len, 8) }
        b.append(&body);
        b.into_bytes()
    }
    #[test]
    fn ops_global_local_payload_and_error_cases() {
        let ops = parse_ops(
            ExtendedLayerId::from_bits(2),
            |b| tbits! { b; bit(0), f(3, 4), f(0, 3) },
        )
        .unwrap();
        assert_eq!(
            (ops.reset_flag, ops.ops_id, ops.ops_cnt, ops.is_global()),
            (false, 3, 0, false)
        );
        assert!(
            ops.payloads.is_empty() && ops.priority.is_none() && ops.local_reserved_2bits.is_none()
        );
        let g_min = one_payload(
            0,
            "000",
            0,
            0,
            |p| tbits! { p; raw("00"), f(0b1, 31), align() },
        );
        let ops = parse_operating_point_set(&mut reader_at_zero(&g_min), GLOBAL_XLAYER_ID).unwrap();
        let p0 = &ops.payloads[0];
        assert_eq!(
            (
                ops.is_global(),
                ops.ops_cnt,
                ops.mlayer_info_idc,
                p0.xlayer_map,
                p0.xlayer_entries.len(),
                p0.has_size_mismatch(),
                p0.xlayer_entries[0].xlayer_id
            ),
            (
                true,
                1,
                Some(0),
                Some(0b1),
                1,
                false,
                ExtendedLayerId::from_bits(0)
            )
        );
        assert!(matches!(
            p0.xlayer_entries[0].mlayer,
            OpsMlayerSource::Absent
        ));
        let loc_res = one_payload(
            1,
            "000",
            0b10,
            0,
            |p| tbits! { p; raw("00"), f(0, 8), align() },
        );
        let ops =
            parse_operating_point_set(&mut reader_at_zero(&loc_res), ExtendedLayerId::from_bits(4))
                .unwrap();
        assert_eq!(
            (
                ops.local_reserved_2bits,
                ops.has_nonzero_local_reserved_bits(),
                ops.has_reserved_mlayer_info_idc()
            ),
            (Some(0b10), true, false)
        );
        let g_res = one_payload(
            0,
            "000",
            3,
            0,
            |p| tbits! { p; raw("00"), f(0b1, 31), align() },
        );
        let ops = parse_operating_point_set(&mut reader_at_zero(&g_res), GLOBAL_XLAYER_ID).unwrap();
        assert_eq!(
            (ops.mlayer_info_idc, ops.has_reserved_mlayer_info_idc()),
            (Some(3), true)
        );
        assert!(matches!(
            ops.payloads[0].xlayer_entries[0].mlayer,
            OpsMlayerSource::Absent
        ));
        let mismatch = one_payload(
            0,
            "000",
            0,
            1,
            |p| tbits! { p; raw("00"), f(0, 8), align() },
        );
        let pm = &parse_operating_point_set(
            &mut reader_at_zero(&mismatch),
            ExtendedLayerId::from_bits(1),
        )
        .unwrap()
        .payloads[0];
        assert_eq!(
            (pm.declared_size_bytes, pm.has_size_mismatch()),
            (pm.computed_size_bytes + 1, true)
        );
        let ptl_res = one_payload(
            0,
            "010",
            0,
            0,
            |p| tbits! { p; f(0, 5), f(0, 5), bit(0), f(0, 3), f(0b01, 2), raw("00"), f(0, 8), align() },
        );
        let ops =
            parse_operating_point_set(&mut reader_at_zero(&ptl_res), ExtendedLayerId::from_bits(2))
                .unwrap();
        let ptl = ops.payloads[0].xlayer_entries[0].ptl_info.as_ref().unwrap();
        assert_eq!(
            (ptl.reserved_2bits, ptl.target_xlayer_id),
            (0b01, ExtendedLayerId::from_bits(2))
        );
        let inherited = one_payload(
            0,
            "000",
            2,
            0,
            |p| tbits! { p; raw("00"), f(0b11, 31), bit(1), f(0, 8), bit(0), f(0, 4), f(5, 3), align() },
        );
        let ops =
            parse_operating_point_set(&mut reader_at_zero(&inherited), GLOBAL_XLAYER_ID).unwrap();
        let es = &ops.payloads[0].xlayer_entries;
        assert!(es.len() == 2 && matches!(es[0].mlayer, OpsMlayerSource::Explicit(_)));
        assert!(
            matches!(es[1].mlayer, OpsMlayerSource::Inherited { embedded_ops_id: 0, embedded_op_index: 5 } if 5 >= ops.ops_cnt)
        );
        let rich = one_payload(
            2,
            "001",
            0,
            0,
            |p| tbits! { p; rg(0, 2), f(1, 8), f(13, 8), f(6, 8), raw("11"), uvlc(10), uvlc(20), raw("11"), f(3, 4), f(0b1, 8), f(0b101, 4), align() },
        );
        let pr =
            &parse_operating_point_set(&mut reader_at_zero(&rich), ExtendedLayerId::from_bits(1))
                .unwrap()
                .payloads[0];
        let (c, dm) = (
            pr.color_info.as_ref().unwrap(),
            pr.decoder_model_info.as_ref().unwrap(),
        );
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
            panic!()
        };
        assert_eq!(
            (ml.mlayer_map, ml.tlayer_maps.as_slice()),
            (1, &[(0, 0b101)][..])
        );
        assert!(
            parse_ops(
                ExtendedLayerId::from_bits(0),
                |b| tbits! { b; bit(0), f(0, 4), f(1, 3) }
            )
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
