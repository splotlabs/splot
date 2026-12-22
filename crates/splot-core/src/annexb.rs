// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 Annex B length-delimited bitstream envelope parsing (AV2 Annex B).

use crate::error::{Error, Result};
use crate::leb128::read_leb128_slice;
use crate::obu::{
    ObuHeader, ObuPayload, ParsedObu, PayloadStatus, dispatch_obu_payload, parse_obu_payload,
    read_obu_header_from_slice,
};
use crate::span::ByteOffset;
use crate::syntax::{NoopObserver, SyntaxObserver};
pub_structs! {
    /// One length-delimited OBU from an Annex B bitstream.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ObuEnvelope<'a> {
        /// Position of the first OBU header byte, after the length prefix.
        pub offset: ByteOffset,
        /// OBU length in bytes from the prefix: header and payload.
        pub size: u32,
        /// Parsed OBU header.
        pub header: ObuHeader,
        /// Bytes after the OBU header.
        pub payload: &'a [u8],
    }
    /// Partial Annex B parse result.
    #[derive(Debug)]
    pub struct PartialParse<'a> {
        /// OBUs before the first error.
        pub obus: Vec<ObuEnvelope<'a>>,
        /// Problem that stopped the parse; `None` when the parse reached the end.
        pub error: Option<Error>,
    }
}
impl<'a> ObuEnvelope<'a> {
    /// Absolute byte offset where this OBU's payload begins.
    pub fn payload_offset(&self) -> ByteOffset {
        self.offset
            .saturating_add(u64::from(self.header.header_size_bytes))
    }
    /// Dispatches this OBU's payload according to its parsed `obu_type`.
    ///
    /// # Errors
    /// Returns typed parser errors for implemented payload syntax.
    pub fn payload_status(&self) -> Result<PayloadStatus<'a, ParsedObu>> {
        dispatch_obu_payload(self.header, self.payload, self.payload_offset())
    }
    /// Parses this OBU's payload and keeps the syntax when only the payload end is malformed.
    ///
    /// `first_picture_in_tu` is the `FirstPictureInTU` value of a frame header (AV2 § 5.18.2).
    ///
    /// # Errors
    /// Returns a typed parser or EOF error when the syntax before the payload end is malformed.
    pub fn parse_payload(&self, first_picture_in_tu: Option<bool>) -> Result<ObuPayload<'a>> {
        let (payload, offset) = (self.payload, self.payload_offset());
        parse_obu_payload(
            self.header,
            payload,
            offset,
            first_picture_in_tu,
            &mut NoopObserver,
        )
    }
    /// [`Self::parse_payload`] with syntax events for `observer`.
    ///
    /// A no-op observer uses the code of [`Self::parse_payload`]. Thus the calling crate does not
    /// get its own copy of the parsers.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::parse_payload`].
    pub fn parse_payload_observed<O: SyntaxObserver>(
        &self,
        first_picture_in_tu: Option<bool>,
        observer: &mut O,
    ) -> Result<ObuPayload<'a>> {
        if observer.is_noop() {
            return self.parse_payload(first_picture_in_tu);
        }
        let (payload, offset) = (self.payload, self.payload_offset());
        parse_obu_payload(self.header, payload, offset, first_picture_in_tu, observer)
    }
}
/// Stateful cursor over an AV2 Annex B length-delimited bitstream.
#[derive(Debug, Clone)]
pub struct AnnexBObuCursor<'a> {
    input: &'a [u8],
    base_offset: ByteOffset,
    cursor: usize,
}
impl<'a> AnnexBObuCursor<'a> {
    /// Creates a cursor for `input` starting at `base_offset`.
    pub const fn new(input: &'a [u8], base_offset: ByteOffset) -> Self {
        Self {
            input,
            base_offset,
            cursor: 0,
        }
    }
    /// Absolute offset of the next unread byte, which is also the end of the parsed OBUs.
    pub const fn offset(&self) -> ByteOffset {
        self.base_offset.saturating_add(self.cursor as u64)
    }
    /// Returns whether unread bytes remain.
    pub fn has_remaining(&self) -> bool {
        self.cursor < self.input.len()
    }
    /// Parses the next OBU envelope, or `Ok(None)` at EOF.
    ///
    /// # Errors
    /// Returns the first malformed length prefix, OBU header, or out-of-range size error.
    pub fn next_obu(&mut self) -> Result<Option<ObuEnvelope<'a>>> {
        if !self.has_remaining() {
            return Ok(None);
        }
        let (envelope, next) = parse_one_obu(self.input, self.cursor, self.base_offset)?;
        self.cursor = next;
        Ok(Some(envelope))
    }
}
/// Parses an AV2 Annex B bitstream, retaining OBUs parsed before the first error (Annex B § B.2).
pub fn parse_annex_b_obus_partial(input: &[u8]) -> PartialParse<'_> {
    parse_annex_b_obus_partial_at(input, ByteOffset::new(0))
}
/// Parses an AV2 Annex B bitstream at `base_offset`, retaining OBUs parsed before the first error.
pub fn parse_annex_b_obus_partial_at(input: &[u8], base_offset: ByteOffset) -> PartialParse<'_> {
    let (mut obus, mut cursor) = (Vec::new(), AnnexBObuCursor::new(input, base_offset));
    let error = loop {
        match cursor.next_obu() {
            Ok(Some(e)) => obus.push(e),
            Ok(None) => break None,
            Err(e) => break Some(e),
        }
    };
    PartialParse { obus, error }
}
/// Parses a complete AV2 Annex B length-delimited bitstream into OBU envelopes (§ B.2).
///
/// # Errors
/// Returns the first malformed length prefix, header, or out-of-range size error.
pub fn parse_annex_b_obus(input: &[u8]) -> Result<Vec<ObuEnvelope<'_>>> {
    let partial = parse_annex_b_obus_partial(input);
    match partial.error {
        Some(e) => Err(e),
        None => Ok(partial.obus),
    }
}
fn parse_one_obu(
    input: &[u8],
    cursor: usize,
    base_offset: ByteOffset,
) -> Result<(ObuEnvelope<'_>, usize)> {
    let prefix_offset = base_offset.saturating_add(cursor as u64);
    let prefix = read_leb128_slice(input.get(cursor..).unwrap_or_default(), prefix_offset)?;
    let header_start = cursor.saturating_add(usize::from(prefix.bytes_read));
    let size = prefix.value;
    if size == 0 {
        return Err(Error::ObuSizeOutOfRange {
            offset: prefix_offset,
            size: 0,
        });
    }
    let remaining = input.len().saturating_sub(header_start);
    let header_offset = base_offset.saturating_add(header_start as u64);
    let obu_end = header_start.saturating_add(size as usize);
    let Some(obu_bytes) = (size as usize <= remaining)
        .then(|| input.get(header_start..obu_end))
        .flatten()
    else {
        return Err(Error::ObuPayloadOutOfRange {
            offset: header_offset,
            size,
            remaining,
        });
    };
    let header = read_obu_header_from_slice(obu_bytes, header_offset)?;
    let payload = obu_bytes
        .get(usize::from(header.header_size_bytes)..)
        .unwrap_or(&[]);
    Ok((
        ObuEnvelope {
            offset: header_offset,
            size,
            header,
            payload,
        },
        obu_end,
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::obu::PayloadStatus;
    use crate::types::{GLOBAL_XLAYER_ID, ObuType};
    #[test]
    fn envelope_payload_status_is_opt_in_and_preserves_raw_payload() {
        let obus = parse_annex_b_obus(&[0x02, 0x1C, 0xAB]).unwrap();
        assert_eq!(
            (obus[0].payload, obus[0].payload_offset()),
            (&[0xAB][..], ByteOffset::new(2))
        );
        assert!(matches!(
            obus[0].payload_status().unwrap(),
            PayloadStatus::PrefixParsed {
                feature: "AV2-5.19-TILE-GROUP",
                blocked_on: "active sequence header state",
                ..
            }
        ));
    }
    #[test]
    fn annexb_parsing_partial_and_error_cases() {
        assert!(parse_annex_b_obus(&[]).unwrap().is_empty());
        let td = parse_annex_b_obus(&[0x01, 0x08]).unwrap();
        assert_eq!(
            (
                td.len(),
                td[0].size,
                td[0].offset,
                td[0].header.obu_type,
                td[0].header.extended_layer_id,
                td[0].payload
            ),
            (
                1,
                1,
                ByteOffset::new(1),
                ObuType::TemporalDelimiter,
                GLOBAL_XLAYER_ID,
                &[][..]
            )
        );
        let two = parse_annex_b_obus(&[0x01, 0x08, 0x02, 0x04, 0xAB]).unwrap();
        assert_eq!(
            (
                two.len(),
                two[1].header.obu_type,
                two[1].size,
                two[1].payload
            ),
            (2, ObuType::SequenceHeader, 2, &[0xAB][..])
        );
        assert!(matches!(
            parse_annex_b_obus(&[0x00]),
            Err(Error::ObuSizeOutOfRange { .. })
        ));
        assert!(matches!(
            parse_annex_b_obus(&[0x05, 0x08]),
            Err(Error::ObuPayloadOutOfRange { .. })
        ));
        assert!(matches!(
            parse_annex_b_obus(&[0x80]),
            Err(Error::UnexpectedEof { .. })
        ));
        let partial = parse_annex_b_obus_partial(&[0x02, 0x88, 0x05, 0x05, 0x08]);
        assert!(
            partial.obus.len() == 1
                && partial.obus[0].header.obu_type == ObuType::TemporalDelimiter
                && matches!(partial.error, Some(Error::ObuPayloadOutOfRange { .. }))
        );
        let pa = parse_annex_b_obus_partial_at(&[0x01, 0x08, 0x05, 0x08], ByteOffset::new(100));
        assert!(
            pa.obus.len() == 1
                && pa.obus[0].offset == ByteOffset::new(101)
                && matches!(pa.error, Some(Error::ObuPayloadOutOfRange { offset, size: 5, remaining: 1 }) if offset == ByteOffset::new(103))
        );
        for bad in [&[0x01u8, 0x88, 0x01, 0x08][..], &[0x01, 0x88]] {
            assert!(matches!(
                parse_annex_b_obus(bad),
                Err(Error::UnexpectedEof { .. })
            ));
        }
        let valid = parse_annex_b_obus(&[0x02, 0x88, 0x05]).unwrap();
        assert!(
            valid.len() == 1
                && valid[0].header.has_header_extension
                && valid[0].header.extended_layer_id.get() == 5
        );
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use crate::leb128::read_leb128;
    use crate::obu::read_obu_header;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn parsers_never_panic(data in proptest::collection::vec(any::<u8>(), 0..1024)) {
            let _ = (read_leb128(&data, ByteOffset::new(0)), read_obu_header(&data, ByteOffset::new(0)));
            if let Ok(obus) = parse_annex_b_obus(&data) {
                for obu in &obus { let _ = obu.payload_status(); }
            }
        }
    }
}
