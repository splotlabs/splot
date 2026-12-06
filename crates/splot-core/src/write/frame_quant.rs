// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header **quantization** writers (`ENC-BITSTREAM-WRITER`) — the inverses
//! of the § 5.18.6 / § 5.18.7.8 / § 5.18.2 quantization parsers in
//! [`crate::headers::frame`]:

use crate::headers::frame::{
    CoreSeqQuantView, DeltaQParams, LosslessInfo, MAX_PIC_QM_NUM, QmSetLevels, QuantizationParams,
    SegmentationParams, SetupQmParams, ceil_log2, get_qindex_ignore_delta_q,
};
use crate::segment::MAX_SEGMENTS;
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};

const DELTA_Q_MIN: i32 = -(1 << 6);
const DELTA_Q_MAX: i32 = (1 << 6) - 1;

const QM_LEVEL_MAX_PLUS_1: u8 = 16;

/// Writes `read_delta_q()` (AV2 v1.0.0 § 5.18.6.3,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-6-3`), the inverse of
/// [`crate::headers::frame::read_delta_q`]: `delta_coded` `f(1)`, then `delta_q` `su(7)`
/// when coded.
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

/// Writes `quantization_params()` (AV2 v1.0.0 § 5.18.6.1,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-6-1`), the inverse of
/// [`crate::headers::frame::parse_quantization_params`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_quantization_params(
    writer: &mut BitWriter,
    params: &QuantizationParams,
    quant: &CoreSeqQuantView,
    tip_frame_as_output: bool,
) -> WriteResult<()> {
    check_quantization_encodable(params, quant, tip_frame_as_output)?;

    let n = if quant.bit_depth == 8 { 8 } else { 9 };
    writer.write_bits(params.base_q_idx, n)?;

    if !tip_frame_as_output && quant.y_dc_delta_q_enabled {
        write_read_delta_q(writer, params.delta_q_y_dc)?;
    }
    if quant.num_planes > 1
        && (quant.uv_ac_delta_q_enabled || (!tip_frame_as_output && quant.uv_dc_delta_q_enabled))
    {
        if quant.separate_uv_delta_q {
            writer.write_flag(params.diff_uv_delta)?;
        }
        if !tip_frame_as_output && quant.uv_dc_delta_q_enabled {
            write_read_delta_q(writer, params.delta_q_u_dc)?;
        }
        if quant.uv_ac_delta_q_enabled {
            write_read_delta_q(writer, params.delta_q_u_ac)?;
        }
        if params.diff_uv_delta {
            if !tip_frame_as_output && quant.uv_dc_delta_q_enabled {
                write_read_delta_q(writer, params.delta_q_v_dc)?;
            }
            if quant.uv_ac_delta_q_enabled {
                write_read_delta_q(writer, params.delta_q_v_ac)?;
            }
        }
    }
    Ok(())
}

fn check_quantization_encodable(
    params: &QuantizationParams,
    quant: &CoreSeqQuantView,
    tip_frame_as_output: bool,
) -> WriteResult<()> {
    let n = if quant.bit_depth == 8 { 8 } else { 9 };
    if params.base_q_idx >= (1u32 << n) {
        return Err(WriteError::ValueTooWide {
            value: u64::from(params.base_q_idx),
            width_bits: n,
        });
    }

    let y_dc_coded = !tip_frame_as_output && quant.y_dc_delta_q_enabled;
    if y_dc_coded {
        check_delta_q_encodable(params.delta_q_y_dc)?;
    } else if params.delta_q_y_dc != 0 {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "delta_q_y_dc",
        });
    }

    let chroma_block = quant.num_planes > 1
        && (quant.uv_ac_delta_q_enabled || (!tip_frame_as_output && quant.uv_dc_delta_q_enabled));
    if !chroma_block {
        if params.diff_uv_delta
            || params.delta_q_u_dc != 0
            || params.delta_q_u_ac != 0
            || params.delta_q_v_dc != 0
            || params.delta_q_v_ac != 0
        {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "quant_chroma_delta",
            });
        }
        return Ok(());
    }

    if !quant.separate_uv_delta_q && params.diff_uv_delta {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "diff_uv_delta",
        });
    }

    let uv_dc_coded = !tip_frame_as_output && quant.uv_dc_delta_q_enabled;
    let uv_ac_coded = quant.uv_ac_delta_q_enabled;

    check_chroma_ac(params.delta_q_u_ac, uv_ac_coded, "delta_q_u_ac")?;
    check_chroma_dc(
        params.delta_q_u_dc,
        params.delta_q_u_ac,
        uv_dc_coded,
        quant.equal_ac_dc_q,
        "delta_q_u_dc",
    )?;

    if params.diff_uv_delta {
        check_chroma_ac(params.delta_q_v_ac, uv_ac_coded, "delta_q_v_ac")?;
        check_chroma_dc(
            params.delta_q_v_dc,
            params.delta_q_v_ac,
            uv_dc_coded,
            quant.equal_ac_dc_q,
            "delta_q_v_dc",
        )?;
    } else if params.delta_q_v_dc != params.delta_q_u_dc
        || params.delta_q_v_ac != params.delta_q_u_ac
    {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "quant_v_inferred",
        });
    }
    Ok(())
}

fn check_chroma_ac(value: i32, coded: bool, what: &'static str) -> WriteResult<()> {
    if coded {
        check_delta_q_encodable(value)
    } else if value != 0 {
        Err(WriteError::NonCanonicalFrameHeader { what })
    } else {
        Ok(())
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
        if dc != ac {
            return Err(WriteError::NonCanonicalFrameHeader { what });
        }
        if dc_coded {
            return check_delta_q_encodable(dc);
        }
        Ok(())
    } else if dc_coded {
        check_delta_q_encodable(dc)
    } else if dc != 0 {
        Err(WriteError::NonCanonicalFrameHeader { what })
    } else {
        Ok(())
    }
}

/// Writes `setup_qm_params()` (AV2 v1.0.0 § 5.18.6.2,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-6-2`), the inverse of
/// [`crate::headers::frame::parse_setup_qm_params`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_setup_qm_params(
    writer: &mut BitWriter,
    qm: &SetupQmParams,
    quant: &CoreSeqQuantView,
    segmentation_enabled: bool,
) -> WriteResult<()> {
    check_setup_qm_encodable(qm, quant, segmentation_enabled)?;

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
        if quant.num_planes > 1 {
            let same_as_y = level.qm_u == level.qm_y && level.qm_v == level.qm_y;
            writer.write_flag(same_as_y)?;
            if !same_as_y {
                writer.write_bits_u8(level.qm_u, 4)?;
                if quant.separate_uv_delta_q {
                    writer.write_bits_u8(level.qm_v, 4)?;
                }
            }
        }
    }
    Ok(())
}

fn check_setup_qm_encodable(
    qm: &SetupQmParams,
    quant: &CoreSeqQuantView,
    segmentation_enabled: bool,
) -> WriteResult<()> {
    if !qm.using_qmatrix {
        if qm.pic_qm_num_minus_1 != 0 || qm.levels.iter().any(|l| *l != QmSetLevels::default()) {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "setup_qm_disabled",
            });
        }
        return Ok(());
    }

    if qm.pic_qm_num_minus_1 >= 4 {
        return Err(WriteError::ValueTooWide {
            value: u64::from(qm.pic_qm_num_minus_1),
            width_bits: 2,
        });
    }
    if !segmentation_enabled && qm.pic_qm_num_minus_1 != 0 {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "pic_qm_num_minus_1",
        });
    }

    let qm_num = usize::from(qm.pic_qm_num_minus_1) + 1;
    for (i, level) in qm.levels.iter().enumerate() {
        if i < qm_num {
            check_qm_level_value(level.qm_y)?;
            if quant.num_planes > 1 {
                check_qm_level_value(level.qm_u)?;
                check_qm_level_value(level.qm_v)?;
                if !quant.separate_uv_delta_q && level.qm_v != level.qm_u {
                    return Err(WriteError::NonCanonicalFrameHeader { what: "qm_v" });
                }
            } else if level.qm_u != 0 || level.qm_v != 0 {
                return Err(WriteError::NonCanonicalFrameHeader {
                    what: "qm_monochrome",
                });
            }
        } else if *level != QmSetLevels::default() {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "qm_level_beyond_num",
            });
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

/// Writes `delta_q_params()` (AV2 v1.0.0 § 5.18.7.8,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-7-8`), the inverse of
/// [`crate::headers::frame::parse_delta_q_params`].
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
    if base_q_idx == 0 && dq.delta_q_present {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "delta_q_present",
        });
    }
    if !dq.delta_q_present && dq.delta_q_res != 0 {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "delta_q_res",
        });
    }
    if dq.delta_q_res >= 4 {
        return Err(WriteError::ValueTooWide {
            value: u64::from(dq.delta_q_res),
            width_bits: 2,
        });
    }
    Ok(())
}

/// Writes the § 5.18.2 per-segment lossless/QM derivation tail (AV2 v1.0.0 § 5.18.2,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-2`), the inverse of
/// [`crate::headers::frame::parse_lossless_info`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
#[expect(clippy::too_many_arguments)]
pub fn write_lossless_info(
    writer: &mut BitWriter,
    info: &LosslessInfo,
    quant: &CoreSeqQuantView,
    quantization: &QuantizationParams,
    qm: &SetupQmParams,
    delta_q: &DeltaQParams,
    segmentation: &SegmentationParams,
    max_segments: u8,
) -> WriteResult<()> {
    let derived = check_lossless_encodable(
        info,
        quant,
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

    if !derived.coded_lossless && quant.choose_tcq_per_frame {
        writer.write_flag(info.allow_tcq)?;
    }
    if !derived.coded_lossless && quant.enable_parity_hiding && !info.allow_tcq {
        writer.write_flag(info.allow_parity_hiding)?;
    }
    Ok(())
}

struct DerivedLossless {
    /// `min(max_segments, MAX_SEGMENTS)`: the spec loop bound.
    count: usize,
    /// Re-derived `CodedLossless`.
    coded_lossless: bool,
    /// Recovered `qm_index` per segment (meaningful only for non-lossless segments when
    /// `using_qmatrix`; `0` otherwise).
    qm_indices: [u8; MAX_SEGMENTS],
}

fn check_lossless_encodable(
    info: &LosslessInfo,
    quant: &CoreSeqQuantView,
    quantization: &QuantizationParams,
    qm: &SetupQmParams,
    delta_q: DeltaQParams,
    segmentation: &SegmentationParams,
    max_segments: u8,
) -> WriteResult<DerivedLossless> {
    check_setup_qm_encodable(qm, quant, segmentation.segmentation_enabled)?;

    let count = usize::from(max_segments).min(MAX_SEGMENTS);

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
            get_qindex_ignore_delta_q(quant, quantization.base_q_idx, segmentation, segment_id);
        let lossless = qindex == 0
            && !delta_q.delta_q_present
            && i64::from(quantization.delta_q_y_dc) + i64::from(quant.base_y_dc_delta_q) <= 0
            && i64::from(quantization.delta_q_u_dc) + i64::from(quant.base_uv_dc_delta_q) <= 0
            && i64::from(quantization.delta_q_v_dc) + i64::from(quant.base_uv_dc_delta_q) <= 0
            && i64::from(quantization.delta_q_u_ac) + i64::from(quant.base_uv_ac_delta_q) <= 0
            && i64::from(quantization.delta_q_v_ac) + i64::from(quant.base_uv_ac_delta_q) <= 0;

        if stored_lossless != lossless {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "lossless_array",
            });
        }
        if lossless {
            has_lossless_segment = true;
        } else {
            coded_lossless = false;
        }

        if qm.using_qmatrix {
            if lossless {
                if stored_levels != [15, 15, 15] {
                    return Err(WriteError::NonCanonicalFrameHeader {
                        what: "seg_qm_level_lossless",
                    });
                }
            } else {
                *qm_index_slot = recover_qm_index(qm, stored_levels)?;
            }
        } else if stored_levels != [0, 0, 0] {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "seg_qm_level_disabled",
            });
        }
    }

    if info.lossless_array.iter().skip(count).any(|&l| l)
        || info
            .seg_qm_levels
            .iter()
            .skip(count)
            .any(|&t| t != [0, 0, 0])
    {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "lossless_tail",
        });
    }

    if info.coded_lossless != coded_lossless {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "coded_lossless",
        });
    }
    if info.has_lossless_segment != has_lossless_segment {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "has_lossless_segment",
        });
    }

    let tcq_coded = !coded_lossless && quant.choose_tcq_per_frame;
    if !tcq_coded {
        let inferred = if coded_lossless {
            false
        } else {
            quant.enable_tcq
        };
        if info.allow_tcq != inferred {
            return Err(WriteError::NonCanonicalFrameHeader { what: "allow_tcq" });
        }
    }
    let ph_coded = !coded_lossless && quant.enable_parity_hiding && !info.allow_tcq;
    if !ph_coded && info.allow_parity_hiding {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "allow_parity_hiding",
        });
    }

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
