// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header quantization structures (AV2 v1.0.0 § 5.18.6, § 5.18.7.8).

use super::segmentation::SegmentationParams;
use crate::bitio::BitReader;
use crate::error::{Error, Result};
use crate::headers::frame::size::ceil_log2;
use crate::headers::sequence::SequenceHeader;
use crate::segment::{MAX_SEGMENTS, SegmentFeature};
use crate::syntax::{SyntaxObserver, SyntaxReader};
/// Maximum `qmNum = pic_qm_num_minus_1 + 1` (AV2 § 5.18.6.2).
pub const MAX_PIC_QM_NUM: usize = 4;
const SEG_LVL_ALT_Q: usize = 0;
pub_structs! {
    /// Parsed `quantization_params()` (AV2 § 5.18.6.1).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
    #[expect(missing_docs, reason = "the fields are syntax elements and variables of § 5.18.6.1")]
    pub struct QuantizationParams {
        pub base_q_idx: u32, pub delta_q_y_dc: i32, pub delta_q_u_dc: i32,
        pub delta_q_u_ac: i32, pub delta_q_v_dc: i32, pub delta_q_v_ac: i32,
        pub diff_uv_delta: bool,
    }
    /// One quantizer-matrix level set `(qm_y, qm_u, qm_v)` (AV2 § 5.18.6.2).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
    #[expect(missing_docs, reason = "the fields are syntax elements of § 5.18.6.2")]
    pub struct QmSetLevels { pub qm_y: u8, pub qm_u: u8, pub qm_v: u8 }
    /// Parsed `setup_qm_params()` (AV2 § 5.18.6.2).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[expect(missing_docs, reason = "the other fields are syntax elements of § 5.18.6.2")]
    pub struct SetupQmParams {
        pub using_qmatrix: bool, pub pic_qm_num_minus_1: u8,
        /// Levels for each set; those after `pic_qm_num_minus_1` are 0.
        pub levels: [QmSetLevels; MAX_PIC_QM_NUM],
    }
    /// Parsed `delta_q_params()` (AV2 § 5.18.7.8).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
    #[expect(missing_docs, reason = "the fields are syntax elements of § 5.18.7.8")]
    pub struct DeltaQParams { pub delta_q_present: bool, pub delta_q_res: u8 }
    /// § 5.18.2 per-segment lossless/QM derivation and `allow_tcq` / `allow_parity_hiding`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    #[expect(
        missing_docs,
        reason = "the other fields are syntax elements and variables of § 5.18.2"
    )]
    pub struct LosslessInfo {
        pub lossless_array: [bool; MAX_SEGMENTS], pub coded_lossless: bool,
        pub has_lossless_segment: bool,
        /// `SegQMLevel` for Y, U and V of each segment; 15 in a lossless segment.
        pub seg_qm_levels: [[u8; 3]; MAX_SEGMENTS],
        pub allow_tcq: bool, pub allow_parity_hiding: bool,
    }
}
impl QuantizationParams {
    /// Builds inferred TIP-as-output quantizer state (AV2 § 5.18.2).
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
    #[doc(hidden)]
    pub fn deltas_non_positive(&self, seq: &SequenceHeader, delta_q: DeltaQParams) -> bool {
        let (by, buv_dc, buv_ac) = (
            seq.base_y_dc_delta_q(),
            seq.base_uv_dc_delta_q(),
            seq.base_uv_ac_delta_q(),
        );
        !delta_q.delta_q_present
            && [
                (self.delta_q_y_dc, by),
                (self.delta_q_u_dc, buv_dc),
                (self.delta_q_v_dc, buv_dc),
                (self.delta_q_u_ac, buv_ac),
                (self.delta_q_v_ac, buv_ac),
            ]
            .into_iter()
            .all(|(d, b)| d.saturating_add(b) <= 0)
    }
}
/// `get_qindex(1, segmentId)` (AV2 § 7.14.2).
pub fn get_qindex_ignore_delta_q(
    seq: &SequenceHeader,
    base_q_idx: u32,
    segmentation: &SegmentationParams,
    segment_id: usize,
) -> i32 {
    let feature = segmentation
        .features
        .get(segment_id)
        .and_then(|f| f.get(SEG_LVL_ALT_Q))
        .copied()
        .unwrap_or(SegmentFeature::DISABLED);
    let base = i32::try_from(base_q_idx).unwrap_or(i32::MAX);
    if segmentation.segmentation_enabled && feature.enabled {
        base.saturating_add(feature.data.into())
            .clamp(0, seq.max_q())
    } else {
        base
    }
}
/// `get_qindex(0, segmentId)` (AV2 § 7.14.2).
pub fn get_qindex(
    seq: &SequenceHeader,
    current_qindex: u32,
    segmentation: &SegmentationParams,
    segment_id: usize,
) -> u32 {
    u32::try_from(get_qindex_ignore_delta_q(
        seq,
        current_qindex,
        segmentation,
        segment_id,
    ))
    .unwrap_or(current_qindex)
}
noop_parsers! {
    /// Parses `read_delta_q()` (AV2 § 5.18.6.3).
    read_delta_q() -> i32 => read_delta_q_with_reader;
    /// Parses `quantization_params()` (AV2 § 5.18.6.1).
    parse_quantization_params<'a>(seq: &'a SequenceHeader, tip_frame_as_output: bool) -> QuantizationParams => parse_quantization_params_with_reader;
    /// Parses `setup_qm_params()` (AV2 § 5.18.6.2).
    parse_setup_qm_params<'a>(seq: &'a SequenceHeader, segmentation_enabled: bool) -> SetupQmParams => parse_setup_qm_params_with_reader;
    /// Parses `delta_q_params()` (AV2 § 5.18.7.8).
    parse_delta_q_params(base_q_idx: u32) -> DeltaQParams => parse_delta_q_params_with_reader;
}
/// Parses § 5.18.2 per-segment lossless/QM derivation and `allow_tcq` / `allow_parity_hiding`.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] if the payload ends mid-field.
pub fn parse_lossless_info(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    quantization: &QuantizationParams,
    qm: &SetupQmParams,
    delta_q: &DeltaQParams,
    segmentation: &SegmentationParams,
    max_segments: u8,
) -> Result<LosslessInfo> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_lossless_info_with_reader(
            sr,
            seq,
            quantization,
            qm,
            *delta_q,
            segmentation,
            max_segments,
        )
    })
}
pub(crate) fn read_delta_q_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<i32> {
    sr.in_struct("read_delta_q", Some("5.18.6.3"), |sr| {
        if sr.read_flag("delta_coded")? {
            sr.read_su("delta_q", 7)
        } else {
            sr.inferred_i64("delta_q", "!delta_coded", 0);
            Ok(0)
        }
    })
}
pub(crate) fn parse_quantization_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    seq: &SequenceHeader,
    tip_frame_as_output: bool,
) -> Result<QuantizationParams> {
    let tq = &seq.transform_quant_entropy;
    sr.in_struct("quantization_params", Some("5.18.6.1"), |sr| {
        let base_q_idx = sr.read_bits("base_q_idx", if seq.bit_depth() == 8 { 8 } else { 9 })?;
        let mut p = QuantizationParams::inferred_tip(base_q_idx, 0, 0);
        if !tip_frame_as_output && tq.y_dc_delta_q_enabled {
            p.delta_q_y_dc = read_delta_q_with_reader(sr)?;
        }
        if seq.num_planes() > 1
            && (tq.uv_ac_delta_q_enabled || (!tip_frame_as_output && tq.uv_dc_delta_q_enabled))
        {
            sr_flag_or!(
                sr,
                p.diff_uv_delta,
                tq.separate_uv_delta_q,
                "!separate_uv_delta_q",
                false
            );
            let mut read_uv = || -> Result<(i32, i32)> {
                let mut dc = if !tip_frame_as_output && tq.uv_dc_delta_q_enabled {
                    read_delta_q_with_reader(sr)?
                } else {
                    0
                };
                let ac = if tq.uv_ac_delta_q_enabled {
                    read_delta_q_with_reader(sr)?
                } else {
                    0
                };
                if tq.equal_ac_dc_q {
                    dc = ac;
                }
                Ok((dc, ac))
            };
            (p.delta_q_u_dc, p.delta_q_u_ac) = read_uv()?;
            (p.delta_q_v_dc, p.delta_q_v_ac) = if p.diff_uv_delta {
                read_uv()?
            } else {
                (p.delta_q_u_dc, p.delta_q_u_ac)
            };
        }
        Ok(p)
    })
}
pub(crate) fn parse_setup_qm_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    seq: &SequenceHeader,
    segmentation_enabled: bool,
) -> Result<SetupQmParams> {
    let tq = &seq.transform_quant_entropy;
    sr.in_struct("setup_qm_params", Some("5.18.6.2"), |sr| {
        let using_qmatrix = sr.read_flag("using_qmatrix")?;
        let (mut pic_qm_num_minus_1, mut levels) = (0u8, [QmSetLevels::default(); MAX_PIC_QM_NUM]);
        if using_qmatrix {
            pic_qm_num_minus_1 = sr.read_bits_u8_or(
                segmentation_enabled,
                "pic_qm_num_minus_1",
                2,
                "!segmentation_enabled",
                0,
            )?;
            for (i, lvl) in levels
                .iter_mut()
                .take(usize::from(pic_qm_num_minus_1) + 1)
                .enumerate()
            {
                sr.in_loop_item("i", i, |sr| {
                    lvl.qm_y = sr.read_bits_u8("qm_y", 4)?;
                    if seq.num_planes() > 1 {
                        if sr.read_flag("qm_uv_same_as_y")? {
                            sr.inferred_u64s(
                                "qm_uv_same_as_y",
                                &[("qm_u", u64::from(lvl.qm_y)), ("qm_v", u64::from(lvl.qm_y))],
                            );
                            (lvl.qm_u, lvl.qm_v) = (lvl.qm_y, lvl.qm_y);
                        } else {
                            lvl.qm_u = sr.read_bits_u8("qm_u", 4)?;
                            lvl.qm_v = sr.read_bits_u8_or(
                                tq.separate_uv_delta_q,
                                "qm_v",
                                4,
                                "!separate_uv_delta_q",
                                lvl.qm_u,
                            )?;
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
pub(crate) fn parse_delta_q_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    base_q_idx: u32,
) -> Result<DeltaQParams> {
    sr.in_struct("delta_q_params", Some("5.18.7.8"), |sr| {
        let delta_q_present =
            sr.read_flag_or(base_q_idx > 0, "delta_q_present", "base_q_idx == 0", false)?;
        let delta_q_res =
            sr.read_bits_u8_or(delta_q_present, "delta_q_res", 2, "!delta_q_present", 0)?;
        Ok(DeltaQParams {
            delta_q_present,
            delta_q_res,
        })
    })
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
    let tq = &seq.transform_quant_entropy;
    let (mut coded_lossless, mut has_lossless_segment) = (true, false);
    let (mut lossless_array, mut seg_qm_levels) = ([false; MAX_SEGMENTS], [[0u8; 3]; MAX_SEGMENTS]);
    let deltas_non_pos = quantization.deltas_non_positive(seq, delta_q);
    for (seg_id, (lossless, qm_levels)) in lossless_array
        .iter_mut()
        .zip(seg_qm_levels.iter_mut())
        .enumerate()
        .take(usize::from(max_segments).min(MAX_SEGMENTS))
    {
        *lossless = get_qindex_ignore_delta_q(seq, quantization.base_q_idx, segmentation, seg_id)
            == 0
            && deltas_non_pos;
        if *lossless {
            has_lossless_segment = true;
        } else {
            coded_lossless = false;
        }
        if qm.using_qmatrix {
            if *lossless {
                *qm_levels = [15, 15, 15];
            } else {
                let bits = ceil_log2(u32::from(qm.pic_qm_num_minus_1) + 1);
                let pos = sr.pos();
                let idx = if bits > 0 {
                    sr.in_loop_item("segment", seg_id, |sr| sr.read_bits_u8("qm_index", bits))?
                } else {
                    0
                };
                let max = qm.pic_qm_num_minus_1;
                if idx > max {
                    return sr.fail_at(pos, Some("qm_index"), |offset, bit_offset| {
                        Error::InvalidQmIndex {
                            offset,
                            bit_offset,
                            qm_index: idx,
                            pic_qm_num_minus_1: max,
                        }
                    });
                }
                let lvl = qm.levels.get(usize::from(idx)).copied().unwrap_or_default();
                *qm_levels = [lvl.qm_y, lvl.qm_u, lvl.qm_v];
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
    let allow_parity_hiding = sr.read_flag_or(
        !(coded_lossless || !tq.enable_parity_hiding || allow_tcq),
        "allow_parity_hiding",
        "CodedLossless || !enable_parity_hiding || allow_tcq",
        false,
    )?;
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
    use crate::test_bits::{Bits, bits_bytes, parse_bits, reader_at_zero, tbits};
    use crate::test_support::{base_seq, seg_params};
    fn qm_off() -> SetupQmParams {
        SetupQmParams {
            using_qmatrix: false,
            pic_qm_num_minus_1: 0,
            levels: [QmSetLevels::default(); MAX_PIC_QM_NUM],
        }
    }
    fn no_dq() -> DeltaQParams {
        DeltaQParams {
            delta_q_present: false,
            delta_q_res: 0,
        }
    }
    #[test]
    fn read_delta_q_and_quantization_params_cases() {
        assert_eq!(QuantizationParams::inferred_tip(91, -3, 4).delta_q_v_ac, 4);
        for (f, exp, used) in [
            (
                (|b: &mut Bits| {
                    b.bit(0);
                }) as fn(&mut Bits),
                0,
                1,
            ),
            (|b| tbits! { b; bit(1), su(5, 7) }, 5, 8),
            (|b| tbits! { b; bit(1), su(-64, 7) }, -64, 8),
        ] {
            let d = bits_bytes(f);
            let mut r = reader_at_zero(&d);
            assert_eq!(
                (read_delta_q(&mut r).unwrap(), r.consumed_bits()),
                (exp, used)
            );
        }
        assert!(matches!(
            read_delta_q(&mut reader_at_zero(&[])),
            Err(Error::UnexpectedEof { .. })
        ));
        let mut r = reader_at_zero(&[0b0010_0000]);
        r.read_bits(2).unwrap();
        assert!(matches!(
            read_delta_q(&mut r),
            Err(Error::UnexpectedEof { .. })
        ));
        let p = parse_bits(
            |b| b.f(100, 8),
            |r| parse_quantization_params(r, &base_seq(), false),
        )
        .unwrap();
        assert_eq!(
            (p.base_q_idx, p.delta_q_y_dc, p.diff_uv_delta),
            (100, 0, false)
        );
        let mut seq10 = base_seq();
        seq10.general.bit_depth_idc = BitDepthIdc::Ten;
        assert_eq!(
            parse_bits(
                |b| b.f(300, 9),
                |r| parse_quantization_params(r, &seq10, false)
            )
            .unwrap()
            .base_q_idx,
            300
        );
        let mut mono = base_seq();
        mono.general.chroma_format_idc = ChromaFormatIdc::Monochrome;
        let tq = &mut mono.transform_quant_entropy;
        (
            tq.separate_uv_delta_q,
            tq.uv_dc_delta_q_enabled,
            tq.uv_ac_delta_q_enabled,
        ) = (true, true, true);
        let p = parse_bits(
            |b| b.f(77, 8),
            |r| parse_quantization_params(r, &mono, false),
        )
        .unwrap();
        assert_eq!(
            (p.base_q_idx, p.delta_q_u_dc, p.diff_uv_delta),
            (77, 0, false)
        );
        let mut seq_dc = base_seq();
        seq_dc.transform_quant_entropy.y_dc_delta_q_enabled = true;
        assert_eq!(
            parse_bits(
                |b| tbits! { b; f(50, 8), bit(1), su(-3, 7) },
                |r| parse_quantization_params(r, &seq_dc, false)
            )
            .unwrap()
            .delta_q_y_dc,
            -3
        );
        assert_eq!(
            parse_bits(
                |b| b.f(60, 8),
                |r| parse_quantization_params(r, &seq_dc, true)
            )
            .unwrap()
            .delta_q_y_dc,
            0
        );
        assert!(matches!(
            parse_bits(
                |b| b.f(50, 8),
                |r| parse_quantization_params(r, &seq_dc, false)
            ),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            parse_quantization_params(&mut reader_at_zero(&[]), &base_seq(), false),
            Err(Error::UnexpectedEof { .. })
        ));
        let mut seq_uv = base_seq();
        let tq = &mut seq_uv.transform_quant_entropy;
        (tq.uv_dc_delta_q_enabled, tq.uv_ac_delta_q_enabled) = (true, true);
        let p = parse_bits(
            |b| tbits! { b; f(40, 8), bit(1), su(2, 7), bit(1), su(-5, 7) },
            |r| parse_quantization_params(r, &seq_uv, false),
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
        seq_uv.transform_quant_entropy.separate_uv_delta_q = true;
        let p = parse_bits(
            |b| tbits! { b; f(40, 8), raw("11"), su(1, 7), raw("01"), su(-2, 7), bit(0) },
            |r| parse_quantization_params(r, &seq_uv, false),
        )
        .unwrap();
        assert_eq!(
            (p.diff_uv_delta, p.delta_q_u_dc, p.delta_q_v_dc),
            (true, 1, -2)
        );
        let mut seq_eq = base_seq();
        let tq = &mut seq_eq.transform_quant_entropy;
        (
            tq.separate_uv_delta_q,
            tq.equal_ac_dc_q,
            tq.uv_ac_delta_q_enabled,
        ) = (true, true, true);
        let p = parse_bits(
            |b| tbits! { b; f(30, 8), raw("11"), su(-4, 7), bit(1), su(6, 7) },
            |r| parse_quantization_params(r, &seq_eq, false),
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
        assert!(
            !parse_bits(
                |b| b.bit(0),
                |r| parse_setup_qm_params(r, &base_seq(), true)
            )
            .unwrap()
            .using_qmatrix
        );
        assert_eq!(
            parse_bits(
                |b| tbits! { b; bit(1), f(9, 4), bit(1) },
                |r| parse_setup_qm_params(r, &base_seq(), false)
            )
            .unwrap()
            .levels[0],
            QmSetLevels {
                qm_y: 9,
                qm_u: 9,
                qm_v: 9
            }
        );
        let mut seq_sep = base_seq();
        seq_sep.transform_quant_entropy.separate_uv_delta_q = true;
        let qm = parse_bits(|b| tbits! { b; bit(1), f(2, 2), f(1, 4), bit(1), f(2, 4), bit(0), f(3, 4), f(4, 4), f(5, 4), bit(0), f(6, 4), f(7, 4) }, |r| parse_setup_qm_params(r, &seq_sep, true)).unwrap();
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
        assert_eq!(
            parse_bits(
                |b| tbits! { b; bit(1), f(8, 4), bit(0), f(2, 4) },
                |r| parse_setup_qm_params(r, &base_seq(), false)
            )
            .unwrap()
            .levels[0],
            QmSetLevels {
                qm_y: 8,
                qm_u: 2,
                qm_v: 2
            }
        );
        assert_eq!(
            parse_bits(
                |b| tbits! { b; bit(1), f(12, 4) },
                |r| parse_setup_qm_params(r, &mono, false)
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
            parse_setup_qm_params(&mut reader_at_zero(&[]), &base_seq(), false),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(
            !parse_delta_q_params(&mut reader_at_zero(&[]), 0)
                .unwrap()
                .delta_q_present
        );
        let dq = parse_bits(
            |b| tbits! { b; bit(1), f(2, 2) },
            |r| parse_delta_q_params(r, 10),
        )
        .unwrap();
        assert_eq!((dq.delta_q_present, dq.delta_q_res), (true, 2));
        let info = parse_lossless_info(
            &mut reader_at_zero(&[]),
            &base_seq(),
            &QuantizationParams::inferred_tip(0, 0, 0),
            &qm_off(),
            &no_dq(),
            &seg_params(false),
            8,
        )
        .unwrap();
        assert!(info.coded_lossless && info.has_lossless_segment && !info.allow_tcq);
        let mut seq_tcq = base_seq();
        let tq = &mut seq_tcq.transform_quant_entropy;
        (
            tq.enable_tcq,
            tq.choose_tcq_per_frame,
            tq.enable_parity_hiding,
        ) = (true, true, true);
        let info = parse_bits(
            |b| b.raw("01"),
            |r| {
                parse_lossless_info(
                    r,
                    &seq_tcq,
                    &QuantizationParams::inferred_tip(40, 0, 0),
                    &qm_off(),
                    &no_dq(),
                    &seg_params(false),
                    8,
                )
            },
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
        let bytes = bits_bytes(|b| b.f(2, 2));
        let mut r = reader_at_zero(&bytes);
        let info = parse_lossless_info(
            &mut r,
            &base_seq(),
            &QuantizationParams::inferred_tip(40, 0, 0),
            &qm_multi,
            &no_dq(),
            &seg,
            2,
        )
        .unwrap();
        assert_eq!(
            (
                r.consumed_bits(),
                info.seg_qm_levels[0][0],
                info.seg_qm_levels[1][0]
            ),
            (2, 15, 7)
        );
        assert!(
            info.lossless_array[0]
                && !info.lossless_array[1]
                && !info.coded_lossless
                && info.has_lossless_segment
        );
        assert!(matches!(
            parse_lossless_info(
                &mut reader_at_zero(&bits_bytes(|b| b.f(3, 2))),
                &base_seq(),
                &QuantizationParams::inferred_tip(40, 0, 0),
                &qm_multi,
                &no_dq(),
                &seg,
                2,
            ),
            Err(Error::InvalidQmIndex {
                qm_index: 3,
                pic_qm_num_minus_1: 2,
                ..
            })
        ));
        assert!(matches!(
            parse_lossless_info(
                &mut reader_at_zero(&[]),
                &seq_tcq,
                &QuantizationParams::inferred_tip(40, 0, 0),
                &qm_off(),
                &no_dq(),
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
    use crate::test_bits::reader_at_zero;
    use crate::test_support::arbitrary_quant_seq;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn quant_parsers_never_panic(
            data in proptest::collection::vec(any::<u8>(), 0..16),
            seq in arbitrary_quant_seq(),
            flags in any::<(bool, bool, bool, bool)>(),
            base_q_idx in any::<u32>(),
            deltas in any::<[i32; 5]>(),
            pic_qm_num_minus_1 in 0u8..4,
            alt_q in any::<(bool, i32)>(),
            max_segments in any::<u8>(),
        ) {
            let (tip, segmentation_enabled, using_qmatrix, delta_q_present) = flags;
            let limit = (data.len() as u64) * 8;
            let mut r = reader_at_zero(&data);
            let _ = read_delta_q(&mut r);
            prop_assert!(r.consumed_bits() <= limit);
            let mut r = reader_at_zero(&data); let _ = parse_quantization_params(&mut r, &seq, tip); prop_assert!(r.consumed_bits() <= limit);
            let mut r = reader_at_zero(&data); let _ = parse_setup_qm_params(&mut r, &seq, segmentation_enabled); prop_assert!(r.consumed_bits() <= limit);
            let mut r = reader_at_zero(&data); let _ = parse_delta_q_params(&mut r, base_q_idx); prop_assert!(r.consumed_bits() <= limit);
            let quant = QuantizationParams { base_q_idx, delta_q_y_dc: deltas[0], delta_q_u_dc: deltas[1], delta_q_u_ac: deltas[2], delta_q_v_dc: deltas[3], delta_q_v_ac: deltas[4], diff_uv_delta: false };
            let qm = SetupQmParams { using_qmatrix, pic_qm_num_minus_1, levels: [QmSetLevels::default(); MAX_PIC_QM_NUM] };
            let dq = DeltaQParams { delta_q_present, delta_q_res: 0 };
            let mut seg = SegmentationParams { segmentation_enabled, reuse_seg_info: false, features: [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS], segmentation_update_map: segmentation_enabled, segmentation_temporal_update: false, seg_id_pre_skip: false, last_active_seg_id: 0 };
            seg.features[0][0] = SegmentFeature { enabled: alt_q.0, data: alt_q.1 as i16 };
            let mut r = reader_at_zero(&data);
            let _ = parse_lossless_info(&mut r, &seq, &quant, &qm, &dq, &seg, max_segments);
            prop_assert!(r.consumed_bits() <= limit);
        }
    }
}
