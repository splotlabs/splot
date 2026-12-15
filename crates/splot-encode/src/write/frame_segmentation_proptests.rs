// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use proptest::prelude::*;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::parse_segmentation_params;
use splot_core::headers::sequence::SequenceHeaderId;
use splot_core::hls::MfhId;
use splot_core::span::ByteOffset;
fn configs() -> impl Strategy<Value = (SequenceSegmentConfig, Option<MultiFrameHeaderRecord>)> {
    let seq = (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        prop_oneof![Just(8u8), Just(16u8), any::<u8>()],
        any::<bool>(),
        0..MAX_SEGMENTS,
        0..SEG_LVL_MAX,
        any::<i32>(),
    );
    let mfh = (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        0..MAX_SEGMENTS,
        0..SEG_LVL_MAX,
        any::<i32>(),
    );
    (seq, mfh).prop_map(
        |(
            (
                seq_present,
                seq_allow,
                enable_ext_seg,
                max_segments,
                has_stored,
                stored_seg,
                stored_feat,
                stored_data,
            ),
            (with_mfh, mfh_ext, mfh_allow, mfh_seg, mfh_feat, mfh_data),
        )| {
            let mut features = ALL_DISABLED;
            features[stored_seg][stored_feat] = SegmentFeature {
                enabled: true,
                data: stored_data,
            };
            let seg = SequenceSegmentConfig {
                enable_ext_seg,
                max_segments,
                seq_seg_info_present_flag: seq_present,
                seq_allow_seg_info_change: Some(seq_allow),
                segment_info: has_stored.then_some(SegmentInfo {
                    num_segments: max_segments.min(MAX_SEGMENTS as u8),
                    features,
                }),
            };
            let mut mfh_features = ALL_DISABLED;
            mfh_features[mfh_seg][mfh_feat] = SegmentFeature {
                enabled: true,
                data: mfh_data,
            };
            let mfh = with_mfh.then(|| {
                let mut rec =
                    MultiFrameHeaderRecord::minimal(MfhId::from_raw(1), SequenceHeaderId::ZERO);
                rec.mfh_seg_info_present_flag = true;
                rec.mfh_ext_seg_flag = Some(mfh_ext);
                rec.mfh_allow_seg_info_change = Some(mfh_allow);
                rec.mfh_segment_info = Some(SegmentInfo {
                    num_segments: max_segments.min(MAX_SEGMENTS as u8),
                    features: mfh_features,
                });
                rec
            });
            (seg, mfh)
        },
    )
}
proptest! {
    #[test]
    fn roundtrip_segmentation_params(data in proptest::collection::vec(any::<u8>(), 0..96), (seg, mfh) in configs()) {
        let mut reader = BitReader::new(&data, ByteOffset::new(0));
        let Ok(params) = parse_segmentation_params(&mut reader, &seg, mfh.as_ref()) else { return Ok(()); };
        let mut w = BitWriter::new();
        write_segmentation_params(&mut w, &params, &seg, mfh.as_ref()).expect("parser-produced model must be writable");
        let bytes = w.into_bytes();
        let reparsed = parse_segmentation_params(&mut BitReader::new(&bytes, ByteOffset::new(0)), &seg, mfh.as_ref()).expect("written bytes must reparse");
        prop_assert_eq!(reparsed, params);
        let mut w2 = BitWriter::new();
        write_segmentation_params(&mut w2, &reparsed, &seg, mfh.as_ref()).unwrap();
        prop_assert_eq!(w2.into_bytes(), bytes);
    }
    #[test]
    fn writer_never_panics_on_constructed_models(
        enabled in any::<bool>(), reuse in any::<bool>(), update_map in any::<bool>(),
        temporal in any::<bool>(), pre_skip in any::<bool>(), last_active in any::<u8>(),
        seg_idx in 0..MAX_SEGMENTS, feat_idx in 0..SEG_LVL_MAX, feat_data in any::<i32>(),
        feat_enabled in any::<bool>(), (seg, mfh) in configs(),
    ) {
        let mut features = ALL_DISABLED;
        features[seg_idx][feat_idx] = SegmentFeature { enabled: feat_enabled, data: feat_data };
        let params = SegmentationParams {
            segmentation_enabled: enabled, reuse_seg_info: reuse, features,
            segmentation_update_map: update_map, segmentation_temporal_update: temporal,
            seg_id_pre_skip: pre_skip, last_active_seg_id: last_active,
        };
        let mut w = BitWriter::new();
        if write_segmentation_params(&mut w, &params, &seg, mfh.as_ref()).is_err() {
            prop_assert_eq!(w.bit_len(), 0);
        }
    }
}
