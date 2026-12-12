// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headers::metadata::{
        MetadataHdrCll, MetadataIccProfile, MetadataTemporalPointInfo, MetadataUnknownRaw,
        MetadataUserDataUnregistered,
    };
    use crate::types::GLOBAL_XLAYER_ID;
    fn unit(metadata_type: MetadataType, payload_size: usize, payload: MetadataPayload) -> MetadataUnit {
        MetadataUnit {
            metadata_type,
            payload_size,
            payload,
        }
    }
    fn short_obu(
        metadata_type: MetadataType,
        leb_bytes: u8,
        unit: Option<MetadataUnit>,
        cancel: bool,
    ) -> MetadataShortObu {
        MetadataShortObu {
            metadata_is_suffix: false,
            muh_layer_idc: 0,
            muh_cancel_flag: cancel,
            muh_persistence_idc: 0,
            metadata_type,
            metadata_type_leb128_bytes: leb_bytes,
            unit,
        }
    }
    fn short_round_trip(obu: &MetadataShortObu, passthrough: &[u8]) {
        let mut w = BitWriter::new();
        write_metadata_short_obu(&mut w, obu, passthrough).unwrap();
        assert_eq!(&reparse_short(&w.into_bytes()).unwrap(), obu);
    }
    fn group_round_trip(obu: &MetadataGroupObu, xlayer: ExtendedLayerId, passthrough: &[&[u8]]) {
        let mut w = BitWriter::new();
        write_metadata_group_obu(&mut w, obu, xlayer, passthrough).unwrap();
        assert_eq!(&reparse_group(&w.into_bytes(), xlayer).unwrap(), obu);
    }
    fn cancel_group_unit(metadata_type: MetadataType, header_size: u8) -> MetadataGroupUnit {
        MetadataGroupUnit {
            metadata_type,
            muh_header_size: header_size,
            muh_cancel_flag: true,
            muh_payload_size: None,
            muh_layer_idc: None,
            muh_persistence_idc: None,
            muh_priority: None,
            muh_reserved_zero_2bits: None,
            muh_xlayer_map: None,
            muh_mlayer_maps: vec![],
            header_extension_len: usize::from(header_size),
            unit: None,
        }
    }
    fn hdr_cll_group_unit() -> MetadataGroupUnit {
        let payload = MetadataPayload::HdrCll(MetadataHdrCll {
            max_cll: 0x1234,
            max_fall: 0x5678,
        });
        MetadataGroupUnit {
            metadata_type: MetadataType::HdrCll,
            muh_header_size: 3,
            muh_cancel_flag: false,
            muh_payload_size: Some(4),
            muh_layer_idc: Some(0),
            muh_persistence_idc: Some(0),
            muh_priority: Some(0),
            muh_reserved_zero_2bits: Some(0),
            muh_xlayer_map: None,
            muh_mlayer_maps: vec![],
            header_extension_len: 0,
            unit: Some(unit(MetadataType::HdrCll, 4, payload)),
        }
    }
    #[test]
    fn short_all_payloads_and_cancel_round_trip() {
        let cases: Vec<(MetadataShortObu, &[u8])> = vec![
            (
                short_obu(
                    MetadataType::HdrCll,
                    1,
                    Some(unit(
                        MetadataType::HdrCll,
                        4,
                        MetadataPayload::HdrCll(MetadataHdrCll {
                            max_cll: 0x1234,
                            max_fall: 0x5678,
                        }),
                    )),
                    false,
                ),
                &[],
            ),
            (
                short_obu(
                    MetadataType::HdrMdcv,
                    1,
                    Some(unit(
                        MetadataType::HdrMdcv,
                        24,
                        MetadataPayload::HdrMdcv(MetadataHdrMdcv {
                            primary_chromaticity_x: [10, 30, 50],
                            primary_chromaticity_y: [20, 40, 60],
                            white_point_chromaticity_x: 70,
                            white_point_chromaticity_y: 80,
                            luminance_max: 1_000_000,
                            luminance_min: 5,
                        }),
                    )),
                    false,
                ),
                &[],
            ),
            (
                short_obu(
                    MetadataType::ItutT35,
                    1,
                    Some(unit(
                        MetadataType::ItutT35,
                        4,
                        MetadataPayload::ItutT35(MetadataItutT35 {
                            itu_t_t35_country_code: 0xFF,
                            itu_t_t35_country_code_extension_byte: Some(0x42),
                            payload_len: 2,
                        }),
                    )),
                    false,
                ),
                &[0xAA, 0xBB],
            ),
            (
                short_obu(
                    MetadataType::Timecode,
                    1,
                    Some(unit(
                        MetadataType::Timecode,
                        5,
                        MetadataPayload::Timecode(MetadataTimecode {
                            counting_type: 0,
                            full_timestamp_flag: true,
                            discontinuity_flag: false,
                            cnt_dropped_flag: false,
                            n_frames: 7,
                            seconds_value: Some(59),
                            minutes_value: Some(58),
                            hours_value: Some(23),
                            time_offset_length: 0,
                            time_offset_value: None,
                        }),
                    )),
                    false,
                ),
                &[],
            ),
            (
                short_obu(
                    MetadataType::ScanType,
                    1,
                    Some(unit(
                        MetadataType::ScanType,
                        1,
                        MetadataPayload::ScanType(MetadataScanType {
                            mps_pic_struct_type: 12,
                            mps_source_scan_type_idc: 1,
                            mps_duplicate_flag: true,
                        }),
                    )),
                    false,
                ),
                &[],
            ),
            (
                short_obu(
                    MetadataType::TemporalPointInfo,
                    1,
                    Some(unit(
                        MetadataType::TemporalPointInfo,
                        3,
                        MetadataPayload::TemporalPointInfo(MetadataTemporalPointInfo {
                            frame_presentation_time: 300,
                        }),
                    )),
                    false,
                ),
                &[],
            ),
            (
                short_obu(
                    MetadataType::DecodedFrameHash,
                    1,
                    Some(unit(
                        MetadataType::DecodedFrameHash,
                        17,
                        MetadataPayload::DecodedFrameHash(MetadataDecodedFrameHash {
                            hash_type: 3,
                            per_plane: false,
                            has_grain: true,
                            is_monochrome: false,
                            reserved: 1,
                            plane_hashes: vec![],
                            frame_hash: Some([0xAB; 16]),
                        }),
                    )),
                    false,
                ),
                &[],
            ),
            (
                short_obu(
                    MetadataType::BandingHints,
                    1,
                    Some(unit(
                        MetadataType::BandingHints,
                        1,
                        MetadataPayload::BandingHints(MetadataBandingHints {
                            coding_banding_present_flag: true,
                            source_banding_present_flag: false,
                            hints: None,
                        }),
                    )),
                    false,
                ),
                &[],
            ),
            (
                short_obu(
                    MetadataType::IccProfile,
                    1,
                    Some(unit(
                        MetadataType::IccProfile,
                        3,
                        MetadataPayload::IccProfile(MetadataIccProfile { payload_len: 3 }),
                    )),
                    false,
                ),
                &[1, 2, 3],
            ),
            (
                short_obu(
                    MetadataType::UserDataUnregistered,
                    1,
                    Some(unit(
                        MetadataType::UserDataUnregistered,
                        18,
                        MetadataPayload::UserDataUnregistered(MetadataUserDataUnregistered {
                            uuid_iso_iec_11578: [0x11; 16],
                            payload_len: 2,
                        }),
                    )),
                    false,
                ),
                &[0xDE, 0xAD],
            ),
            (
                short_obu(
                    MetadataType::Reserved(42),
                    2,
                    Some(unit(
                        MetadataType::Reserved(42),
                        2,
                        MetadataPayload::UnknownRaw(MetadataUnknownRaw { raw_len: 2 }),
                    )),
                    false,
                ),
                &[9, 8],
            ),
            (short_obu(MetadataType::HdrCll, 1, None, true), &[]),
        ];
        for (obu, pt) in &cases {
            short_round_trip(obu, pt);
        }
    }
    #[test]
    fn metadata_unit_preserves_partial_byte_on_size_error() {
        let mut unit = hdr_cll_group_unit().unit.unwrap();
        unit.payload_size = 3;
        let mut writer = BitWriter::new();
        writer.write_bits(0xA, 4).unwrap();
        assert_eq!(
            write_metadata_unit(&mut writer, &unit, &[]),
            Err(WriteError::NonCanonicalMetadata { what: "payload_overflows_size" })
        );
        assert_eq!(writer.bit_len(), 4);
        unit.payload_size = 4;
        write_metadata_unit(&mut writer, &unit, &[]).unwrap();
        assert_eq!(writer.into_bytes(), [0xA1, 0x23, 0x45, 0x67, 0x80]);
    }
    #[test]
    fn short_and_payload_reject_non_canonical_before_write() {
        let mut bad_layer = short_obu(MetadataType::HdrCll, 1, None, true);
        bad_layer.muh_layer_idc = 8;
        let bad_short_cases: Vec<(MetadataShortObu, &[u8])> = vec![
            (bad_layer, &[]),
            (short_obu(MetadataType::HdrCll, 1, None, false), &[]),
            (short_obu(MetadataType::HdrCll, 1, None, true), &[1]),
            (short_obu(MetadataType::Reserved(200), 1, None, true), &[]),
            (
                short_obu(
                    MetadataType::HdrCll,
                    1,
                    Some(unit(
                        MetadataType::ScanType,
                        1,
                        MetadataPayload::ScanType(MetadataScanType {
                            mps_pic_struct_type: 0,
                            mps_source_scan_type_idc: 0,
                            mps_duplicate_flag: false,
                        }),
                    )),
                    false,
                ),
                &[],
            ),
        ];
        for (obu, pt) in &bad_short_cases {
            let mut w = BitWriter::new();
            assert!(write_metadata_short_obu(&mut w, obu, pt).is_err());
            assert_eq!(w.bit_len(), 0);
        }
        let bad_payloads: Vec<(MetadataPayload, &[u8])> = vec![
            (
                MetadataPayload::ScanType(MetadataScanType {
                    mps_pic_struct_type: 32,
                    mps_source_scan_type_idc: 0,
                    mps_duplicate_flag: false,
                }),
                &[],
            ),
            (
                MetadataPayload::HdrCll(MetadataHdrCll {
                    max_cll: 1,
                    max_fall: 2,
                }),
                &[0xFF],
            ),
            (
                MetadataPayload::IccProfile(MetadataIccProfile { payload_len: 3 }),
                &[1, 2],
            ),
            (
                MetadataPayload::ItutT35(MetadataItutT35 {
                    itu_t_t35_country_code: 0xFF,
                    itu_t_t35_country_code_extension_byte: None,
                    payload_len: 0,
                }),
                &[],
            ),
        ];
        for (p, pt) in &bad_payloads {
            let mut w = BitWriter::new();
            assert!(write_metadata_payload(&mut w, p, pt).is_err());
            assert_eq!(w.bit_len(), 0);
        }
    }
    #[test]
    fn group_obu_round_trips_and_rejections() {
        let local = ExtendedLayerId::from_bits(0);
        let group = MetadataGroupObu {
            metadata_is_suffix: false,
            metadata_necessity_idc: 1,
            metadata_application_id: 2,
            units: vec![
                cancel_group_unit(MetadataType::Timecode, 2),
                hdr_cll_group_unit(),
            ],
        };
        group_round_trip(&group, local, &[&[], &[]]);
        let mut global_u = hdr_cll_group_unit();
        global_u.muh_layer_idc = Some(3);
        global_u.muh_xlayer_map = Some(0b101);
        global_u.muh_mlayer_maps = vec![0x01, 0x03];
        global_u.muh_header_size = 3 + 4 + 2;
        let global_group = MetadataGroupObu {
            metadata_is_suffix: true,
            metadata_necessity_idc: 0,
            metadata_application_id: 0,
            units: vec![global_u],
        };
        group_round_trip(&global_group, GLOBAL_XLAYER_ID, &[&[]]);
        let raw_u = |n: usize| MetadataGroupUnit {
            metadata_type: MetadataType::Reserved(99),
            muh_header_size: 3,
            muh_cancel_flag: false,
            muh_payload_size: Some(n as u32),
            muh_layer_idc: Some(0),
            muh_persistence_idc: Some(0),
            muh_priority: Some(0),
            muh_reserved_zero_2bits: Some(0),
            muh_xlayer_map: None,
            muh_mlayer_maps: vec![],
            header_extension_len: 0,
            unit: Some(unit(
                MetadataType::Reserved(99),
                n,
                MetadataPayload::UnknownRaw(MetadataUnknownRaw { raw_len: n }),
            )),
        };
        let flat_group = MetadataGroupObu {
            metadata_is_suffix: false,
            metadata_necessity_idc: 0,
            metadata_application_id: 0,
            units: vec![raw_u(2), raw_u(3)],
        };
        let mut w = BitWriter::new();
        write_metadata_group_obu_flat(&mut w, &flat_group, local, &[1, 2, 3, 4, 5]).unwrap();
        assert_eq!(reparse_group(&w.into_bytes(), local).unwrap(), flat_group);
        let mut w_bad = BitWriter::new();
        assert!(write_metadata_group_obu_flat(&mut w_bad, &flat_group, local, &[1, 2]).is_err());
        assert_eq!(w_bad.bit_len(), 0);
        let empty = MetadataGroupObu {
            metadata_is_suffix: false,
            metadata_necessity_idc: 0,
            metadata_application_id: 0,
            units: vec![],
        };
        let mut w_empty = BitWriter::new();
        assert!(write_metadata_group_obu(&mut w_empty, &empty, local, &[]).is_err());
        assert_eq!(w_empty.bit_len(), 0);
    }
}
