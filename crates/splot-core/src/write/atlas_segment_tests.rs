// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::atlas_segment::parse_atlas_segment;
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;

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
        // SINGLE_ATLAS (mode 2)
        let mut b = Bits::default();
        b.f(3, 3);
        b.uvlc(2);
        b.uvlc(1919);
        b.uvlc(1079);
        b.bit(0);
        let single = parse(b);
        round_trip(&single);

        // BASIC_ATLAS (mode 1) with signaled ids
        let mut b = Bits::default();
        b.f(0, 3);
        b.uvlc(1);
        b.bit(1);
        b.uvlc(640);
        b.uvlc(480);
        b.uvlc(1);
        for id in [5, 9] {
            b.f(id, 5);
            b.uvlc(0);
            b.uvlc(0);
            b.uvlc(100);
            b.uvlc(100);
        }
        b.bit(1);
        b.f(10, 8);
        b.f(20, 8);
        let basic = parse(b);
        round_trip(&basic);

        // MULTISTREAM_ATLAS (mode 3)
        let mut b = Bits::default();
        b.f(2, 3);
        b.uvlc(3);
        b.uvlc(3840);
        b.uvlc(2160);
        b.uvlc(0);
        b.bit(0);
        b.f(1, 5);
        b.uvlc(0);
        b.uvlc(0);
        b.uvlc(1920);
        b.uvlc(1080);
        b.bit(0);
        round_trip(&parse(b));

        // Rejections (reject-before-write)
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
