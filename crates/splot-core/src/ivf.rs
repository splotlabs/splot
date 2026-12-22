// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! IVF (`DKIF`) container parsing and writing for Annex B payloads.

use crate::span::ByteOffset;
use core::fmt;
use serde::{Deserialize, Serialize};
use std::io;
/// IVF file signature.
pub const IVF_SIGNATURE: [u8; 4] = *b"DKIF";
/// Size of the baseline IVF header in bytes.
pub const IVF_HEADER_SIZE: u16 = 32;
pub(crate) const IVF_HEADER_SIZE_BYTES: usize = IVF_HEADER_SIZE as usize;
/// Size of each IVF frame header in bytes.
pub const IVF_FRAME_HEADER_SIZE: usize = 12;
pub_structs! {
    /// Parsed IVF file header.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct IvfHeader {
        /// Container version; [`IvfHeader::new`] writes 0.
        pub version: u16,
        /// Bytes before the first frame header, 32 or more.
        pub header_len: u16,
        /// Codec tag, `AV02` for AV2.
        pub fourcc: [u8; 4],
        /// Picture width in pixels.
        pub width: u16,
        /// Picture height in pixels.
        pub height: u16,
        /// Dividend of the timestamp rate: `timebase_denominator / timebase_numerator` units per second.
        pub timebase_denominator: u32,
        /// Divisor of the timestamp rate.
        pub timebase_numerator: u32,
        /// Frame count from the file; the parser does not compare it with the frames.
        pub frame_count: u32,
        /// Last four bytes of the fixed header, not interpreted.
        pub unused: u32,
    }
    /// One IVF frame record and its payload.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct IvfFrame<'a> {
        /// Position in the file, from 0.
        pub index: usize,
        /// Position of the 12-byte frame header.
        pub header_offset: ByteOffset,
        /// Position of the first payload byte.
        pub payload_offset: ByteOffset,
        /// Payload length in bytes from the frame header.
        pub size: u32,
        /// Presentation timestamp in timebase units of the file header.
        pub pts: u64,
        /// Annex B data of the frame.
        pub payload: &'a [u8],
    }
    /// Partial IVF parse result.
    #[derive(Debug)]
    pub struct PartialIvfParse<'a> {
        /// File header; `None` when it did not parse.
        pub header: Option<IvfHeader>,
        /// Frames before the first error.
        pub frames: Vec<IvfFrame<'a>>,
        /// Problems that did not stop the parse.
        pub warnings: Vec<IvfWarning>,
        /// Problem that stopped the parse; `None` when the parse reached the end.
        pub error: Option<IvfError>,
    }
}
impl IvfHeader {
    /// Creates a baseline 32-byte IVF header for writer use.
    pub const fn new(
        fourcc: [u8; 4],
        width: u16,
        height: u16,
        timebase_denominator: u32,
        timebase_numerator: u32,
        frame_count: u32,
    ) -> Self {
        Self {
            version: 0,
            header_len: IVF_HEADER_SIZE,
            fourcc,
            width,
            height,
            timebase_denominator,
            timebase_numerator,
            frame_count,
            unused: 0,
        }
    }
}
/// One step produced by [`IvfFrameCursor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IvfFrameRead<'a> {
    /// Complete IVF frame record and payload.
    Frame(IvfFrame<'a>),
    /// Non-fatal IVF warning encountered after complete frames.
    Warning(IvfWarning),
    /// End of stream.
    End,
}
/// Stateful cursor over IVF frame records after a parsed header.
#[derive(Debug, Clone)]
pub struct IvfFrameCursor<'a> {
    input: &'a [u8],
    cursor: usize,
    frame_index: usize,
}
impl<'a> IvfFrameCursor<'a> {
    /// Creates a cursor positioned after `header`'s declared header length.
    pub fn new(input: &'a [u8], header: IvfHeader) -> Self {
        Self {
            input,
            cursor: usize::from(header.header_len),
            frame_index: 0,
        }
    }
    /// Returns whether unread IVF bytes remain.
    pub fn has_remaining(&self) -> bool {
        self.cursor < self.input.len()
    }
    /// Parses the next IVF frame record, warning, or end marker.
    ///
    /// # Errors
    /// Returns the first structural IVF frame-header or frame-payload error.
    pub fn next_frame_record(&mut self) -> Result<IvfFrameRead<'a>, IvfError> {
        let rest = self.input.get(self.cursor..).unwrap_or_default();
        if rest.is_empty() {
            return Ok(IvfFrameRead::End);
        }
        let Some((header, data)) = rest.split_first_chunk::<IVF_FRAME_HEADER_SIZE>() else {
            let warning = short_frame_header(
                self.frame_index,
                ByteOffset::new(self.input.len() as u64),
                IVF_FRAME_HEADER_SIZE - rest.len(),
            )?;
            self.cursor = self.input.len();
            return Ok(IvfFrameRead::Warning(warning));
        };
        let (size, pts) = decode_frame_header(header);
        let payload = data
            .get(..size as usize)
            .ok_or(IvfError::TruncatedFramePayload {
                frame_index: self.frame_index,
                offset: ByteOffset::new(self.input.len() as u64),
                size,
                remaining: data.len(),
            })?;
        let payload_start = self.cursor + IVF_FRAME_HEADER_SIZE;
        let frame = IvfFrame {
            index: self.frame_index,
            header_offset: ByteOffset::new(self.cursor as u64),
            payload_offset: ByteOffset::new(payload_start as u64),
            size,
            pts,
            payload,
        };
        self.cursor = payload_start + payload.len();
        self.frame_index += 1;
        Ok(IvfFrameRead::Frame(frame))
    }
}
error_enums! {
    /// Errors produced by the IVF container parser.
    #[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
    #[non_exhaustive]
    #[expect(missing_docs, reason = "each variant's error message describes it")]
    pub enum IvfError {
        #[error("truncated IVF header at byte {offset}: needed {needed} more byte(s)")] TruncatedHeader { offset: ByteOffset, needed: usize },
        #[error("invalid IVF signature: expected DKIF, found 0x{:02X}{:02X}{:02X}{:02X}", .signature[0], .signature[1], .signature[2], .signature[3])] InvalidSignature { offset: ByteOffset, signature: [u8; 4] },
        #[error("invalid IVF header length: {header_len} byte(s), expected at least {IVF_HEADER_SIZE}")] InvalidHeaderLength { offset: ByteOffset, header_len: u16 },
        #[error("truncated IVF frame {frame_index} header at byte {offset}: needed {needed} more byte(s)")] TruncatedFrameHeader { frame_index: usize, offset: ByteOffset, needed: usize },
        #[error("truncated IVF frame {frame_index} payload at byte {offset}: declared {size} byte(s), only {remaining} available")] TruncatedFramePayload { frame_index: usize, offset: ByteOffset, size: u32, remaining: usize },
    }
}
impl IvfError {
    /// Stable validator diagnostic rule id.
    pub const fn rule_id(&self) -> &'static str {
        match self {
            Self::TruncatedHeader { .. } => "ivf/truncated-header",
            Self::InvalidSignature { .. } => "ivf/invalid-signature",
            Self::InvalidHeaderLength { .. } => "ivf/invalid-header-length",
            Self::TruncatedFrameHeader { .. } => "ivf/truncated-frame-header",
            Self::TruncatedFramePayload { .. } => "ivf/truncated-frame-payload",
        }
    }
    /// Byte offset carried by this error.
    pub const fn offset(&self) -> ByteOffset {
        match self {
            Self::TruncatedHeader { offset, .. }
            | Self::InvalidSignature { offset, .. }
            | Self::InvalidHeaderLength { offset, .. }
            | Self::TruncatedFrameHeader { offset, .. }
            | Self::TruncatedFramePayload { offset, .. } => *offset,
        }
    }
}
pub_enums! {
    /// Non-fatal warnings produced by the IVF container parser.
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum IvfWarning {
        /// The file ends in the middle of a 12-byte frame header.
        TrailingPartialFrameHeader {
            /// Index that the incomplete frame would have.
            frame_index: usize,
            /// Position of the end of the file.
            offset: ByteOffset,
            /// Bytes that are missing from the frame header.
            needed: usize,
        },
    }
}
impl IvfWarning {
    /// Stable validator diagnostic rule id.
    pub const fn rule_id(&self) -> &'static str {
        match self {
            Self::TrailingPartialFrameHeader { .. } => "ivf/trailing-partial-frame-header",
        }
    }
    /// Byte offset carried by this warning.
    pub const fn offset(&self) -> ByteOffset {
        match self {
            Self::TrailingPartialFrameHeader { offset, .. } => *offset,
        }
    }
}
impl fmt::Display for IvfWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self::TrailingPartialFrameHeader {
            frame_index,
            offset,
            needed,
        } = self;
        write!(
            f,
            "trailing partial IVF frame {frame_index} header at byte {offset}: needed {needed} more byte(s); treating EOF as end-of-stream"
        )
    }
}
/// Returns `true` when `input` starts with the IVF `DKIF` signature.
pub fn is_ivf(input: &[u8]) -> bool {
    input.starts_with(&IVF_SIGNATURE)
}
/// Parses a complete IVF header.
///
/// # Errors
/// Returns [`IvfError`] for truncated header, bad signature, or header length < 32.
pub fn parse_ivf_header(input: &[u8]) -> Result<IvfHeader, IvfError> {
    let wire = input
        .first_chunk::<IVF_HEADER_SIZE_BYTES>()
        .ok_or(IvfError::TruncatedHeader {
            offset: ByteOffset::new(input.len() as u64),
            needed: IVF_HEADER_SIZE_BYTES.saturating_sub(input.len()),
        })?;
    let u16_at = |at: usize| u16::from_le_bytes([wire[at], wire[at + 1]]);
    let u32_at =
        |at: usize| u32::from_le_bytes([wire[at], wire[at + 1], wire[at + 2], wire[at + 3]]);
    let magic = u32_at(0).to_le_bytes();
    if magic != IVF_SIGNATURE {
        return Err(IvfError::InvalidSignature {
            offset: ByteOffset::new(0),
            signature: magic,
        });
    }
    let header_len = declared_header_len(wire);
    if header_len < IVF_HEADER_SIZE {
        return Err(IvfError::InvalidHeaderLength {
            offset: ByteOffset::new(6),
            header_len,
        });
    }
    if input.len() < usize::from(header_len) {
        return Err(IvfError::TruncatedHeader {
            offset: ByteOffset::new(input.len() as u64),
            needed: usize::from(header_len).saturating_sub(input.len()),
        });
    }
    Ok(IvfHeader {
        version: u16_at(4),
        header_len,
        fourcc: u32_at(8).to_le_bytes(),
        width: u16_at(12),
        height: u16_at(14),
        timebase_denominator: u32_at(16),
        timebase_numerator: u32_at(20),
        frame_count: u32_at(24),
        unused: u32_at(28),
    })
}
/// Parses an IVF stream, retaining frames parsed before the first error.
pub fn parse_ivf_partial(input: &[u8]) -> PartialIvfParse<'_> {
    let mut parsed = PartialIvfParse {
        header: None,
        frames: Vec::new(),
        warnings: Vec::new(),
        error: None,
    };
    let header = match parse_ivf_header(input) {
        Ok(h) => h,
        Err(e) => {
            parsed.error = Some(e);
            return parsed;
        }
    };
    parsed.header = Some(header);
    let mut cursor = IvfFrameCursor::new(input, header);
    loop {
        match cursor.next_frame_record() {
            Ok(IvfFrameRead::Frame(f)) => parsed.frames.push(f),
            Ok(IvfFrameRead::Warning(w)) => parsed.warnings.push(w),
            Ok(IvfFrameRead::End) => break,
            Err(e) => {
                parsed.error = Some(e);
                break;
            }
        }
    }
    parsed
}
/// Writes an IVF header.
///
/// # Errors
/// Returns I/O errors or `InvalidInput` if `header.header_len < 32`.
pub fn write_ivf_header<W: io::Write + ?Sized>(
    writer: &mut W,
    header: &IvfHeader,
) -> io::Result<()> {
    if header.header_len < IVF_HEADER_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IVF header length must be at least 32 bytes",
        ));
    }
    let mut wire = [0u8; IVF_HEADER_SIZE_BYTES];
    wire[0..4].copy_from_slice(&IVF_SIGNATURE);
    wire[4..6].copy_from_slice(&header.version.to_le_bytes());
    wire[6..8].copy_from_slice(&header.header_len.to_le_bytes());
    wire[8..12].copy_from_slice(&header.fourcc);
    wire[12..14].copy_from_slice(&header.width.to_le_bytes());
    wire[14..16].copy_from_slice(&header.height.to_le_bytes());
    wire[16..20].copy_from_slice(&header.timebase_denominator.to_le_bytes());
    wire[20..24].copy_from_slice(&header.timebase_numerator.to_le_bytes());
    wire[24..28].copy_from_slice(&header.frame_count.to_le_bytes());
    wire[28..32].copy_from_slice(&header.unused.to_le_bytes());
    writer.write_all(&wire)?;
    let mut extra = usize::from(header.header_len.saturating_sub(IVF_HEADER_SIZE));
    let zeros = [0u8; 64];
    while extra > 0 {
        let chunk = extra.min(zeros.len());
        writer.write_all(&zeros[..chunk])?;
        extra -= chunk;
    }
    Ok(())
}
/// Writes one IVF frame record and payload.
///
/// # Errors
/// Returns I/O errors or `InvalidInput` if `payload.len() > u32::MAX`.
pub fn write_ivf_frame<W: io::Write + ?Sized>(
    writer: &mut W,
    pts: u64,
    payload: &[u8],
) -> io::Result<()> {
    let size = u32::try_from(payload.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "IVF frame payload length exceeds u32::MAX",
        )
    })?;
    let mut header = [0u8; IVF_FRAME_HEADER_SIZE];
    header[0..4].copy_from_slice(&size.to_le_bytes());
    header[4..12].copy_from_slice(&pts.to_le_bytes());
    writer.write_all(&header)?;
    writer.write_all(payload)
}
pub(crate) const fn declared_header_len(wire: &[u8; IVF_HEADER_SIZE_BYTES]) -> u16 {
    u16::from_le_bytes([wire[6], wire[7]])
}
pub(crate) fn decode_frame_header(header: &[u8; IVF_FRAME_HEADER_SIZE]) -> (u32, u64) {
    let [s0, s1, s2, s3, pts @ ..] = *header;
    (
        u32::from_le_bytes([s0, s1, s2, s3]),
        u64::from_le_bytes(pts),
    )
}
pub(crate) fn short_frame_header(
    frame_index: usize,
    offset: ByteOffset,
    needed: usize,
) -> Result<IvfWarning, IvfError> {
    if frame_index > 0 {
        Ok(IvfWarning::TrailingPartialFrameHeader {
            frame_index,
            offset,
            needed,
        })
    } else {
        Err(IvfError::TruncatedFrameHeader {
            frame_index,
            offset,
            needed,
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ivf_header_frames_warnings_and_errors() {
        let mut hdr_bytes = Vec::new();
        write_ivf_header(
            &mut hdr_bytes,
            &IvfHeader::new(*b"AV02", 1920, 1080, 24, 1, 1),
        )
        .unwrap();
        let h = parse_ivf_header(&hdr_bytes).unwrap();
        assert_eq!(
            (
                h.version,
                h.header_len,
                h.fourcc,
                h.width,
                h.height,
                h.timebase_denominator,
                h.timebase_numerator,
                h.frame_count
            ),
            (0, IVF_HEADER_SIZE, *b"AV02", 1920, 1080, 24, 1, 1)
        );
        let mut bad_sig = hdr_bytes.clone();
        bad_sig[0..4].copy_from_slice(b"FIKD");
        assert!(
            matches!(parse_ivf_header(&bad_sig), Err(IvfError::InvalidSignature { signature, .. }) if signature == *b"FIKD")
        );
        assert!(
            matches!(parse_ivf_header(&hdr_bytes[..20]), Err(IvfError::TruncatedHeader { offset, needed: 12 }) if offset == ByteOffset::new(20))
        );
        let mut short_len = hdr_bytes.clone();
        short_len[6..8].copy_from_slice(&31u16.to_le_bytes());
        assert!(
            matches!(parse_ivf_header(&short_len), Err(IvfError::InvalidHeaderLength { offset, header_len: 31 }) if offset == ByteOffset::new(6))
        );
        let mut bytes = hdr_bytes.clone();
        write_ivf_frame(&mut bytes, 7, &[0x01, 0x08]).unwrap();
        let p = parse_ivf_partial(&bytes);
        assert!(p.error.is_none() && p.warnings.is_empty() && p.frames.len() == 1);
        let f = p.frames[0];
        assert_eq!(
            (
                f.index,
                f.header_offset,
                f.payload_offset,
                f.size,
                f.pts,
                f.payload
            ),
            (
                0,
                ByteOffset::new(32),
                ByteOffset::new(44),
                2,
                7,
                &[0x01u8, 0x08][..]
            )
        );
        let mut warn = hdr_bytes.clone();
        write_ivf_frame(&mut warn, 0, &[0x01, 0x08]).unwrap();
        warn.extend_from_slice(&[0x05, 0x00]);
        let pw = parse_ivf_partial(&warn);
        assert!(
            pw.frames.len() == 1
                && pw.error.is_none()
                && pw.warnings
                    == vec![IvfWarning::TrailingPartialFrameHeader {
                        frame_index: 1,
                        offset: ByteOffset::new(warn.len() as u64),
                        needed: 10
                    }]
        );
        let mut cb = hdr_bytes.clone();
        write_ivf_frame(&mut cb, 0, &[]).unwrap();
        cb.push(5);
        let mut cur = IvfFrameCursor::new(&cb, parse_ivf_header(&cb).unwrap());
        assert!(
            matches!(cur.next_frame_record(), Ok(IvfFrameRead::Frame(_))) && cur.has_remaining()
        );
        assert!(
            matches!(cur.next_frame_record(), Ok(IvfFrameRead::Warning(_))) && !cur.has_remaining()
        );
        assert_eq!(cur.next_frame_record(), Ok(IvfFrameRead::End));
        let mut ti = hdr_bytes.clone();
        ti.extend_from_slice(&[0x05, 0x00]);
        let pt = parse_ivf_partial(&ti);
        assert!(
            pt.frames.is_empty()
                && pt.warnings.is_empty()
                && matches!(pt.error, Some(IvfError::TruncatedFrameHeader { frame_index: 0, offset, needed: 10 }) if offset == ByteOffset::new(ti.len() as u64))
        );
        let mut retry = IvfFrameCursor::new(&ti, parse_ivf_header(&ti).unwrap());
        let first = retry.next_frame_record();
        assert!(
            first == retry.next_frame_record()
                && matches!(
                    first,
                    Err(IvfError::TruncatedFrameHeader {
                        frame_index: 0,
                        needed: 10,
                        ..
                    })
                )
        );
        let mut tp = hdr_bytes;
        write_ivf_frame(&mut tp, 0, &[0x01, 0x08]).unwrap();
        tp.extend_from_slice(&5u32.to_le_bytes());
        tp.extend_from_slice(&3u64.to_le_bytes());
        tp.extend_from_slice(&[0x01, 0x08]);
        let pp = parse_ivf_partial(&tp);
        assert!(
            pp.frames.len() == 1
                && matches!(pp.error, Some(IvfError::TruncatedFramePayload { frame_index: 1, offset, size: 5, remaining: 2 }) if offset == ByteOffset::new(tp.len() as u64))
        );
        let (mut rt, hdr) = (Vec::new(), IvfHeader::new(*b"AV02", 16, 16, 30, 1, 1));
        write_ivf_header(&mut rt, &hdr).unwrap();
        write_ivf_frame(&mut rt, 9, &[0x01, 0x08]).unwrap();
        let prt = parse_ivf_partial(&rt);
        assert_eq!(
            (prt.header, prt.frames[0].pts, prt.frames[0].payload),
            (Some(hdr), 9, &[0x01u8, 0x08][..])
        );
        for len in 0..IVF_HEADER_SIZE {
            let z = vec![0; usize::from(len)];
            let _ = (parse_ivf_header(&z), parse_ivf_partial(&z));
        }
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn ivf_parsers_never_panic(data in proptest::collection::vec(any::<u8>(), 0..2048)) {
            let _ = (parse_ivf_header(&data), parse_ivf_partial(&data));
        }
    }
}
