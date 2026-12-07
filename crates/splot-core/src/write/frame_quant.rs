// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header **quantization** writers (`ENC-BITSTREAM-WRITER`) — the inverses
//! of the § 5.18.6 / § 5.18.7.8 / § 5.18.2 quantization parsers in
//! [`crate::headers::frame`]:

use crate::headers::frame::{
    DeltaQParams, LosslessInfo, MAX_PIC_QM_NUM, QmSetLevels, QuantizationParams,
    SegmentationParams, SetupQmParams, ceil_log2, get_qindex_ignore_delta_q,
};
use crate::headers::sequence::SequenceHeader;
use crate::segment::MAX_SEGMENTS;
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};

const DELTA_Q_MIN: i32 = -(1 << 6);
const DELTA_Q_MAX: i32 = (1 << 6) - 1;

const QM_LEVEL_MAX_PLUS_1: u8 = 16;

/// Writes `read_delta_q()` (AV2 v1.0.0 § 5.18.6.3, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-6-3`), the inverse of [`crate::headers::frame::read_delta_q`]: `delta_coded` `f(1)`, then `delta_q` `su(7)` when coded.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_read_delta_q(writer: &mut BitWriter, delta_q: i32) -> WriteResult<()> {
    check_delta_q_encodable(delta_q)?;
    if delta_q == 0 {
        writer.write_bit(0)
    } else {
        writer.write_bit(1)?;
        writer.write_su(delta_q, 7)
    }
}

fn check_delta_q_encodable(delta_q: i32) -> WriteResult<()> {
    if !(DELTA_Q_MIN..=DELTA_Q_MAX).contains(&delta_q) {
        return Err(WriteError::ValueOutOfRange {
            descriptor: "su",
            value: i64::from(delta_q),
        });
    }
    Ok(())
}

/// Writes `quantization_params()` (AV2 v1.0.0 § 5.18.6.1, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-6-1`), the inverse of [`crate::headers::frame::parse_quantization_params`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_quantization_params(
    writer: &mut BitWriter,
    params: &QuantizationParams,
    seq: &SequenceHeader,
    tip_frame_as_output: bool,
) -> WriteResult<()> {
    let tq = seq
        .transform_quant_entropy
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.4.8-SEQUENCE-TQ-ENTROPY-CONFIG",
        })?;
    check_quantization_encodable(params, seq, tip_frame_as_output)?;

    let n = if seq.bit_depth() == 8 { 8 } else { 9 };
    writer.write_bits(params.base_q_idx, n)?;

    if !tip_frame_as_output && tq.y_dc_delta_q_enabled {
        write_read_delta_q(writer, params.delta_q_y_dc)?;
    }
    if seq.num_planes() > 1
        && (tq.uv_ac_delta_q_enabled || (!tip_frame_as_output && tq.uv_dc_delta_q_enabled))
    {
        if tq.separate_uv_delta_q {
            writer.write_flag(params.diff_uv_delta)?;
        }
        if !tip_frame_as_output && tq.uv_dc_delta_q_enabled {
            write_read_delta_q(writer, params.delta_q_u_dc)?;
        }
        if tq.uv_ac_delta_q_enabled {
            write_read_delta_q(writer, params.delta_q_u_ac)?;
        }
        if params.diff_uv_delta {
            if !tip_frame_as_output && tq.uv_dc_delta_q_enabled {
                write_read_delta_q(writer, params.delta_q_v_dc)?;
            }
            if tq.uv_ac_delta_q_enabled {
                write_read_delta_q(writer, params.delta_q_v_ac)?;
            }
        }
    }
    Ok(())
}

fn ensure_hdr(cond: bool, what: &'static str) -> WriteResult<()> {
    if cond {
        Ok(())
    } else {
        Err(WriteError::NonCanonicalFrameHeader { what })
    }
}

fn check_quantization_encodable(
    params: &QuantizationParams,
    seq: &SequenceHeader,
    tip_frame_as_output: bool,
) -> WriteResult<()> {
    let tq = seq
        .transform_quant_entropy
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.4.8-SEQUENCE-TQ-ENTROPY-CONFIG",
        })?;
    let n = if seq.bit_depth() == 8 { 8 } else { 9 };
    if params.base_q_idx >= (1u32 << n) {
        return Err(WriteError::ValueTooWide {
            value: u64::from(params.base_q_idx),
            width_bits: n,
        });
    }
    if !tip_frame_as_output && tq.y_dc_delta_q_enabled {
        check_delta_q_encodable(params.delta_q_y_dc)?;
    } else {
        ensure_hdr(params.delta_q_y_dc == 0, "delta_q_y_dc")?;
    }
    let chroma_block = seq.num_planes() > 1
        && (tq.uv_ac_delta_q_enabled || (!tip_frame_as_output && tq.uv_dc_delta_q_enabled));
    if !chroma_block {
        return ensure_hdr(
            !params.diff_uv_delta
                && params.delta_q_u_dc == 0
                && params.delta_q_u_ac == 0
                && params.delta_q_v_dc == 0
                && params.delta_q_v_ac == 0,
            "quant_chroma_delta",
        );
    }
    ensure_hdr(
        tq.separate_uv_delta_q || !params.diff_uv_delta,
        "diff_uv_delta",
    )?;
    let uv_dc_coded = !tip_frame_as_output && tq.uv_dc_delta_q_enabled;
    let uv_ac_coded = tq.uv_ac_delta_q_enabled;
    check_chroma_ac(params.delta_q_u_ac, uv_ac_coded, "delta_q_u_ac")?;
    check_chroma_dc(
        params.delta_q_u_dc,
        params.delta_q_u_ac,
        uv_dc_coded,
        tq.equal_ac_dc_q,
        "delta_q_u_dc",
    )?;
    if params.diff_uv_delta {
        check_chroma_ac(params.delta_q_v_ac, uv_ac_coded, "delta_q_v_ac")?;
        check_chroma_dc(
            params.delta_q_v_dc,
            params.delta_q_v_ac,
            uv_dc_coded,
            tq.equal_ac_dc_q,
            "delta_q_v_dc",
        )?;
    } else {
        ensure_hdr(
            params.delta_q_v_dc == params.delta_q_u_dc
                && params.delta_q_v_ac == params.delta_q_u_ac,
            "quant_v_inferred",
        )?;
    }
    Ok(())
}

fn check_chroma_ac(value: i32, coded: bool, what: &'static str) -> WriteResult<()> {
    if coded {
        check_delta_q_encodable(value)
    } else {
        ensure_hdr(value == 0, what)
    }
}

fn check_chroma_dc(
    dc: i32,
    ac: i32,
    dc_coded: bool,
    equal_ac_dc_q: bool,
    what: &'static str,
) -> WriteResult<()> {
    if equal_ac_dc_q {
        ensure_hdr(dc == ac, what)?;
        return if dc_coded {
            check_delta_q_encodable(dc)
        } else {
            Ok(())
        };
    }
    if dc_coded {
        check_delta_q_encodable(dc)
    } else {
        ensure_hdr(dc == 0, what)
    }
}

/// Writes `setup_qm_params()` (AV2 v1.0.0 § 5.18.6.2, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-6-2`), the inverse of [`crate::headers::frame::parse_setup_qm_params`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_setup_qm_params(
    writer: &mut BitWriter,
    qm: &SetupQmParams,
    seq: &SequenceHeader,
    segmentation_enabled: bool,
) -> WriteResult<()> {
    let tq = seq
        .transform_quant_entropy
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.4.8-SEQUENCE-TQ-ENTROPY-CONFIG",
        })?;
    check_setup_qm_encodable(qm, seq, segmentation_enabled)?;

    writer.write_flag(qm.using_qmatrix)?;
    if !qm.using_qmatrix {
        return Ok(());
    }
    if segmentation_enabled {
        writer.write_bits_u8(qm.pic_qm_num_minus_1, 2)?;
    }
    let qm_num = usize::from(qm.pic_qm_num_minus_1) + 1;
    for level in qm.levels.iter().take(qm_num) {
        writer.write_bits_u8(level.qm_y, 4)?;
        if seq.num_planes() > 1 {
            let same_as_y = level.qm_u == level.qm_y && level.qm_v == level.qm_y;
            writer.write_flag(same_as_y)?;
            if !same_as_y {
                writer.write_bits_u8(level.qm_u, 4)?;
                if tq.separate_uv_delta_q {
                    writer.write_bits_u8(level.qm_v, 4)?;
                }
            }
        }
    }
    Ok(())
}

fn check_setup_qm_encodable(
    qm: &SetupQmParams,
    seq: &SequenceHeader,
    segmentation_enabled: bool,
) -> WriteResult<()> {
    let tq = seq
        .transform_quant_entropy
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.4.8-SEQUENCE-TQ-ENTROPY-CONFIG",
        })?;
    if !qm.using_qmatrix {
        return ensure_hdr(
            qm.pic_qm_num_minus_1 == 0 && qm.levels.iter().all(|l| *l == QmSetLevels::default()),
            "setup_qm_disabled",
        );
    }
    if qm.pic_qm_num_minus_1 >= 4 {
        return Err(WriteError::ValueTooWide {
            value: u64::from(qm.pic_qm_num_minus_1),
            width_bits: 2,
        });
    }
    ensure_hdr(
        segmentation_enabled || qm.pic_qm_num_minus_1 == 0,
        "pic_qm_num_minus_1",
    )?;
    let qm_num = usize::from(qm.pic_qm_num_minus_1) + 1;
    for (i, level) in qm.levels.iter().enumerate() {
        if i < qm_num {
            check_qm_level_value(level.qm_y)?;
            if seq.num_planes() > 1 {
                check_qm_level_value(level.qm_u)?;
                check_qm_level_value(level.qm_v)?;
                ensure_hdr(tq.separate_uv_delta_q || level.qm_v == level.qm_u, "qm_v")?;
            } else {
                ensure_hdr(level.qm_u == 0 && level.qm_v == 0, "qm_monochrome")?;
            }
        } else {
            ensure_hdr(*level == QmSetLevels::default(), "qm_level_beyond_num")?;
        }
    }
    Ok(())
}

fn check_qm_level_value(value: u8) -> WriteResult<()> {
    if value >= QM_LEVEL_MAX_PLUS_1 {
        return Err(WriteError::ValueTooWide {
            value: u64::from(value),
            width_bits: 4,
        });
    }
    Ok(())
}

/// Writes `delta_q_params()` (AV2 v1.0.0 § 5.18.7.8, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-7-8`), the inverse of [`crate::headers::frame::parse_delta_q_params`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_delta_q_params(
    writer: &mut BitWriter,
    dq: &DeltaQParams,
    base_q_idx: u32,
) -> WriteResult<()> {
    check_delta_q_params_encodable(*dq, base_q_idx)?;

    if base_q_idx > 0 {
        writer.write_flag(dq.delta_q_present)?;
    }
    if dq.delta_q_present {
        writer.write_bits_u8(dq.delta_q_res, 2)?;
    }
    Ok(())
}

fn check_delta_q_params_encodable(dq: DeltaQParams, base_q_idx: u32) -> WriteResult<()> {
    ensure_hdr(base_q_idx != 0 || !dq.delta_q_present, "delta_q_present")?;
    ensure_hdr(dq.delta_q_present || dq.delta_q_res == 0, "delta_q_res")?;
    if dq.delta_q_res >= 4 {
        return Err(WriteError::ValueTooWide {
            value: u64::from(dq.delta_q_res),
            width_bits: 2,
        });
    }
    Ok(())
}

/// Writes the § 5.18.2 per-segment lossless/QM derivation tail (AV2 v1.0.0 § 5.18.2, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-2`), the inverse of [`crate::headers::frame::parse_lossless_info`].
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
    let tq = seq
        .transform_quant_entropy
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.4.8-SEQUENCE-TQ-ENTROPY-CONFIG",
        })?;
    let derived = check_lossless_encodable(
        info,
        seq,
        quantization,
        qm,
        *delta_q,
        segmentation,
        max_segments,
    )?;

    if qm.using_qmatrix {
        let qm_num = u32::from(qm.pic_qm_num_minus_1) + 1;
        let qm_index_bits = ceil_log2(qm_num);
        for (&lossless, &qm_index) in info
            .lossless_array
            .iter()
            .zip(derived.qm_indices.iter())
            .take(derived.count)
        {
            if !lossless {
                writer.write_bits(u32::from(qm_index), qm_index_bits)?;
            }
        }
    }

    if !derived.coded_lossless && tq.choose_tcq_per_frame {
        writer.write_flag(info.allow_tcq)?;
    }
    if !derived.coded_lossless && tq.enable_parity_hiding && !info.allow_tcq {
        writer.write_flag(info.allow_parity_hiding)?;
    }
    Ok(())
}

struct DerivedLossless {
    count: usize,
    coded_lossless: bool,
    qm_indices: [u8; MAX_SEGMENTS],
}

fn check_lossless_encodable(
    info: &LosslessInfo,
    seq: &SequenceHeader,
    quantization: &QuantizationParams,
    qm: &SetupQmParams,
    delta_q: DeltaQParams,
    segmentation: &SegmentationParams,
    max_segments: u8,
) -> WriteResult<DerivedLossless> {
    let tq = seq
        .transform_quant_entropy
        .as_ref()
        .ok_or(WriteError::UnwritableSequenceHeader {
            feature: "AV2-5.4.8-SEQUENCE-TQ-ENTROPY-CONFIG",
        })?;
    check_setup_qm_encodable(qm, seq, segmentation.segmentation_enabled)?;

    let count = usize::from(max_segments).min(MAX_SEGMENTS);
    let base_y_dc = i64::from(seq.base_y_dc_delta_q());
    let base_uv_dc = i64::from(seq.base_uv_dc_delta_q());
    let base_uv_ac = i64::from(seq.base_uv_ac_delta_q());

    let mut coded_lossless = true;
    let mut has_lossless_segment = false;
    let mut qm_indices = [0u8; MAX_SEGMENTS];

    for (segment_id, ((qm_index_slot, &stored_lossless), &stored_levels)) in qm_indices
        .iter_mut()
        .zip(info.lossless_array.iter())
        .zip(info.seg_qm_levels.iter())
        .enumerate()
        .take(count)
    {
        let qindex =
            get_qindex_ignore_delta_q(seq, quantization.base_q_idx, segmentation, segment_id);
        let lossless = qindex == 0
            && !delta_q.delta_q_present
            && i64::from(quantization.delta_q_y_dc) + base_y_dc <= 0
            && i64::from(quantization.delta_q_u_dc) + base_uv_dc <= 0
            && i64::from(quantization.delta_q_v_dc) + base_uv_dc <= 0
            && i64::from(quantization.delta_q_u_ac) + base_uv_ac <= 0
            && i64::from(quantization.delta_q_v_ac) + base_uv_ac <= 0;

        ensure_hdr(stored_lossless == lossless, "lossless_array")?;
        if lossless {
            has_lossless_segment = true;
        } else {
            coded_lossless = false;
        }
        if qm.using_qmatrix {
            if lossless {
                ensure_hdr(stored_levels == [15, 15, 15], "seg_qm_level_lossless")?;
            } else {
                *qm_index_slot = recover_qm_index(qm, stored_levels)?;
            }
        } else {
            ensure_hdr(stored_levels == [0, 0, 0], "seg_qm_level_disabled")?;
        }
    }

    ensure_hdr(
        info.lossless_array.iter().skip(count).all(|&l| !l)
            && info
                .seg_qm_levels
                .iter()
                .skip(count)
                .all(|&t| t == [0, 0, 0]),
        "lossless_tail",
    )?;
    ensure_hdr(info.coded_lossless == coded_lossless, "coded_lossless")?;
    ensure_hdr(
        info.has_lossless_segment == has_lossless_segment,
        "has_lossless_segment",
    )?;

    if coded_lossless || !tq.choose_tcq_per_frame {
        ensure_hdr(
            info.allow_tcq == (!coded_lossless && tq.enable_tcq),
            "allow_tcq",
        )?;
    }
    let ph_coded = !coded_lossless && tq.enable_parity_hiding && !info.allow_tcq;
    ensure_hdr(ph_coded || !info.allow_parity_hiding, "allow_parity_hiding")?;

    Ok(DerivedLossless {
        count,
        coded_lossless,
        qm_indices,
    })
}

fn recover_qm_index(qm: &SetupQmParams, stored: [u8; 3]) -> WriteResult<u8> {
    let qm_index_bits = ceil_log2(u32::from(qm.pic_qm_num_minus_1) + 1);
    let coded_domain = (1usize << qm_index_bits).min(MAX_PIC_QM_NUM);
    for (i, level) in qm.levels.iter().enumerate().take(coded_domain) {
        if [level.qm_y, level.qm_u, level.qm_v] == stored {
            return Ok(i as u8);
        }
    }
    Err(WriteError::NonCanonicalFrameHeader {
        what: "seg_qm_level",
    })
}

#[cfg(test)]
include!("frame_quant_tests.rs");
#[cfg(test)]
include!("frame_quant_proptests.rs");
