// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::hls::parse_multi_frame_header;
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;
    fn parse(bytes: &[u8]) -> MultiFrameHeader {
        parse_multi_frame_header(&mut BitReader::new(bytes, ByteOffset::new(0))).unwrap()
    }
    fn round_trip(mfh: &MultiFrameHeader) {
        let mut w = BitWriter::new();
        write_multi_frame_header(&mut w, mfh).unwrap();
        assert_eq!(&parse(&w.into_bytes()), mfh);
    }
    #[test]
    fn multi_frame_header_round_trips_and_rejects() {
        let mut b = Bits::default();
        crate::test_bits::tbits! { b; uvlc(0), uvlc(0), raw("000") }
        let minimal = parse(&b.into_bytes());
        round_trip(&minimal);
        let mut b = Bits::default();
        crate::test_bits::tbits! { b; uvlc(16), uvlc(16), raw("000") }
        let oor = parse(&b.into_bytes());
        assert!(!oor.seq_header_id_in_range() && !oor.mfh_id_in_range());
        round_trip(&oor);
        let mut b = Bits::default();
        crate::test_bits::tbits! { b; uvlc(1), uvlc(2) }
        b.bit(1);
        crate::test_bits::tbits! { b; f(3, 4), f(3, 4), f(15, 4), f(7, 4) }
        b.raw("11010101");
        for _ in 0..8 {
            b.f(0, 3);
        }
        let full = parse(&b.into_bytes());
        round_trip(&full);
        let mut bad_id = minimal;
        bad_id.mfh_id_minus_1 = u32::MAX;
        let mut bad_deblock = minimal;
        bad_deblock.mfh_apply_deblocking_filter[0] = true;
        let mut bad_seg = minimal;
        bad_seg.mfh_allow_seg_info_change = Some(true);
        for bad in [bad_id, bad_deblock, bad_seg] {
            let mut w = BitWriter::new();
            assert!(write_multi_frame_header(&mut w, &bad).is_err());
            assert_eq!(w.bit_len(), 0);
        }
    }
}
