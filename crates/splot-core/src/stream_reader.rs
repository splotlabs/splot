// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Forward-only, `Read`-based temporal-unit demuxer (`INFRA-STREAMING-TU-READER`).

use crate::annexb::AnnexBObuCursor;
use crate::ivf::{
    IVF_FRAME_HEADER_SIZE, IVF_HEADER_SIZE_BYTES, IVF_SIGNATURE, IvfError, IvfHeader, IvfWarning,
    declared_header_len, decode_frame_header, parse_ivf_header, short_frame_header,
};
use crate::leb128::read_leb128;
use crate::span::ByteOffset;
use crate::stream::BitstreamFormat;
use crate::types::ObuType;
use std::io::{self, Read, Seek, SeekFrom};
/// Default per-unit byte cap (256 MiB).
pub const DEFAULT_MAX_UNIT_BYTES: usize = 256 * 1024 * 1024;
const READ_CHUNK_BYTES: usize = 64 * 1024;
/// One framed unit borrowed from the reader's reused buffer.
#[derive(Debug)]
pub enum StreamUnit<'a> {
    /// One Annex B OBU's bytes (`[leb128 length ++ OBU]`).
    AnnexBObu {
        /// Absolute offset of this OBU's length prefix.
        offset: ByteOffset,
        /// `[leb128 length ++ OBU]` bytes.
        bytes: &'a [u8],
    },
    /// One IVF frame payload.
    IvfFrame {
        /// Zero-based IVF frame index.
        index: usize,
        /// Presentation timestamp from the IVF frame header.
        pts: u64,
        /// Absolute offset of the frame payload.
        payload_offset: ByteOffset,
        /// Frame payload bytes (Annex B OBUs).
        payload: &'a [u8],
    },
    /// Non-fatal IVF container warning surfaced after the last complete frame.
    IvfWarning(IvfWarning),
}
/// Where one temporal unit starts in the stream, for [`TemporalUnitReader::seek`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitPosition {
    offset: u64,
    index: usize,
}
pub_structs! {
    /// One whole temporal unit borrowed from the reader.
    #[derive(Debug)]
    pub struct TemporalUnit<'a> {
        /// Position in the stream, from 0; an IVF file counts frames.
        pub index: usize,
        /// Timestamp from the IVF frame header; `None` for Annex B input.
        pub pts: Option<u64>,
        /// Position of the first byte of `bytes` in the stream.
        pub offset: ByteOffset,
        /// Annex B data of the unit, with the length prefixes.
        pub bytes: &'a [u8],
    }
}
impl TemporalUnit<'_> {
    /// Where the unit starts for [`TemporalUnitReader::seek`].
    pub const fn position(&self) -> UnitPosition {
        let hdr = if self.pts.is_some() {
            IVF_FRAME_HEADER_SIZE as u64
        } else {
            0
        };
        UnitPosition {
            offset: self.offset.get() - hdr,
            index: self.index,
        }
    }
}
/// Whether `unit` opens with a temporal delimiter and a sequence header before a key/RAS frame.
pub fn is_random_access_point(unit: &[u8]) -> bool {
    let mut obus = AnnexBObuCursor::new(unit, ByteOffset::new(0));
    let (mut sequence, mut first) = (false, true);
    while let Ok(Some(obu)) = obus.next_obu() {
        let k = obu.header.obu_type;
        if core::mem::take(&mut first) && k != ObuType::TemporalDelimiter {
            return false;
        }
        if k == ObuType::SequenceHeader {
            sequence = true;
        } else if k.is_tile_group() || k.is_sef() || k.is_tip_frame() || k == ObuType::BridgeFrame {
            return sequence
                && matches!(
                    k,
                    ObuType::ClosedLoopKey | ObuType::OpenLoopKey | ObuType::RasFrame
                );
        }
    }
    false
}
/// An error that aborts streaming.
#[derive(Debug, thiserror::Error)]
pub enum ReaderError {
    /// Non-EOF I/O error from the underlying reader.
    #[error("input read error: {0}")]
    Io(#[source] io::Error),
    /// Declared unit size exceeded the configured per-unit byte cap.
    #[error(
        "temporal unit at byte {offset} declares {declared} byte(s), exceeding the {cap}-byte cap"
    )]
    UnitTooLarge {
        /// Absolute offset of the offending unit.
        offset: ByteOffset,
        /// Declared unit size in bytes.
        declared: u64,
        /// Configured cap.
        cap: usize,
    },
    /// Terminal IVF container structural error.
    #[error(transparent)]
    Ivf(IvfError),
}
/// Forward-only, `Read`-based temporal-unit demuxer.
#[derive(Debug)]
pub struct TemporalUnitReader<R: Read> {
    inner: R,
    buf: Vec<u8>,
    pending: [u8; 4],
    pending_len: usize,
    pending_pos: usize,
    pos: u64,
    cap: usize,
    format: Option<BitstreamFormat>,
    ivf_header: Option<IvfHeader>,
    frame_index: usize,
    last_ivf_payload_valid: bool,
    done: bool,
    unit: Vec<u8>,
    unit_offset: u64,
    carried: bool,
    warning: Option<IvfWarning>,
}
impl<R: Read> TemporalUnitReader<R> {
    /// Creates a reader with [`DEFAULT_MAX_UNIT_BYTES`].
    pub fn new(inner: R) -> Self {
        Self::with_max_unit_bytes(inner, DEFAULT_MAX_UNIT_BYTES)
    }
    /// Creates a reader with an explicit per-unit byte cap.
    pub fn with_max_unit_bytes(inner: R, cap: usize) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            pending: [0; 4],
            pending_len: 0,
            pending_pos: 0,
            pos: 0,
            cap,
            format: None,
            ivf_header: None,
            frame_index: 0,
            last_ivf_payload_valid: false,
            done: false,
            unit: Vec::new(),
            unit_offset: 0,
            carried: false,
            warning: None,
        }
    }
    #[cfg(test)]
    fn buf_capacity(&self) -> usize {
        self.buf.capacity()
    }
    /// The IVF file header, available after the first IVF unit is read.
    pub const fn ivf_header(&self) -> Option<IvfHeader> {
        self.ivf_header
    }
    /// Borrows the most recent IVF payload that the reader still owns.
    pub fn last_ivf_payload(&self) -> Option<&[u8]> {
        self.last_ivf_payload_valid.then_some(self.buf.as_slice())
    }
    /// Borrows the underlying reader.
    pub const fn get_ref(&self) -> &R {
        &self.inner
    }
    /// The IVF container warning that ended [`Self::next_temporal_unit`].
    pub const fn ivf_warning(&self) -> Option<&IvfWarning> {
        self.warning.as_ref()
    }
    /// Reads the next framed unit, or `Ok(None)` at clean end of stream.
    ///
    /// # Errors
    /// Returns [`ReaderError`] for I/O, over-cap unit, or terminal IVF container errors.
    pub fn next_unit(&mut self) -> Result<Option<StreamUnit<'_>>, ReaderError> {
        self.last_ivf_payload_valid = false;
        if self.done {
            return Ok(None);
        }
        match self.detect_format()? {
            BitstreamFormat::AnnexB => self.next_annexb_unit(),
            BitstreamFormat::Ivf => self.next_ivf_unit(),
        }
    }
    /// Reads the next whole temporal unit, or `Ok(None)` at end of stream.
    /// Reserved OBUs before the first delimiter belong to its unit (AV2 § 6.3).
    ///
    /// # Errors
    /// Returns [`ReaderError`] on I/O, cap overflow, or terminal IVF container error.
    pub fn next_temporal_unit(&mut self) -> Result<Option<TemporalUnit<'_>>, ReaderError> {
        self.read_temporal_unit(|storage| storage.as_slice())
    }
    /// Reads a temporal unit and swaps its storage into `destination`.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::next_temporal_unit`].
    pub fn next_temporal_unit_into<'a>(
        &mut self,
        destination: &'a mut Vec<u8>,
    ) -> Result<Option<TemporalUnit<'a>>, ReaderError> {
        let unit = self.read_temporal_unit(move |storage| {
            core::mem::swap(storage, destination);
            destination.as_slice()
        });
        self.last_ivf_payload_valid = false;
        unit
    }
    /// Appends `len` bytes of a raw stream, or fewer at its end, and returns their number. `None`
    /// is an IVF file. Do not mix this with the unit methods: they can keep bytes of the next unit.
    ///
    /// # Errors
    /// Returns [`ReaderError::Io`].
    pub fn read_raw_into(
        &mut self,
        destination: &mut Vec<u8>,
        len: usize,
    ) -> Result<Option<usize>, ReaderError> {
        if self.detect_format()? == BitstreamFormat::Ivf {
            return Ok(None);
        }
        core::mem::swap(&mut self.buf, destination);
        let read = self.read_into_buf(len);
        core::mem::swap(&mut self.buf, destination);
        read.map(Some)
    }
    fn check_cap(&mut self, offset: u64, declared: u64) -> Result<(), ReaderError> {
        if declared > self.cap as u64 {
            self.done = true;
            return Err(ReaderError::UnitTooLarge {
                offset: ByteOffset::new(offset),
                declared,
                cap: self.cap,
            });
        }
        Ok(())
    }
    fn read_temporal_unit<'reader, 'bytes>(
        &'reader mut self,
        view: impl FnOnce(&'reader mut Vec<u8>) -> &'bytes [u8],
    ) -> Result<Option<TemporalUnit<'bytes>>, ReaderError> {
        if self.detect_format()? == BitstreamFormat::Ivf {
            let (index, pts, offset) = match self.next_unit()? {
                Some(StreamUnit::IvfFrame {
                    index,
                    pts,
                    payload_offset,
                    ..
                }) => (index, pts, payload_offset),
                Some(StreamUnit::IvfWarning(w)) => {
                    self.warning = Some(w);
                    return Ok(None);
                }
                _ => return Ok(None),
            };
            return Ok(Some(TemporalUnit {
                index,
                pts: Some(pts),
                offset,
                bytes: view(&mut self.buf),
            }));
        }
        self.unit.clear();
        let mut started = core::mem::take(&mut self.carried);
        if started {
            self.unit.extend_from_slice(&self.buf);
        }
        while let Some(StreamUnit::AnnexBObu { offset, bytes }) = self.next_unit()? {
            let obu_type = AnnexBObuCursor::new(bytes, offset)
                .next_obu()
                .ok()
                .flatten()
                .map(|obu| obu.header.obu_type);
            if started && obu_type == Some(ObuType::TemporalDelimiter) {
                self.carried = true;
                break;
            }
            started |= !obu_type.is_some_and(ObuType::is_reserved);
            if self.unit.is_empty() {
                self.unit_offset = offset.get();
            }
            self.check_cap(
                self.unit_offset,
                self.unit.len() as u64 + self.buf.len() as u64,
            )?;
            self.unit.extend_from_slice(&self.buf);
        }
        if self.unit.is_empty() {
            return Ok(None);
        }
        let offset = ByteOffset::new(self.unit_offset);
        if self.carried {
            self.unit_offset = self.pos - self.buf.len() as u64;
        }
        self.frame_index += 1;
        Ok(Some(TemporalUnit {
            index: self.frame_index - 1,
            pts: None,
            offset,
            bytes: view(&mut self.unit),
        }))
    }
    fn detect_format(&mut self) -> Result<BitstreamFormat, ReaderError> {
        if let Some(format) = self.format {
            return Ok(format);
        }
        while self.pending_len < IVF_SIGNATURE.len() {
            match self.inner.read(&mut self.pending[self.pending_len..]) {
                Ok(0) => break,
                Ok(n) => self.pending_len += n,
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(ReaderError::Io(e)),
            }
        }
        let format = if self.pending[..self.pending_len] == IVF_SIGNATURE {
            BitstreamFormat::Ivf
        } else {
            BitstreamFormat::AnnexB
        };
        self.format = Some(format);
        Ok(format)
    }
    fn read_into_buf(&mut self, want: usize) -> Result<usize, ReaderError> {
        let mut got = 0;
        let take = (self.pending_len - self.pending_pos).min(want);
        if take > 0 {
            self.buf
                .extend_from_slice(&self.pending[self.pending_pos..self.pending_pos + take]);
            self.pending_pos += take;
            self.pos += take as u64;
            got += take;
        }
        let mut filled = self.buf.len();
        while got < want {
            if filled == self.buf.len() {
                self.buf
                    .resize(filled + (want - got).min(READ_CHUNK_BYTES), 0);
            }
            match self.inner.read(&mut self.buf[filled..]) {
                Ok(0) => {
                    self.buf.truncate(filled);
                    break;
                }
                Ok(n) => {
                    filled += n;
                    self.pos += n as u64;
                    got += n;
                }
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.buf.truncate(filled);
                    return Err(ReaderError::Io(e));
                }
            }
        }
        Ok(got)
    }
    fn next_annexb_unit(&mut self) -> Result<Option<StreamUnit<'_>>, ReaderError> {
        self.buf.clear();
        let unit_offset = self.pos;
        loop {
            if self.read_into_buf(1)? == 0 {
                self.done = true;
                return Ok((!self.buf.is_empty()).then_some(StreamUnit::AnnexBObu {
                    offset: ByteOffset::new(unit_offset),
                    bytes: &self.buf,
                }));
            }
            if self.buf.len() == 8 || self.buf.last().is_some_and(|byte| byte & 0x80 == 0) {
                break;
            }
        }
        let Ok(leb) = read_leb128(&self.buf, ByteOffset::new(0)) else {
            self.done = true;
            return Ok(Some(StreamUnit::AnnexBObu {
                offset: ByteOffset::new(unit_offset),
                bytes: &self.buf,
            }));
        };
        let size = u64::from(leb.value);
        self.check_cap(unit_offset, size)?;
        if self.read_into_buf(size as usize)? < size as usize {
            self.done = true;
        }
        Ok(Some(StreamUnit::AnnexBObu {
            offset: ByteOffset::new(unit_offset),
            bytes: &self.buf,
        }))
    }
    fn read_ivf_header(&mut self) -> Result<(), ReaderError> {
        if self.ivf_header.is_some() {
            return Ok(());
        }
        self.buf.clear();
        self.read_into_buf(IVF_HEADER_SIZE_BYTES)?;
        if let Some(wire) = self.buf.first_chunk::<IVF_HEADER_SIZE_BYTES>() {
            let header_len = usize::from(declared_header_len(wire));
            if header_len > IVF_HEADER_SIZE_BYTES {
                self.read_into_buf(header_len - IVF_HEADER_SIZE_BYTES)?;
            }
        }
        match parse_ivf_header(&self.buf) {
            Ok(h) => {
                self.ivf_header = Some(h);
                Ok(())
            }
            Err(e) => {
                self.done = true;
                Err(ReaderError::Ivf(e))
            }
        }
    }
    fn next_ivf_unit(&mut self) -> Result<Option<StreamUnit<'_>>, ReaderError> {
        self.read_ivf_header()?;
        self.buf.clear();
        let got = self.read_into_buf(IVF_FRAME_HEADER_SIZE)?;
        let Some(header) = self.buf.first_chunk::<IVF_FRAME_HEADER_SIZE>() else {
            self.done = true;
            if got == 0 {
                return Ok(None);
            }
            let w = short_frame_header(
                self.frame_index,
                ByteOffset::new(self.pos),
                IVF_FRAME_HEADER_SIZE - got,
            )
            .map_err(ReaderError::Ivf)?;
            return Ok(Some(StreamUnit::IvfWarning(w)));
        };
        let (size, pts) = decode_frame_header(header);
        let payload_offset = self.pos;
        self.check_cap(payload_offset, u64::from(size))?;
        self.buf.clear();
        let got = self.read_into_buf(size as usize)?;
        if got < size as usize {
            self.done = true;
            return Err(ReaderError::Ivf(IvfError::TruncatedFramePayload {
                frame_index: self.frame_index,
                offset: ByteOffset::new(self.pos),
                size,
                remaining: got,
            }));
        }
        self.frame_index += 1;
        self.last_ivf_payload_valid = true;
        Ok(Some(StreamUnit::IvfFrame {
            index: self.frame_index - 1,
            pts,
            payload_offset: ByteOffset::new(payload_offset),
            payload: &self.buf,
        }))
    }
}
impl<R: Read + Seek> TemporalUnitReader<R> {
    /// Moves the reader to a previously yielded [`UnitPosition`].
    ///
    /// # Errors
    /// Returns [`ReaderError`] when stream probing or seeking fails.
    pub fn seek(&mut self, position: UnitPosition) -> Result<(), ReaderError> {
        self.last_ivf_payload_valid = false;
        if self.detect_format()? == BitstreamFormat::Ivf {
            self.read_ivf_header()?;
        }
        self.inner
            .seek(SeekFrom::Start(position.offset))
            .map_err(ReaderError::Io)?;
        self.pos = position.offset;
        self.pending_pos = self.pending_len;
        self.frame_index = position.index;
        (self.carried, self.warning, self.done) = (false, None, false);
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::ivf::{IvfHeader, write_ivf_header};
    use crate::test_support::ivf_with_frame;
    struct OneByteAtATime<'a>(&'a [u8], usize);
    impl Read for OneByteAtATime<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if out.is_empty() || self.1 >= self.0.len() {
                return Ok(0);
            }
            out[0] = self.0[self.1];
            self.1 += 1;
            Ok(1)
        }
    }
    const TWO_ANNEX_B_UNITS: [u8; 10] =
        [0x01, 0x08, 0x02, 0x04, 0xAB, 0x01, 0x08, 0x02, 0x04, 0xCD];
    fn collect_ab<R: Read>(mut r: TemporalUnitReader<R>) -> Vec<(u64, Vec<u8>)> {
        let mut out = Vec::new();
        while let Some(StreamUnit::AnnexBObu { offset, bytes }) = r.next_unit().unwrap() {
            out.push((offset.get(), bytes.to_vec()));
        }
        out
    }
    fn collect_tus<R: Read>(r: &mut TemporalUnitReader<R>) -> Vec<(u64, Vec<u8>)> {
        let mut out = Vec::new();
        while let Some(u) = r.next_temporal_unit().unwrap() {
            assert_eq!(u.index, out.len());
            out.push((u.offset.get(), u.bytes.to_vec()));
        }
        out
    }
    #[test]
    fn annexb_and_ivf_streaming_seek_and_limits() {
        let data = [0x01, 0x08, 0x02, 0x04, 0xAB];
        let exp = vec![(0, vec![0x01, 0x08]), (2, vec![0x02, 0x04, 0xAB])];
        assert_eq!(collect_ab(TemporalUnitReader::new(&data[..])), exp);
        assert_eq!(
            collect_ab(TemporalUnitReader::new(OneByteAtATime(&data, 0))),
            exp
        );
        assert!(
            TemporalUnitReader::new(&[][..])
                .next_unit()
                .unwrap()
                .is_none()
        );
        for t in [[0x05, 0x08], [0x81, 0x80]] {
            assert_eq!(
                collect_ab(TemporalUnitReader::new(&t[..])),
                vec![(0, t.to_vec())]
            );
        }
        let exp_tus = vec![
            (0, TWO_ANNEX_B_UNITS[..5].to_vec()),
            (5, TWO_ANNEX_B_UNITS[5..].to_vec()),
        ];
        assert_eq!(
            collect_tus(&mut TemporalUnitReader::new(&TWO_ANNEX_B_UNITS[..])),
            exp_tus
        );
        assert_eq!(
            collect_tus(&mut TemporalUnitReader::new(OneByteAtATime(
                &TWO_ANNEX_B_UNITS,
                0
            ))),
            exp_tus
        );
        let (mut r, mut owned) = (TemporalUnitReader::new(&TWO_ANNEX_B_UNITS[..]), Vec::new());
        assert_eq!(
            r.next_temporal_unit_into(&mut owned)
                .unwrap()
                .unwrap()
                .bytes,
            &TWO_ANNEX_B_UNITS[..5]
        );
        let s = r.next_temporal_unit().unwrap().unwrap();
        assert_eq!(
            (s.index, s.offset.get(), s.bytes),
            (1, 5, &TWO_ANNEX_B_UNITS[5..])
        );
        assert!(matches!(
            TemporalUnitReader::with_max_unit_bytes(&TWO_ANNEX_B_UNITS[..], 4).next_temporal_unit(),
            Err(ReaderError::UnitTooLarge { declared: 5, .. })
        ));
        let mut over = vec![0xE8, 0x07];
        over.extend_from_slice(&[0u8; 8]);
        assert!(matches!(
            TemporalUnitReader::with_max_unit_bytes(&over[..], 16).next_unit(),
            Err(ReaderError::UnitTooLarge {
                declared: 1000,
                cap: 16,
                ..
            })
        ));
        let mut ivf = ivf_with_frame(&[0x01, 0x08]);
        crate::ivf::write_ivf_frame(&mut ivf, 7, &[]).unwrap();
        let mut r = TemporalUnitReader::new(io::Cursor::new(ivf.as_slice()));
        assert_eq!(r.last_ivf_payload(), None);
        let pos = r.next_temporal_unit().unwrap().unwrap().position();
        assert_eq!(r.last_ivf_payload(), Some([0x01u8, 0x08].as_slice()));
        r.seek(pos).unwrap();
        assert_eq!(r.last_ivf_payload(), None);
        assert!(
            matches!(r.next_unit().unwrap(), Some(StreamUnit::IvfFrame { payload_offset, payload, .. }) if payload_offset == ByteOffset::new(44) && payload == [0x01u8, 0x08].as_slice())
        );
        assert!(r.next_unit().unwrap().is_some() && r.last_ivf_payload() == Some([].as_slice()));
        assert!(r.next_unit().unwrap().is_none() && r.last_ivf_payload().is_none());
        let chunk: Vec<u8> = (0..=u8::MAX).cycle().take(READ_CHUNK_BYTES + 3).collect();
        let chunk_ivf = ivf_with_frame(&chunk);
        let mut cr = TemporalUnitReader::new(OneByteAtATime(&chunk_ivf, 0));
        assert!(
            matches!(cr.next_unit().unwrap(), Some(StreamUnit::IvfFrame { payload, .. }) if payload == chunk)
        );
        assert!(cr.next_unit().unwrap().is_none());
        let mut xfer = ivf_with_frame(&[1, 2]);
        crate::ivf::write_ivf_frame(&mut xfer, 7, &[3]).unwrap();
        let (mut xr, mut dest) = (TemporalUnitReader::new(&xfer[..]), vec![99]);
        let first = xr.next_temporal_unit_into(&mut dest).unwrap().unwrap();
        assert!(
            xr.last_ivf_payload().is_none()
                && xr.next_temporal_unit().unwrap().unwrap().bytes == [3]
        );
        assert_eq!(
            (xr.last_ivf_payload(), first.bytes),
            (Some([3].as_slice()), &[1, 2][..])
        );
        let mut trunc_hdr = Vec::new();
        write_ivf_header(&mut trunc_hdr, &IvfHeader::new(*b"AV02", 16, 16, 24, 1, 1)).unwrap();
        trunc_hdr.extend_from_slice(&[0x05, 0x00]);
        assert!(matches!(
            TemporalUnitReader::new(&trunc_hdr[..])
                .next_unit()
                .unwrap_err(),
            ReaderError::Ivf(IvfError::TruncatedFrameHeader {
                frame_index: 0,
                needed: 10,
                ..
            })
        ));
        let mut warn = ivf_with_frame(&[0x01, 0x08]);
        warn.extend_from_slice(&[0x05, 0x00]);
        let mut wr = TemporalUnitReader::new(&warn[..]);
        assert!(matches!(
            wr.next_unit().unwrap(),
            Some(StreamUnit::IvfFrame { .. })
        ));
        assert!(matches!(
            wr.next_unit().unwrap(),
            Some(StreamUnit::IvfWarning(
                IvfWarning::TrailingPartialFrameHeader {
                    frame_index: 1,
                    needed: 10,
                    ..
                }
            ))
        ));
        let mut gr = TemporalUnitReader::new(&warn[..]);
        assert!(
            gr.next_temporal_unit().unwrap().is_some()
                && gr.ivf_warning().is_none()
                && gr.next_temporal_unit().unwrap().is_none()
        );
        assert!(matches!(
            gr.ivf_warning(),
            Some(IvfWarning::TrailingPartialFrameHeader { frame_index: 1, .. })
        ));
        let mut tp = ivf_with_frame(&[0x01, 0x08]);
        tp.extend_from_slice(&5u32.to_le_bytes());
        tp.extend_from_slice(&3u64.to_le_bytes());
        tp.extend_from_slice(&[0x01, 0x08]);
        let mut pr = TemporalUnitReader::new(&tp[..]);
        assert!(matches!(
            pr.next_unit().unwrap(),
            Some(StreamUnit::IvfFrame { .. })
        ));
        assert!(
            matches!(
                pr.next_unit().unwrap_err(),
                ReaderError::Ivf(IvfError::TruncatedFramePayload {
                    frame_index: 1,
                    size: 5,
                    remaining: 2,
                    ..
                })
            ) && pr.last_ivf_payload().is_none()
        );
        let mut seek_ivf = ivf_with_frame(&[0x01, 0x08, 0x02, 0x04, 0xAB]);
        crate::ivf::write_ivf_frame(&mut seek_ivf, 7, &[0x01, 0x08]).unwrap();
        let seek_ab = [
            0x01, 0x08, 0x03, 0x04, 0xAB, 0xAB, 0x01, 0x08, 0x02, 0x04, 0xCD,
        ];
        for buf in [&seek_ab[..], &seek_ivf[..]] {
            let mut r = TemporalUnitReader::new(io::Cursor::new(buf));
            let mut pos = Vec::new();
            while let Some(u) = r.next_temporal_unit().unwrap() {
                pos.push(u.position());
            }
            r.seek(pos[0]).unwrap();
            let units = collect_tus(&mut r);
            let cap = units[1].1.len();
            assert!(units.len() == 2 && cap < units[0].1.len());
            let mut f = TemporalUnitReader::with_max_unit_bytes(io::Cursor::new(buf), cap);
            f.seek(pos[1]).unwrap();
            let last = f.next_temporal_unit().unwrap().unwrap();
            assert!(
                (last.index, last.bytes) == (1, &units[1].1[..])
                    && f.next_temporal_unit().unwrap().is_none()
            );
        }
        let rep = [0x01u8, 0x08].repeat(1000);
        let (mut rr, mut cnt) = (TemporalUnitReader::new(&rep[..]), 0);
        while rr.next_unit().unwrap().is_some() {
            cnt += 1;
        }
        assert!(cnt == 1000 && rr.buf_capacity() < 64);
        let mut big_ivf = Vec::new();
        write_ivf_header(&mut big_ivf, &IvfHeader::new(*b"AV02", 16, 16, 24, 1, 1)).unwrap();
        big_ivf.extend_from_slice(&(200u32 * 1024 * 1024).to_le_bytes());
        big_ivf.extend_from_slice(&0u64.to_le_bytes());
        let mut ir = TemporalUnitReader::new(&big_ivf[..]);
        assert!(
            matches!(
                ir.next_unit().unwrap_err(),
                ReaderError::Ivf(IvfError::TruncatedFramePayload { .. })
            ) && ir.buf_capacity() < (1 << 20)
        );
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;
    fn drain(data: &[u8]) {
        let mut r = TemporalUnitReader::new(data);
        for _ in 0..100_000 {
            if !matches!(r.next_unit(), Ok(Some(_))) {
                break;
            }
        }
        let (mut r, mut pos) = (TemporalUnitReader::new(io::Cursor::new(data)), Vec::new());
        while let Ok(Some(u)) = r.next_temporal_unit() {
            pos.push((u.position(), u.bytes.to_vec()));
        }
        for (p, bytes) in pos.into_iter().rev() {
            assert!(r.seek(p).is_ok());
            assert!(matches!(r.next_temporal_unit(), Ok(Some(u)) if u.bytes == bytes));
        }
    }
    proptest! {
        #[test]
        fn reader_and_ivf_never_panic(data in proptest::collection::vec(any::<u8>(), 0..2048)) {
            drain(&data);
            let mut ivf = Vec::with_capacity(IVF_SIGNATURE.len() + data.len());
            ivf.extend_from_slice(&IVF_SIGNATURE);
            ivf.extend_from_slice(&data);
            drain(&ivf);
        }
    }
}
