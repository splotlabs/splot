// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 OBU-header and Annex B framing writers — the inverse of the § 5.2.2 header parser ([`crate::obu::read_obu_header_from_slice`]; `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-2-2`) and the Annex B OBU envelope ([`crate::annexb`]; `docs/spec/av2/1.0.0/annex-b-length-delimited-bitstream-format.md#s-annex-b-2`) (`AV2-5.2.2-OBU-HEADER`, with trailing bits in [`crate::write::BitWriter::write_trailing_bits`] for `AV2-5.2.3-TRAILING-BITS`).

use crate::obu::ObuHeader;
use crate::types::{EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};

/// Writes an OBU header (AV2 v1.0.0 § 5.2.2, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-2-2`), the inverse of [`crate::obu::read_obu_header_from_slice`]. MSB-first: one byte without the extension, two bytes with it. No size prefix is written (Annex B framing is [`write_annexb_obu`]).
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_obu_header(writer: &mut BitWriter, header: &ObuHeader) -> WriteResult<()> {
    if !writer.is_byte_aligned() {
        return Err(WriteError::WriterNotByteAligned);
    }
    check_header_encodable(*header)?;
    writer.write_flag(header.has_header_extension)?;
    writer.write_bits_u8(header.obu_type.raw(), 5)?;
    writer.write_bits_u8(header.temporal_layer_id.get(), 2)?;
    if header.has_header_extension {
        write_obu_header_extension(writer, header.embedded_layer_id, header.extended_layer_id)
    } else {
        Ok(())
    }
}

fn check_header_encodable(header: ObuHeader) -> WriteResult<()> {
    let expected_size = if header.has_header_extension { 2 } else { 1 };
    if header.header_size_bytes != expected_size {
        return Err(WriteError::InconsistentHeader {
            flag: header.has_header_extension,
            size_bytes: header.header_size_bytes,
        });
    }
    check_field_width(header.obu_type.raw(), 5)?;
    check_field_width(header.temporal_layer_id.get(), 2)?;
    if ObuType::from_raw(header.obu_type.raw()) != header.obu_type {
        return Err(WriteError::NonCanonicalObuType {
            raw: header.obu_type.raw(),
        });
    }
    if header.has_header_extension {
        check_field_width(header.embedded_layer_id.get(), 3)?;
        check_field_width(header.extended_layer_id.get(), 5)?;
    } else {
        let inferred_xlayer = if header.obu_type.requires_global_xlayer() {
            GLOBAL_XLAYER_ID
        } else {
            ExtendedLayerId::from_bits(0)
        };
        if header.embedded_layer_id.get() != 0 || header.extended_layer_id != inferred_xlayer {
            return Err(WriteError::NonInferableLayerIds {
                embedded: header.embedded_layer_id.get(),
                extended: header.extended_layer_id.get(),
            });
        }
    }
    Ok(())
}

fn check_field_width(value: u8, width_bits: u32) -> WriteResult<()> {
    if u32::from(value) >= (1u32 << width_bits) {
        return Err(WriteError::ValueTooWide {
            value: u64::from(value),
            width_bits,
        });
    }
    Ok(())
}

/// Writes the one-byte OBU extension (`obu_mlayer_id` f(3), `obu_xlayer_id` f(5); AV2 v1.0.0 § 5.2.2, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-2-2`). Called by [`write_obu_header`] when the extension is present; public for symmetry and direct testing.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_obu_header_extension(
    writer: &mut BitWriter,
    embedded_layer_id: EmbeddedLayerId,
    extended_layer_id: ExtendedLayerId,
) -> WriteResult<()> {
    if !writer.is_byte_aligned() {
        return Err(WriteError::WriterNotByteAligned);
    }
    check_field_width(embedded_layer_id.get(), 3)?;
    check_field_width(extended_layer_id.get(), 5)?;
    writer.write_bits_u8(embedded_layer_id.get(), 3)?;
    writer.write_bits_u8(extended_layer_id.get(), 5)
}

fn obu_total_len(header_size_bytes: u8, payload_len: usize) -> WriteResult<u32> {
    let total = u64::from(header_size_bytes).saturating_add(payload_len as u64);
    u32::try_from(total).map_err(|_| WriteError::ObuTooLarge { total })
}

/// Writes one Annex B framed OBU: `leb128(num_bytes_in_obu)` then the OBU header then the payload bytes, where `num_bytes_in_obu == header_size_bytes + payload.len()` (AV2 v1.0.0 Annex B § B.2, `docs/spec/av2/1.0.0/annex-b-length-delimited-bitstream-format.md#s-annex-b-2`). The inverse of one [`crate::annexb`] OBU envelope.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_annexb_obu(
    writer: &mut BitWriter,
    header: &ObuHeader,
    payload: &[u8],
) -> WriteResult<()> {
    if !writer.is_byte_aligned() {
        return Err(WriteError::WriterNotByteAligned);
    }
    check_header_encodable(*header)?;
    let total = obu_total_len(header.header_size_bytes, payload.len())?;
    writer.write_leb128(total)?;
    write_obu_header(writer, header)?;
    writer.write_le(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annexb::parse_annex_b_obus_partial;
    use crate::obu::read_obu_header_from_slice;
    use crate::span::ByteOffset;
    use crate::types::{ObuType, TemporalLayerId};

    fn write_header(header: ObuHeader) -> Vec<u8> {
        let mut w = BitWriter::new();
        write_obu_header(&mut w, &header).unwrap();
        w.into_bytes()
    }

    fn mk_hdr(ext: bool, obu_type: ObuType, tl: u8, el: u8, xl: u8, sz: u8) -> ObuHeader {
        ObuHeader {
            has_header_extension: ext,
            obu_type,
            temporal_layer_id: TemporalLayerId::from_bits(tl),
            embedded_layer_id: EmbeddedLayerId::from_bits(el),
            extended_layer_id: ExtendedLayerId::from_bits(xl),
            header_size_bytes: sz,
        }
    }

    #[test]
    fn obu_header_and_annexb_round_trips() {
        for bytes in [&[0x04u8][..], &[0x99, 0x65], &[0x08], &[0x50]] {
            let h = read_obu_header_from_slice(bytes, ByteOffset::new(0)).unwrap();
            let written = write_header(h);
            assert_eq!(written, bytes);
            assert_eq!(
                read_obu_header_from_slice(&written, ByteOffset::new(0)).unwrap(),
                h
            );
        }
        for type_raw in 0u8..32 {
            for tlayer in 0u8..4 {
                let h = read_obu_header_from_slice(&[(type_raw << 2) | tlayer], ByteOffset::new(0))
                    .unwrap();
                assert_eq!(
                    read_obu_header_from_slice(&write_header(h), ByteOffset::new(0)).unwrap(),
                    h
                );
            }
        }
        for mlayer in 0u8..8 {
            for xlayer in 0u8..32 {
                let byte1 = (mlayer << 5) | xlayer;
                let h = read_obu_header_from_slice(&[0x98, byte1], ByteOffset::new(0)).unwrap();
                let mut ext = BitWriter::new();
                write_obu_header_extension(&mut ext, h.embedded_layer_id, h.extended_layer_id)
                    .unwrap();
                assert_eq!(ext.into_bytes(), [byte1]);
                assert_eq!(
                    read_obu_header_from_slice(&write_header(h), ByteOffset::new(0)).unwrap(),
                    h
                );
            }
        }
        let td = read_obu_header_from_slice(&[0x08], ByteOffset::new(0)).unwrap();
        let seq = read_obu_header_from_slice(&[0x04], ByteOffset::new(0)).unwrap();
        let ext = read_obu_header_from_slice(&[0x99, 0x65], ByteOffset::new(0)).unwrap();
        for (header, payload, expected) in [
            (&td, &[][..], &[0x01u8, 0x08][..]),
            (&seq, &[0xAB][..], &[0x02, 0x04, 0xAB]),
            (&ext, &[][..], &[0x02, 0x99, 0x65]),
        ] {
            let mut w = BitWriter::new();
            write_annexb_obu(&mut w, header, payload).unwrap();
            let bytes = w.into_bytes();
            assert_eq!(bytes, expected);
            let parsed = parse_annex_b_obus_partial(&bytes);
            assert!(parsed.error.is_none() && parsed.obus.len() == 1);
            assert_eq!(
                (parsed.obus[0].header, parsed.obus[0].payload),
                (*header, payload)
            );
        }

        let input = [0x81u8, 0x00, 0x08];
        let parsed = parse_annex_b_obus_partial(&input);
        assert!(parsed.error.is_none() && parsed.obus.len() == 1);
        let (header, payload) = (parsed.obus[0].header, parsed.obus[0].payload.to_vec());
        let mut w = BitWriter::new();
        write_annexb_obu(&mut w, &header, &payload).unwrap();
        let reemitted = w.into_bytes();
        assert_eq!(reemitted, vec![0x01, 0x08]);
        let reparsed = parse_annex_b_obus_partial(&reemitted);
        assert_eq!(
            (reparsed.obus[0].header, reparsed.obus[0].payload),
            (header, payload.as_slice())
        );
    }

    #[test]
    fn rejects_invalid_headers_and_oversize() {
        let bad = mk_hdr(true, ObuType::SequenceHeader, 0, 0, 0, 1);
        let bad_ids = mk_hdr(false, ObuType::SequenceHeader, 0, 0, 5, 1);
        let wide_tl = mk_hdr(false, ObuType::SequenceHeader, 4, 0, 0, 1);
        let wide_xl = mk_hdr(true, ObuType::SequenceHeader, 0, 0, 32, 2);
        let aliased = mk_hdr(false, ObuType::Reserved(1), 0, 0, 0, 1);

        let mut w = BitWriter::new();
        assert!(matches!(
            write_obu_header(&mut w, &bad),
            Err(WriteError::InconsistentHeader {
                flag: true,
                size_bytes: 1
            })
        ));
        assert!(matches!(
            write_obu_header(&mut w, &bad_ids),
            Err(WriteError::NonInferableLayerIds {
                embedded: 0,
                extended: 5
            })
        ));
        assert!(matches!(
            write_annexb_obu(&mut w, &bad, &[0xAB]),
            Err(WriteError::InconsistentHeader { .. })
        ));
        assert!(matches!(
            write_obu_header(&mut w, &wide_tl),
            Err(WriteError::ValueTooWide { .. })
        ));
        assert!(matches!(
            write_annexb_obu(&mut w, &wide_xl, &[]),
            Err(WriteError::ValueTooWide { .. })
        ));
        assert!(matches!(
            write_obu_header(&mut w, &aliased),
            Err(WriteError::NonCanonicalObuType { raw: 1 })
        ));
        assert_eq!(w.bit_len(), 0);
        assert_eq!(obu_total_len(1, 0).unwrap(), 1);
        assert!(matches!(
            obu_total_len(1, u32::MAX as usize),
            Err(WriteError::ObuTooLarge { .. })
        ));

        let td = read_obu_header_from_slice(&[0x08], ByteOffset::new(0)).unwrap();
        let mut unaligned = BitWriter::new();
        unaligned.write_bit(1).unwrap();
        assert!(matches!(
            write_annexb_obu(&mut unaligned, &td, &[]),
            Err(WriteError::WriterNotByteAligned)
        ));
        assert!(matches!(
            write_obu_header(&mut unaligned, &td),
            Err(WriteError::WriterNotByteAligned)
        ));
        assert_eq!(unaligned.bit_len(), 1);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::annexb::parse_annex_b_obus_partial;
    use crate::obu::read_obu_header_from_slice;
    use crate::span::ByteOffset;
    use crate::types::{ObuType, TemporalLayerId};
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn obu_roundtrip_and_never_panic(
            p in (any::<bool>(), 0u8..32, 0u8..4, 0u8..8, 0u8..32),
            raw_fuzz in (any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>(), any::<u8>()),
            payload in proptest::collection::vec(any::<u8>(), 0..64),
        ) {
            let (ext, type_raw, tlayer, mlayer, xlayer) = p;
            let obu_type = ObuType::from_raw(type_raw);
            let (embedded, extended, size) = if ext {
                (mlayer, xlayer, 2)
            } else {
                (0, if obu_type.requires_global_xlayer() { GLOBAL_XLAYER_ID.get() } else { 0 }, 1)
            };
            let header = ObuHeader {
                has_header_extension: ext,
                obu_type,
                temporal_layer_id: TemporalLayerId::from_bits(tlayer),
                embedded_layer_id: EmbeddedLayerId::from_bits(embedded),
                extended_layer_id: ExtendedLayerId::from_bits(extended),
                header_size_bytes: size,
            };
            let mut w = BitWriter::new();
            write_obu_header(&mut w, &header).unwrap();
            prop_assert_eq!(read_obu_header_from_slice(&w.into_bytes(), ByteOffset::new(0)).unwrap(), header);

            let mut wf = BitWriter::new();
            write_annexb_obu(&mut wf, &header, &payload).unwrap();
            let wf_bytes = wf.into_bytes();
            let parsed = parse_annex_b_obus_partial(&wf_bytes);
            prop_assert!(parsed.error.is_none() && parsed.obus.len() == 1);
            prop_assert_eq!((parsed.obus[0].header, parsed.obus[0].payload), (header, payload.as_slice()));

            let (rt, rtl, rml, rxl, rsz) = raw_fuzz;
            let arb = ObuHeader {
                has_header_extension: ext,
                obu_type: ObuType::from_raw(rt & 0x1f),
                temporal_layer_id: TemporalLayerId::from_bits(rtl & 0x03),
                embedded_layer_id: EmbeddedLayerId::from_bits(rml),
                extended_layer_id: ExtendedLayerId::from_bits(rxl),
                header_size_bytes: rsz,
            };
            let _ = write_obu_header(&mut BitWriter::new(), &arb);
            let _ = write_annexb_obu(&mut BitWriter::new(), &arb, &payload);
        }
    }
}
