// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 sequence-header child-config writers (§ 5.4.3 – § 5.4.8, `ENC-BITSTREAM-WRITER`).

use crate::headers::sequence::{
    DrlReorder, SequenceInterConfig, SequenceIntraConfig, SequencePartitionConfig,
    SequenceSccConfig, SequenceSegmentConfig, SequenceTqEntropyConfig,
};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult, reject_seq};
use crate::write::segment::write_seg_info;

const MOTION_MODES: usize = 5;
const INTERINTRA: usize = 1;
const DELTAWARP: usize = 3;
const MAX_REF_MV_STACK_SIZE: u32 = 6;
const MAX_REF_BV_STACK_SIZE: u32 = 4;
const SELECT_SCREEN_CONTENT_TOOLS: u8 = 2;
const SELECT_INTEGER_MV: u8 = 2;

/// Writes `sequence_partition_config()` (AV2 v1.0.0 § 5.4.3), the exact inverse of [`crate::headers::sequence::parse_sequence_partition_config`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_partition_config(
    writer: &mut BitWriter,
    config: &SequencePartitionConfig,
    monochrome: bool,
    single_picture: bool,
) -> WriteResult<()> {
    writer.draft(|w| {
        w.write_flag(config.use_256x256_superblock)?;
        if config.use_256x256_superblock {
            reject_seq(config.use_128x128_superblock, "use_128x128_superblock")?;
        } else {
            w.write_flag(config.use_128x128_superblock)?;
        }
        if monochrome {
            reject_seq(config.enable_sdp, "enable_sdp")?;
        } else {
            w.write_flag(config.enable_sdp)?;
        }
        if config.enable_sdp && !single_picture {
            w.write_flag(config.enable_extended_sdp)?;
        } else {
            reject_seq(config.enable_extended_sdp, "enable_extended_sdp")?;
        }
        w.write_flag(config.enable_ext_partitions)?;
        if config.enable_ext_partitions {
            w.write_flag(config.enable_uneven_4way_partitions)?;
        } else {
            reject_seq(
                config.enable_uneven_4way_partitions,
                "enable_uneven_4way_partitions",
            )?;
        }
        w.write_flag(config.reduce_pb_aspect_ratio)?;
        if config.reduce_pb_aspect_ratio {
            let log2_minus_1 = match config.max_pb_aspect_ratio {
                2 => 0,
                4 => 1,
                _ => {
                    return Err(WriteError::NonCanonicalSequenceValue {
                        what: "max_pb_aspect_ratio",
                    });
                }
            };
            w.write_bits_u8(log2_minus_1, 1)?;
        } else {
            reject_seq(config.max_pb_aspect_ratio != 8, "max_pb_aspect_ratio")?;
        }
        Ok(())
    })
}

/// Writes `sequence_segment_config()` (AV2 v1.0.0 § 5.4.4), the exact inverse of [`crate::headers::sequence::parse_sequence_segment_config`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_segment_config(
    writer: &mut BitWriter,
    config: &SequenceSegmentConfig,
) -> WriteResult<()> {
    writer.draft(|w| {
        let expected_max = if config.enable_ext_seg { 16 } else { 8 };
        reject_seq(config.max_segments != expected_max, "max_segments")?;
        reject_seq(
            config.seq_allow_seg_info_change.is_some() != config.seq_seg_info_present_flag
                || config.segment_info.is_some() != config.seq_seg_info_present_flag,
            "seq_seg_info_present_flag",
        )?;
        w.write_flag(config.enable_ext_seg)?;
        w.write_flag(config.seq_seg_info_present_flag)?;
        if config.seq_seg_info_present_flag
            && let (Some(allow), Some(info)) = (
                config.seq_allow_seg_info_change,
                config.segment_info.as_ref(),
            )
        {
            w.write_flag(allow)?;
            write_seg_info(w, info, config.max_segments)?;
        }
        Ok(())
    })
}

/// Writes `sequence_intra_config()` (AV2 v1.0.0 § 5.4.5), the exact inverse of [`crate::headers::sequence::parse_sequence_intra_config`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_intra_config(
    writer: &mut BitWriter,
    config: &SequenceIntraConfig,
    monochrome: bool,
) -> WriteResult<()> {
    writer.draft(|w| {
        w.write_flag(config.enable_dip)?;
        w.write_flag(config.enable_intra_edge_filter)?;
        w.write_flag(config.enable_mrls)?;
        w.write_flag(config.enable_cfl_intra)?;
        if monochrome {
            reject_seq(config.cfl_ds_filter_index != 0, "cfl_ds_filter_index")?;
        } else {
            w.write_bits_u8(config.cfl_ds_filter_index, 2)?;
        }
        w.write_flag(config.enable_mhccp)?;
        w.write_flag(config.enable_ibp)
    })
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

/// Writes `sequence_inter_config()` (AV2 v1.0.0 § 5.4.6), the exact inverse of [`crate::headers::sequence::parse_sequence_inter_config`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_inter_config(
    writer: &mut BitWriter,
    config: &SequenceInterConfig,
    single_picture: bool,
) -> WriteResult<()> {
    writer.draft(|w| {
        reject_seq(
            config.seq_enabled_motion_modes[0],
            "seq_enabled_motion_modes_simple",
        )?;
        let any_motion = config.seq_enabled_motion_modes[INTERINTRA..MOTION_MODES]
            .iter()
            .any(|&e| e);
        if single_picture {
            let ok = !any_motion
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
            reject_seq(!ok, "single_picture_inter_inferred")?;
            w.write_flag(config.enable_refmvbank)?;
            write_drl_reorder(w, config.drl_reorder)?;
            w.write_ns(
                config.seq_max_bvp_drl_bits_minus_1,
                MAX_REF_BV_STACK_SIZE - 1,
            )?;
            w.write_flag(config.allow_frame_max_bvp_drl_bits)?;
            return w.write_flag(config.enable_bawp);
        }
        for mode in INTERINTRA..MOTION_MODES {
            w.write_flag(config.seq_enabled_motion_modes[mode])?;
        }
        if any_motion {
            w.write_flag(config.seq_frame_motion_modes_present_flag)?;
        } else {
            reject_seq(
                config.seq_frame_motion_modes_present_flag,
                "seq_frame_motion_modes_present_flag",
            )?;
        }
        if config.seq_enabled_motion_modes[DELTAWARP] {
            w.write_flag(config.enable_six_param_warp_delta)?;
        } else {
            reject_seq(
                config.enable_six_param_warp_delta,
                "enable_six_param_warp_delta",
            )?;
        }
        w.write_flag(config.enable_masked_compound)?;
        w.write_flag(config.enable_ref_frame_mvs)?;
        if config.enable_ref_frame_mvs {
            w.write_flag(config.reduced_ref_frame_mvs_mode)?;
        } else {
            reject_seq(
                config.reduced_ref_frame_mvs_mode,
                "reduced_ref_frame_mvs_mode",
            )?;
        }
        reject_seq(config.order_hint_bits == 0, "order_hint_bits")?;
        w.write_bits_u8(config.order_hint_bits - 1, 4)?;
        w.write_flag(config.enable_refmvbank)?;
        write_drl_reorder(w, config.drl_reorder)?;
        w.write_flag(config.explicit_ref_frame_map)?;
        reject_seq(config.num_ref_frames == 0, "num_ref_frames")?;
        let explicit_num_ref_frames = config.num_ref_frames != 8;
        w.write_flag(explicit_num_ref_frames)?;
        if explicit_num_ref_frames {
            w.write_bits_u8(config.num_ref_frames - 1, 4)?;
        }
        w.write_bits_u8(config.long_term_frame_id_bits, 3)?;
        w.write_ns(config.seq_max_drl_bits_minus_1, MAX_REF_MV_STACK_SIZE - 1)?;
        w.write_flag(config.allow_frame_max_drl_bits)?;
        w.write_ns(
            config.seq_max_bvp_drl_bits_minus_1,
            MAX_REF_BV_STACK_SIZE - 1,
        )?;
        w.write_flag(config.allow_frame_max_bvp_drl_bits)?;
        w.write_bits_u8(config.num_same_ref_compound, 2)?;
        w.write_flag(config.enable_tip)?;
        if config.enable_tip {
            w.write_flag(!config.enable_tip_output)?;
            w.write_flag(config.enable_tip_hole_fill)?;
        } else {
            reject_seq(
                config.enable_tip_output || config.enable_tip_hole_fill,
                "enable_tip_subfields",
            )?;
        }
        w.write_flag(config.enable_mv_traj)?;
        w.write_flag(config.enable_bawp)?;
        w.write_flag(config.enable_cwp)?;
        w.write_flag(config.enable_imp_msk_bld)?;
        w.write_flag(config.enable_df_sub_pu)?;
        if config.enable_tip_output && config.enable_df_sub_pu {
            w.write_flag(config.enable_tip_explicit_qp)?;
        } else {
            reject_seq(config.enable_tip_explicit_qp, "enable_tip_explicit_qp")?;
        }
        w.write_bits_u8(config.enable_opfl_refine, 2)?;
        w.write_flag(config.enable_refinemv)?;
        if config.enable_tip && (config.enable_opfl_refine != 0 || config.enable_refinemv) {
            w.write_flag(config.enable_tip_refinemv)?;
        } else {
            reject_seq(config.enable_tip_refinemv, "enable_tip_refinemv")?;
        }
        w.write_flag(config.enable_bru)?;
        w.write_flag(config.enable_adaptive_mvd)?;
        w.write_flag(config.enable_mvd_sign_derive)?;
        w.write_flag(config.enable_flex_mvres)?;
        w.write_flag(config.enable_global_motion)?;
        w.write_flag(config.enable_short_refresh_frame_flags)
    })
}

/// Writes `sequence_scc_config()` (AV2 v1.0.0 § 5.4.7), the exact inverse of [`crate::headers::sequence::parse_sequence_scc_config`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_scc_config(
    writer: &mut BitWriter,
    config: &SequenceSccConfig,
    single_picture: bool,
) -> WriteResult<()> {
    writer.draft(|w| {
        let (sct, imv) = (
            config.seq_force_screen_content_tools,
            config.seq_force_integer_mv,
        );
        if single_picture {
            return reject_seq(
                sct != SELECT_SCREEN_CONTENT_TOOLS || imv != SELECT_INTEGER_MV,
                "single_picture_scc_inferred",
            );
        }
        reject_seq(
            sct > SELECT_SCREEN_CONTENT_TOOLS,
            "seq_force_screen_content_tools",
        )?;
        reject_seq(imv > SELECT_INTEGER_MV, "seq_force_integer_mv")?;
        let choose_sct = sct == SELECT_SCREEN_CONTENT_TOOLS;
        w.write_flag(choose_sct)?;
        if !choose_sct {
            w.write_bits_u8(sct, 1)?;
        }
        if sct > 0 {
            let choose_imv = imv == SELECT_INTEGER_MV;
            w.write_flag(choose_imv)?;
            if !choose_imv {
                w.write_bits_u8(imv, 1)?;
            }
        } else {
            reject_seq(imv != SELECT_INTEGER_MV, "seq_force_integer_mv")?;
        }
        Ok(())
    })
}

/// Writes `sequence_transform_quant_entropy_config()` (AV2 v1.0.0 § 5.4.8), the exact inverse of [`crate::headers::sequence::parse_sequence_transform_quant_entropy_config`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_transform_quant_entropy_config(
    writer: &mut BitWriter,
    config: &SequenceTqEntropyConfig,
    monochrome: bool,
    single_picture: bool,
) -> WriteResult<()> {
    writer.draft(|w| {
        w.write_flag(config.enable_fsc)?;
        if config.enable_fsc {
            reject_seq(!config.enable_idtx_intra, "enable_idtx_intra")?;
        } else {
            w.write_flag(config.enable_idtx_intra)?;
        }
        w.write_flag(config.enable_intra_ist)?;
        w.write_flag(config.enable_inter_ist)?;
        if monochrome {
            reject_seq(
                config.enable_chroma_dctonly
                    || config.enable_cctx
                    || config.separate_uv_delta_q
                    || config.base_uv_dc_delta_q != 0
                    || config.uv_dc_delta_q_enabled
                    || config.base_uv_ac_delta_q != 0
                    || config.uv_ac_delta_q_enabled,
                "monochrome_chroma_fields",
            )?;
        } else {
            w.write_flag(config.enable_chroma_dctonly)?;
        }
        if single_picture {
            reject_seq(config.enable_inter_ddt, "enable_inter_ddt")?;
        } else {
            w.write_flag(config.enable_inter_ddt)?;
        }
        w.write_flag(config.reduced_tx_part_set)?;
        if !monochrome {
            w.write_flag(config.enable_cctx)?;
        }
        w.write_flag(config.enable_tcq)?;
        if config.enable_tcq && !single_picture {
            w.write_flag(config.choose_tcq_per_frame)?;
        } else {
            reject_seq(config.choose_tcq_per_frame, "choose_tcq_per_frame")?;
        }
        if config.enable_tcq && !config.choose_tcq_per_frame {
            reject_seq(config.enable_parity_hiding, "enable_parity_hiding")?;
        } else {
            w.write_flag(config.enable_parity_hiding)?;
        }
        if single_picture {
            reject_seq(
                !config.enable_avg_cdf || config.avg_cdf_type != 1,
                "single_picture_avg_cdf",
            )?;
        } else {
            w.write_flag(config.enable_avg_cdf)?;
            if config.enable_avg_cdf {
                w.write_bits_u8(config.avg_cdf_type, 1)?;
            } else {
                reject_seq(config.avg_cdf_type != 0, "avg_cdf_type")?;
            }
        }
        if !monochrome {
            w.write_flag(config.separate_uv_delta_q)?;
        }
        w.write_flag(config.equal_ac_dc_q)?;
        if config.equal_ac_dc_q {
            reject_seq(
                config.base_y_dc_delta_q != 0 || config.y_dc_delta_q_enabled,
                "base_y_dc_delta_q",
            )?;
        } else {
            w.write_bits_u8(config.base_y_dc_delta_q, 5)?;
            w.write_flag(config.y_dc_delta_q_enabled)?;
        }
        if !monochrome {
            if config.equal_ac_dc_q {
                reject_seq(
                    config.base_uv_dc_delta_q != config.base_uv_ac_delta_q,
                    "base_uv_dc_delta_q",
                )?;
                reject_seq(config.uv_dc_delta_q_enabled, "uv_dc_delta_q_enabled")?;
            } else {
                w.write_bits_u8(config.base_uv_dc_delta_q, 5)?;
                w.write_flag(config.uv_dc_delta_q_enabled)?;
            }
            w.write_bits_u8(config.base_uv_ac_delta_q, 5)?;
            w.write_flag(config.uv_ac_delta_q_enabled)?;
        }
        Ok(())
    })
}

#[cfg(test)]
include!("seq_config_tests.rs");
