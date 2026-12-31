// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 `seg_info(numSegments)` writer — the inverse of the § 5.4.9 `seg_info()` parser ([`splot_core::segment::parse_seg_info`]; `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-4-9`) (`ENC-BITSTREAM-WRITER`).

use crate::write::guard::{WriteResult, reject_seq};
use splot_core::segment::{MAX_SEGMENTS, SEG_LVL_MAX, SegmentFeature, SegmentInfo};
use splot_core::write::BitWriter;

const SEGMENTATION_FEATURE_BITS: [u32; SEG_LVL_MAX] = [9, 0, 0];

const SEGMENTATION_FEATURE_SIGNED: [bool; SEG_LVL_MAX] = [true, false, false];

const MAXQ_BITS: i16 = 255 + 4 * 24;

const SEGMENTATION_FEATURE_MAX: [i16; SEG_LVL_MAX] = [MAXQ_BITS, 0, 0];

/// Writes `seg_info(numSegments)` (AV2 v1.0.0 § 5.4.9, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-4-9`), the exact inverse of [`splot_core::segment::parse_seg_info`].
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
                    w.write_su(i32::from(f.data), 1 + bits)?;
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
    use crate::write::WriteError;
    use crate::write::test_bits::{bits_bytes, reader_at_zero, tbits};
    use splot_core::segment::parse_seg_info;

    fn parse(bytes: &[u8], n: u8) -> SegmentInfo {
        parse_seg_info(&mut reader_at_zero(bytes), n).unwrap()
    }

    fn write(info: &SegmentInfo, n: u8) -> Vec<u8> {
        let mut w = BitWriter::new();
        write_seg_info(&mut w, info, n).unwrap();
        w.into_bytes()
    }

    fn assert_roundtrip(info: &SegmentInfo, n: u8) {
        let bytes = write(info, n);
        let reparsed = parse(&bytes, n);
        assert_eq!((&reparsed, write(&reparsed, n)), (info, bytes));
    }

    #[test]
    fn seg_info_round_trips_and_rejections() {
        type RejectCase = (&'static str, fn(&mut SegmentInfo));
        let z8 = bits_bytes(|b| {
            for _ in 0..(8 * SEG_LVL_MAX) {
                b.bit(0);
            }
        });
        let i8 = parse(&z8, 8);
        assert_eq!(write(&i8, 8), z8);
        assert_roundtrip(&i8, 8);

        let i16 = parse(
            &bits_bytes(|b| {
                for _ in 0..(16 * SEG_LVL_MAX) {
                    b.bit(0);
                }
            }),
            16,
        );
        assert_eq!(i16.num_segments, 16);
        assert_roundtrip(&i16, 16);

        let signed = parse(
            &bits_bytes(|b| {
                tbits! { b; bit(1), f(100, 10), raw("00") }
            }),
            1,
        );
        assert_eq!(
            (signed.features[0][0].enabled, signed.features[0][0].data),
            (true, 100)
        );
        assert_roundtrip(&signed, 1);

        let clipped = parse(
            &bits_bytes(|b| {
                tbits! { b; bit(1), f(0b10_0000_0000, 10), raw("00000") }
            }),
            2,
        );
        assert_eq!(clipped.features[0][0].data, -351);
        assert_roundtrip(&clipped, 2);

        let zero_w = parse(&bits_bytes(|b| b.raw("010")), 1);
        assert_eq!(
            (zero_w.features[0][1].enabled, zero_w.features[0][1].data),
            (true, 0)
        );
        assert_roundtrip(&zero_w, 1);

        let mut w = BitWriter::new();
        assert!(matches!(
            write_seg_info(&mut w, &parse(&[0u8; 6], 8), 16),
            Err(WriteError::NonCanonicalSequenceValue {
                what: "seg_info_num_segments"
            })
        ));
        let cases: &[RejectCase] = &[
            ("seg_info_unsignaled_segment", |i| {
                i.features[8][0] = SegmentFeature {
                    enabled: true,
                    data: 0,
                }
            }),
            ("seg_info_disabled_data", |i| {
                i.features[0][0] = SegmentFeature {
                    enabled: false,
                    data: 5,
                }
            }),
            ("seg_info_signed_data", |i| {
                i.features[0][0] = SegmentFeature {
                    enabled: true,
                    data: MAXQ_BITS + 1,
                }
            }),
            ("seg_info_unsigned_data", |i| {
                i.features[0][1] = SegmentFeature {
                    enabled: true,
                    data: 1,
                }
            }),
        ];
        for &(what, mutate) in cases {
            let mut info = parse(&[0u8; 3], 8);
            mutate(&mut info);
            assert!(
                matches!(write_seg_info(&mut w, &info, 8), Err(WriteError::NonCanonicalSequenceValue { what: got }) if got == what)
            );
        }
        assert_eq!(w.bit_len(), 0);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::write::test_bits::reader_at_zero;
    use proptest::prelude::*;
    use splot_core::segment::parse_seg_info;

    proptest! {
        #[test]
        fn roundtrip_and_never_panic_seg_info(
            num_segments in prop_oneof![Just(8u8), Just(16u8)],
            arb_n in any::<u8>(),
            data in proptest::collection::vec(any::<u8>(), 0..64),
        ) {
            if let Ok(info) = parse_seg_info(&mut reader_at_zero(&data), num_segments) {
                let mut w = BitWriter::new();
                write_seg_info(&mut w, &info, num_segments).unwrap();
                let bytes = w.into_bytes();
                let reparsed = parse_seg_info(&mut reader_at_zero(&bytes), num_segments).unwrap();
                prop_assert_eq!(&reparsed, &info);
                let mut w2 = BitWriter::new();
                write_seg_info(&mut w2, &reparsed, num_segments).unwrap();
                prop_assert_eq!(w2.into_bytes(), bytes);
            }
            if let Ok(info) = parse_seg_info(&mut reader_at_zero(&data), arb_n) {
                let _ = write_seg_info(&mut BitWriter::new(), &info, arb_n);
            }
        }
    }
}
