// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::write::test_bits::Bits;
    use splot_core::bitio::BitReader;
    use splot_core::headers::atlas_segment::parse_atlas_segment;
    use splot_core::span::ByteOffset;
    fn parse(bits: Bits) -> AtlasSegment {
        let bytes = bits.into_bytes();
        parse_atlas_segment(&mut BitReader::new(&bytes, ByteOffset::new(0))).unwrap()
    }
    fn round_trip(atlas: &AtlasSegment) {
        let mut w = BitWriter::new();
        write_atlas_segment(&mut w, atlas).unwrap();
        let bytes = w.into_bytes();
        assert_eq!(
            &parse_atlas_segment(&mut BitReader::new(&bytes, ByteOffset::new(0))).unwrap(),
            atlas
        );
    }
    #[test]
    fn atlas_segment_modes_round_trip_and_reject() {
        let mut b = Bits::default();
        crate::write::test_bits::tbits! { b; f(3, 3), uvlc(2), uvlc(1919), uvlc(1079), bit(0) }
        let single = parse(b);
        round_trip(&single);
        let mut b = Bits::default();
        crate::write::test_bits::tbits! { b; f(0, 3), uvlc(1), bit(1), uvlc(640), uvlc(480), uvlc(1) }
        for id in [5, 9] {
            crate::write::test_bits::tbits! { b; f(id, 5), uvlc(0), uvlc(0), uvlc(100), uvlc(100) }
        }
        crate::write::test_bits::tbits! { b; bit(1), f(10, 8), f(20, 8) }
        let basic = parse(b);
        round_trip(&basic);
        let mut b = Bits::default();
        crate::write::test_bits::tbits! { b; f(2, 3), uvlc(3), uvlc(3840), uvlc(2160), uvlc(0) }
        crate::write::test_bits::tbits! { b; bit(0), f(1, 5), uvlc(0), uvlc(0), uvlc(1920) }
        crate::write::test_bits::tbits! { b; uvlc(1080), bit(0) }
        round_trip(&parse(b));
        let mut bad_id = single.clone();
        bad_id.atlas_segment_id = 8;
        let mut bad_count = basic;
        bad_count.num_segments = 99;
        for bad in [bad_id, bad_count] {
            let mut w = BitWriter::new();
            assert!(write_atlas_segment(&mut w, &bad).is_err());
            assert_eq!(w.bit_len(), 0);
        }
    }
}
