// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header quantization structures (AV2 v1.0.0 § 5.18.6, § 5.18.7.8).

use crate::bitio::BitReader;
use crate::error::{Error, Result};
use crate::headers::frame::size::ceil_log2;
use crate::headers::sequence::SequenceHeader;
use crate::segment::{MAX_SEGMENTS, SegmentFeature};
use crate::syntax::{NoopObserver, SyntaxObserver, SyntaxReader};

use super::segmentation::SegmentationParams;

/// Maximum `qmNum = pic_qm_num_minus_1 + 1` (AV2 v1.0.0 § 5.18.6.2).
pub const MAX_PIC_QM_NUM: usize = 4;

const SEG_LVL_ALT_Q: usize = 0;

/// Parsed `quantization_params()` (AV2 v1.0.0 § 5.18.6.1,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-6-1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct QuantizationParams {
    /// `base_q_idx` (`f(8)` for 8-bit streams, `f(9)` otherwise).
    pub base_q_idx: u32,
    /// `DeltaQYDc`.
    pub delta_q_y_dc: i32,
    /// `DeltaQUDc`.
    pub delta_q_u_dc: i32,
    /// `DeltaQUAc`.
    pub delta_q_u_ac: i32,
    /// `DeltaQVDc`.
    pub delta_q_v_dc: i32,
    /// `DeltaQVAc`.
    pub delta_q_v_ac: i32,
    /// `diff_uv_delta` (inferred `0` unless `separate_uv_delta_q`).
    pub diff_uv_delta: bool,
}

impl QuantizationParams {
    #[doc = "Builds the inferred TIP-as-output quantizer state from AV2 § 5.18.2."]
    #[must_use]
    pub const fn inferred_tip(base_q_idx: u32, delta_q_u_ac: i32, delta_q_v_ac: i32) -> Self {
        Self {
            base_q_idx,
            delta_q_y_dc: 0,
            delta_q_u_dc: 0,
            delta_q_u_ac,
            delta_q_v_dc: 0,
            delta_q_v_ac,
            diff_uv_delta: false,
        }
    }
}

/// One quantizer-matrix level set `(qm_y[i], qm_u[i], qm_v[i])` parsed by
/// `setup_qm_params()` (AV2 v1.0.0 § 5.18.6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub struct QmSetLevels {
    /// `qm_y[i]`.
    pub qm_y: u8,
    /// `qm_u[i]` (copied from `qm_y[i]` when `qm_uv_same_as_y`; `0` for monochrome).
    pub qm_u: u8,
    /// `qm_v[i]` (copied from `qm_u[i]` when `!separate_uv_delta_q`).
    pub qm_v: u8,
}

/// Parsed `setup_qm_params()` (AV2 v1.0.0 § 5.18.6.2,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-6-2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupQmParams {
    /// `using_qmatrix`.
    pub using_qmatrix: bool,
    /// `pic_qm_num_minus_1` (`f(2)` when `segmentation_enabled`, else inferred `0`;
    /// meaningful only when `using_qmatrix`).
    pub pic_qm_num_minus_1: u8,
    /// The `qmNum = pic_qm_num_minus_1 + 1` parsed level sets; entries beyond
    /// `qmNum` (and all entries when `!using_qmatrix`) are zeroed.
    pub levels: [QmSetLevels; MAX_PIC_QM_NUM],
}

/// Parsed `delta_q_params()` (AV2 v1.0.0 § 5.18.7.8,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-7-8`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct DeltaQParams {
    /// `delta_q_present` (read only when `base_q_idx > 0`, else inferred `0`).
    pub delta_q_present: bool,
    /// `delta_q_res` (read only when `delta_q_present`, else inferred `0`).
    pub delta_q_res: u8,
}

/// The § 5.18.2 per-segment lossless/QM derivation and the `allow_tcq` / `allow_parity_hiding` reads (AV2 v1.0.0 § 5.18.2, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct LosslessInfo {
    /// `LosslessArray[segmentId]`; entries at and beyond `MaxSegments` stay `false`.
    pub lossless_array: [bool; MAX_SEGMENTS],
    /// `CodedLossless`.
    pub coded_lossless: bool,
    /// `HasLosslessSegment`.
    pub has_lossless_segment: bool,
    /// `SegQMLevel[plane][segmentId]`, indexed here as `[segmentId][plane]` (planes `0..3` = Y/U/V). Meaningful only when `using_qmatrix`; lossless segments hold the spec-assigned level `15`.
    pub seg_qm_levels: [[u8; 3]; MAX_SEGMENTS],
    /// `allow_tcq` (`0` when `CodedLossless`; read when `choose_tcq_per_frame`;
    /// else inferred `enable_tcq`).
    pub allow_tcq: bool,
    /// `allow_parity_hiding` (`0` when
    /// `CodedLossless || !enable_parity_hiding || allow_tcq`, else read).
    pub allow_parity_hiding: bool,
}

/// `get_qindex(1, segmentId)` (AV2 v1.0.0 § 7.14.2).
pub fn get_qindex_ignore_delta_q(
    seq: &SequenceHeader,
    base_q_idx: u32,
    segmentation: &SegmentationParams,
    segment_id: usize,
) -> i32 {
    let feature = segmentation
        .features
        .get(segment_id)
        .and_then(|features| features.get(SEG_LVL_ALT_Q))
        .copied()
        .unwrap_or(SegmentFeature::DISABLED);
    let base_q_idx = i32::try_from(base_q_idx).unwrap_or(i32::MAX);
    if segmentation.segmentation_enabled && feature.enabled {
        let qindex = base_q_idx.saturating_add(feature.data);
        qindex.clamp(0, seq.max_q())
    } else {
        base_q_idx
    }
}

/// `get_qindex(0, segmentId)` (AV2 v1.0.0 § 7.14.2).
#[must_use]
pub fn get_qindex(
    seq: &SequenceHeader,
    current_qindex: u32,
    segmentation: &SegmentationParams,
    segment_id: usize,
) -> u32 {
    let qindex = get_qindex_ignore_delta_q(seq, current_qindex, segmentation, segment_id);
    u32::try_from(qindex).unwrap_or(current_qindex)
}

/// Parses `read_delta_q()` (AV2 v1.0.0 § 5.18.6.3, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-6-3`): `delta_coded` `f(1)`, then `delta_q` `su(7)` when coded (else `0`).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) if the payload ends mid-field.
pub fn read_delta_q(reader: &mut BitReader<'_>) -> Result<i32> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    read_delta_q_with_reader(&mut sr)
}

pub(crate) fn read_delta_q_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<i32> {
    sr.in_struct("read_delta_q", Some("5.18.6.3"), |sr| {
        let delta_coded = sr.read_flag("delta_coded")?;
        if delta_coded {
            sr.read_su("delta_q", 7)
        } else {
            sr.inferred_i64("delta_q", "!delta_coded", 0);
            Ok(0)
        }
    })
}

/// Parses `quantization_params()` (AV2 v1.0.0 § 5.18.6.1).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) if the payload ends mid-field.
pub fn parse_quantization_params(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    tip_frame_as_output: bool,
) -> Result<QuantizationParams> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_quantization_params_with_reader(&mut sr, seq, tip_frame_as_output)
}

pub(crate) fn parse_quantization_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    seq: &SequenceHeader,
    tip_frame_as_output: bool,
) -> Result<QuantizationParams> {
    let tq = seq
        .transform_quant_entropy
        .as_ref()
        .ok_or(Error::Unimplemented {
            feature: "AV2-5.4.8-SEQUENCE-TQ-ENTROPY-CONFIG",
        })?;
    sr.in_struct("quantization_params", Some("5.18.6.1"), |sr| {
        let n = if seq.bit_depth() == 8 { 8 } else { 9 };
        let base_q_idx = sr.read_bits("base_q_idx", n)?;
        let mut params = QuantizationParams {
            base_q_idx,
            delta_q_y_dc: 0,
            delta_q_u_dc: 0,
            delta_q_u_ac: 0,
            delta_q_v_dc: 0,
            delta_q_v_ac: 0,
            diff_uv_delta: false,
        };
        if !tip_frame_as_output && tq.y_dc_delta_q_enabled {
            params.delta_q_y_dc = read_delta_q_with_reader(sr)?;
        }
        if seq.num_planes() > 1
            && (tq.uv_ac_delta_q_enabled || (!tip_frame_as_output && tq.uv_dc_delta_q_enabled))
        {
            if tq.separate_uv_delta_q {
                params.diff_uv_delta = sr.read_flag("diff_uv_delta")?;
            } else {
                sr.inferred_bool("diff_uv_delta", "!separate_uv_delta_q", false);
            }
            if !tip_frame_as_output && tq.uv_dc_delta_q_enabled {
                params.delta_q_u_dc = read_delta_q_with_reader(sr)?;
            }
            if tq.uv_ac_delta_q_enabled {
                params.delta_q_u_ac = read_delta_q_with_reader(sr)?;
            }
            if tq.equal_ac_dc_q {
                params.delta_q_u_dc = params.delta_q_u_ac;
            }
            if params.diff_uv_delta {
                if !tip_frame_as_output && tq.uv_dc_delta_q_enabled {
                    params.delta_q_v_dc = read_delta_q_with_reader(sr)?;
                }
                if tq.uv_ac_delta_q_enabled {
                    params.delta_q_v_ac = read_delta_q_with_reader(sr)?;
                }
                if tq.equal_ac_dc_q {
                    params.delta_q_v_dc = params.delta_q_v_ac;
                }
            } else {
                params.delta_q_v_dc = params.delta_q_u_dc;
                params.delta_q_v_ac = params.delta_q_u_ac;
            }
        }
        Ok(params)
    })
}

/// Parses `setup_qm_params()` (AV2 v1.0.0 § 5.18.6.2).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) if the payload ends mid-field.
pub fn parse_setup_qm_params(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    segmentation_enabled: bool,
) -> Result<SetupQmParams> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_setup_qm_params_with_reader(&mut sr, seq, segmentation_enabled)
}

pub(crate) fn parse_setup_qm_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    seq: &SequenceHeader,
    segmentation_enabled: bool,
) -> Result<SetupQmParams> {
    let tq = seq
        .transform_quant_entropy
        .as_ref()
        .ok_or(Error::Unimplemented {
            feature: "AV2-5.4.8-SEQUENCE-TQ-ENTROPY-CONFIG",
        })?;
    sr.in_struct("setup_qm_params", Some("5.18.6.2"), |sr| {
        let using_qmatrix = sr.read_flag("using_qmatrix")?;
        let mut pic_qm_num_minus_1 = 0u8;
        let mut levels = [QmSetLevels::default(); MAX_PIC_QM_NUM];
        if using_qmatrix {
            if segmentation_enabled {
                pic_qm_num_minus_1 = sr.read_bits_u8("pic_qm_num_minus_1", 2)?;
            } else {
                sr.inferred_u64("pic_qm_num_minus_1", "!segmentation_enabled", 0);
            }
            let qm_num = usize::from(pic_qm_num_minus_1) + 1;
            for (i, level) in levels.iter_mut().take(qm_num).enumerate() {
                sr.in_loop_item("i", i, |sr| {
                    level.qm_y = sr.read_bits_u8("qm_y", 4)?;
                    if seq.num_planes() > 1 {
                        let qm_uv_same_as_y = sr.read_flag("qm_uv_same_as_y")?;
                        if qm_uv_same_as_y {
                            sr.inferred_u64("qm_u", "qm_uv_same_as_y", u64::from(level.qm_y));
                            sr.inferred_u64("qm_v", "qm_uv_same_as_y", u64::from(level.qm_y));
                            level.qm_u = level.qm_y;
                            level.qm_v = level.qm_y;
                        } else {
                            level.qm_u = sr.read_bits_u8("qm_u", 4)?;
                            if tq.separate_uv_delta_q {
                                level.qm_v = sr.read_bits_u8("qm_v", 4)?;
                            } else {
                                sr.inferred_u64(
                                    "qm_v",
                                    "!separate_uv_delta_q",
                                    u64::from(level.qm_u),
                                );
                                level.qm_v = level.qm_u;
                            }
                        }
                    }
                    Ok(())
                })?;
            }
        }
        Ok(SetupQmParams {
            using_qmatrix,
            pic_qm_num_minus_1,
            levels,
        })
    })
}

/// Parses `delta_q_params()` (AV2 v1.0.0 § 5.18.7.8).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) if the payload ends mid-field.
pub fn parse_delta_q_params(reader: &mut BitReader<'_>, base_q_idx: u32) -> Result<DeltaQParams> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_delta_q_params_with_reader(&mut sr, base_q_idx)
}

pub(crate) fn parse_delta_q_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    base_q_idx: u32,
) -> Result<DeltaQParams> {
    sr.in_struct("delta_q_params", Some("5.18.7.8"), |sr| {
        let delta_q_present = if base_q_idx > 0 {
            sr.read_flag("delta_q_present")?
        } else {
            sr.inferred_bool("delta_q_present", "base_q_idx == 0", false);
            false
        };
        let delta_q_res = if delta_q_present {
            sr.read_bits_u8("delta_q_res", 2)?
        } else {
            sr.inferred_u64("delta_q_res", "!delta_q_present", 0);
            0
        };
        Ok(DeltaQParams {
            delta_q_present,
            delta_q_res,
        })
    })
}

/// Parses the § 5.18.2 per-segment lossless/QM derivation loop and the
/// `allow_tcq` / `allow_parity_hiding` reads.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) if the payload ends mid-field.
pub fn parse_lossless_info(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    quantization: &QuantizationParams,
    qm: &SetupQmParams,
    delta_q: &DeltaQParams,
    segmentation: &SegmentationParams,
    max_segments: u8,
) -> Result<LosslessInfo> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_lossless_info_with_reader(
        &mut sr,
        seq,
        quantization,
        qm,
        *delta_q,
        segmentation,
        max_segments,
    )
}

pub(crate) fn parse_lossless_info_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    seq: &SequenceHeader,
    quantization: &QuantizationParams,
    qm: &SetupQmParams,
    delta_q: DeltaQParams,
    segmentation: &SegmentationParams,
    max_segments: u8,
) -> Result<LosslessInfo> {
    let tq = seq
        .transform_quant_entropy
        .as_ref()
        .ok_or(Error::Unimplemented {
            feature: "AV2-5.4.8-SEQUENCE-TQ-ENTROPY-CONFIG",
        })?;
    let mut coded_lossless = true;
    let mut has_lossless_segment = false;
    let mut lossless_array = [false; MAX_SEGMENTS];
    let mut seg_qm_levels = [[0u8; 3]; MAX_SEGMENTS];
    let count = usize::from(max_segments).min(MAX_SEGMENTS);
    let base_y_dc = seq.base_y_dc_delta_q();
    let base_uv_dc = seq.base_uv_dc_delta_q();
    let base_uv_ac = seq.base_uv_ac_delta_q();
    let deltas_non_positive = !delta_q.delta_q_present
        && [
            (quantization.delta_q_y_dc, base_y_dc),
            (quantization.delta_q_u_dc, base_uv_dc),
            (quantization.delta_q_v_dc, base_uv_dc),
            (quantization.delta_q_u_ac, base_uv_ac),
            (quantization.delta_q_v_ac, base_uv_ac),
        ]
        .into_iter()
        .all(|(delta, base)| delta.saturating_add(base) <= 0);
    for (segment_id, (lossless, qm_levels)) in lossless_array
        .iter_mut()
        .zip(seg_qm_levels.iter_mut())
        .enumerate()
        .take(count)
    {
        let qindex =
            get_qindex_ignore_delta_q(seq, quantization.base_q_idx, segmentation, segment_id);
        *lossless = qindex == 0 && deltas_non_positive;
        if *lossless {
            has_lossless_segment = true;
        } else {
            coded_lossless = false;
        }
        if qm.using_qmatrix {
            if *lossless {
                *qm_levels = [15, 15, 15];
            } else {
                let qm_num = u32::from(qm.pic_qm_num_minus_1) + 1;
                let qm_index_bits = ceil_log2(qm_num);
                let qm_index = if qm_index_bits > 0 {
                    sr.in_loop_item("segment", segment_id, |sr| {
                        sr.read_bits("qm_index", qm_index_bits)
                    })?
                } else {
                    0
                };
                let level = qm
                    .levels
                    .get(qm_index as usize)
                    .copied()
                    .unwrap_or_default();
                *qm_levels = [level.qm_y, level.qm_u, level.qm_v];
            }
        }
    }
    let allow_tcq = if coded_lossless {
        sr.inferred_bool("allow_tcq", "CodedLossless", false);
        false
    } else if tq.choose_tcq_per_frame {
        sr.read_flag("allow_tcq")?
    } else {
        sr.inferred_bool("allow_tcq", "!choose_tcq_per_frame", tq.enable_tcq);
        tq.enable_tcq
    };
    let allow_parity_hiding = if coded_lossless || !tq.enable_parity_hiding || allow_tcq {
        sr.inferred_bool(
            "allow_parity_hiding",
            "CodedLossless || !enable_parity_hiding || allow_tcq",
            false,
        );
        false
    } else {
        sr.read_flag("allow_parity_hiding")?
    };
    Ok(LosslessInfo {
        lossless_array,
        coded_lossless,
        has_lossless_segment,
        seg_qm_levels,
        allow_tcq,
        allow_parity_hiding,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::headers::sequence::{BitDepthIdc, ChromaFormatIdc};
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;
    use crate::test_support::{base_seq, seg_params};

    fn quant_params(base_q_idx: u32) -> QuantizationParams {
        QuantizationParams {
            base_q_idx,
            delta_q_y_dc: 0,
            delta_q_u_dc: 0,
            delta_q_u_ac: 0,
            delta_q_v_dc: 0,
            delta_q_v_ac: 0,
            diff_uv_delta: false,
        }
    }

    fn qm_disabled() -> SetupQmParams {
        SetupQmParams {
            using_qmatrix: false,
            pic_qm_num_minus_1: 0,
            levels: [QmSetLevels::default(); MAX_PIC_QM_NUM],
        }
    }

    fn no_delta_q() -> DeltaQParams {
        DeltaQParams {
            delta_q_present: false,
            delta_q_res: 0,
        }
    }

    #[test]
    fn read_delta_q_and_quantization_params_cases() {
        assert_eq!(QuantizationParams::inferred_tip(91, -3, 4).delta_q_v_ac, 4);
        for (bits_fn, expected, consumed) in [
            (
                (|b: &mut Bits| {
                    b.bit(0);
                }) as fn(&mut Bits),
                0,
                1,
            ),
            (
                |b: &mut Bits| {
                    b.bit(1);
                    b.su(5, 7);
                },
                5,
                8,
            ),
            (
                |b: &mut Bits| {
                    b.bit(1);
                    b.su(-64, 7);
                },
                -64,
                8,
            ),
        ] {
            let mut b = Bits::default();
            bits_fn(&mut b);
            let d = b.into_bytes();
            let mut r = BitReader::new(&d, ByteOffset::new(0));
            assert_eq!(
                (read_delta_q(&mut r).unwrap(), r.consumed_bits()),
                (expected, consumed)
            );
        }
        assert!(matches!(
            read_delta_q(&mut BitReader::new(&[], ByteOffset::new(0))),
            Err(Error::UnexpectedEof { .. })
        ));
        let mut r = BitReader::new(&[0b0010_0000], ByteOffset::new(0));
        r.read_bits(2).unwrap();
        assert!(matches!(
            read_delta_q(&mut r),
            Err(Error::UnexpectedEof { .. })
        ));

        // Base 8-bit, 10-bit 9-bit base_q_idx, monochrome
        let mut b = Bits::default();
        b.f(100, 8);
        let p = parse_quantization_params(
            &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
            &base_seq(),
            false,
        )
        .unwrap();
        assert_eq!(
            (p.base_q_idx, p.delta_q_y_dc, p.diff_uv_delta),
            (100, 0, false)
        );

        let mut seq10 = base_seq();
        seq10.general.bit_depth_idc = BitDepthIdc::Ten;
        let mut b = Bits::default();
        b.f(300, 9);
        assert_eq!(
            parse_quantization_params(
                &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
                &seq10,
                false
            )
            .unwrap()
            .base_q_idx,
            300
        );

        let mut mono = base_seq();
        mono.general.chroma_format_idc = ChromaFormatIdc::Monochrome;
        let tq = mono.transform_quant_entropy.as_mut().unwrap();
        tq.separate_uv_delta_q = true;
        tq.uv_dc_delta_q_enabled = true;
        tq.uv_ac_delta_q_enabled = true;
        let mut b = Bits::default();
        b.f(77, 8);
        let p = parse_quantization_params(
            &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
            &mono,
            false,
        )
        .unwrap();
        assert_eq!(
            (p.base_q_idx, p.delta_q_u_dc, p.diff_uv_delta),
            (77, 0, false)
        );

        // y_dc, TIP skip, shared UV, separate UV, equal_ac_dc_q, EOFs
        let mut seq_dc = base_seq();
        seq_dc
            .transform_quant_entropy
            .as_mut()
            .unwrap()
            .y_dc_delta_q_enabled = true;
        let mut b = Bits::default();
        b.f(50, 8);
        b.bit(1);
        b.su(-3, 7);
        assert_eq!(
            parse_quantization_params(
                &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
                &seq_dc,
                false
            )
            .unwrap()
            .delta_q_y_dc,
            -3
        );
        let mut b = Bits::default();
        b.f(60, 8);
        assert_eq!(
            parse_quantization_params(
                &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
                &seq_dc,
                true
            )
            .unwrap()
            .delta_q_y_dc,
            0
        );
        let mut b = Bits::default();
        b.f(50, 8);
        assert!(matches!(
            parse_quantization_params(
                &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
                &seq_dc,
                false
            ),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            parse_quantization_params(
                &mut BitReader::new(&[], ByteOffset::new(0)),
                &base_seq(),
                false
            ),
            Err(Error::UnexpectedEof { .. })
        ));

        let mut seq_uv = base_seq();
        let tq = seq_uv.transform_quant_entropy.as_mut().unwrap();
        tq.uv_dc_delta_q_enabled = true;
        tq.uv_ac_delta_q_enabled = true;
        let mut b = Bits::default();
        b.f(40, 8);
        b.bit(1);
        b.su(2, 7);
        b.bit(1);
        b.su(-5, 7);
        let p = parse_quantization_params(
            &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
            &seq_uv,
            false,
        )
        .unwrap();
        assert_eq!(
            (
                p.delta_q_u_dc,
                p.delta_q_u_ac,
                p.delta_q_v_dc,
                p.delta_q_v_ac
            ),
            (2, -5, 2, -5)
        );

        seq_uv
            .transform_quant_entropy
            .as_mut()
            .unwrap()
            .separate_uv_delta_q = true;
        let mut b = Bits::default();
        b.f(40, 8);
        b.bit(1);
        b.bit(1);
        b.su(1, 7);
        b.bit(0);
        b.bit(1);
        b.su(-2, 7);
        b.bit(0);
        let p = parse_quantization_params(
            &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
            &seq_uv,
            false,
        )
        .unwrap();
        assert_eq!(
            (p.diff_uv_delta, p.delta_q_u_dc, p.delta_q_v_dc),
            (true, 1, -2)
        );

        let mut seq_eq = base_seq();
        let tq = seq_eq.transform_quant_entropy.as_mut().unwrap();
        tq.separate_uv_delta_q = true;
        tq.equal_ac_dc_q = true;
        tq.uv_ac_delta_q_enabled = true;
        let mut b = Bits::default();
        b.f(30, 8);
        b.bit(1);
        b.bit(1);
        b.su(-4, 7);
        b.bit(1);
        b.su(6, 7);
        let p = parse_quantization_params(
            &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
            &seq_eq,
            false,
        )
        .unwrap();
        assert_eq!(
            (
                p.delta_q_u_dc,
                p.delta_q_u_ac,
                p.delta_q_v_dc,
                p.delta_q_v_ac
            ),
            (-4, -4, 6, 6)
        );
    }

    #[test]
    fn setup_qm_delta_q_and_lossless_cases() {
        let mut b = Bits::default();
        b.bit(0);
        assert!(
            !parse_setup_qm_params(
                &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
                &base_seq(),
                true
            )
            .unwrap()
            .using_qmatrix
        );

        let mut b = Bits::default();
        b.bit(1);
        b.f(9, 4);
        b.bit(1);
        let qm = parse_setup_qm_params(
            &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
            &base_seq(),
            false,
        )
        .unwrap();
        assert_eq!(
            qm.levels[0],
            QmSetLevels {
                qm_y: 9,
                qm_u: 9,
                qm_v: 9
            }
        );

        let mut seq_sep = base_seq();
        seq_sep
            .transform_quant_entropy
            .as_mut()
            .unwrap()
            .separate_uv_delta_q = true;
        let mut b = Bits::default();
        b.bit(1);
        b.f(2, 2);
        b.f(1, 4);
        b.bit(1);
        b.f(2, 4);
        b.bit(0);
        b.f(3, 4);
        b.f(4, 4);
        b.f(5, 4);
        b.bit(0);
        b.f(6, 4);
        b.f(7, 4);
        let qm = parse_setup_qm_params(
            &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
            &seq_sep,
            true,
        )
        .unwrap();
        assert_eq!(
            (qm.pic_qm_num_minus_1, qm.levels[1], qm.levels[2]),
            (
                2,
                QmSetLevels {
                    qm_y: 2,
                    qm_u: 3,
                    qm_v: 4
                },
                QmSetLevels {
                    qm_y: 5,
                    qm_u: 6,
                    qm_v: 7
                }
            )
        );

        let mut b = Bits::default();
        b.bit(1);
        b.f(8, 4);
        b.bit(0);
        b.f(2, 4);
        assert_eq!(
            parse_setup_qm_params(
                &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
                &base_seq(),
                false
            )
            .unwrap()
            .levels[0],
            QmSetLevels {
                qm_y: 8,
                qm_u: 2,
                qm_v: 2
            }
        );

        let mut mono = base_seq();
        mono.general.chroma_format_idc = ChromaFormatIdc::Monochrome;
        let mut b = Bits::default();
        b.bit(1);
        b.f(12, 4);
        assert_eq!(
            parse_setup_qm_params(
                &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
                &mono,
                false
            )
            .unwrap()
            .levels[0],
            QmSetLevels {
                qm_y: 12,
                qm_u: 0,
                qm_v: 0
            }
        );
        assert!(matches!(
            parse_setup_qm_params(
                &mut BitReader::new(&[], ByteOffset::new(0)),
                &base_seq(),
                false
            ),
            Err(Error::UnexpectedEof { .. })
        ));

        // delta_q_params
        assert!(
            !parse_delta_q_params(&mut BitReader::new(&[], ByteOffset::new(0)), 0)
                .unwrap()
                .delta_q_present
        );
        let mut b = Bits::default();
        b.bit(1);
        b.f(2, 2);
        let dq = parse_delta_q_params(&mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)), 10)
            .unwrap();
        assert_eq!((dq.delta_q_present, dq.delta_q_res), (true, 2));

        // lossless + TCQ + parity hiding + seg_qm_levels
        let info = parse_lossless_info(
            &mut BitReader::new(&[], ByteOffset::new(0)),
            &base_seq(),
            &quant_params(0),
            &qm_disabled(),
            &no_delta_q(),
            &seg_params(false),
            8,
        )
        .unwrap();
        assert!(info.coded_lossless && info.has_lossless_segment && !info.allow_tcq);

        let mut seq_tcq = base_seq();
        let tq = seq_tcq.transform_quant_entropy.as_mut().unwrap();
        tq.enable_tcq = true;
        tq.choose_tcq_per_frame = true;
        tq.enable_parity_hiding = true;
        let mut b = Bits::default();
        b.bit(0);
        b.bit(1);
        let info = parse_lossless_info(
            &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
            &seq_tcq,
            &quant_params(40),
            &qm_disabled(),
            &no_delta_q(),
            &seg_params(false),
            8,
        )
        .unwrap();
        assert!(!info.coded_lossless && !info.allow_tcq && info.allow_parity_hiding);

        let mut seg = seg_params(true);
        seg.features[0][0] = SegmentFeature {
            enabled: true,
            data: -40,
        };
        let mut levels = [QmSetLevels::default(); MAX_PIC_QM_NUM];
        levels[2] = QmSetLevels {
            qm_y: 7,
            qm_u: 7,
            qm_v: 7,
        };
        let qm_multi = SetupQmParams {
            using_qmatrix: true,
            pic_qm_num_minus_1: 2,
            levels,
        };
        let mut b = Bits::default();
        b.ns(1, 3);
        b.ns(2, 3);
        let info = parse_lossless_info(
            &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
            &base_seq(),
            &quant_params(40),
            &qm_multi,
            &no_delta_q(),
            &seg,
            2,
        )
        .unwrap();
        assert!(
            info.lossless_array[0]
                && !info.lossless_array[1]
                && !info.coded_lossless
                && info.has_lossless_segment
        );
        assert_eq!(
            (info.seg_qm_levels[0][0], info.seg_qm_levels[1][0]),
            (15, 7)
        );
        assert!(matches!(
            parse_lossless_info(
                &mut BitReader::new(&[], ByteOffset::new(0)),
                &seq_tcq,
                &quant_params(40),
                &qm_disabled(),
                &no_delta_q(),
                &seg_params(false),
                8
            ),
            Err(Error::UnexpectedEof { .. })
        ));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::segment::SEG_LVL_MAX;
    use crate::span::ByteOffset;
    use crate::test_support::arbitrary_quant_seq;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn read_delta_q_never_panics(data in proptest::collection::vec(any::<u8>(), 0..4)) {
            let mut reader = BitReader::new(&data, ByteOffset::new(0));
            let _ = read_delta_q(&mut reader);
            prop_assert!(reader.consumed_bits() <= (data.len() as u64) * 8);
        }

        #[test]
        fn quantization_params_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..16),
            seq in arbitrary_quant_seq(),
            tip in any::<bool>(),
        ) {
            let mut reader = BitReader::new(&data, ByteOffset::new(0));
            let _ = parse_quantization_params(&mut reader, &seq, tip);
            prop_assert!(reader.consumed_bits() <= (data.len() as u64) * 8);
        }

        #[test]
        fn setup_qm_params_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..16),
            seq in arbitrary_quant_seq(),
            segmentation_enabled in any::<bool>(),
        ) {
            let mut reader = BitReader::new(&data, ByteOffset::new(0));
            let _ = parse_setup_qm_params(&mut reader, &seq, segmentation_enabled);
            prop_assert!(reader.consumed_bits() <= (data.len() as u64) * 8);
        }

        #[test]
        fn delta_q_params_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..2),
            base_q_idx in any::<u32>(),
        ) {
            let mut reader = BitReader::new(&data, ByteOffset::new(0));
            let _ = parse_delta_q_params(&mut reader, base_q_idx);
            prop_assert!(reader.consumed_bits() <= (data.len() as u64) * 8);
        }

        #[test]
        fn lossless_info_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..8),
            seq in arbitrary_quant_seq(),
            base_q_idx in any::<u32>(),
            deltas in any::<[i32; 5]>(),
            using_qmatrix in any::<bool>(),
            pic_qm_num_minus_1 in 0u8..4,
            segmentation_enabled in any::<bool>(),
            alt_q in any::<(bool, i32)>(),
            delta_q_present in any::<bool>(),
            max_segments in any::<u8>(),
        ) {
            let quantization = QuantizationParams {
                base_q_idx, delta_q_y_dc: deltas[0], delta_q_u_dc: deltas[1], delta_q_u_ac: deltas[2],
                delta_q_v_dc: deltas[3], delta_q_v_ac: deltas[4], diff_uv_delta: false,
            };
            let qm = SetupQmParams { using_qmatrix, pic_qm_num_minus_1, levels: [QmSetLevels::default(); MAX_PIC_QM_NUM] };
            let delta_q = DeltaQParams { delta_q_present, delta_q_res: 0 };
            let mut segmentation = SegmentationParams {
                segmentation_enabled, reuse_seg_info: false,
                features: [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS],
                segmentation_update_map: segmentation_enabled, segmentation_temporal_update: false,
                seg_id_pre_skip: false, last_active_seg_id: 0,
            };
            segmentation.features[0][0] = SegmentFeature { enabled: alt_q.0, data: alt_q.1 };
            let mut reader = BitReader::new(&data, ByteOffset::new(0));
            let _ = parse_lossless_info(&mut reader, &seq, &quantization, &qm, &delta_q, &segmentation, max_segments);
            prop_assert!(reader.consumed_bits() <= (data.len() as u64) * 8);
        }
    }
}
