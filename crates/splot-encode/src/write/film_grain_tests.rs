// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::write::test_bits::Bits;
    use splot_core::bitio::BitReader;
    use splot_core::headers::film_grain::parse_film_grain;
    use splot_core::span::ByteOffset;
    fn parse(bytes: &[u8]) -> FilmGrainObu {
        parse_film_grain(&mut BitReader::new(bytes, ByteOffset::new(0))).unwrap()
    }
    fn round_trip(fg: &FilmGrainObu) {
        let mut w = BitWriter::new();
        write_film_grain(&mut w, fg).unwrap();
        assert_eq!(&parse(&w.into_bytes()), fg);
    }
    fn write_minimal_model(bits: &mut Bits) {
        crate::write::test_bits::tbits! { bits; bit(0), f(0, 4), f(0, 4), f(0, 4), f(0, 2), f(0, 2) }
        crate::write::test_bits::tbits! { bits; f(0, 2), f(0, 2), raw("000") }
    }
    #[test]
    fn film_grain_round_trips_and_rejections() {
        let mut b = Bits::default();
        crate::write::test_bits::tbits! { b; f(0, 8), uvlc(CHROMA_FORMAT_420) }
        round_trip(&parse(&b.into_bytes()));
        let mut b = Bits::default();
        crate::write::test_bits::tbits! { b; f(1, 8), uvlc(CHROMA_FORMAT_400), f(0, 4), f(0, 2) }
        crate::write::test_bits::tbits! { b; f(0, 2), f(0, 2), f(0, 2), raw("000") }
        round_trip(&parse(&b.into_bytes()));
        let mut b = Bits::default();
        crate::write::test_bits::tbits! { b; f(0b0000_0101, 8), uvlc(CHROMA_FORMAT_444) }
        write_minimal_model(&mut b);
        write_minimal_model(&mut b);
        let multi = parse(&b.into_bytes());
        round_trip(&multi);
        let mut bad_mask = multi.clone();
        bad_mask.update_flags = 0;
        let mut bad_fmt = multi;
        bad_fmt.monochrome = true;
        for bad in [bad_mask, bad_fmt] {
            let mut w = BitWriter::new();
            assert!(write_film_grain(&mut w, &bad).is_err());
            assert_eq!(w.bit_len(), 0);
        }
        let mut unaligned = BitWriter::new();
        unaligned.write_bit(1).unwrap();
        let mut b = Bits::default();
        crate::write::test_bits::tbits! { b; f(0, 8), uvlc(CHROMA_FORMAT_420) }
        assert_eq!(
            write_film_grain(&mut unaligned, &parse(&b.into_bytes())).unwrap_err(),
            WriteError::WriterNotByteAligned
        );
        assert_eq!(unaligned.bit_len(), 1);
    }
}
