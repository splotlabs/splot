// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::write::test_bits::Bits;
    use splot_core::bitio::BitReader;
    use splot_core::headers::layer_config_record::{LcrXlayerAtlasRef, parse_layer_config_record};
    use splot_core::span::ByteOffset;
    use splot_core::types::{ExtendedLayerId, GLOBAL_XLAYER_ID};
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
        crate::write::test_bits::tbits! { bits; f(global_id, 3), f(xlayer_map, 31) }
        crate::write::test_bits::tbits! { bits; bit(u8::from(agg)), bit(u8::from(ptl)) }
        crate::write::test_bits::tbits! { bits; bit(u8::from(payload)), bit(u8::from(dependent)) }
        crate::write::test_bits::tbits! { bits; bit(u8::from(atlas)), f(0, 7), raw("00"), f(0, 3) }
        crate::write::test_bits::tbits! { bits; f(0, 5) }
        bits
    }
    fn minimal_xlayer_info(global_atlas: bool) -> Bits {
        let mut bits = Bits::default();
        crate::write::test_bits::tbits! { bits; f(0, 4), align() }
        if global_atlas {
            crate::write::test_bits::tbits! { bits; f(0, 8), f(0, 8), f(0, 8) }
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
        round_trip(
            &global_prefix(0, 0b1, false, false, false, false, false).into_bytes(),
            GLOBAL_XLAYER_ID,
        );
        let mut b = global_prefix(2, 0b101, true, true, true, false, true);
        crate::write::test_bits::tbits! { b; f(1, 6), f(4, 5), bit(0), f(0, 4) }
        for _ in 0..2 {
            crate::write::test_bits::tbits! { b; f(0, 5), f(4, 5), bit(0), f(1, 3), f(0, 2) }
        }
        let xinfo = minimal_xlayer_info(true).into_bytes();
        for _ in 0..2 {
            b.leb128_byte(xinfo.len() as u32);
            for &byte in &xinfo {
                b.f(u32::from(byte), 8);
            }
        }
        round_trip(&b.into_bytes(), GLOBAL_XLAYER_ID);
        let mut lb = Bits::default();
        crate::write::test_bits::tbits! { lb; f(0, 3), f(1, 3), raw("10"), f(0, 5), f(4, 5), bit(0) }
        crate::write::test_bits::tbits! { lb; f(1, 3), f(0, 2), f(0, 3), f(0, 5) }
        let lx = minimal_xlayer_info(false).into_bytes();
        for &byte in &lx {
            lb.f(u32::from(byte), 8);
        }
        let local_id = ExtendedLayerId::from_bits(3);
        let local_model = round_trip(&lb.into_bytes(), local_id);
        let mut w = BitWriter::new();
        assert!(write_layer_config_record(&mut w, &local_model, GLOBAL_XLAYER_ID).is_err());
        assert_eq!(w.bit_len(), 0);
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
