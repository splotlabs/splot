// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 `seg_info(numSegments)` writer — the inverse of the § 5.4.9 `seg_info()` parser ([`crate::segment::parse_seg_info`]; `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-4-9`) (`ENC-BITSTREAM-WRITER`).

use crate::segment::{MAX_SEGMENTS, SEG_LVL_MAX, SegmentFeature, SegmentInfo};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteResult, reject_seq};

const SEGMENTATION_FEATURE_BITS: [u32; SEG_LVL_MAX] = [9, 0, 0];

const SEGMENTATION_FEATURE_SIGNED: [bool; SEG_LVL_MAX] = [true, false, false];

const MAXQ_BITS: i32 = 255 + 4 * 24;

const SEGMENTATION_FEATURE_MAX: [i32; SEG_LVL_MAX] = [MAXQ_BITS, 0, 0];

/// Writes `seg_info(numSegments)` (AV2 v1.0.0 § 5.4.9, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-4-9`), the exact inverse of [`crate::segment::parse_seg_info`].
///
/// # Errors
/// Returns [`crate::write::WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_seg_info(
    writer: &mut BitWriter,
    info: &SegmentInfo,
    num_segments: u8,
) -> WriteResult<()> {
    writer.draft(|w| {
        let count = (num_segments as usize).min(MAX_SEGMENTS);
        reject_seq(info.num_segments as usize != count, "seg_info_num_segments")?;
        for (i, segment) in info.features.iter().enumerate() {
            for (j, &f) in segment.iter().enumerate() {
                if i >= count {
                    reject_seq(f != SegmentFeature::DISABLED, "seg_info_unsignaled_segment")?;
                    continue;
                }
                w.write_flag(f.enabled)?;
                if !f.enabled {
                    reject_seq(f.data != 0, "seg_info_disabled_data")?;
                    continue;
                }
                let (bits, limit) = (SEGMENTATION_FEATURE_BITS[j], SEGMENTATION_FEATURE_MAX[j]);
                if SEGMENTATION_FEATURE_SIGNED[j] {
                    reject_seq(f.data < -limit || f.data > limit, "seg_info_signed_data")?;
                    w.write_su(f.data, 1 + bits)?;
                } else {
                    reject_seq(
                        f.data < 0
                            || f.data > limit
                            || (bits < 32 && (f.data as u32) >= (1u32 << bits)),
                        "seg_info_unsigned_data",
                    )?;
                    w.write_bits(f.data as u32, bits)?;
                }
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::segment::parse_seg_info;
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;
    use crate::write::WriteError;
    fn parse(bytes: &[u8], num_segments: u8) -> SegmentInfo {
        let mut reader = BitReader::new(bytes, ByteOffset::new(0));
        parse_seg_info(&mut reader, num_segments).unwrap()
    }
    fn write(info: &SegmentInfo, num_segments: u8) -> Vec<u8> {
        let mut writer = BitWriter::new();
        write_seg_info(&mut writer, info, num_segments).unwrap();
        writer.into_bytes()
    }
    fn assert_roundtrip(info: &SegmentInfo, num_segments: u8) {
        let bytes = write(info, num_segments);
        let reparsed = parse(&bytes, num_segments);
        assert_eq!(&reparsed, info, "parse(write(info)) != info");
        assert_eq!(
            write(&reparsed, num_segments),
            bytes,
            "write not idempotent"
        );
    }
    #[test]
    fn all_disabled_eight_segments_byte_exact() {
        let mut bits = Bits::default();
        for _ in 0..(8 * SEG_LVL_MAX) {
            bits.bit(0);
        }
        let data = bits.into_bytes();
        let info = parse(&data, 8);
        let written = write(&info, 8);
        assert_eq!(written, data, "all-disabled seg_info not byte-exact");
        assert_roundtrip(&info, 8);
    }
    #[test]
    fn all_disabled_sixteen_segments_round_trips() {
        let mut bits = Bits::default();
        for _ in 0..(16 * SEG_LVL_MAX) {
            bits.bit(0);
        }
        let info = parse(&bits.into_bytes(), 16);
        assert_eq!(info.num_segments, 16);
        assert_roundtrip(&info, 16);
    }
    #[test]
    fn signed_quantizer_feature_round_trips() {
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; bit(1), f(100, 10), raw("00") }
        let info = parse(&bits.into_bytes(), 1);
        assert!(info.features[0][0].enabled);
        assert_eq!(info.features[0][0].data, 100);
        assert_roundtrip(&info, 1);
    }
    #[test]
    fn clipped_negative_quantizer_round_trips_at_the_clip_limit() {
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; bit(1), f(0b10_0000_0000, 10), raw("00000") }
        let info = parse(&bits.into_bytes(), 2);
        assert_eq!(info.features[0][0].data, -351);
        assert_roundtrip(&info, 2);
    }
    #[test]
    fn enabled_zero_width_feature_round_trips() {
        let mut bits = Bits::default();
        bits.raw("010");
        let info = parse(&bits.into_bytes(), 1);
        assert!(info.features[0][1].enabled);
        assert_eq!(info.features[0][1].data, 0);
        assert_roundtrip(&info, 1);
    }
    #[test]
    fn rejects_wrong_num_segments() {
        let info = parse(&[0u8; 6], 8);
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_seg_info(&mut writer, &info, 16),
            Err(WriteError::NonCanonicalSequenceValue {
                what: "seg_info_num_segments"
            })
        ));
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn rejects_non_disabled_segment_beyond_count() {
        let mut info = parse(&[0u8; 3], 8);
        info.features[8][0] = SegmentFeature {
            enabled: true,
            data: 0,
        };
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_seg_info(&mut writer, &info, 8),
            Err(WriteError::NonCanonicalSequenceValue {
                what: "seg_info_unsignaled_segment"
            })
        ));
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn rejects_disabled_feature_with_non_zero_data() {
        let mut info = parse(&[0u8; 3], 8);
        info.features[0][0] = SegmentFeature {
            enabled: false,
            data: 5, // disabled must be 0
        };
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_seg_info(&mut writer, &info, 8),
            Err(WriteError::NonCanonicalSequenceValue {
                what: "seg_info_disabled_data"
            })
        ));
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn rejects_signed_data_out_of_clip_window() {
        let mut info = parse(&[0u8; 3], 8);
        info.features[0][0] = SegmentFeature {
            enabled: true,
            data: MAXQ_BITS + 1, // beyond the +/-351 clip window
        };
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_seg_info(&mut writer, &info, 8),
            Err(WriteError::NonCanonicalSequenceValue {
                what: "seg_info_signed_data"
            })
        ));
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn rejects_enabled_zero_width_feature_with_non_zero_data() {
        let mut info = parse(&[0u8; 3], 8);
        info.features[0][1] = SegmentFeature {
            enabled: true,
            data: 1, // feature 1 has bitsToRead 0 / limit 0; only 0 decodes
        };
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_seg_info(&mut writer, &info, 8),
            Err(WriteError::NonCanonicalSequenceValue {
                what: "seg_info_unsigned_data"
            })
        ));
        assert_eq!(writer.bit_len(), 0);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::segment::parse_seg_info;
    use crate::span::ByteOffset;
    use proptest::prelude::*;
    fn parse_ok(bytes: &[u8], num_segments: u8) -> Option<SegmentInfo> {
        let mut reader = BitReader::new(bytes, ByteOffset::new(0));
        parse_seg_info(&mut reader, num_segments).ok()
    }
    proptest! {
        #[test]
        fn roundtrip_seg_info(
            num_segments in prop_oneof![Just(8u8), Just(16u8)],
            data in proptest::collection::vec(any::<u8>(), 0..64),
        ) {
            let Some(info) = parse_ok(&data, num_segments) else { return Ok(()); };
            let mut writer = BitWriter::new();
            write_seg_info(&mut writer, &info, num_segments).unwrap();
            let bytes = writer.into_bytes();
            let reparsed = parse_ok(&bytes, num_segments).expect("written bytes must reparse");
            prop_assert_eq!(&reparsed, &info);
            let mut w2 = BitWriter::new();
            write_seg_info(&mut w2, &reparsed, num_segments).unwrap();
            prop_assert_eq!(w2.into_bytes(), bytes);
        }
        #[test]
        fn writer_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..64),
            num_segments in any::<u8>(),
        ) {
            if let Some(info) = parse_ok(&data, num_segments) {
                let mut writer = BitWriter::new();
                let _ = write_seg_info(&mut writer, &info, num_segments);
            }
        }
    }
}
