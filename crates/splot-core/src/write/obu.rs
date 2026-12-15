// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 OBU-header (§ 5.2.2) and Annex B (§ B.2) framing writers.

use crate::obu::ObuHeader;
use crate::types::{EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};
/// Writes an OBU header (AV2 § 5.2.2) without an Annex B size prefix.
///
/// # Errors
/// Returns [`WriteError`] if the writer is unaligned or `header` is non-canonical.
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
/// Writes the one-byte OBU header extension (`obu_mlayer_id` f(3), `obu_xlayer_id` f(5); § 5.2.2).
///
/// # Errors
/// Returns [`WriteError`] if unaligned or either layer id exceeds its bit width.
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
/// Writes one Annex B framed OBU (`leb128(size) + header + payload`; § B.2).
///
/// # Errors
/// Returns [`WriteError`] if unaligned, non-canonical, or total size exceeds `u32`.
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
    fn write_hdr(h: ObuHeader) -> Vec<u8> {
        let mut w = BitWriter::new();
        write_obu_header(&mut w, &h).unwrap();
        w.into_bytes()
    }
    fn mk_hdr(ext: bool, obu_type: ObuType, tl: u8, el: u8, xl: u8, sz: u8) -> ObuHeader {
        ObuHeader {
            has_header_extension: ext,
            obu_type,
            header_size_bytes: sz,
            temporal_layer_id: TemporalLayerId::from_bits(tl),
            embedded_layer_id: EmbeddedLayerId::from_bits(el),
            extended_layer_id: ExtendedLayerId::from_bits(xl),
        }
    }
    #[test]
    fn obu_header_and_annexb_round_trips() {
        for bytes in [&[0x04u8][..], &[0x99, 0x65], &[0x08], &[0x50]] {
            let h = read_obu_header_from_slice(bytes, ByteOffset::new(0)).unwrap();
            let written = write_hdr(h);
            assert!(
                written == bytes
                    && read_obu_header_from_slice(&written, ByteOffset::new(0)).unwrap() == h
            );
        }
        for raw in 0u8..32 {
            for tl in 0u8..4 {
                let h = read_obu_header_from_slice(&[(raw << 2) | tl], ByteOffset::new(0)).unwrap();
                assert_eq!(
                    read_obu_header_from_slice(&write_hdr(h), ByteOffset::new(0)).unwrap(),
                    h
                );
            }
        }
        for ml in 0u8..8 {
            for xl in 0u8..32 {
                let b1 = (ml << 5) | xl;
                let h = read_obu_header_from_slice(&[0x98, b1], ByteOffset::new(0)).unwrap();
                let mut ext = BitWriter::new();
                write_obu_header_extension(&mut ext, h.embedded_layer_id, h.extended_layer_id)
                    .unwrap();
                assert!(
                    ext.into_bytes() == [b1]
                        && read_obu_header_from_slice(&write_hdr(h), ByteOffset::new(0)).unwrap()
                            == h
                );
            }
        }
        for (raw_h, payload, expected) in [
            (&[0x08u8][..], &[][..], &[0x01u8, 0x08][..]),
            (&[0x04], &[0xAB][..], &[0x02, 0x04, 0xAB]),
            (&[0x99, 0x65], &[][..], &[0x02, 0x99, 0x65]),
        ] {
            let h = read_obu_header_from_slice(raw_h, ByteOffset::new(0)).unwrap();
            let mut w = BitWriter::new();
            write_annexb_obu(&mut w, &h, payload).unwrap();
            let bytes = w.into_bytes();
            assert_eq!(bytes, expected);
            let p = parse_annex_b_obus_partial(&bytes);
            assert!(
                p.error.is_none()
                    && p.obus.len() == 1
                    && (p.obus[0].header, p.obus[0].payload) == (h, payload)
            );
        }
        let p = parse_annex_b_obus_partial(&[0x81, 0x00, 0x08]);
        let (h, pl) = (p.obus[0].header, p.obus[0].payload.to_vec());
        let mut w = BitWriter::new();
        write_annexb_obu(&mut w, &h, &pl).unwrap();
        let re = w.into_bytes();
        assert_eq!(re, vec![0x01, 0x08]);
        let rp = parse_annex_b_obus_partial(&re);
        assert_eq!((rp.obus[0].header, rp.obus[0].payload), (h, pl.as_slice()));
    }
    #[test]
    fn rejects_invalid_headers_and_oversize() {
        let mut w = BitWriter::new();
        let bad = mk_hdr(true, ObuType::SequenceHeader, 0, 0, 0, 1);
        assert!(matches!(
            write_obu_header(&mut w, &bad),
            Err(WriteError::InconsistentHeader {
                flag: true,
                size_bytes: 1
            })
        ));
        assert!(matches!(
            write_obu_header(&mut w, &mk_hdr(false, ObuType::SequenceHeader, 0, 0, 5, 1)),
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
            write_obu_header(&mut w, &mk_hdr(false, ObuType::SequenceHeader, 4, 0, 0, 1)),
            Err(WriteError::ValueTooWide { .. })
        ));
        assert!(matches!(
            write_annexb_obu(
                &mut w,
                &mk_hdr(true, ObuType::SequenceHeader, 0, 0, 32, 2),
                &[]
            ),
            Err(WriteError::ValueTooWide { .. })
        ));
        assert!(matches!(
            write_obu_header(&mut w, &mk_hdr(false, ObuType::Reserved(1), 0, 0, 0, 1)),
            Err(WriteError::NonCanonicalObuType { raw: 1 })
        ));
        assert!(w.bit_len() == 0 && obu_total_len(1, 0).unwrap() == 1);
        assert!(matches!(
            obu_total_len(1, u32::MAX as usize),
            Err(WriteError::ObuTooLarge { .. })
        ));
        let td = read_obu_header_from_slice(&[0x08], ByteOffset::new(0)).unwrap();
        let mut u = BitWriter::new();
        u.write_bit(1).unwrap();
        assert!(matches!(
            write_annexb_obu(&mut u, &td, &[]),
            Err(WriteError::WriterNotByteAligned)
        ));
        assert!(matches!(
            write_obu_header(&mut u, &td),
            Err(WriteError::WriterNotByteAligned)
        ));
        assert_eq!(u.bit_len(), 1);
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
            let ((ext, raw, tl, ml, xl), (rt, rtl, rml, rxl, rsz)) = (p, raw_fuzz);
            let obu_type = ObuType::from_raw(raw);
            let (el, xid, sz) = if ext { (ml, xl, 2) } else { (0, if obu_type.requires_global_xlayer() { GLOBAL_XLAYER_ID.get() } else { 0 }, 1) };
            let h = ObuHeader {
                has_header_extension: ext, obu_type, header_size_bytes: sz,
                temporal_layer_id: TemporalLayerId::from_bits(tl),
                embedded_layer_id: EmbeddedLayerId::from_bits(el),
                extended_layer_id: ExtendedLayerId::from_bits(xid),
            };
            let mut w = BitWriter::new();
            write_obu_header(&mut w, &h).unwrap();
            prop_assert_eq!(read_obu_header_from_slice(&w.into_bytes(), ByteOffset::new(0)).unwrap(), h);
            let mut wf = BitWriter::new();
            write_annexb_obu(&mut wf, &h, &payload).unwrap();
            let bytes = wf.into_bytes();
            let p = parse_annex_b_obus_partial(&bytes);
            prop_assert!(p.error.is_none() && p.obus.len() == 1 && (p.obus[0].header, p.obus[0].payload) == (h, payload.as_slice()));
            let arb = ObuHeader {
                has_header_extension: ext, obu_type: ObuType::from_raw(rt & 0x1f), header_size_bytes: rsz,
                temporal_layer_id: TemporalLayerId::from_bits(rtl & 0x03),
                embedded_layer_id: EmbeddedLayerId::from_bits(rml),
                extended_layer_id: ExtendedLayerId::from_bits(rxl),
            };
            let _ = (write_obu_header(&mut BitWriter::new(), &arb), write_annexb_obu(&mut BitWriter::new(), &arb, &payload));
        }
    }
}
