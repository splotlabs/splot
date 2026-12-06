// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 sequence-header **child-config** writers — the inverse of the § 5.4.3 – § 5.4.8
//! config cascade parsers in [`crate::headers::sequence`] (`ENC-BITSTREAM-WRITER`):

use crate::headers::sequence::{
    DrlReorder, SequenceInterConfig, SequenceIntraConfig, SequencePartitionConfig,
    SequenceSccConfig, SequenceSegmentConfig, SequenceTqEntropyConfig,
};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};
use crate::write::segment::{check_seg_info_encodable, write_seg_info};

const MOTION_MODES: usize = 5;
const INTERINTRA: usize = 1;
const DELTAWARP: usize = 3;
const MAX_REF_MV_STACK_SIZE: u32 = 6;
const MAX_REF_BV_STACK_SIZE: u32 = 4;
const SELECT_SCREEN_CONTENT_TOOLS: u8 = 2;
const SELECT_INTEGER_MV: u8 = 2;

pub(super) fn check_field_width(value: u64, width_bits: u32) -> WriteResult<()> {
    let fits = width_bits >= 64 || value < (1u64 << width_bits);
    if fits {
        Ok(())
    } else {
        Err(WriteError::ValueTooWide { value, width_bits })
    }
}

/// Writes `sequence_partition_config()` (AV2 v1.0.0 § 5.4.3,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-4-3`), the exact inverse of
/// [`crate::headers::sequence::parse_sequence_partition_config`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_partition_config(
    writer: &mut BitWriter,
    config: &SequencePartitionConfig,
    monochrome: bool,
    single_picture: bool,
) -> WriteResult<()> {
    check_partition_encodable(config, monochrome, single_picture)?;

    writer.write_flag(config.use_256x256_superblock)?;
    if !config.use_256x256_superblock {
        writer.write_flag(config.use_128x128_superblock)?;
    }
    if !monochrome {
        writer.write_flag(config.enable_sdp)?;
    }
    if config.enable_sdp && !single_picture {
        writer.write_flag(config.enable_extended_sdp)?;
    }
    writer.write_flag(config.enable_ext_partitions)?;
    if config.enable_ext_partitions {
        writer.write_flag(config.enable_uneven_4way_partitions)?;
    }
    writer.write_flag(config.reduce_pb_aspect_ratio)?;
    if config.reduce_pb_aspect_ratio {
        let log2_minus_1 = partition_aspect_log2_minus_1(config.max_pb_aspect_ratio)?;
        writer.write_bits_u8(log2_minus_1, 1)?;
    }
    Ok(())
}

fn partition_aspect_log2_minus_1(max_pb_aspect_ratio: u32) -> WriteResult<u8> {
    match max_pb_aspect_ratio {
        2 => Ok(0),
        4 => Ok(1),
        _ => Err(WriteError::NonCanonicalSequenceValue {
            what: "max_pb_aspect_ratio",
        }),
    }
}

pub(crate) fn check_partition_encodable(
    config: &SequencePartitionConfig,
    monochrome: bool,
    single_picture: bool,
) -> WriteResult<()> {
    if config.use_256x256_superblock && config.use_128x128_superblock {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "use_128x128_superblock",
        });
    }
    if monochrome && config.enable_sdp {
        return Err(WriteError::NonCanonicalSequenceValue { what: "enable_sdp" });
    }
    let extended_sdp_signaled = config.enable_sdp && !single_picture;
    if !extended_sdp_signaled && config.enable_extended_sdp {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "enable_extended_sdp",
        });
    }
    if !config.enable_ext_partitions && config.enable_uneven_4way_partitions {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "enable_uneven_4way_partitions",
        });
    }
    if config.reduce_pb_aspect_ratio {
        partition_aspect_log2_minus_1(config.max_pb_aspect_ratio)?;
    } else if config.max_pb_aspect_ratio != 8 {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "max_pb_aspect_ratio",
        });
    }
    Ok(())
}

/// Writes `sequence_segment_config()` (AV2 v1.0.0 § 5.4.4,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-4-4`), the exact inverse of
/// [`crate::headers::sequence::parse_sequence_segment_config`]. It delegates to
/// [`crate::write::write_seg_info`] for the `seg_info(MaxSegments)` body (§ 5.4.9).
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_segment_config(
    writer: &mut BitWriter,
    config: &SequenceSegmentConfig,
) -> WriteResult<()> {
    check_segment_encodable(config)?;

    writer.write_flag(config.enable_ext_seg)?;
    writer.write_flag(config.seq_seg_info_present_flag)?;
    if config.seq_seg_info_present_flag {
        let allow =
            config
                .seq_allow_seg_info_change
                .ok_or(WriteError::NonCanonicalSequenceValue {
                    what: "seq_allow_seg_info_change",
                })?;
        let info = config
            .segment_info
            .as_ref()
            .ok_or(WriteError::NonCanonicalSequenceValue {
                what: "segment_info",
            })?;
        writer.write_flag(allow)?;
        write_seg_info(writer, info, config.max_segments)?;
    }
    Ok(())
}

pub(crate) fn check_segment_encodable(config: &SequenceSegmentConfig) -> WriteResult<()> {
    let expected_max = if config.enable_ext_seg { 16 } else { 8 };
    if config.max_segments != expected_max {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "max_segments",
        });
    }
    let allow_present = config.seq_allow_seg_info_change.is_some();
    let info_present = config.segment_info.is_some();
    if allow_present != config.seq_seg_info_present_flag
        || info_present != config.seq_seg_info_present_flag
    {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "seq_seg_info_present_flag",
        });
    }
    if let Some(info) = &config.segment_info {
        check_seg_info_encodable(info, config.max_segments)?;
    }
    Ok(())
}

/// Writes `sequence_intra_config()` (AV2 v1.0.0 § 5.4.5,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-4-5`), the exact inverse of
/// [`crate::headers::sequence::parse_sequence_intra_config`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_intra_config(
    writer: &mut BitWriter,
    config: &SequenceIntraConfig,
    monochrome: bool,
) -> WriteResult<()> {
    check_intra_encodable(*config, monochrome)?;

    writer.write_flag(config.enable_dip)?;
    writer.write_flag(config.enable_intra_edge_filter)?;
    writer.write_flag(config.enable_mrls)?;
    writer.write_flag(config.enable_cfl_intra)?;
    if !monochrome {
        writer.write_bits_u8(config.cfl_ds_filter_index, 2)?;
    }
    writer.write_flag(config.enable_mhccp)?;
    writer.write_flag(config.enable_ibp)?;
    Ok(())
}

pub(crate) fn check_intra_encodable(
    config: SequenceIntraConfig,
    monochrome: bool,
) -> WriteResult<()> {
    if monochrome {
        if config.cfl_ds_filter_index != 0 {
            return Err(WriteError::NonCanonicalSequenceValue {
                what: "cfl_ds_filter_index",
            });
        }
    } else {
        check_field_width(u64::from(config.cfl_ds_filter_index), 2)?;
    }
    Ok(())
}

fn write_drl_reorder(writer: &mut BitWriter, reorder: DrlReorder) -> WriteResult<()> {
    match reorder {
        DrlReorder::Disabled => writer.write_bit(1),
        DrlReorder::Constraint => {
            writer.write_bit(0)?;
            writer.write_bit(1)
        }
        DrlReorder::Always => {
            writer.write_bit(0)?;
            writer.write_bit(0)
        }
    }
}

/// Writes `sequence_inter_config()` (AV2 v1.0.0 § 5.4.6,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-4-6`), the exact inverse of
/// [`crate::headers::sequence::parse_sequence_inter_config`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_inter_config(
    writer: &mut BitWriter,
    config: &SequenceInterConfig,
    single_picture: bool,
) -> WriteResult<()> {
    check_inter_encodable(config, single_picture)?;

    if single_picture {
        writer.write_flag(config.enable_refmvbank)?;
        write_drl_reorder(writer, config.drl_reorder)?;
        writer.write_ns(
            config.seq_max_bvp_drl_bits_minus_1,
            MAX_REF_BV_STACK_SIZE - 1,
        )?;
        writer.write_flag(config.allow_frame_max_bvp_drl_bits)?;
        writer.write_flag(config.enable_bawp)?;
        return Ok(());
    }

    for mode in INTERINTRA..MOTION_MODES {
        writer.write_flag(config.seq_enabled_motion_modes[mode])?;
    }
    if any_motion_mode_enabled(config) {
        writer.write_flag(config.seq_frame_motion_modes_present_flag)?;
    }
    if config.seq_enabled_motion_modes[DELTAWARP] {
        writer.write_flag(config.enable_six_param_warp_delta)?;
    }
    writer.write_flag(config.enable_masked_compound)?;
    writer.write_flag(config.enable_ref_frame_mvs)?;
    if config.enable_ref_frame_mvs {
        writer.write_flag(config.reduced_ref_frame_mvs_mode)?;
    }
    writer.write_bits_u8(config.order_hint_bits - 1, 4)?;
    writer.write_flag(config.enable_refmvbank)?;
    write_drl_reorder(writer, config.drl_reorder)?;
    writer.write_flag(config.explicit_ref_frame_map)?;
    let explicit_num_ref_frames = config.num_ref_frames != 8;
    writer.write_flag(explicit_num_ref_frames)?;
    if explicit_num_ref_frames {
        writer.write_bits_u8(config.num_ref_frames - 1, 4)?;
    }
    writer.write_bits_u8(config.long_term_frame_id_bits, 3)?;
    writer.write_ns(config.seq_max_drl_bits_minus_1, MAX_REF_MV_STACK_SIZE - 1)?;
    writer.write_flag(config.allow_frame_max_drl_bits)?;
    writer.write_ns(
        config.seq_max_bvp_drl_bits_minus_1,
        MAX_REF_BV_STACK_SIZE - 1,
    )?;
    writer.write_flag(config.allow_frame_max_bvp_drl_bits)?;
    writer.write_bits_u8(config.num_same_ref_compound, 2)?;
    writer.write_flag(config.enable_tip)?;
    if config.enable_tip {
        writer.write_flag(!config.enable_tip_output)?;
        writer.write_flag(config.enable_tip_hole_fill)?;
    }
    writer.write_flag(config.enable_mv_traj)?;
    writer.write_flag(config.enable_bawp)?;
    writer.write_flag(config.enable_cwp)?;
    writer.write_flag(config.enable_imp_msk_bld)?;
    writer.write_flag(config.enable_df_sub_pu)?;
    if config.enable_tip_output && config.enable_df_sub_pu {
        writer.write_flag(config.enable_tip_explicit_qp)?;
    }
    writer.write_bits_u8(config.enable_opfl_refine, 2)?;
    writer.write_flag(config.enable_refinemv)?;
    if config.enable_tip && (config.enable_opfl_refine != 0 || config.enable_refinemv) {
        writer.write_flag(config.enable_tip_refinemv)?;
    }
    writer.write_flag(config.enable_bru)?;
    writer.write_flag(config.enable_adaptive_mvd)?;
    writer.write_flag(config.enable_mvd_sign_derive)?;
    writer.write_flag(config.enable_flex_mvres)?;
    writer.write_flag(config.enable_global_motion)?;
    writer.write_flag(config.enable_short_refresh_frame_flags)?;
    Ok(())
}

fn any_motion_mode_enabled(config: &SequenceInterConfig) -> bool {
    config.seq_enabled_motion_modes[INTERINTRA..MOTION_MODES]
        .iter()
        .any(|&enabled| enabled)
}

pub(crate) fn check_inter_encodable(
    config: &SequenceInterConfig,
    single_picture: bool,
) -> WriteResult<()> {
    if config.seq_enabled_motion_modes[0] {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "seq_enabled_motion_modes_simple",
        });
    }

    if single_picture {
        let inferred_ok = !any_motion_mode_enabled(config)
            && !config.seq_frame_motion_modes_present_flag
            && !config.enable_six_param_warp_delta
            && !config.enable_masked_compound
            && !config.enable_ref_frame_mvs
            && !config.reduced_ref_frame_mvs_mode
            && config.order_hint_bits == 0
            && !config.explicit_ref_frame_map
            && config.num_ref_frames == 2
            && config.long_term_frame_id_bits == 0
            && config.seq_max_drl_bits_minus_1 == 0
            && !config.allow_frame_max_drl_bits
            && config.num_same_ref_compound == 0
            && !config.enable_tip
            && !config.enable_tip_output
            && !config.enable_tip_hole_fill
            && !config.enable_mv_traj
            && !config.enable_cwp
            && !config.enable_imp_msk_bld
            && !config.enable_df_sub_pu
            && !config.enable_tip_explicit_qp
            && config.enable_opfl_refine == 0
            && !config.enable_refinemv
            && !config.enable_tip_refinemv
            && !config.enable_bru
            && !config.enable_adaptive_mvd
            && !config.enable_mvd_sign_derive
            && !config.enable_flex_mvres
            && !config.enable_global_motion
            && !config.enable_short_refresh_frame_flags;
        if !inferred_ok {
            return Err(WriteError::NonCanonicalSequenceValue {
                what: "single_picture_inter_inferred",
            });
        }
        if config.seq_max_bvp_drl_bits_minus_1 >= MAX_REF_BV_STACK_SIZE - 1 {
            return Err(WriteError::ValueOutOfRange {
                descriptor: "ns",
                value: i64::from(config.seq_max_bvp_drl_bits_minus_1),
            });
        }
        return Ok(());
    }

    if config.order_hint_bits == 0 {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "order_hint_bits",
        });
    }
    check_field_width(u64::from(config.order_hint_bits - 1), 4)?;
    if config.num_ref_frames == 0 {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "num_ref_frames",
        });
    }
    if config.num_ref_frames != 8 {
        check_field_width(u64::from(config.num_ref_frames - 1), 4)?;
    }
    check_field_width(u64::from(config.long_term_frame_id_bits), 3)?;
    check_field_width(u64::from(config.num_same_ref_compound), 2)?;
    check_field_width(u64::from(config.enable_opfl_refine), 2)?;
    if config.seq_max_drl_bits_minus_1 >= MAX_REF_MV_STACK_SIZE - 1 {
        return Err(WriteError::ValueOutOfRange {
            descriptor: "ns",
            value: i64::from(config.seq_max_drl_bits_minus_1),
        });
    }
    if config.seq_max_bvp_drl_bits_minus_1 >= MAX_REF_BV_STACK_SIZE - 1 {
        return Err(WriteError::ValueOutOfRange {
            descriptor: "ns",
            value: i64::from(config.seq_max_bvp_drl_bits_minus_1),
        });
    }

    if !any_motion_mode_enabled(config) && config.seq_frame_motion_modes_present_flag {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "seq_frame_motion_modes_present_flag",
        });
    }
    if !config.seq_enabled_motion_modes[DELTAWARP] && config.enable_six_param_warp_delta {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "enable_six_param_warp_delta",
        });
    }
    if !config.enable_ref_frame_mvs && config.reduced_ref_frame_mvs_mode {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "reduced_ref_frame_mvs_mode",
        });
    }
    if !config.enable_tip && (config.enable_tip_output || config.enable_tip_hole_fill) {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "enable_tip_subfields",
        });
    }
    if !(config.enable_tip_output && config.enable_df_sub_pu) && config.enable_tip_explicit_qp {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "enable_tip_explicit_qp",
        });
    }
    if !(config.enable_tip && (config.enable_opfl_refine != 0 || config.enable_refinemv))
        && config.enable_tip_refinemv
    {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "enable_tip_refinemv",
        });
    }
    Ok(())
}

/// Writes `sequence_scc_config()` (AV2 v1.0.0 § 5.4.7,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-4-7`), the exact inverse of
/// [`crate::headers::sequence::parse_sequence_scc_config`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_scc_config(
    writer: &mut BitWriter,
    config: &SequenceSccConfig,
    single_picture: bool,
) -> WriteResult<()> {
    check_scc_encodable(*config, single_picture)?;

    if single_picture {
        return Ok(());
    }

    let sct = config.seq_force_screen_content_tools;
    let choose_sct = sct == SELECT_SCREEN_CONTENT_TOOLS;
    writer.write_flag(choose_sct)?;
    if !choose_sct {
        writer.write_bits_u8(sct, 1)?;
    }
    if sct > 0 {
        let imv = config.seq_force_integer_mv;
        let choose_imv = imv == SELECT_INTEGER_MV;
        writer.write_flag(choose_imv)?;
        if !choose_imv {
            writer.write_bits_u8(imv, 1)?;
        }
    }
    Ok(())
}

pub(crate) fn check_scc_encodable(
    config: SequenceSccConfig,
    single_picture: bool,
) -> WriteResult<()> {
    if single_picture {
        if config.seq_force_screen_content_tools != SELECT_SCREEN_CONTENT_TOOLS
            || config.seq_force_integer_mv != SELECT_INTEGER_MV
        {
            return Err(WriteError::NonCanonicalSequenceValue {
                what: "single_picture_scc_inferred",
            });
        }
        return Ok(());
    }
    if config.seq_force_screen_content_tools > SELECT_SCREEN_CONTENT_TOOLS {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "seq_force_screen_content_tools",
        });
    }
    if config.seq_force_integer_mv > SELECT_INTEGER_MV {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "seq_force_integer_mv",
        });
    }
    if config.seq_force_screen_content_tools == 0
        && config.seq_force_integer_mv != SELECT_INTEGER_MV
    {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "seq_force_integer_mv",
        });
    }
    Ok(())
}

/// Writes `sequence_transform_quant_entropy_config()` (AV2 v1.0.0 § 5.4.8,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-4-8`), the exact inverse of
/// [`crate::headers::sequence::parse_sequence_transform_quant_entropy_config`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_transform_quant_entropy_config(
    writer: &mut BitWriter,
    config: &SequenceTqEntropyConfig,
    monochrome: bool,
    single_picture: bool,
) -> WriteResult<()> {
    check_tq_entropy_encodable(config, monochrome, single_picture)?;

    writer.write_flag(config.enable_fsc)?;
    if !config.enable_fsc {
        writer.write_flag(config.enable_idtx_intra)?;
    }
    writer.write_flag(config.enable_intra_ist)?;
    writer.write_flag(config.enable_inter_ist)?;
    if !monochrome {
        writer.write_flag(config.enable_chroma_dctonly)?;
    }
    if !single_picture {
        writer.write_flag(config.enable_inter_ddt)?;
    }
    writer.write_flag(config.reduced_tx_part_set)?;
    if !monochrome {
        writer.write_flag(config.enable_cctx)?;
    }
    writer.write_flag(config.enable_tcq)?;
    if config.enable_tcq && !single_picture {
        writer.write_flag(config.choose_tcq_per_frame)?;
    }
    let parity_hiding_inferred = config.enable_tcq && !config.choose_tcq_per_frame;
    if !parity_hiding_inferred {
        writer.write_flag(config.enable_parity_hiding)?;
    }
    if !single_picture {
        writer.write_flag(config.enable_avg_cdf)?;
        if config.enable_avg_cdf {
            writer.write_bits_u8(config.avg_cdf_type, 1)?;
        }
    }
    if !monochrome {
        writer.write_flag(config.separate_uv_delta_q)?;
    }
    writer.write_flag(config.equal_ac_dc_q)?;
    if !config.equal_ac_dc_q {
        writer.write_bits_u8(config.base_y_dc_delta_q, 5)?;
        writer.write_flag(config.y_dc_delta_q_enabled)?;
    }
    if !monochrome {
        if !config.equal_ac_dc_q {
            writer.write_bits_u8(config.base_uv_dc_delta_q, 5)?;
            writer.write_flag(config.uv_dc_delta_q_enabled)?;
        }
        writer.write_bits_u8(config.base_uv_ac_delta_q, 5)?;
        writer.write_flag(config.uv_ac_delta_q_enabled)?;
    }
    Ok(())
}

pub(crate) fn check_tq_entropy_encodable(
    config: &SequenceTqEntropyConfig,
    monochrome: bool,
    single_picture: bool,
) -> WriteResult<()> {
    if config.enable_fsc && !config.enable_idtx_intra {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "enable_idtx_intra",
        });
    }
    if monochrome
        && (config.enable_chroma_dctonly
            || config.enable_cctx
            || config.separate_uv_delta_q
            || config.base_uv_dc_delta_q != 0
            || config.uv_dc_delta_q_enabled
            || config.base_uv_ac_delta_q != 0
            || config.uv_ac_delta_q_enabled)
    {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "monochrome_chroma_fields",
        });
    }
    if single_picture && config.enable_inter_ddt {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "enable_inter_ddt",
        });
    }
    let choose_tcq_signaled = config.enable_tcq && !single_picture;
    if !choose_tcq_signaled && config.choose_tcq_per_frame {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "choose_tcq_per_frame",
        });
    }
    if config.enable_tcq && !config.choose_tcq_per_frame && config.enable_parity_hiding {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "enable_parity_hiding",
        });
    }
    if single_picture {
        if !config.enable_avg_cdf || config.avg_cdf_type != 1 {
            return Err(WriteError::NonCanonicalSequenceValue {
                what: "single_picture_avg_cdf",
            });
        }
    } else if config.enable_avg_cdf {
        check_field_width(u64::from(config.avg_cdf_type), 1)?;
    } else if config.avg_cdf_type != 0 {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "avg_cdf_type",
        });
    }
    if config.equal_ac_dc_q && (config.base_y_dc_delta_q != 0 || config.y_dc_delta_q_enabled) {
        return Err(WriteError::NonCanonicalSequenceValue {
            what: "base_y_dc_delta_q",
        });
    }
    if !config.equal_ac_dc_q {
        check_field_width(u64::from(config.base_y_dc_delta_q), 5)?;
    }
    if !monochrome {
        if !config.equal_ac_dc_q {
            check_field_width(u64::from(config.base_uv_dc_delta_q), 5)?;
        } else if config.base_uv_dc_delta_q != config.base_uv_ac_delta_q {
            return Err(WriteError::NonCanonicalSequenceValue {
                what: "base_uv_dc_delta_q",
            });
        }
        check_field_width(u64::from(config.base_uv_ac_delta_q), 5)?;
        if config.equal_ac_dc_q && config.uv_dc_delta_q_enabled {
            return Err(WriteError::NonCanonicalSequenceValue {
                what: "uv_dc_delta_q_enabled",
            });
        }
    }
    Ok(())
}

#[cfg(test)]
include!("seq_config_tests.rs");
