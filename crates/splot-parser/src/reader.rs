// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Forward-only temporal unit reader over raw streams and IVF files.

use crate::framer::{Framing, FramingError, TuFramer};
use crate::obus::Obus;
use splot_core::ivf::{IvfHeader, IvfWarning};
use splot_core::span::ByteOffset;
use splot_core::stream_reader::{DEFAULT_MAX_UNIT_BYTES, TemporalUnitReader};
use std::io::Read;
use std::ops::Range;

/// The IVF record that contains a unit. One record can contain several units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IvfRecord {
    /// The IVF file header, which has the timebase of `pts`.
    pub header: IvfHeader,
    /// Zero-based index of the record in the file.
    pub index: usize,
    /// Presentation timestamp of the record, in IVF timebase units. It belongs to the record and
    /// not to each unit in it.
    pub pts: u64,
    /// Absolute offset of the record payload.
    pub offset: ByteOffset,
    /// Length of the record payload in bytes.
    pub len: usize,
}

/// One temporal unit borrowed from a [`UnitReader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unit<'a> {
    /// Zero-based index of the unit in the input.
    pub index: usize,
    /// Absolute offset of the unit in the input.
    pub offset: ByteOffset,
    /// The length-delimited OBUs of the unit.
    pub bytes: &'a [u8],
    /// The container record, or `None` for a raw stream.
    pub record: Option<IvfRecord>,
}

impl<'a> Unit<'a> {
    /// Iterates the OBUs of the unit.
    pub const fn obus(&self) -> Obus<'a> {
        Obus::new(self.bytes, self.offset)
    }
}

/// Reads temporal units from a raw Annex B stream or an IVF file.
///
/// An IVF record also ends the unit in it. An error in one IVF record does not stop the reader:
/// the next call continues with the next record. All other errors end the stream.
#[derive(Debug)]
pub struct UnitReader<R: Read> {
    source: TemporalUnitReader<R>,
    framer: TuFramer,
    chunk: Vec<u8>,
    chunk_offset: ByteOffset,
    consumed: usize,
    record: Option<IvfRecord>,
    index: usize,
    rejected: Option<Range<usize>>,
    done: bool,
}

impl<R: Read> UnitReader<R> {
    /// Creates a reader that accepts units and IVF records up to [`DEFAULT_MAX_UNIT_BYTES`]. It
    /// makes many small reads, so put a [`BufReader`](std::io::BufReader) around a file.
    pub fn new(source: R) -> Self {
        Self::with_max_unit_bytes(source, DEFAULT_MAX_UNIT_BYTES)
    }
    /// Creates a reader that accepts units and IVF records up to `cap` bytes.
    pub fn with_max_unit_bytes(source: R, cap: usize) -> Self {
        Self {
            source: TemporalUnitReader::with_max_unit_bytes(source, cap),
            framer: TuFramer::with_max_unit_bytes(cap),
            chunk: Vec::new(),
            chunk_offset: ByteOffset::new(0),
            consumed: 0,
            record: None,
            index: 0,
            rejected: None,
            done: false,
        }
    }
    /// The IVF file header, available after the first [`Self::next_unit`] call.
    pub const fn ivf_header(&self) -> Option<IvfHeader> {
        self.source.ivf_header()
    }
    /// The incomplete IVF record header that ended the input, if any.
    pub const fn ivf_warning(&self) -> Option<&IvfWarning> {
        self.source.ivf_warning()
    }
    /// The unit that the last [`Self::next_unit`] call rejected, up to its last complete OBU.
    /// The bytes are empty when the first OBU is not valid.
    pub fn valid_prefix(&self) -> Option<Unit<'_>> {
        self.rejected.clone().map(|range| self.unit(range))
    }
    /// Reads the next unit, or `None` at the end of the input.
    ///
    /// # Errors
    /// Returns [`FramingError`] for a read failure, a malformed container, or a unit that
    /// [`TuFramer`] rejects. A unit that [`TuFramer`] rejects also has an index. An IVF record
    /// above the limit has no index and no [`Self::valid_prefix`], because it is not read.
    pub fn next_unit(&mut self) -> Result<Option<Unit<'_>>, FramingError> {
        self.rejected = None;
        loop {
            let start = self.consumed;
            let rest = self.chunk.get(start..).unwrap_or_default();
            match self
                .framer
                .frame(rest, self.done || self.source.ivf_header().is_some())
            {
                Ok(Framing::Unit { len }) => {
                    self.consumed += len;
                    self.index += 1;
                    return Ok(Some(self.unit(start..self.consumed)));
                }
                Ok(_) if self.done => return Ok(None),
                Ok(Framing::End) => self.fill(0)?,
                Ok(Framing::NeedMore { len }) => self.fill(len - rest.len())?,
                Err(error) => {
                    self.done = self.record.is_none();
                    self.rejected = Some(start..start + error.valid_len());
                    self.consumed = self.chunk.len();
                    self.framer.reset(ByteOffset::new(0));
                    self.index += 1;
                    return Err(error);
                }
            }
        }
    }

    fn unit(&self, range: Range<usize>) -> Unit<'_> {
        Unit {
            index: self.index - 1,
            offset: self.chunk_offset.saturating_add(range.start as u64),
            bytes: self.chunk.get(range).unwrap_or_default(),
            record: self.record,
        }
    }

    /// Reads `missing` bytes of a raw stream, or the next IVF record.
    fn fill(&mut self, missing: usize) -> Result<(), FramingError> {
        self.done = true;
        self.chunk.drain(..core::mem::take(&mut self.consumed));
        self.chunk_offset = self.framer.offset();
        let raw = self.source.read_raw_into(&mut self.chunk, missing);
        if let Some(read) = raw.inspect_err(|_| {
            self.chunk.clear();
            self.framer.reset(ByteOffset::new(0));
        })? {
            self.done = read < missing;
            return Ok(());
        }
        let Some(chunk) = self.source.next_temporal_unit_into(&mut self.chunk)? else {
            return Ok(());
        };
        (self.done, self.chunk_offset) = (false, chunk.offset);
        let file = self.source.ivf_header();
        self.record = chunk.pts.zip(file).map(|(pts, header)| IvfRecord {
            header,
            index: chunk.index,
            pts,
            offset: chunk.offset,
            len: chunk.bytes.len(),
        });
        self.framer.reset(chunk.offset);
        Ok(())
    }
}
