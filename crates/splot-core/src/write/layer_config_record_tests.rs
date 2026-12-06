// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::layer_config_record::{LcrXlayerAtlasRef, parse_layer_config_record};
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;
    use crate::types::{ExtendedLayerId, GLOBAL_XLAYER_ID};

    fn global_prefix(
        global_id: u32,
        xlayer_map: u32,
        agg: bool,
        ptl: bool,
        payload: bool,
        dependent: bool,
        atlas: bool,
    ) -> Bits {
        let mut bits = Bits::default();
        bits.f(global_id, 3);
        bits.f(xlayer_map, 31);
        bits.bit(u8::from(agg));
        bits.bit(u8::from(ptl));
        bits.bit(u8::from(payload));
        bits.bit(u8::from(dependent));
        bits.bit(u8::from(atlas));
        bits.f(0, 7);
        bits.bit(0);
        bits.bit(0);
        bits.f(0, 3);
        bits.f(0, 5);
        bits
    }

    fn minimal_xlayer_info(global_atlas: bool) -> Bits {
        let mut bits = Bits::default();
        bits.f(0, 4);
        bits.align();
        if global_atlas {
            bits.f(0, 8);
            bits.f(0, 8);
            bits.f(0, 8);
        }
        bits
    }

    fn parse(body: &[u8], xlayer: ExtendedLayerId) -> LayerConfigurationRecord {
        parse_layer_config_record(&mut BitReader::new(body, ByteOffset::new(0)), xlayer).unwrap()
    }

    fn round_trip(body: &[u8], xlayer: ExtendedLayerId) -> LayerConfigurationRecord {
        let model = parse(body, xlayer);
        let mut w = BitWriter::new();
        write_layer_config_record(&mut w, &model, xlayer).unwrap();
        let bytes = w.into_bytes();
        assert_eq!(bytes, body);
        assert_eq!(parse(&bytes, xlayer), model);
        model
    }

    #[test]
    fn global_and_local_lcr_round_trip_byte_exact() {
        // Minimal global
        round_trip(&global_prefix(0, 0b1, false, false, false, false, false).into_bytes(), GLOBAL_XLAYER_ID);

        // Global with aggregate + PTL + payload + atlas
        let mut b = global_prefix(2, 0b101, true, true, true, false, true);
        b.f(1, 6);
        b.f(4, 5);
        b.bit(0);
        b.f(0, 4);
        for _ in 0..2 {
            b.f(0, 5);
            b.f(4, 5);
            b.bit(0);
            b.f(1, 3);
            b.f(0, 2);
        }
        let xinfo = minimal_xlayer_info(true).into_bytes();
        for _ in 0..2 {
            b.leb128_byte(xinfo.len() as u32);
            for &byte in &xinfo {
                b.f(u32::from(byte), 8);
            }
        }
        round_trip(&b.into_bytes(), GLOBAL_XLAYER_ID);

        // Local with PTL + xlayer_info
        let mut lb = Bits::default();
        lb.f(0, 3); // lcr_global_id
        lb.f(1, 3); // lcr_local_id
        lb.bit(1); // seq_ptl_info_present
        lb.bit(0); // local_atlas_id_present
        lb.f(0, 3); // reserved_zero_3bits
        lb.f(0, 5); // reserved_zero_5bits
        lb.f(0, 5); // ptl profile
        lb.f(4, 5); // ptl level
        lb.bit(0); // ptl tier
        lb.f(1, 3); // ptl mlayer_count
        lb.f(0, 2); // ptl reserved_2bits
        let lx = minimal_xlayer_info(false).into_bytes();
        for &byte in &lx {
            lb.f(u32::from(byte), 8);
        }
        let local_id = ExtendedLayerId::from_bits(3);
        let local_model = round_trip(&lb.into_bytes(), local_id);

        // Scope mismatch rejected before write
        let mut w = BitWriter::new();
        assert!(write_layer_config_record(&mut w, &local_model, GLOBAL_XLAYER_ID).is_err());
        assert_eq!(w.bit_len(), 0);

        // Atlas on local with local_atlas_id_present=false rejected
        let mut bad_local = local_model;
        if let LayerConfigurationRecord::Local(ref mut info) = bad_local {
            info.xlayer_info.xlayer_atlas = Some(LcrXlayerAtlasRef {
                atlas_segment_id: 0,
                priority_order: 0,
                rendering_method: 0,
            });
        }
        let mut w = BitWriter::new();
        assert!(write_layer_config_record(&mut w, &bad_local, local_id).is_err());
        assert_eq!(w.bit_len(), 0);
    }
}
