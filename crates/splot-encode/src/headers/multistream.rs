// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Global multistream OBU builders for `OBU_MSDO` (§ 5.6), global
//! `OBU_LAYER_CONFIGURATION_RECORD` (§ 5.8.1), global `OBU_OPERATING_POINT_SET`
//! (§ 5.10, § 5.11), and multistream mode-3 `OBU_ATLAS_SEGMENT` (§ 5.9.3).

use crate::headers::inter_stream::annexb_obu;
use crate::headers::stream::EncoderHeaderError;
use splot_core::headers::AggregateInfo;
use splot_core::headers::atlas_segment::{
    AtlasLabelSegmentInfo, AtlasModeInfo, AtlasMultistreamInfo, AtlasMultistreamSegment,
    AtlasSegment, AtlasSegmentMode,
};
use splot_core::headers::layer_config_record::{
    LayerConfigurationRecord, LcrGlobalInfo, LcrSeqProfileTierLevelInfo,
};
use splot_core::headers::operating_point_set::{
    OperatingPointPayload, OperatingPointSet, OpsAggregateInfo, OpsMlayerInfo, OpsMlayerSource,
    OpsSeqProfileTierLevelInfo, OpsXlayerEntry,
};
use splot_core::headers::sequence::{LevelIdx, ProfileIdc, Tier};
use splot_core::hls::{MultistreamDecoderOperation, SubStreamConfig};
use splot_core::obu::ParsedObu;
use splot_core::types::{
    EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType, TemporalLayerId,
};
use splot_core::write::WriteError;

/// Per-substream summary used to assemble multistream global OBUs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MultistreamSubStreamInfo {
    /// Target `obu_xlayer_id` (`0..=30`).
    pub xlayer: ExtendedLayerId,
    /// Maximum `seq_profile_idc` activated by this sub-stream.
    pub max_profile: ProfileIdc,
    /// Maximum `seq_level_idx` activated by this sub-stream.
    pub max_level: LevelIdx,
    /// Maximum `seq_tier` activated by this sub-stream.
    pub max_tier: Tier,
    /// Highest `max_mlayer_id` across sequence headers of this sub-stream.
    pub max_mlayer_id: EmbeddedLayerId,
    /// Highest `max_tlayer_id` across sequence headers of this sub-stream.
    pub max_tlayer_id: TemporalLayerId,
    /// Maximum `SeqMaxMlayerCnt` (`1..=7`) across sequence headers of this sub-stream.
    pub max_mlayer_count: u8,
    /// Active frame width in luma samples.
    pub width: u32,
    /// Active frame height in luma samples.
    pub height: u32,
}

/// Aggregate multistream descriptor shared by `OBU_MSDO`, global LCR, global
/// OPS, and multistream mode-3 `OBU_ATLAS_SEGMENT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultistreamDescriptor {
    /// Aggregate `multistream_profile_idc` (§ 5.6, § 6.6).
    pub profile_idc: ProfileIdc,
    /// Aggregate `multistream_level_idx` (§ 5.6, Annex A.4).
    pub level_idx: LevelIdx,
    /// Aggregate `multistream_tier` (§ 5.6, Annex A.4).
    pub tier: Tier,
    /// `multistream_doh_constraint_flag` / `lcr_doh_constraint_flag` (§ 6.6, § 6.8.2).
    pub doh_constraint: bool,
    /// Sub-streams in strictly ascending `xlayer` order (`2..=8`).
    pub sub_streams: Vec<MultistreamSubStreamInfo>,
}

/// Maps `profile` to a consistent `lcr_config_idc` / `ops_config_idc`
/// (Annex A.3 Table A.6).
const fn config_idc_for_profile(profile: ProfileIdc) -> u8 {
    match profile.get() {
        3 => 1,
        4 => 2,
        _ => 0,
    }
}

/// Maps `profile` to its `lcr_max_interop` / `ops_max_interop` value
/// (Annex A.2 Table A.1, Annex A.3 Table A.3).
const fn max_interop_for_profile(profile: ProfileIdc) -> u8 {
    match profile.get() {
        0 => 0,
        1 | 3 | 4 => 1,
        2 => 2,
        _ => 15,
    }
}

/// Validates that `desc.sub_streams` holds `2..=8` entries with strictly
/// ascending non-global `xlayer` IDs.
#[cold]
#[inline(never)]
fn validate_sub_streams(
    sub_streams: &[MultistreamSubStreamInfo],
) -> Result<(), EncoderHeaderError> {
    if !(2..=8).contains(&sub_streams.len()) {
        return Err(WriteError::NonCanonicalMsdo {
            what: "sub_stream_count",
        }
        .into());
    }
    let mut prev: Option<u8> = None;
    for sub in sub_streams {
        let id = sub.xlayer.get();
        if id > 30 {
            return Err(WriteError::NonCanonicalMsdo {
                what: "sub_xlayer_id",
            }
            .into());
        }
        if sub.max_mlayer_id.get() > 7 {
            return Err(WriteError::NonCanonicalOperatingPointSet {
                what: "mlayer_tlayer_maps",
            }
            .into());
        }
        if sub.max_tlayer_id.get() > 3 {
            return Err(WriteError::NonCanonicalOperatingPointSet {
                what: "mlayer_tlayer_maps",
            }
            .into());
        }
        if prev.is_some_and(|p| id <= p) {
            return Err(WriteError::NonCanonicalMsdo {
                what: "sub_xlayer_order",
            }
            .into());
        }
        prev = Some(id);
    }
    Ok(())
}

/// Builds the [`MultistreamDecoderOperation`] model for `desc` (§ 5.6) using
/// even allocation (`multistream_even_allocation_flag = 1`).
///
/// # Errors
/// Returns [`EncoderHeaderError`] if `desc.sub_streams` does not have `2..=8`
/// strictly ascending non-global extended layer IDs.
#[cold]
#[inline(never)]
pub fn build_msdo(
    desc: &MultistreamDescriptor,
) -> Result<MultistreamDecoderOperation, EncoderHeaderError> {
    validate_sub_streams(&desc.sub_streams)?;
    let count = desc.sub_streams.len();
    let mut sub_streams = [SubStreamConfig {
        sub_xlayer_id: 0,
        sub_stream_max_profile: 0,
        sub_stream_max_level: 0,
        sub_stream_max_tier: 0,
    }; 9];
    for (slot, sub) in sub_streams.iter_mut().zip(&desc.sub_streams) {
        *slot = SubStreamConfig {
            sub_xlayer_id: sub.xlayer.get(),
            sub_stream_max_profile: sub.max_profile.get(),
            sub_stream_max_level: sub.max_level.get(),
            sub_stream_max_tier: u8::from(sub.max_tier == Tier::High),
        };
    }
    Ok(MultistreamDecoderOperation {
        num_streams_minus_2: (count - 2) as u8,
        multistream_profile_idc: desc.profile_idc,
        multistream_level_idx: desc.level_idx.get(),
        multistream_tier: u8::from(desc.tier == Tier::High),
        multistream_even_allocation_flag: true,
        multistream_large_picture_idc: None,
        sub_stream_count: count as u8,
        sub_streams,
        multistream_doh_constraint_flag: desc.doh_constraint,
    })
}

/// Serializes an Annex B `OBU_MSDO` (`obu_xlayer_id = GLOBAL_XLAYER_ID`, § 5.6)
/// from `desc`.
///
/// # Errors
/// Returns [`EncoderHeaderError`] if `desc` is invalid or serialization fails.
#[cold]
#[inline(never)]
pub fn encode_msdo_obu(desc: &MultistreamDescriptor) -> Result<Vec<u8>, EncoderHeaderError> {
    let msdo = build_msdo(desc)?;
    annexb_obu(
        (
            ObuType::Msdo,
            GLOBAL_XLAYER_ID,
            EmbeddedLayerId::BASE,
            TemporalLayerId::BASE,
        ),
        &ParsedObu::Msdo(msdo),
        &[],
    )
}

/// Serializes a global (`obu_xlayer_id = GLOBAL_XLAYER_ID`)
/// `OBU_LAYER_CONFIGURATION_RECORD` (§ 5.8.1) consistent with `desc` (§ 6.8.2):
/// `lcr_global_config_record_id = global_id` (`1..=7`), `lcr_xlayer_map`
/// covering every sub-stream, `lcr_aggregate_info()`, per-xlayer
/// `lcr_seq_profile_tier_level_info()`, `lcr_doh_constraint_flag`, and optional
/// `lcr_global_atlas_id`.
///
/// # Errors
/// Returns [`EncoderHeaderError`] if `global_id` is outside `1..=7`, `atlas_id`
/// exceeds 7, `desc` is invalid, or serialization fails.
#[cold]
#[inline(never)]
pub fn encode_global_lcr_obu(
    desc: &MultistreamDescriptor,
    global_id: u8,
    atlas_id: Option<u8>,
) -> Result<Vec<u8>, EncoderHeaderError> {
    validate_sub_streams(&desc.sub_streams)?;
    if !(1..=7).contains(&global_id) {
        return Err(WriteError::NonCanonicalLayerConfigRecord {
            what: "global_config_record_id",
        }
        .into());
    }
    if atlas_id.is_some_and(|id| id > 7) {
        return Err(WriteError::NonCanonicalLayerConfigRecord {
            what: "global_atlas_id",
        }
        .into());
    }
    let xlayer_map = desc
        .sub_streams
        .iter()
        .fold(0u32, |mask, sub| mask | (1u32 << sub.xlayer.get()));
    let seq_ptl_infos = desc
        .sub_streams
        .iter()
        .map(|sub| LcrSeqProfileTierLevelInfo {
            xlayer_id: sub.xlayer.get(),
            seq_profile_idc: sub.max_profile,
            max_level_idx: sub.max_level.get(),
            tier_flag: sub.max_tier == Tier::High,
            max_mlayer_count: sub.max_mlayer_count.clamp(1, 7),
            reserved_2bits: 0,
        })
        .collect();
    let aggregate_info = (!desc.profile_idc.is_configurable()).then(|| AggregateInfo {
        config_idc: config_idc_for_profile(desc.profile_idc),
        aggregate_level_idx: desc.level_idx.get(),
        max_tier_flag: desc.tier == Tier::High,
        max_interop: max_interop_for_profile(desc.profile_idc),
    });
    let record = LayerConfigurationRecord::Global(LcrGlobalInfo {
        global_config_record_id: global_id,
        xlayer_map,
        aggregate_info_present: aggregate_info.is_some(),
        seq_ptl_info_present: true,
        global_payload_present: false,
        dependent_xlayers_flag: false,
        global_atlas_id_present: atlas_id.is_some(),
        global_purpose_id: 0,
        doh_constraint_flag: desc.doh_constraint,
        enforce_tile_alignment_flag: false,
        global_atlas_id: atlas_id,
        reserved_zero_3bits: 0,
        reserved_zero_5bits: 0,
        aggregate_info,
        seq_ptl_infos,
        payloads: Vec::new(),
    });
    annexb_obu(
        (
            ObuType::LayerConfigurationRecord,
            GLOBAL_XLAYER_ID,
            EmbeddedLayerId::BASE,
            TemporalLayerId::BASE,
        ),
        &ParsedObu::LayerConfigurationRecord(Box::new(record)),
        &[],
    )
}

#[cold]
#[inline(never)]
fn global_op_payload(
    index: u8,
    aggregate: Option<OpsAggregateInfo>,
    subs: &[MultistreamSubStreamInfo],
) -> OperatingPointPayload {
    let xlayer_map = subs
        .iter()
        .fold(0u32, |mask, sub| mask | (1u32 << sub.xlayer.get()));
    let ptl_present = aggregate.is_some();
    let mut total_bits = if ptl_present { 49u32 } else { 33u32 };
    let mut xlayer_entries = Vec::with_capacity(subs.len());
    for sub in subs {
        let max_m = sub.max_mlayer_id.get();
        let max_t = sub.max_tlayer_id.get();
        let mlayer_map = u8::MAX >> (7 - max_m);
        let tlayer_mask = (1u8 << (max_t + 1)) - 1;
        total_bits += if ptl_present { 24 } else { 8 } + 4 * u32::from(max_m + 1);
        xlayer_entries.push(OpsXlayerEntry {
            xlayer_id: sub.xlayer,
            ptl_info: ptl_present.then(|| OpsSeqProfileTierLevelInfo {
                target_xlayer_id: sub.xlayer,
                seq_profile_idc: sub.max_profile,
                level_idx: sub.max_level.get(),
                tier_flag: sub.max_tier == Tier::High,
                mlayer_count: sub.max_mlayer_count.clamp(1, 7),
                reserved_2bits: 0,
            }),
            mlayer: OpsMlayerSource::Explicit(OpsMlayerInfo {
                mlayer_map,
                tlayer_maps: (0..=max_m).map(|m| (m, tlayer_mask)).collect(),
            }),
        });
    }
    let size_bytes = total_bits.div_ceil(8);
    OperatingPointPayload {
        index,
        declared_size_bytes: size_bytes,
        computed_size_bytes: size_bytes,
        op_intent: None,
        aggregate_info: aggregate,
        color_info: None,
        decoder_model_info: None,
        initial_display_delay_minus_1: None,
        xlayer_map: Some(xlayer_map),
        xlayer_entries,
    }
}

/// Serializes global (`obu_xlayer_id = GLOBAL_XLAYER_ID`)
/// `OBU_OPERATING_POINT_SET` OBU(s) (§ 5.10, § 5.11) for `desc`.
///
/// Operating point `0` of `ops_id = 0` selects all sub-streams together; the
/// following operating points select each individual sub-stream in ascending
/// `xlayer` order. When more than 6 sub-streams are present (`> 7` operating
/// points total), the remaining single-stream operating points continue in
/// `ops_id = 1` with `ops_reset_flag = 0`.
///
/// # Errors
/// Returns [`EncoderHeaderError`] if `desc` is invalid or serialization fails.
#[cold]
#[inline(never)]
pub fn encode_global_ops_obus(
    desc: &MultistreamDescriptor,
) -> Result<Vec<Vec<u8>>, EncoderHeaderError> {
    validate_sub_streams(&desc.sub_streams)?;
    let ptl_present = !desc.profile_idc.is_configurable()
        && desc
            .sub_streams
            .iter()
            .all(|s| !s.max_profile.is_configurable());
    let mut specs: Vec<(Option<OpsAggregateInfo>, Vec<MultistreamSubStreamInfo>)> =
        Vec::with_capacity(desc.sub_streams.len() + 1);
    specs.push((
        ptl_present.then(|| OpsAggregateInfo {
            config_idc: config_idc_for_profile(desc.profile_idc),
            aggregate_level_idx: desc.level_idx.get(),
            max_tier_flag: desc.tier == Tier::High,
            max_interop: max_interop_for_profile(desc.profile_idc),
        }),
        desc.sub_streams.clone(),
    ));
    for &sub in &desc.sub_streams {
        specs.push((
            ptl_present.then(|| OpsAggregateInfo {
                config_idc: config_idc_for_profile(sub.max_profile),
                aggregate_level_idx: sub.max_level.get(),
                max_tier_flag: sub.max_tier == Tier::High,
                max_interop: max_interop_for_profile(sub.max_profile),
            }),
            vec![sub],
        ));
    }
    let mut obus = Vec::with_capacity(specs.len().div_ceil(7));
    for (ops_id, chunk) in specs.chunks(7).enumerate() {
        let payloads: Vec<OperatingPointPayload> = chunk
            .iter()
            .enumerate()
            .map(|(idx, (agg, subs))| global_op_payload(idx as u8, *agg, subs))
            .collect();
        let ops = OperatingPointSet {
            xlayer_id: GLOBAL_XLAYER_ID,
            reset_flag: ops_id == 0,
            ops_id: ops_id as u8,
            ops_cnt: payloads.len() as u8,
            priority: Some(0),
            intent: Some(0),
            intent_present: false,
            ptl_present,
            color_info_present: false,
            mlayer_info_idc: Some(1),
            local_reserved_2bits: None,
            payloads,
        };
        obus.push(annexb_obu(
            (
                ObuType::OperatingPointSet,
                GLOBAL_XLAYER_ID,
                EmbeddedLayerId::BASE,
                TemporalLayerId::BASE,
            ),
            &ParsedObu::OperatingPointSet(Box::new(ops)),
            &[],
        )?);
    }
    Ok(obus)
}

/// Serializes a global (`obu_xlayer_id = GLOBAL_XLAYER_ID`) multistream mode-3
/// (`AtlasSegmentMode::Multistream`, § 5.9.3) `OBU_ATLAS_SEGMENT` laying out
/// `desc.sub_streams` side-by-side horizontally on a `(sum width, max height)`
/// canvas with `atlas_segment_id = 0` and inferred segment labels `0..N`.
///
/// # Errors
/// Returns [`EncoderHeaderError`] if `desc` is invalid, any sub-stream has zero
/// dimensions, the total canvas width overflows `u32::MAX - 1`, or
/// serialization fails.
#[cold]
#[inline(never)]
pub fn encode_multistream_atlas_obu(
    desc: &MultistreamDescriptor,
) -> Result<Vec<u8>, EncoderHeaderError> {
    validate_sub_streams(&desc.sub_streams)?;
    let mut canvas_width = 0u32;
    let mut canvas_height = 0u32;
    let mut segments = Vec::with_capacity(desc.sub_streams.len());
    for sub in &desc.sub_streams {
        if sub.width == 0 || sub.height == 0 {
            return Err(WriteError::NonCanonicalAtlasSegment {
                what: "zero_segment_dimension",
            }
            .into());
        }
        let next_width = canvas_width
            .checked_add(sub.width)
            .filter(|&w| w < u32::MAX)
            .ok_or(WriteError::NonCanonicalAtlasSegment {
                what: "canvas_width_overflow",
            })?;
        segments.push(AtlasMultistreamSegment {
            input_stream_id: sub.xlayer.get(),
            top_left_pos_x: canvas_width,
            top_left_pos_y: 0,
            width: sub.width,
            height: sub.height,
            alpha_segment_flag: false,
        });
        canvas_width = next_width;
        canvas_height = canvas_height.max(sub.height);
    }
    let count = desc.sub_streams.len();
    let atlas = AtlasSegment {
        atlas_segment_id: 0,
        mode: AtlasSegmentMode::Multistream,
        num_segments: count as u32,
        mode_info: AtlasModeInfo::Multistream(AtlasMultistreamInfo {
            width: canvas_width,
            height: canvas_height,
            num_atlas_segments_minus_1: (count - 1) as u32,
            alpha_segments_present: None,
            background: None,
            segments,
        }),
        label: AtlasLabelSegmentInfo {
            signaled_atlas_segment_ids: false,
            segment_ids: (0..count as u8).collect(),
        },
    };
    annexb_obu(
        (
            ObuType::AtlasSegment,
            GLOBAL_XLAYER_ID,
            EmbeddedLayerId::BASE,
            TemporalLayerId::BASE,
        ),
        &ParsedObu::AtlasSegment(Box::new(atlas)),
        &[],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_core::annexb::parse_annex_b_obus;
    use splot_core::obu::PayloadStatus;

    fn sample_desc(count: usize) -> MultistreamDescriptor {
        let xlayers = [1u8, 3, 5, 7, 9, 11, 13, 15];
        let sub_streams = xlayers[..count]
            .iter()
            .enumerate()
            .map(|(i, &x)| MultistreamSubStreamInfo {
                xlayer: ExtendedLayerId::from_bits(x),
                max_profile: ProfileIdc::Main420Ip0,
                max_level: LevelIdx::from_bits(0),
                max_tier: Tier::Main,
                max_mlayer_id: EmbeddedLayerId::BASE,
                max_tlayer_id: TemporalLayerId::BASE,
                max_mlayer_count: 1,
                width: 64 + 16 * (i as u32),
                height: 64,
            })
            .collect();
        MultistreamDescriptor {
            profile_idc: ProfileIdc::Main420Ip0,
            level_idx: LevelIdx::from_bits(4),
            tier: Tier::Main,
            doh_constraint: true,
            sub_streams,
        }
    }

    #[test]
    fn multistream_global_obus_round_trip() {
        let desc = sample_desc(2);

        let msdo_bytes = encode_msdo_obu(&desc).unwrap();
        let obus = parse_annex_b_obus(&msdo_bytes).unwrap();
        assert_eq!(obus.len(), 1);
        assert_eq!(obus[0].header.obu_type, ObuType::Msdo);
        assert_eq!(obus[0].header.extended_layer_id, GLOBAL_XLAYER_ID);
        assert_eq!(obus[0].header.header_size_bytes, 1);
        let PayloadStatus::Parsed(ParsedObu::Msdo(msdo)) = obus[0].payload_status().unwrap() else {
            panic!("expected MSDO");
        };
        assert_eq!(msdo.num_streams_minus_2, 0);
        assert_eq!(msdo.sub_streams()[0].sub_xlayer_id, 1);
        assert_eq!(msdo.sub_streams()[1].sub_xlayer_id, 3);
        assert!(msdo.multistream_doh_constraint_flag);

        let lcr_bytes = encode_global_lcr_obu(&desc, 1, Some(0)).unwrap();
        let obus = parse_annex_b_obus(&lcr_bytes).unwrap();
        assert_eq!(obus.len(), 1);
        assert_eq!(obus[0].header.extended_layer_id, GLOBAL_XLAYER_ID);
        assert_eq!(obus[0].header.header_size_bytes, 2);
        let PayloadStatus::Parsed(ParsedObu::LayerConfigurationRecord(lcr)) =
            obus[0].payload_status().unwrap()
        else {
            panic!("expected global LCR");
        };
        let LayerConfigurationRecord::Global(global) = *lcr else {
            panic!("expected global variant");
        };
        assert_eq!(global.global_config_record_id, 1);
        assert_eq!(global.xlayer_map, (1 << 1) | (1 << 3));
        assert_eq!(global.global_atlas_id, Some(0));
        assert!(global.doh_constraint_flag);

        let ops_list = encode_global_ops_obus(&desc).unwrap();
        assert_eq!(ops_list.len(), 1);
        let obus = parse_annex_b_obus(&ops_list[0]).unwrap();
        let PayloadStatus::Parsed(ParsedObu::OperatingPointSet(ops)) =
            obus[0].payload_status().unwrap()
        else {
            panic!("expected global OPS");
        };
        assert_eq!(ops.ops_id, 0);
        assert_eq!(ops.ops_cnt, 3);
        assert_eq!(ops.payloads[0].xlayer_map, Some((1 << 1) | (1 << 3)));
        assert_eq!(ops.payloads[1].xlayer_map, Some(1 << 1));
        assert_eq!(ops.payloads[2].xlayer_map, Some(1 << 3));

        let atlas_bytes = encode_multistream_atlas_obu(&desc).unwrap();
        let obus = parse_annex_b_obus(&atlas_bytes).unwrap();
        let PayloadStatus::Parsed(ParsedObu::AtlasSegment(atlas)) =
            obus[0].payload_status().unwrap()
        else {
            panic!("expected global multistream atlas");
        };
        assert_eq!(atlas.mode, AtlasSegmentMode::Multistream);
        let AtlasModeInfo::Multistream(info) = atlas.mode_info else {
            panic!("expected multistream info");
        };
        assert_eq!((info.width, info.height), (144, 64));
        assert_eq!(info.segments[0].input_stream_id, 1);
        assert_eq!(info.segments[0].top_left_pos_x, 0);
        assert_eq!(info.segments[1].input_stream_id, 3);
        assert_eq!(info.segments[1].top_left_pos_x, 64);
    }

    #[test]
    fn eight_stream_global_ops_splits_across_two_sets() {
        let desc = sample_desc(8);
        let ops_list = encode_global_ops_obus(&desc).unwrap();
        assert_eq!(ops_list.len(), 2);
        let first = parse_annex_b_obus(&ops_list[0]).unwrap();
        let second = parse_annex_b_obus(&ops_list[1]).unwrap();
        let PayloadStatus::Parsed(ParsedObu::OperatingPointSet(ops0)) =
            first[0].payload_status().unwrap()
        else {
            panic!("expected OPS 0");
        };
        let PayloadStatus::Parsed(ParsedObu::OperatingPointSet(ops1)) =
            second[0].payload_status().unwrap()
        else {
            panic!("expected OPS 1");
        };
        assert!(ops0.reset_flag);
        assert_eq!((ops0.ops_id, ops0.ops_cnt), (0, 7));
        assert!(!ops1.reset_flag);
        assert_eq!((ops1.ops_id, ops1.ops_cnt), (1, 2));
    }

    #[test]
    fn multistream_builders_reject_invalid_inputs() {
        let mut desc = sample_desc(2);
        desc.sub_streams.truncate(1);
        assert!(encode_msdo_obu(&desc).is_err());

        let mut dup = sample_desc(2);
        dup.sub_streams[1].xlayer = dup.sub_streams[0].xlayer;
        assert!(encode_msdo_obu(&dup).is_err());

        let valid = sample_desc(2);
        assert!(encode_global_lcr_obu(&valid, 0, None).is_err());
        assert!(encode_global_lcr_obu(&valid, 8, None).is_err());
        assert!(encode_global_lcr_obu(&valid, 1, Some(8)).is_err());

        let mut zero_dim = sample_desc(2);
        zero_dim.sub_streams[0].width = 0;
        assert!(encode_multistream_atlas_obu(&zero_dim).is_err());

        let mut bad_ml = sample_desc(2);
        bad_ml.sub_streams[0].max_mlayer_id = EmbeddedLayerId::from_bits(8);
        assert!(encode_global_ops_obus(&bad_ml).is_err());

        let mut bad_tl = sample_desc(2);
        bad_tl.sub_streams[0].max_tlayer_id = TemporalLayerId::from_bits(4);
        assert!(encode_global_ops_obus(&bad_tl).is_err());

        let mut cfg_desc = sample_desc(2);
        cfg_desc.profile_idc = ProfileIdc::Configurable;
        let lcr_bytes = encode_global_lcr_obu(&cfg_desc, 1, None).unwrap();
        let lcr_obus = parse_annex_b_obus(&lcr_bytes).unwrap();
        let PayloadStatus::Parsed(ParsedObu::LayerConfigurationRecord(lcr)) =
            lcr_obus[0].payload_status().unwrap()
        else {
            panic!("expected global LCR");
        };
        let LayerConfigurationRecord::Global(global) = *lcr else {
            panic!("expected global variant");
        };
        assert!(!global.aggregate_info_present);
        let ops_list = encode_global_ops_obus(&cfg_desc).unwrap();
        let ops_obus = parse_annex_b_obus(&ops_list[0]).unwrap();
        let PayloadStatus::Parsed(ParsedObu::OperatingPointSet(ops)) =
            ops_obus[0].payload_status().unwrap()
        else {
            panic!("expected global OPS");
        };
        assert!(!ops.ptl_present);
    }
}
