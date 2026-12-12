// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>


#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::buffer_removal_timing::{BufferRemovalOpTiming, BufferRemovalTiming};
    use crate::headers::content_interpretation::{
        AspectRatioInfo, ColorDescription, ContentInterpretation, ScanTypeIdc,
    };
    use crate::headers::sequence::ProfileIdc;
    use crate::hls::{MultistreamDecoderOperation, SubStreamConfig};
    use crate::hls::MultiFrameHeader;
    use crate::headers::metadata::{
        MetadataHdrCll, MetadataPayload, MetadataShortObu, MetadataType, MetadataUnit,
        parse_metadata_short,
    };
    use crate::headers::sequence::{SequenceHeader, parse_sequence_header};
    use crate::obu::{
        ObuHeader, PayloadStatus, dispatch_obu_payload, read_obu_header_from_slice,
    };
    use crate::span::ByteOffset;
    use crate::types::{GLOBAL_XLAYER_ID, ObuType};
    use crate::write::bit_writer::BitWriter;
    use crate::write::error::WriteError;
    use crate::write::obu::write_annexb_obu;
    use crate::test_bits::Bits;
    fn still_picture_sequence_header() -> SequenceHeader {
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(0), uvlc(0) }
        crate::test_bits::tbits! { bits; f(3, 4), f(3, 4), f(15, 4), f(7, 4) }
        crate::test_bits::tbits! { bits; raw("000000000000"), f(0, 2) }
        crate::test_bits::tbits! { bits; raw("000100000000000001"), f(0, 5), raw("000000") }
        crate::test_bits::tbits! { bits; f(0, 2), raw("00") }
        let body = bits.into_bytes();
        let mut reader = BitReader::new(&body, ByteOffset::new(0));
        let header = parse_sequence_header(&mut reader).unwrap();
        assert!(header.is_fully_parsed(), "fixture header is fully parsed");
        header
    }
    fn reparse_payload(header: ObuHeader, payload: &[u8]) -> ParsedObu {
        let status = dispatch_obu_payload(header, payload, ByteOffset::new(0)).unwrap();
        match status {
            PayloadStatus::Parsed(parsed) => parsed,
            other => panic!("expected Parsed, got {other:?}"),
        }
    }
    fn header_for(obu_type: ObuType) -> ObuHeader {
        let header_byte = obu_type.raw() << 2;
        read_obu_header_from_slice(&[header_byte], ByteOffset::new(0)).unwrap()
    }
    include!("dispatch_roundtrip_tests.rs");
    #[test]
    fn complete_obu_sequence_header_round_trips_via_annexb() {
        let header = read_obu_header_from_slice(&[0x04], ByteOffset::new(0)).unwrap();
        assert_eq!(header.obu_type, ObuType::SequenceHeader);
        let payload = ParsedObu::SequenceHeader(Box::new(still_picture_sequence_header()));
        let mut payload_writer = BitWriter::new();
        write_obu_payload(&mut payload_writer, &payload, true, &[]).unwrap();
        let payload_bytes = payload_writer.into_bytes();
        let mut framed = BitWriter::new();
        write_annexb_obu(&mut framed, &header, &payload_bytes).unwrap();
        let bytes = framed.into_bytes();
        let parsed = crate::annexb::parse_annex_b_obus_partial(&bytes);
        assert!(parsed.error.is_none());
        assert_eq!(parsed.obus.len(), 1);
        assert_eq!(parsed.obus[0].header, header);
        let reparsed = reparse_payload(parsed.obus[0].header, parsed.obus[0].payload);
        assert_eq!(reparsed, payload);
        let mut complete = BitWriter::new();
        write_complete_obu(&mut complete, &header, &payload, &[]).unwrap();
        let complete_bytes = complete.into_bytes();
        let mut expected = BitWriter::new();
        write_obu_payload(&mut expected, &payload, true, &[]).unwrap();
        let expected_payload = expected.into_bytes();
        assert_eq!(&complete_bytes[..1], &[0x04]); // the §5.2.2 header byte
        assert_eq!(&complete_bytes[1..], &expected_payload[..]);
    }
    #[test]
    fn complete_obu_temporal_delimiter_round_trips_via_annexb() {
        let header = read_obu_header_from_slice(&[0x08], ByteOffset::new(0)).unwrap();
        assert_eq!(header.obu_type, ObuType::TemporalDelimiter);
        let payload = ParsedObu::TemporalDelimiter;
        let mut framed = BitWriter::new();
        write_annexb_obu(&mut framed, &header, &[]).unwrap();
        let bytes = framed.into_bytes();
        assert_eq!(bytes, vec![0x01, 0x08], "leb128(1) + TD header, empty payload");
        let parsed = crate::annexb::parse_annex_b_obus_partial(&bytes);
        assert!(parsed.error.is_none());
        let reparsed = reparse_payload(parsed.obus[0].header, parsed.obus[0].payload);
        assert_eq!(reparsed, payload);
    }
    #[test]
    fn complete_obu_group_uses_header_xlayer() {
        let header = read_obu_header_from_slice(&[0xA4, 0x1F], ByteOffset::new(0)).unwrap();
        assert_eq!(header.obu_type, ObuType::MetadataGroup);
        assert_eq!(header.extended_layer_id, GLOBAL_XLAYER_ID);
        let fixture = [0x00u8, 0x00, 0x04, 0x01, 0x80];
        let payload = reparse_payload(header, &fixture);
        let mut complete = BitWriter::new();
        write_complete_obu(&mut complete, &header, &payload, &[]).unwrap();
        let bytes = complete.into_bytes();
        let reparsed = reparse_payload(header, &bytes[2..]);
        assert_eq!(reparsed, payload);
    }
    #[test]
    fn non_canonical_sequence_header_reject_propagates() {
        let mut header = still_picture_sequence_header();
        header.unimplemented_at = Some("AV2-5.4.2-SEQUENCE-TILE-CONFIG");
        let payload = ParsedObu::SequenceHeader(Box::new(header));
        let mut writer = BitWriter::new();
        let err = write_obu_payload(&mut writer, &payload, true, &[]).unwrap_err();
        assert!(
            matches!(err, WriteError::UnwritableSequenceHeader { .. }),
            "expected UnwritableSequenceHeader, got {err:?}"
        );
        assert_eq!(writer.bit_len(), 0, "sub-writer reject left bits in the writer");
    }
    #[test]
    fn non_canonical_metadata_reject_propagates() {
        let bytes = [0x08u8, 0x04, 0x80];
        let mut reader = BitReader::new(&bytes, ByteOffset::new(0));
        let mut obu = parse_metadata_short(&mut reader, bytes.len()).unwrap();
        obu.muh_cancel_flag = true;
        obu.unit = Some(MetadataUnit {
            metadata_type: MetadataType::HdrCll,
            payload_size: 4,
            payload: MetadataPayload::HdrCll(MetadataHdrCll {
                max_cll: 0,
                max_fall: 0,
            }),
        });
        let payload = ParsedObu::MetadataShort(Box::new(obu));
        let mut writer = BitWriter::new();
        let err = write_obu_payload(&mut writer, &payload, false, &[]).unwrap_err();
        assert!(
            matches!(err, WriteError::NonCanonicalMetadata { .. }),
            "expected NonCanonicalMetadata, got {err:?}"
        );
        assert_eq!(writer.bit_len(), 0, "metadata reject left bits in the writer");
    }
    #[test]
    fn padding_passthrough_mismatch_rejects_without_writing() {
        let payload = ParsedObu::Padding(PaddingObu {
            padding_len: 2,
            trailing_len: 1,
        });
        let mut writer = BitWriter::new();
        let err = write_obu_payload(&mut writer, &payload, false, &[0xDE]).unwrap_err();
        assert!(
            matches!(err, WriteError::NonCanonicalMetadata { what } if what == "padding_passthrough_len"),
            "expected padding_passthrough_len, got {err:?}"
        );
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn padding_trailing_len_zero_with_padding_bytes_rejects_without_writing() {
        let payload = ParsedObu::Padding(PaddingObu {
            padding_len: 3,
            trailing_len: 0,
        });
        let mut writer = BitWriter::new();
        let err = write_obu_payload(&mut writer, &payload, false, &[0xDE, 0xAD, 0xBE]).unwrap_err();
        assert!(
            matches!(err, WriteError::NonCanonicalMetadata { what } if what == "padding_trailing_len"),
            "expected padding_trailing_len, got {err:?}"
        );
        assert_eq!(writer.bit_len(), 0, "padding reject left bits in the writer");
    }
    #[test]
    fn temporal_delimiter_rejects_non_empty_passthrough() {
        let payload = ParsedObu::TemporalDelimiter;
        let mut writer = BitWriter::new();
        let err = write_obu_payload(&mut writer, &payload, false, &[0x00]).unwrap_err();
        assert!(
            matches!(err, WriteError::NonCanonicalMetadata { what } if what == "temporal_delimiter_passthrough"),
            "expected temporal_delimiter_passthrough, got {err:?}"
        );
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn complete_obu_restores_prior_bytes_when_payload_fails() {
        let header = header_for(ObuType::BufferRemovalTiming);
        let payload = ParsedObu::BufferRemovalTiming(BufferRemovalTiming::ExtendedLayer {
            br_time: 512,
        });
        let mut writer = BitWriter::new();
        writer.write_le(&[0xAA, 0x55]).unwrap();
        assert_eq!(
            write_complete_obu(&mut writer, &header, &payload, &[]),
            Err(WriteError::ValueOutOfRange { descriptor: "rg", value: 512 })
        );
        assert_eq!(writer.into_bytes(), [0xAA, 0x55]);
    }
    #[test]
    fn complete_obu_rejects_unaligned_writer() {
        let header = read_obu_header_from_slice(&[0x08], ByteOffset::new(0)).unwrap();
        let mut writer = BitWriter::new();
        writer.write_bit(1).unwrap();
        let err =
            write_complete_obu(&mut writer, &header, &ParsedObu::TemporalDelimiter, &[]).unwrap_err();
        assert!(matches!(err, WriteError::WriterNotByteAligned));
        assert_eq!(writer.bit_len(), 1, "unaligned reject left the writer untouched");
    }
    #[test]
    fn complete_obu_rejects_mismatched_header_payload() {
        let header = header_for(ObuType::SequenceHeader);
        let mut writer = BitWriter::new();
        let err = write_complete_obu(&mut writer, &header, &ParsedObu::TemporalDelimiter, &[])
            .unwrap_err();
        assert_eq!(
            err,
            WriteError::ObuTypePayloadMismatch {
                payload: "temporal_delimiter_obu"
            }
        );
        assert_eq!(writer.bit_len(), 0, "mismatch reject left the writer untouched");
    }
}
