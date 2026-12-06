// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[test]
fn temporal_delimiter_payload_round_trips() {
    let header = header_for(ObuType::TemporalDelimiter);
    let payload = ParsedObu::TemporalDelimiter;
    let mut writer = BitWriter::new();
    write_obu_payload(&mut writer, &payload, false, &[]).unwrap();
    let bytes = writer.into_bytes();
    assert!(bytes.is_empty());
    assert_eq!(reparse_payload(header, &bytes), payload);
}

#[test]
fn padding_payload_round_trips() {
    let header = header_for(ObuType::Padding);
    for (pt, padding_len, trailing_len, expected) in [
        (&[0xDE, 0xAD][..], 2, 1, vec![0xDE, 0xAD, 0x80]),
        (&[][..], 0, 0, vec![]),
        (&[][..], 0, 1, vec![0x80]),
    ] {
        let payload = ParsedObu::Padding(PaddingObu {
            padding_len,
            trailing_len,
        });
        let mut w = BitWriter::new();
        write_obu_payload(&mut w, &payload, false, pt).unwrap();
        let bytes = w.into_bytes();
        assert_eq!(bytes, expected);
        assert_eq!(reparse_payload(header, &bytes), payload);
    }
}

#[test]
fn quantization_matrix_payload_round_trips() {
    let header = read_obu_header_from_slice(&[0x58], ByteOffset::new(0)).unwrap();
    let mut bits = Bits::default();
    bits.f(1, 15);
    bits.bit(0);
    bits.bit(1);
    bits.bit(1);
    while bits.bits.len() % 8 != 0 {
        bits.bit(0);
    }
    let payload = reparse_payload(header, &bits.into_bytes());
    let mut writer = BitWriter::new();
    write_obu_payload(&mut writer, &payload, false, &[]).unwrap();
    assert_eq!(reparse_payload(header, &writer.into_bytes()), payload);
}

#[test]
fn sequence_content_brt_msdo_mfh_and_metadata_payloads_round_trip() {
    let mut sub_streams = [SubStreamConfig {
        sub_xlayer_id: 0,
        sub_stream_max_profile: 0,
        sub_stream_max_level: 0,
        sub_stream_max_tier: 0,
    }; 9];
    sub_streams[0] = SubStreamConfig {
        sub_xlayer_id: 1,
        sub_stream_max_profile: 4,
        sub_stream_max_level: 3,
        sub_stream_max_tier: 0,
    };
    sub_streams[1] = SubStreamConfig {
        sub_xlayer_id: 2,
        sub_stream_max_profile: 3,
        sub_stream_max_level: 4,
        sub_stream_max_tier: 1,
    };
    let cases: Vec<(ObuHeader, ParsedObu, &[u8])> = vec![
        (
            header_for(ObuType::SequenceHeader),
            ParsedObu::SequenceHeader(Box::new(still_picture_sequence_header())),
            &[],
        ),
        (
            header_for(ObuType::ContentInterpretation),
            ParsedObu::ContentInterpretation(ContentInterpretation {
                scan_type_idc: ScanTypeIdc::from_bits(1),
                color_description: Some(ColorDescription {
                    color_description_idc: 2,
                    primaries: None,
                    full_range_flag: false,
                }),
                chroma_sample_position: None,
                aspect_ratio: Some(AspectRatioInfo {
                    aspect_ratio_idc: 1,
                    extended_sar: None,
                }),
                timing_info: None,
                reserved_2bit: 0,
            }),
            &[],
        ),
        (
            header_for(ObuType::BufferRemovalTiming),
            ParsedObu::BufferRemovalTiming(BufferRemovalTiming::OperatingPointSet {
                br_ops_id: 3,
                br_ops_cnt: 2,
                op_times: vec![
                    BufferRemovalOpTiming {
                        index: 0,
                        decoder_model_present: true,
                        br_time_op: Some(7),
                    },
                    BufferRemovalOpTiming {
                        index: 1,
                        decoder_model_present: false,
                        br_time_op: None,
                    },
                ],
            }),
            &[],
        ),
        (
            header_for(ObuType::Msdo),
            ParsedObu::Msdo(MultistreamDecoderOperation {
                num_streams_minus_2: 0,
                multistream_profile_idc: ProfileIdc::from_bits(5),
                multistream_level_idx: 10,
                multistream_tier: 1,
                multistream_even_allocation_flag: true,
                multistream_large_picture_idc: None,
                sub_stream_count: 2,
                sub_streams,
                multistream_doh_constraint_flag: false,
            }),
            &[],
        ),
        (
            header_for(ObuType::MultiFrameHeader),
            ParsedObu::MultiFrameHeader(Box::new(MultiFrameHeader {
                mfh_seq_header_id: 0,
                mfh_id_minus_1: 0,
                mfh_frame_size: None,
                mfh_deblocking_filter_update: false,
                mfh_apply_deblocking_filter: [false; 4],
                mfh_seg_info_present_flag: false,
                mfh_ext_seg_flag: None,
                mfh_allow_seg_info_change: None,
                segment_info: None,
            })),
            &[],
        ),
        (
            header_for(ObuType::MetadataShort),
            ParsedObu::MetadataShort(Box::new(MetadataShortObu {
                metadata_is_suffix: false,
                muh_layer_idc: 0,
                muh_cancel_flag: false,
                muh_persistence_idc: 0,
                metadata_type: MetadataType::HdrCll,
                metadata_type_leb128_bytes: 1,
                unit: Some(MetadataUnit {
                    metadata_type: MetadataType::HdrCll,
                    payload_size: 4,
                    payload: MetadataPayload::HdrCll(MetadataHdrCll {
                        max_cll: 1000,
                        max_fall: 400,
                    }),
                }),
            })),
            &[],
        ),
    ];

    for (header, payload, pt) in cases {
        let mut w = BitWriter::new();
        write_obu_payload(&mut w, &payload, header.obu_type.is_extensible_obu(), pt).unwrap();
        let bytes = w.into_bytes();
        assert_eq!(reparse_payload(header, &bytes), payload);
    }

    // MetadataGroup via fixture round-trip
    let mg_header = header_for(ObuType::MetadataGroup);
    let mg_payload = reparse_payload(mg_header, &[0x00u8, 0x01, 0x04, 0x01, 0x04, 0x01, 0x80]);
    let mut w = BitWriter::new();
    write_obu_payload(&mut w, &mg_payload, false, &[]).unwrap();
    assert_eq!(reparse_payload(mg_header, &w.into_bytes()), mg_payload);
}
