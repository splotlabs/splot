// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header quantization writers (§ 5.18.6 / § 5.18.7.8 / § 5.18.2, `ENC-BITSTREAM-WRITER`).

use crate::headers::frame::{
    DeltaQParams, LosslessInfo, MAX_PIC_QM_NUM, QmSetLevels, QuantizationParams,
    SegmentationParams, SetupQmParams, ceil_log2, get_qindex_ignore_delta_q,
};
use crate::headers::sequence::SequenceHeader;
use crate::segment::MAX_SEGMENTS;
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult, ensure_fh};

#[cfg(test)]
const DELTA_Q_MIN: i32 = -(1 << 6);
#[cfg(test)]
const DELTA_Q_MAX: i32 = (1 << 6) - 1;

/// Writes `read_delta_q()` (AV2 v1.0.0 § 5.18.6.3), the inverse of [`crate::headers::frame::read_delta_q`].
///
/// # Errors
/// Returns [`WriteError`] if `delta_q` is out of the `su(7)` range.
pub fn write_read_delta_q(writer: &mut BitWriter, delta_q: i32) -> WriteResult<()> {
    writer.draft(|w| {
        if delta_q == 0 {
            w.write_bit(0)
        } else {
            w.write_bit(1)?;
            w.write_su(delta_q, 7)
        }
    })
}

/// Writes `quantization_params()` (AV2 v1.0.0 § 5.18.6.1), the inverse of [`crate::headers::frame::parse_quantization_params`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_quantization_params(
    writer: &mut BitWriter,
    params: &QuantizationParams,
    seq: &SequenceHeader,
    tip_frame_as_output: bool,
) -> WriteResult<()> {
    writer.draft(|w| {
        let tq =
            seq.transform_quant_entropy
                .as_ref()
                .ok_or(WriteError::UnwritableSequenceHeader {
                    feature: "AV2-5.4.8-SEQUENCE-TQ-ENTROPY-CONFIG",
                })?;
        w.write_bits(params.base_q_idx, if seq.bit_depth() == 8 { 8 } else { 9 })?;
        if !tip_frame_as_output && tq.y_dc_delta_q_enabled {
            write_read_delta_q(w, params.delta_q_y_dc)?;
        } else {
            ensure_fh(params.delta_q_y_dc == 0, "delta_q_y_dc")?;
        }
        let uv_dc_coded = !tip_frame_as_output && tq.uv_dc_delta_q_enabled;
        let uv_ac_coded = tq.uv_ac_delta_q_enabled;
        if seq.num_planes() <= 1 || !(uv_ac_coded || uv_dc_coded) {
            return ensure_fh(
                !params.diff_uv_delta
                    && params.delta_q_u_dc == 0
                    && params.delta_q_u_ac == 0
                    && params.delta_q_v_dc == 0
                    && params.delta_q_v_ac == 0,
                "quant_chroma_delta",
            );
        }
        if tq.separate_uv_delta_q {
            w.write_flag(params.diff_uv_delta)?;
        } else {
            ensure_fh(!params.diff_uv_delta, "diff_uv_delta")?;
        }
        write_chroma_pair(
            w,
            params.delta_q_u_dc,
            params.delta_q_u_ac,
            uv_dc_coded,
            uv_ac_coded,
            tq.equal_ac_dc_q,
            ("delta_q_u_dc", "delta_q_u_ac"),
        )?;
        if params.diff_uv_delta {
            write_chroma_pair(
                w,
                params.delta_q_v_dc,
                params.delta_q_v_ac,
                uv_dc_coded,
                uv_ac_coded,
                tq.equal_ac_dc_q,
                ("delta_q_v_dc", "delta_q_v_ac"),
            )
        } else {
            ensure_fh(
                params.delta_q_v_dc == params.delta_q_u_dc
                    && params.delta_q_v_ac == params.delta_q_u_ac,
                "quant_v_inferred",
            )
        }
    })
}

fn write_chroma_pair(
    w: &mut BitWriter,
    dc: i32,
    ac: i32,
    dc_coded: bool,
    ac_coded: bool,
    equal_ac_dc_q: bool,
    (what_dc, what_ac): (&'static str, &'static str),
) -> WriteResult<()> {
    if equal_ac_dc_q {
        ensure_fh(dc == ac, what_dc)?;
    }
    if dc_coded {
        write_read_delta_q(w, dc)?;
    } else if !equal_ac_dc_q {
        ensure_fh(dc == 0, what_dc)?;
    }
    if ac_coded {
        write_read_delta_q(w, ac)
    } else {
        ensure_fh(ac == 0, what_ac)
    }
}

/// Writes `setup_qm_params()` (AV2 v1.0.0 § 5.18.6.2), the inverse of [`crate::headers::frame::parse_setup_qm_params`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_setup_qm_params(
    writer: &mut BitWriter,
    qm: &SetupQmParams,
    seq: &SequenceHeader,
    segmentation_enabled: bool,
) -> WriteResult<()> {
    writer.draft(|w| {
        let tq =
            seq.transform_quant_entropy
                .as_ref()
                .ok_or(WriteError::UnwritableSequenceHeader {
                    feature: "AV2-5.4.8-SEQUENCE-TQ-ENTROPY-CONFIG",
                })?;
        w.write_flag(qm.using_qmatrix)?;
        if !qm.using_qmatrix {
            return ensure_fh(
                qm.pic_qm_num_minus_1 == 0
                    && qm.levels.iter().all(|l| *l == QmSetLevels::default()),
                "setup_qm_disabled",
            );
        }
        if segmentation_enabled {
            w.write_bits_u8(qm.pic_qm_num_minus_1, 2)?;
        } else {
            ensure_fh(qm.pic_qm_num_minus_1 == 0, "pic_qm_num_minus_1")?;
        }
        let qm_num = usize::from(qm.pic_qm_num_minus_1) + 1;
        for (i, level) in qm.levels.iter().enumerate() {
            if i >= qm_num {
                ensure_fh(*level == QmSetLevels::default(), "qm_level_beyond_num")?;
                continue;
            }
            w.write_bits_u8(level.qm_y, 4)?;
            if seq.num_planes() > 1 {
                ensure_fh(tq.separate_uv_delta_q || level.qm_v == level.qm_u, "qm_v")?;
                let same_as_y = level.qm_u == level.qm_y && level.qm_v == level.qm_y;
                w.write_flag(same_as_y)?;
                if !same_as_y {
                    w.write_bits_u8(level.qm_u, 4)?;
                    if tq.separate_uv_delta_q {
                        w.write_bits_u8(level.qm_v, 4)?;
                    }
                }
            } else {
                ensure_fh(level.qm_u == 0 && level.qm_v == 0, "qm_monochrome")?;
            }
        }
        Ok(())
    })
}

/// Writes `delta_q_params()` (AV2 v1.0.0 § 5.18.7.8), the inverse of [`crate::headers::frame::parse_delta_q_params`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_delta_q_params(
    writer: &mut BitWriter,
    dq: &DeltaQParams,
    base_q_idx: u32,
) -> WriteResult<()> {
    writer.draft(|w| {
        if base_q_idx > 0 {
            w.write_flag(dq.delta_q_present)?;
        } else {
            ensure_fh(!dq.delta_q_present, "delta_q_present")?;
        }
        if dq.delta_q_present {
            w.write_bits_u8(dq.delta_q_res, 2)
        } else {
            ensure_fh(dq.delta_q_res == 0, "delta_q_res")
        }
    })
}

/// Writes the § 5.18.2 per-segment lossless/QM derivation tail, the inverse of [`crate::headers::frame::parse_lossless_info`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
#[expect(clippy::too_many_arguments)]
pub fn write_lossless_info(
    writer: &mut BitWriter,
    info: &LosslessInfo,
    seq: &SequenceHeader,
    quantization: &QuantizationParams,
    qm: &SetupQmParams,
    delta_q: &DeltaQParams,
    segmentation: &SegmentationParams,
    max_segments: u8,
) -> WriteResult<()> {
    writer.draft(|w| {
        let tq =
            seq.transform_quant_entropy
                .as_ref()
                .ok_or(WriteError::UnwritableSequenceHeader {
                    feature: "AV2-5.4.8-SEQUENCE-TQ-ENTROPY-CONFIG",
                })?;
        write_setup_qm_params(
            &mut BitWriter::new(),
            qm,
            seq,
            segmentation.segmentation_enabled,
        )?;
        let count = usize::from(max_segments).min(MAX_SEGMENTS);
        let (base_y_dc, base_uv_dc, base_uv_ac) = (
            i64::from(seq.base_y_dc_delta_q()),
            i64::from(seq.base_uv_dc_delta_q()),
            i64::from(seq.base_uv_ac_delta_q()),
        );
        let qm_index_bits = ceil_log2(u32::from(qm.pic_qm_num_minus_1) + 1);
        let coded_domain = (1usize << qm_index_bits).min(MAX_PIC_QM_NUM);
        let (mut coded_lossless, mut has_lossless_segment) = (true, false);
        for (seg_id, (&stored_lossless, &stored_levels)) in info
            .lossless_array
            .iter()
            .zip(info.seg_qm_levels.iter())
            .enumerate()
            .take(count)
        {
            let qindex =
                get_qindex_ignore_delta_q(seq, quantization.base_q_idx, segmentation, seg_id);
            let lossless = qindex == 0
                && !delta_q.delta_q_present
                && i64::from(quantization.delta_q_y_dc) + base_y_dc <= 0
                && i64::from(quantization.delta_q_u_dc) + base_uv_dc <= 0
                && i64::from(quantization.delta_q_v_dc) + base_uv_dc <= 0
                && i64::from(quantization.delta_q_u_ac) + base_uv_ac <= 0
                && i64::from(quantization.delta_q_v_ac) + base_uv_ac <= 0;
            ensure_fh(stored_lossless == lossless, "lossless_array")?;
            if lossless {
                has_lossless_segment = true;
            } else {
                coded_lossless = false;
            }
            if qm.using_qmatrix {
                if lossless {
                    ensure_fh(stored_levels == [15, 15, 15], "seg_qm_level_lossless")?;
                } else {
                    let qm_index = qm.levels[..coded_domain]
                        .iter()
                        .position(|l| [l.qm_y, l.qm_u, l.qm_v] == stored_levels)
                        .ok_or(WriteError::NonCanonicalFrameHeader {
                            what: "seg_qm_level",
                        })?;
                    w.write_bits(qm_index as u32, qm_index_bits)?;
                }
            } else {
                ensure_fh(stored_levels == [0, 0, 0], "seg_qm_level_disabled")?;
            }
        }
        ensure_fh(
            info.lossless_array[count..].iter().all(|&l| !l)
                && info.seg_qm_levels[count..].iter().all(|&t| t == [0, 0, 0]),
            "lossless_tail",
        )?;
        ensure_fh(info.coded_lossless == coded_lossless, "coded_lossless")?;
        ensure_fh(
            info.has_lossless_segment == has_lossless_segment,
            "has_lossless_segment",
        )?;
        if !coded_lossless && tq.choose_tcq_per_frame {
            w.write_flag(info.allow_tcq)?;
        } else {
            ensure_fh(
                info.allow_tcq == (!coded_lossless && tq.enable_tcq),
                "allow_tcq",
            )?;
        }
        if !coded_lossless && tq.enable_parity_hiding && !info.allow_tcq {
            w.write_flag(info.allow_parity_hiding)
        } else {
            ensure_fh(!info.allow_parity_hiding, "allow_parity_hiding")
        }
    })
}

#[cfg(test)]
include!("frame_quant_tests.rs");
#[cfg(test)]
include!("frame_quant_proptests.rs");
