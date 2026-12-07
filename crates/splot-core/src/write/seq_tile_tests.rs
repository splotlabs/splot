// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::sequence::{
        LevelIdx, parse_sequence_filter_config, parse_sequence_header, parse_sequence_tile_config,
    };
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;
    use crate::tile::TileParamsInput;

    fn tile_input(frame_width: u32, frame_height: u32) -> TileParamsInput {
        TileParamsInput {
            frame_width,
            frame_height,
            uniform_sb_size: SuperblockSize::Block64x64,
            sb_size: SuperblockSize::Block64x64,
            is_bridge: false,
            seq_tier: Tier::Main,
            seq_level_idx: LevelIdx::from_bits(0),
        }
    }

    fn push_still_header_until_tile(
        bits: &mut Bits,
        w_m1: u32,
        h_m1: u32,
        wb: u32,
        hb: u32,
        level: u32,
    ) {
        bits.uvlc(0);
        bits.f(0, 5);
        bits.bit(1);
        bits.f(level, 5);
        bits.uvlc(0);
        bits.uvlc(0);
        bits.f(wb - 1, 4);
        bits.f(hb - 1, 4);
        bits.f(w_m1, wb);
        bits.f(h_m1, hb);
        for _ in 0..17 {
            bits.bit(0);
        }
        bits.bit(1); // disable_drl_reorder
        for _ in 0..13 {
            bits.bit(0);
        }
        bits.bit(1); // equal_ac_dc_q
        bits.f(0, 5);
        for _ in 0..6 {
            bits.bit(0);
        }
        bits.f(0, 2); // df_par_bits_minus_2
    }

    fn parse_header(bytes: &[u8]) -> SequenceHeader {
        parse_sequence_header(&mut BitReader::new(bytes, ByteOffset::new(0))).unwrap()
    }

    fn write_header(header: &SequenceHeader) -> Vec<u8> {
        let mut w = BitWriter::new();
        write_sequence_header(&mut w, header).unwrap();
        w.into_bytes()
    }

    #[test]
    fn sequence_header_and_tile_configs_round_trip_byte_exact() {
        for (w_m1, h_m1, wb, hb, tail) in [
            (15, 7, 4, 4, "00"),     // no tile info
            (15, 7, 4, 4, "1010"),   // uniform single tile
            (127, 7, 7, 4, "10000"), // non-uniform 2 cols
        ] {
            let mut b = Bits::default();
            push_still_header_until_tile(&mut b, w_m1, h_m1, wb, hb, 0);
            b.raw(tail);
            let data = b.into_bytes();
            let header = parse_header(&data);
            assert!(header.is_fully_parsed());
            let written = write_header(&header);
            assert_eq!(written, data);
            assert_eq!(parse_header(&written), header);
        }

        // Filter config round-trip & rejection
        let mut b = Bits::default();
        b.raw("111110011101100");
        let fdata = b.into_bytes();
        let fcfg = parse_sequence_filter_config(
            &mut BitReader::new(&fdata, ByteOffset::new(0)),
            false,
            SuperblockSize::Block64x64,
        )
        .unwrap();
        let mut w = BitWriter::new();
        write_sequence_filter_config(&mut w, &fcfg, false, SuperblockSize::Block64x64).unwrap();
        assert_eq!(
            parse_sequence_filter_config(
                &mut BitReader::new(&w.into_bytes(), ByteOffset::new(0)),
                false,
                SuperblockSize::Block64x64,
            )
            .unwrap(),
            fcfg
        );
    }

    #[test]
    fn sequence_header_and_tile_rejections_leave_writer_untouched() {
        // Reserved-level residual is unwritable
        let mut b = Bits::default();
        push_still_header_until_tile(&mut b, 15, 7, 4, 4, 22);
        b.raw("10");
        let res_hdr = parse_header(&b.into_bytes());
        let mut w = BitWriter::new();
        assert_eq!(
            write_sequence_header(&mut w, &res_hdr).unwrap_err(),
            WriteError::UnwritableSequenceHeader {
                feature: "AV2-5.4.2-SEQUENCE-TILE-CONFIG"
            }
        );
        assert_eq!(w.bit_len(), 0);

        // Unaligned writer rejected
        let mut b = Bits::default();
        push_still_header_until_tile(&mut b, 15, 7, 4, 4, 0);
        b.raw("00");
        let hdr = parse_header(&b.into_bytes());
        let mut w = BitWriter::new();
        w.write_bit(1).unwrap();
        assert_eq!(
            write_sequence_header(&mut w, &hdr).unwrap_err(),
            WriteError::WriterNotByteAligned
        );
        assert_eq!(w.bit_len(), 1);

        // Missing child / film_grain_params_present rejected
        for mutate in [
            (|h: &mut SequenceHeader| h.filter = None) as fn(&mut SequenceHeader),
            |h| h.film_grain_params_present = None,
        ] {
            let mut bad = hdr.clone();
            mutate(&mut bad);
            let mut w = BitWriter::new();
            assert!(write_sequence_header(&mut w, &bad).is_err());
            assert_eq!(w.bit_len(), 0);
        }

        // Tile config rejections: bridge, reserved-level None params, grid mismatch, bad starts
        let mut b = Bits::default();
        b.raw("1100");
        let input = tile_input(128, 8);
        let tcfg =
            parse_sequence_tile_config(&mut BitReader::new(&b.into_bytes(), ByteOffset::new(0)), input)
                .unwrap();
        let mut bridge_in = input;
        bridge_in.is_bridge = true;
        let mut w = BitWriter::new();
        assert!(write_sequence_tile_config(&mut w, &tcfg, bridge_in).is_err());
        assert_eq!(w.bit_len(), 0);

        let mut bad_starts = tcfg.clone();
        bad_starts.seq_sb_col_starts = std::sync::Arc::from(vec![0, 0]);
        let mut w = BitWriter::new();
        assert!(write_sequence_tile_config(&mut w, &bad_starts, input).is_err());
        assert_eq!(w.bit_len(), 0);

        let mut w = BitWriter::new();
        assert!(write_sequence_tile_config(&mut w, &tcfg, tile_input(16, 8)).is_err());
        assert_eq!(w.bit_len(), 0);
    }
}
