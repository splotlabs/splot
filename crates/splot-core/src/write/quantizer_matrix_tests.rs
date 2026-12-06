// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::quantizer_matrix::parse_quantizer_matrix;
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;

    fn parse(bytes: &[u8]) -> QuantizerMatrixObu {
        parse_quantizer_matrix(&mut BitReader::new(bytes, ByteOffset::new(0))).unwrap()
    }

    #[test]
    fn quantizer_matrix_round_trips_and_rejects() {
        // Reset bitmap = 0
        let mut b = Bits::default();
        b.f(0, 15);
        let reset = parse(&b.into_bytes());
        let mut w = BitWriter::new();
        write_quantizer_matrix(&mut w, &reset).unwrap();
        assert_eq!(parse(&w.into_bytes()), reset);

        // Default level 0
        let mut b = Bits::default();
        b.f(1, 15);
        b.bit(0); // chroma_info_present=0
        b.bit(1); // is_default=1
        let data = b.into_bytes();
        let def = parse(&data);
        let mut w = BitWriter::new();
        write_quantizer_matrix(&mut w, &def).unwrap();
        assert_eq!(w.into_bytes(), data);
        assert_eq!(parse(&data), def);

        // Compact writer
        let mut wc = BitWriter::new();
        write_quantizer_matrix_compact(&mut wc, &def).unwrap();
        assert_eq!(parse(&wc.into_bytes()), def);

        // Rejections (reject-before-write)
        let mut bad_bm = def.clone();
        bad_bm.qm_bit_map = 1 << 15;
        let mut bad_len = def;
        bad_len.levels.clear();
        for bad in [bad_bm, bad_len] {
            let mut w = BitWriter::new();
            assert!(write_quantizer_matrix(&mut w, &bad).is_err());
            assert_eq!(w.bit_len(), 0);
        }
    }
}
