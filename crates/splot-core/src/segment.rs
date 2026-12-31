// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 `seg_info(numSegments)` segment-information syntax (AV2 § 5.4.9).

use crate::error::Result;
use crate::syntax::{SyntaxObserver, SyntaxReader};
/// `MAX_SEGMENTS`: maximum segments allowed in segmentation (AV2 § 3).
pub const MAX_SEGMENTS: usize = 16;
/// `SEG_LVL_MAX`: number of segment features (AV2 § 3).
pub const SEG_LVL_MAX: usize = 3;
const SEGMENTATION_FEATURE_BITS: [u32; SEG_LVL_MAX] = [9, 0, 0];
const SEGMENTATION_FEATURE_SIGNED: [bool; SEG_LVL_MAX] = [true, false, false];
const MAXQ_BITS: i32 = 255 + 4 * 24;
const SEGMENTATION_FEATURE_MAX: [i32; SEG_LVL_MAX] = [MAXQ_BITS, 0, 0];
pub_structs! {
    /// One segment feature `(enabled, data)` pair (AV2 § 5.4.9).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct SegmentFeature {
        /// `feature_enabled`: the feature applies to the segment.
        pub enabled: bool,
        /// `feature_value`, clipped to the range of the feature; 0 when the feature is off.
        pub data: i16,
    }
    /// Parsed `seg_info(numSegments)` (AV2 § 5.4.9).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct SegmentInfo {
        /// `numSegments`, 8 or 16.
        pub num_segments: u8,
        /// Features for each segment; those from `num_segments` up are off.
        pub features: [[SegmentFeature; SEG_LVL_MAX]; MAX_SEGMENTS],
    }
}
impl SegmentFeature {
    /// A disabled feature with zero data.
    pub const DISABLED: Self = Self {
        enabled: false,
        data: 0,
    };
}
impl SegmentInfo {
    /// Returns the parsed features for segment `i`, if `i < num_segments`.
    pub fn segment(&self, i: usize) -> Option<&[SegmentFeature; SEG_LVL_MAX]> {
        (i < self.num_segments as usize)
            .then(|| self.features.get(i))
            .flatten()
    }
}
noop_parsers! {
    /// Parses `seg_info(numSegments)` (AV2 § 5.4.9).
    parse_seg_info(num_segments: u8) -> SegmentInfo => parse_seg_info_with_reader;
}
pub(crate) fn parse_seg_info_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    num_segments: u8,
) -> Result<SegmentInfo> {
    sr.in_struct("seg_info", Some("5.4.9"), |sr| {
        let count = (num_segments as usize).min(MAX_SEGMENTS);
        let mut features = [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS];
        for (i, segment) in features.iter_mut().take(count).enumerate() {
            sr.in_loop_item("i", i, |sr| {
                for (j, feature) in segment.iter_mut().enumerate() {
                    sr.in_loop_item("j", j, |sr| {
                        let enabled = sr.read_flag("feature_enabled")?;
                        let data = if enabled {
                            let (bits, limit) =
                                (SEGMENTATION_FEATURE_BITS[j], SEGMENTATION_FEATURE_MAX[j]);
                            if SEGMENTATION_FEATURE_SIGNED[j] {
                                sr.read_su("feature_value", 1 + bits)?.clamp(-limit, limit) as i16
                            } else {
                                (sr.read_bits("feature_value", bits)? as i32).clamp(0, limit) as i16
                            }
                        } else {
                            sr.inferred_i64("feature_value", "!feature_enabled", 0);
                            0
                        };
                        *feature = SegmentFeature { enabled, data };
                        Ok(())
                    })?;
                }
                Ok(())
            })?;
        }
        Ok(SegmentInfo {
            num_segments: count as u8,
            features,
        })
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::error::Error;
    use crate::span::ByteOffset;
    use crate::test_bits::{Bits, tbits};
    #[test]
    fn seg_info_disabled_signed_clipping_and_eof() {
        for n in [8u8, 16] {
            let mut b = Bits::default();
            for _ in 0..(usize::from(n) * SEG_LVL_MAX) {
                b.bit(0);
            }
            let data = b.into_bytes();
            let mut r = BitReader::new(&data, ByteOffset::new(0));
            let info = parse_seg_info(&mut r, n).unwrap();
            assert_eq!(
                (info.num_segments, r.consumed_bits()),
                (n, (usize::from(n) * SEG_LVL_MAX) as u64)
            );
            assert!(
                info.features
                    .iter()
                    .flatten()
                    .all(|f| *f == SegmentFeature::DISABLED)
            );
            if n == 8 {
                assert_eq!(info.segment(8), None);
            }
        }
        for (raw_val, tail, segs, expected) in
            [(0b10_0000_0000u32, "00000", 2u8, -351), (100, "00", 1, 100)]
        {
            let mut b = Bits::default();
            tbits! { b; bit(1), f(raw_val, 10), raw(tail) }
            let info = parse_seg_info(
                &mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)),
                segs,
            )
            .unwrap();
            assert_eq!(
                (info.num_segments, info.features[0][0]),
                (
                    segs,
                    SegmentFeature {
                        enabled: true,
                        data: expected
                    }
                )
            );
            assert_eq!(info.features[0][1], SegmentFeature::DISABLED);
        }
        assert!(matches!(
            parse_seg_info(&mut BitReader::new(&[], ByteOffset::new(0)), 8),
            Err(Error::UnexpectedEof { .. })
        ));
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::span::ByteOffset;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn parse_seg_info_never_panics(data in proptest::collection::vec(any::<u8>(), 0..64), num_segments in any::<u8>()) {
            let _ = parse_seg_info(&mut BitReader::new(&data, ByteOffset::new(0)), num_segments);
        }
    }
}
