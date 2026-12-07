// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::frame::parse_segmentation_params;
    use crate::segment::{SegmentFeature, SegmentInfo};
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;

    fn no_seq_info_view(max_segments: u8) -> CoreSeqSegView {
        CoreSeqSegView {
            seq_seg_info_present_flag: false,
            seq_allow_seg_info_change: false,
            enable_ext_seg: max_segments == 16,
            max_segments,
            seq_segment_info: None,
        }
    }

    fn parse(bytes: &[u8], seq: &CoreSeqSegView, mfh: Option<&MfhSegView>) -> SegmentationParams {
        parse_segmentation_params(&mut BitReader::new(bytes, ByteOffset::new(0)), seq, mfh).unwrap()
    }

    fn alt_q_segment_two() -> SegmentationParams {
        let mut features = ALL_DISABLED;
        features[2][0] = SegmentFeature {
            enabled: true,
            data: -100,
        };
        SegmentationParams {
            segmentation_enabled: true,
            reuse_seg_info: false,
            features,
            segmentation_update_map: true,
            segmentation_temporal_update: false,
            seg_id_pre_skip: false,
            last_active_seg_id: 2,
        }
    }

    fn write_coded_map(params: &SegmentationParams, is_switch: bool) -> WriteResult<Vec<u8>> {
        let mut w = BitWriter::new();
        let seg = no_seq_info_view(8);
        write_inter_segmentation_params(&mut w, params, (&seg, None), Some(is_switch))?;
        Ok(w.into_bytes())
    }

    #[test]
    fn segmentation_round_trips_and_rejections() {
        let seg = no_seq_info_view(8);
        let mut b = Bits::default();
        b.bit(0);
        let disabled = parse(&b.into_bytes(), &seg, None);
        let mut w = BitWriter::new();
        write_segmentation_params(&mut w, &disabled, &seg, None).unwrap();
        assert_eq!(parse(&w.into_bytes(), &seg, None), disabled);

        let mut seq_features = ALL_DISABLED;
        seq_features[0][0] = SegmentFeature {
            enabled: true,
            data: 20,
        };
        let info = SegmentInfo {
            num_segments: 8,
            features: seq_features,
        };
        let inherited = CoreSeqSegView {
            seq_seg_info_present_flag: true,
            seq_allow_seg_info_change: false,
            enable_ext_seg: false,
            max_segments: 8,
            seq_segment_info: Some(info),
        };
        let mut b = Bits::default();
        b.bit(1);
        let p = parse(&b.into_bytes(), &inherited, None);
        let mut w = BitWriter::new();
        write_segmentation_params(&mut w, &p, &inherited, None).unwrap();
        assert_eq!(parse(&w.into_bytes(), &inherited, None), p);

        let mfh = MfhSegView {
            mfh_ext_seg_flag: false,
            mfh_allow_seg_info_change: true,
            mfh_segment_info: info,
        };
        let mut b = Bits::default();
        b.bit(1).bit(1);
        let mp = parse(&b.into_bytes(), &seg, Some(&mfh));
        let mut w = BitWriter::new();
        write_segmentation_params(&mut w, &mp, &seg, Some(&mfh)).unwrap();
        assert_eq!(parse(&w.into_bytes(), &seg, Some(&mfh)), mp);

        let mut bad = alt_q_segment_two();
        bad.last_active_seg_id = 7;
        let mut w = BitWriter::new();
        assert!(write_segmentation_params(&mut w, &bad, &seg, None).is_err());
        assert_eq!(w.bit_len(), 0);

        let mut bad_map = alt_q_segment_two();
        bad_map.segmentation_update_map = false;
        let mut w = BitWriter::new();
        assert!(write_segmentation_params(&mut w, &bad_map, &seg, None).is_err());
        assert_eq!(w.bit_len(), 0);
    }

    #[test]
    fn coded_map_flags_follow_the_feature_data() {
        let mut bits = Bits::default();
        bits.bit(1);
        for _ in 0..2 {
            bits.f(0, 3);
        }
        bits.bit(1);
        bits.f(0x39c, 10);
        bits.bit(0);
        bits.bit(0);
        for _ in 0..5 {
            bits.f(0, 3);
        }
        let inferred = bits.clone().into_bytes();
        bits.bit(1);
        bits.bit(0);
        let coded = bits.into_bytes();
        let params = alt_q_segment_two();
        assert_eq!(parse(&inferred, &no_seq_info_view(8), None), params);
        assert_eq!(write_coded_map(&params, false).unwrap(), coded);
        let mut switch = BitWriter::new();
        let seg = no_seq_info_view(8);
        write_inter_segmentation_params(&mut switch, &params, (&seg, None), Some(true)).unwrap();
        assert_eq!(switch.bit_len(), 36);

        let mut bad_temporal = params;
        bad_temporal.segmentation_temporal_update = true;
        assert!(write_coded_map(&bad_temporal, true).is_err());
        bad_temporal.segmentation_update_map = false;
        assert!(write_coded_map(&bad_temporal, false).is_err());
    }
}
