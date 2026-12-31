// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header segmentation parameters (AV2 § 5.18.7.1).

#[cfg(test)]
use crate::bitio::BitReader;
use crate::error::Result;
use crate::headers::sequence::SequenceSegmentConfig;
use crate::hls::MultiFrameHeaderRecord;
use crate::segment::{MAX_SEGMENTS, SEG_LVL_MAX, SegmentFeature, parse_seg_info_with_reader};
use crate::syntax::{SyntaxObserver, SyntaxReader};
const SEG_LVL_SKIP: usize = 1;
pub_structs! {
    /// Parsed `segmentation_params()` (AV2 § 5.18.7.1).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[expect(
        missing_docs,
        reason = "the other fields are syntax elements and variables of § 5.18.7.1"
    )]
    pub struct SegmentationParams {
        pub segmentation_enabled: bool, pub reuse_seg_info: bool,
        /// `FeatureEnabled` and `FeatureData` for each segment.
        pub features: [[SegmentFeature; SEG_LVL_MAX]; MAX_SEGMENTS],
        pub segmentation_update_map: bool, pub segmentation_temporal_update: bool,
        pub seg_id_pre_skip: bool, pub last_active_seg_id: u8,
    }
}
noop_parsers! {
    /// Parses `segmentation_params()` (AV2 § 5.18.7.1) on the intra path.
    parse_segmentation_params(
        seg: &SequenceSegmentConfig,
        mfh: Option<&MultiFrameHeaderRecord>,
    ) -> SegmentationParams => parse_segmentation_params_with_reader;
}
pub(crate) fn parse_segmentation_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    seg: &SequenceSegmentConfig,
    mfh: Option<&MultiFrameHeaderRecord>,
) -> Result<SegmentationParams> {
    sr.in_struct("segmentation_params", Some("5.18.7.1"), |sr| {
        let enabled = sr.read_flag("segmentation_enabled")?;
        parse_segmentation_params_body(sr, seg, mfh, enabled, true, false)
    })
}
#[cfg(test)]
pub(crate) fn parse_inter_segmentation_params(
    reader: &mut BitReader<'_>,
    seg: &SequenceSegmentConfig,
    mfh: Option<&MultiFrameHeaderRecord>,
    derived_primary_is_none: Option<bool>,
    frame_is_switch: bool,
) -> Result<Option<SegmentationParams>> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_inter_segmentation_params_with_reader(
            sr,
            seg,
            mfh,
            derived_primary_is_none,
            frame_is_switch,
        )
    })
}
pub(crate) fn parse_inter_segmentation_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    seg: &SequenceSegmentConfig,
    mfh: Option<&MultiFrameHeaderRecord>,
    derived_primary_is_none: Option<bool>,
    frame_is_switch: bool,
) -> Result<Option<SegmentationParams>> {
    sr.in_struct("segmentation_params", Some("5.18.7.1"), |sr| {
        let enabled = sr.read_flag("segmentation_enabled")?;
        let Some(primary_none) = derived_primary_is_none.or((!enabled).then_some(true)) else {
            return Ok(None);
        };
        parse_segmentation_params_body(sr, seg, mfh, enabled, primary_none, frame_is_switch)
            .map(Some)
    })
}
fn parse_segmentation_params_body<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    seg: &SequenceSegmentConfig,
    mfh: Option<&MultiFrameHeaderRecord>,
    segmentation_enabled: bool,
    derived_primary_is_none: bool,
    frame_is_switch: bool,
) -> Result<SegmentationParams> {
    let mut features = [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS];
    let (mut reuse_seg_info, mut segmentation_update_map, mut segmentation_temporal_update) =
        (false, false, false);
    if segmentation_enabled {
        let (have_seg_params, allow_change, reuse_source) =
            if let Some((mfh_ext, mfh_allow, mfh_info)) =
                mfh.and_then(MultiFrameHeaderRecord::seg_info)
            {
                let have = mfh_ext == seg.enable_ext_seg;
                (have, have && mfh_allow, Some(mfh_info))
            } else if seg.seq_seg_info_present_flag {
                (
                    true,
                    seg.seq_allow_seg_info_change.unwrap_or(false),
                    seg.segment_info,
                )
            } else {
                (false, false, None)
            };
        reuse_seg_info = sr.read_flag_or(
            allow_change,
            "reuse_seg_info",
            "!allow_change",
            have_seg_params,
        )?;
        if reuse_seg_info {
            if let Some(info) = reuse_source {
                features = info.features;
            }
        } else {
            features = parse_seg_info_with_reader(sr, seg.max_segments)?.features;
        }
        if derived_primary_is_none {
            sr.inferred_bool(
                "segmentation_update_map",
                "primary_ref_frame == PRIMARY_REF_NONE",
                true,
            );
            segmentation_update_map = true;
        } else {
            segmentation_update_map = sr.read_flag("segmentation_update_map")?;
            segmentation_temporal_update = sr.read_flag_or(
                segmentation_update_map && !frame_is_switch,
                "segmentation_temporal_update",
                "!(segmentation_update_map && !frame_is_switch)",
                false,
            )?;
        }
    }
    let (mut seg_id_pre_skip, mut last_active_seg_id) = (false, 0u8);
    for (i, segment) in features
        .iter()
        .enumerate()
        .take((seg.max_segments as usize).min(MAX_SEGMENTS))
    {
        for (j, feature) in segment.iter().enumerate() {
            if feature.enabled {
                last_active_seg_id = i as u8;
                seg_id_pre_skip |= j >= SEG_LVL_SKIP;
            }
        }
    }
    Ok(SegmentationParams {
        segmentation_enabled,
        reuse_seg_info,
        features,
        segmentation_update_map,
        segmentation_temporal_update,
        seg_id_pre_skip,
        last_active_seg_id,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::headers::sequence::SequenceHeaderId;
    use crate::hls::{MfhId, MultiFrameHeaderRecord};
    use crate::segment::SegmentInfo;
    use crate::test_bits::{Bits, bits_bytes, reader_at_zero, tbits};
    fn no_seq(max_segments: u8) -> SequenceSegmentConfig {
        SequenceSegmentConfig {
            enable_ext_seg: max_segments == 16,
            max_segments,
            seq_seg_info_present_flag: false,
            seq_allow_seg_info_change: None,
            segment_info: None,
        }
    }
    fn seq_info(allow_change: bool) -> SequenceSegmentConfig {
        let mut features = [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS];
        features[7][2] = SegmentFeature {
            enabled: true,
            data: 0,
        };
        SequenceSegmentConfig {
            enable_ext_seg: false,
            max_segments: 8,
            seq_seg_info_present_flag: true,
            seq_allow_seg_info_change: Some(allow_change),
            segment_info: Some(SegmentInfo {
                num_segments: 8,
                features,
            }),
        }
    }
    fn mfh_seg(ext_seg: bool, allow_change: bool) -> MultiFrameHeaderRecord {
        let mut features = [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS];
        features[3][0] = SegmentFeature {
            enabled: true,
            data: 9,
        };
        let mut mfh = MultiFrameHeaderRecord::minimal(MfhId::from_raw(1), SequenceHeaderId::ZERO);
        (
            mfh.mfh_seg_info_present_flag,
            mfh.mfh_ext_seg_flag,
            mfh.mfh_allow_seg_info_change,
        ) = (true, Some(ext_seg), Some(allow_change));
        mfh.mfh_segment_info = Some(SegmentInfo {
            num_segments: 8,
            features,
        });
        mfh
    }
    fn run_seg(
        seg: &SequenceSegmentConfig,
        mfh: Option<&MultiFrameHeaderRecord>,
        build: impl FnOnce(&mut Bits),
    ) -> (SegmentationParams, u64) {
        let d = bits_bytes(build);
        let mut r = reader_at_zero(&d);
        let p = parse_segmentation_params(&mut r, seg, mfh).unwrap();
        (p, r.consumed_bits())
    }
    #[test]
    fn mfh_arm_reuse_inferred_copies_mfh_feature_data_when_change_not_allowed() {
        let (p, n) = run_seg(&no_seq(8), Some(&mfh_seg(false, false)), |b| {
            b.bit(1);
        });
        assert_eq!(
            (
                n,
                p.reuse_seg_info,
                p.features[3][0].enabled,
                p.features[3][0].data,
                p.last_active_seg_id
            ),
            (1, true, true, 9, 3)
        );
    }
    #[test]
    fn mfh_arm_ext_seg_mismatch_yields_no_seg_params_and_parses_fresh() {
        let (p, n) = run_seg(&no_seq(8), Some(&mfh_seg(true, true)), |b| {
            b.bit(1);
            for _ in 0..8 {
                b.f(0, 3);
            }
        });
        assert_eq!((n, p.reuse_seg_info, p.last_active_seg_id), (25, false, 0));
        assert!(p.features.iter().flatten().all(|f| !f.enabled));
    }
    #[test]
    fn mfh_arm_takes_priority_over_sequence_branch() {
        let (p, _) = run_seg(&seq_info(false), Some(&mfh_seg(false, false)), |b| {
            b.bit(1);
        });
        assert_eq!(
            (
                p.features[3][0].enabled,
                p.features[7][2].enabled,
                p.last_active_seg_id
            ),
            (true, false, 3)
        );
    }
    #[test]
    fn segmentation_intra_reuse_mfh_inter_and_eof_cases() {
        let (p, n) = run_seg(&no_seq(8), None, |b| {
            b.bit(0);
        });
        assert_eq!(
            (
                n,
                p.segmentation_enabled,
                p.reuse_seg_info,
                p.segmentation_update_map,
                p.segmentation_temporal_update,
                p.seg_id_pre_skip,
                p.last_active_seg_id
            ),
            (1, false, false, false, false, false, 0)
        );
        assert!(
            p.features
                .iter()
                .flatten()
                .all(|f| *f == SegmentFeature::DISABLED)
        );
        let (p, n) = run_seg(&no_seq(8), None, |b| {
            b.bit(1);
            for _ in 0..2 {
                b.f(0, 3);
            }
            tbits! { b; bit(1), f(100, 10), raw("00") }
            for _ in 0..5 {
                b.f(0, 3);
            }
        });
        assert_eq!(
            (
                n,
                p.segmentation_enabled,
                p.reuse_seg_info,
                p.features[2][0].enabled,
                p.features[2][0].data,
                p.segmentation_update_map,
                p.segmentation_temporal_update,
                p.last_active_seg_id,
                p.seg_id_pre_skip
            ),
            (35, true, false, true, 100, true, false, 2, false)
        );
        let (p, n) = run_seg(&no_seq(8), None, |b| {
            b.bit(1);
            for _ in 0..5 {
                b.f(0, 3);
            }
            b.raw("010");
            for _ in 0..2 {
                b.f(0, 3);
            }
        });
        assert_eq!(
            (
                n,
                p.features[5][1].enabled,
                p.last_active_seg_id,
                p.seg_id_pre_skip
            ),
            (25, true, 5, true)
        );
        let (p, n) = run_seg(&no_seq(16), None, |b| {
            b.bit(1);
            for _ in 0..15 {
                b.f(0, 3);
            }
            tbits! { b; bit(1), f(1, 10), raw("00") }
        });
        assert_eq!(
            (n, p.last_active_seg_id, p.seg_id_pre_skip),
            (59, 15, false)
        );
        for (allow, raw, exp_n) in [(false, "1", 1), (true, "11", 2)] {
            let v = seq_info(allow);
            let (p, n) = run_seg(&v, None, |b| b.raw(raw));
            assert_eq!(
                (
                    n,
                    p.reuse_seg_info,
                    p.features,
                    p.segmentation_update_map,
                    p.segmentation_temporal_update,
                    p.last_active_seg_id,
                    p.seg_id_pre_skip
                ),
                (
                    exp_n,
                    true,
                    v.segment_info.unwrap().features,
                    true,
                    false,
                    7,
                    true
                )
            );
        }
        let (p, n) = run_seg(&seq_info(true), None, |b| {
            b.raw("10");
            for _ in 0..8 {
                b.f(0, 3);
            }
        });
        assert_eq!(
            (n, p.reuse_seg_info, p.last_active_seg_id, p.seg_id_pre_skip),
            (26, false, 0, false)
        );
        assert!(
            p.features
                .iter()
                .flatten()
                .all(|f| *f == SegmentFeature::DISABLED)
        );
        let (p, n) = run_seg(&no_seq(8), Some(&mfh_seg(false, true)), |b| b.raw("11"));
        assert_eq!(
            (
                n,
                p.reuse_seg_info,
                p.features[3][0].enabled,
                p.last_active_seg_id
            ),
            (2, true, true, 3)
        );
        for (buf, mfh) in [
            (&[][..], None),
            (&[0b1000_0000u8][..], None),
            (&[][..], Some(mfh_seg(false, true))),
        ] {
            assert!(matches!(
                parse_segmentation_params(&mut reader_at_zero(buf), &no_seq(8), mfh.as_ref()),
                Err(Error::UnexpectedEof { .. })
            ));
        }
        for (raw, primary_none, exp) in [
            ("1", Some(true), Some((true, false, 1))),
            ("111", Some(false), Some((true, true, 3))),
            ("1", None, None),
        ] {
            let d = bits_bytes(|b| b.raw(raw));
            let mut r = reader_at_zero(&d);
            let got = parse_inter_segmentation_params(
                &mut r,
                &seq_info(false),
                None,
                primary_none,
                false,
            )
            .unwrap();
            assert_eq!(
                got.map(|p| (
                    p.segmentation_update_map,
                    p.segmentation_temporal_update,
                    r.consumed_bits()
                )),
                exp
            );
            if exp.is_none() {
                assert_eq!(r.consumed_bits(), 1);
            }
        }
        let mut features = [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS];
        for (slot, data) in features.iter_mut().zip([-9, -3, 3, 9]) {
            slot[0] = SegmentFeature {
                enabled: true,
                data,
            };
        }
        let seg = no_seq(8);
        let mut w = crate::write::BitWriter::new();
        w.write_flag(true).unwrap();
        for seg_f in features.iter().take(seg.max_segments as usize) {
            w.write_flag(seg_f[0].enabled).unwrap();
            if seg_f[0].enabled {
                w.write_su(i32::from(seg_f[0].data), 10).unwrap();
            }
            w.write_bits(0, 2).unwrap();
        }
        w.write_flag(true).unwrap();
        w.write_flag(false).unwrap();
        let (bit_len, data) = (w.bit_len(), w.into_bytes());
        let mut r = reader_at_zero(&data);
        assert_eq!(
            (
                parse_inter_segmentation_params(&mut r, &seg, None, Some(false), false).unwrap(),
                r.consumed_bits()
            ),
            (
                Some(SegmentationParams {
                    segmentation_enabled: true,
                    reuse_seg_info: false,
                    features,
                    segmentation_update_map: true,
                    segmentation_temporal_update: false,
                    seg_id_pre_skip: false,
                    last_active_seg_id: 3,
                }),
                bit_len
            )
        );
        assert!(matches!(
            parse_inter_segmentation_params(
                &mut reader_at_zero(&data[..data.len() - 1]),
                &seg,
                None,
                Some(false),
                false
            ),
            Err(Error::UnexpectedEof { .. })
        ));
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use crate::segment::SegmentInfo;
    use crate::test_bits::reader_at_zero;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn parse_segmentation_params_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..96),
            flags in any::<(bool, bool, bool, bool, bool, bool, bool)>(),
            max_segments in any::<u8>(),
            stored in (0..MAX_SEGMENTS, 0..SEG_LVL_MAX, any::<i16>()),
            mfh_slot in (0..MAX_SEGMENTS, 0..SEG_LVL_MAX, any::<i16>()),
        ) {
            let (seq_pres, seq_allow, ext, has_stored, with_mfh, mfh_ext, mfh_allow) = flags;
            let mk = |(s, f, d): (usize, usize, i16)| {
                let mut arr = [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS];
                arr[s][f] = SegmentFeature { enabled: true, data: d };
                SegmentInfo { num_segments: max_segments.min(MAX_SEGMENTS as u8), features: arr }
            };
            let seg = SequenceSegmentConfig {
                enable_ext_seg: ext, max_segments, seq_seg_info_present_flag: seq_pres,
                seq_allow_seg_info_change: Some(seq_allow), segment_info: has_stored.then(|| mk(stored)),
            };
            let mfh = with_mfh.then(|| {
                let mut rec = MultiFrameHeaderRecord::minimal(crate::hls::MfhId::from_raw(1), crate::headers::sequence::SequenceHeaderId::ZERO);
                (rec.mfh_seg_info_present_flag, rec.mfh_ext_seg_flag, rec.mfh_allow_seg_info_change) = (true, Some(mfh_ext), Some(mfh_allow));
                rec.mfh_segment_info = Some(mk(mfh_slot));
                rec
            });
            let _ = parse_segmentation_params(&mut reader_at_zero(&data), &seg, mfh.as_ref());
        }
    }
}
