// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::frame::{
        QmSetLevels, parse_delta_q_params, parse_lossless_info, parse_quantization_params,
        parse_setup_qm_params, read_delta_q,
    };
    use crate::segment::{SEG_LVL_MAX, SegmentFeature};
    use crate::span::ByteOffset;
    use crate::test_support::arbitrary_quant_seq;
    use proptest::prelude::*;

    fn pack(bits: &[bool]) -> Vec<u8> {
        crate::test_bits::Bits::pack_padded(bits, 8)
    }

    fn reader(bytes: &[u8]) -> BitReader<'_> {
        BitReader::new(bytes, ByteOffset::new(0))
    }

    proptest! {
        #[test]
        fn read_delta_q_round_trips(value in -64i32..=63) {
            let mut w = BitWriter::new();
            write_read_delta_q(&mut w, value).unwrap();
            prop_assert_eq!(read_delta_q(&mut reader(&w.into_bytes())).unwrap(), value);
        }

        #[test]
        fn quantization_params_round_trips(
            seq in arbitrary_quant_seq(),
            tip in any::<bool>(),
            bits in proptest::collection::vec(any::<bool>(), 0..40),
        ) {
            let packed = pack(&bits);
            if let Ok(params) = parse_quantization_params(&mut reader(&packed), &seq, tip) {
                let mut w = BitWriter::new();
                write_quantization_params(&mut w, &params, &seq, tip).unwrap();
                prop_assert_eq!(parse_quantization_params(&mut reader(&w.into_bytes()), &seq, tip).unwrap(), params);
            }
        }

        #[test]
        fn setup_qm_params_round_trips(
            seq in arbitrary_quant_seq(),
            seg_enabled in any::<bool>(),
            bits in proptest::collection::vec(any::<bool>(), 0..40),
        ) {
            let packed = pack(&bits);
            if let Ok(qm) = parse_setup_qm_params(&mut reader(&packed), &seq, seg_enabled) {
                let mut w = BitWriter::new();
                write_setup_qm_params(&mut w, &qm, &seq, seg_enabled).unwrap();
                prop_assert_eq!(parse_setup_qm_params(&mut reader(&w.into_bytes()), &seq, seg_enabled).unwrap(), qm);
            }
        }

        #[test]
        fn delta_q_params_round_trips(
            base_q_idx in any::<u32>(),
            bits in proptest::collection::vec(any::<bool>(), 0..8),
        ) {
            let packed = pack(&bits);
            if let Ok(dq) = parse_delta_q_params(&mut reader(&packed), base_q_idx) {
                let mut w = BitWriter::new();
                write_delta_q_params(&mut w, &dq, base_q_idx).unwrap();
                prop_assert_eq!(parse_delta_q_params(&mut reader(&w.into_bytes()), base_q_idx).unwrap(), dq);
            }
        }

        #[test]
        fn lossless_info_round_trips(
            seq in arbitrary_quant_seq(),
            base_q_idx in 0u32..=64,
            deltas in (-4i32..=4, -4i32..=4, -4i32..=4, -4i32..=4, -4i32..=4),
            using_qmatrix in any::<bool>(),
            pic_qm_num_minus_1 in 0u8..4,
            seg_enabled in any::<bool>(),
            alt_q in (any::<bool>(), -64i32..=64),
            delta_q_present in any::<bool>(),
            qm_levels in proptest::collection::vec((0u8..16, 0u8..16, 0u8..16), 4),
            max_segments in prop_oneof![Just(8u8), Just(16u8)],
            bits in proptest::collection::vec(any::<bool>(), 0..40),
        ) {
            let quantization = QuantizationParams {
                base_q_idx, delta_q_y_dc: deltas.0, delta_q_u_dc: deltas.1,
                delta_q_u_ac: deltas.2, delta_q_v_dc: deltas.3, delta_q_v_ac: deltas.4,
                diff_uv_delta: false,
            };
            let pic_qm_num_minus_1 = if using_qmatrix && seg_enabled { pic_qm_num_minus_1 } else { 0 };
            let qm_num = usize::from(pic_qm_num_minus_1) + 1;
            let mut levels = [QmSetLevels::default(); MAX_PIC_QM_NUM];
            let sep_uv = seq.transform_quant_entropy.as_ref().unwrap().separate_uv_delta_q;
            if using_qmatrix {
                for (slot, &(y, u, v)) in levels.iter_mut().zip(qm_levels.iter()).take(qm_num) {
                    let (qm_u, qm_v) = if seq.num_planes() <= 1 { (0, 0) } else if !sep_uv { (u, u) } else { (u, v) };
                    *slot = QmSetLevels { qm_y: y, qm_u, qm_v };
                }
            }
            let qm = SetupQmParams { using_qmatrix, pic_qm_num_minus_1, levels };
            let delta_q = DeltaQParams { delta_q_present, delta_q_res: 0 };
            let mut segmentation = SegmentationParams {
                segmentation_enabled: seg_enabled, reuse_seg_info: false,
                features: [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS],
                segmentation_update_map: seg_enabled, segmentation_temporal_update: false,
                seg_id_pre_skip: false, last_active_seg_id: 0,
            };
            segmentation.features[0][0] = SegmentFeature { enabled: alt_q.0, data: alt_q.1 };
            let packed = pack(&bits);
            if let Ok(info) = parse_lossless_info(&mut reader(&packed), &seq, &quantization, &qm, &delta_q, &segmentation, max_segments) {
                let mut w = BitWriter::new();
                write_lossless_info(&mut w, &info, &seq, &quantization, &qm, &delta_q, &segmentation, max_segments).unwrap();
                let reparsed = parse_lossless_info(&mut reader(&w.into_bytes()), &seq, &quantization, &qm, &delta_q, &segmentation, max_segments).unwrap();
                prop_assert_eq!(reparsed, info);
            }
        }
    }
}
