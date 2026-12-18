// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Incremental temporal unit framing (AV2 Annex B § B.2, § 7.3.2).

use splot_core::annexb::AnnexBObuCursor;
use splot_core::error::Error;
use splot_core::ivf::IvfError;
use splot_core::leb128::read_leb128;
use splot_core::obu::read_obu_header_from_slice;
use splot_core::span::ByteOffset;
use splot_core::stream_reader::{DEFAULT_MAX_UNIT_BYTES, ReaderError};
use splot_core::types::ObuType;
use std::io;

/// What [`TuFramer::frame`] found at the start of the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    /// The first `len` bytes are one temporal unit. The caller removes them from the input.
    Unit {
        /// Length of the unit in bytes.
        len: usize,
    },
    /// The unit is incomplete. The result cannot change before the input holds `len` bytes.
    NeedMore {
        /// Smallest input length that can make progress.
        len: usize,
    },
    /// The input ended at the end of a unit.
    End,
}

/// A failure to frame the stream.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FramingError {
    /// The OBU after the valid bytes is malformed. More input cannot repair it.
    #[error("{source}")]
    Malformed {
        /// The parse failure and its absolute offset.
        source: Error,
        /// See [`FramingError::valid_len`].
        valid_len: usize,
    },
    /// The input ended inside the OBU after the valid bytes.
    #[error("truncated temporal unit: {source}")]
    Truncated {
        /// The parse failure and its absolute offset.
        source: Error,
        /// See [`FramingError::valid_len`].
        valid_len: usize,
    },
    /// The unit, or the IVF record with the unit, needs more bytes than the limit.
    #[error(
        "temporal unit at byte {offset} needs {declared} byte(s), which exceeds the {cap}-byte limit"
    )]
    UnitTooLarge {
        /// Absolute offset of the unit or of the record payload.
        offset: ByteOffset,
        /// Record length, or bytes that the unit needs from the declared OBU lengths read so far.
        declared: u64,
        /// The configured limit.
        cap: usize,
        /// See [`FramingError::valid_len`].
        valid_len: usize,
    },
    /// The IVF container is malformed. Only [`UnitReader`](crate::UnitReader) returns this.
    #[error(transparent)]
    Ivf(IvfError),
    /// The source failed. Only [`UnitReader`](crate::UnitReader) returns this.
    #[error("input read error: {0}")]
    Io(#[source] io::Error),
}

impl FramingError {
    /// Length of the complete OBUs at the start of the failed unit.
    pub const fn valid_len(&self) -> usize {
        match *self {
            Self::Malformed { valid_len, .. }
            | Self::Truncated { valid_len, .. }
            | Self::UnitTooLarge { valid_len, .. } => valid_len,
            Self::Ivf(_) | Self::Io(_) => 0,
        }
    }
}

impl From<ReaderError> for FramingError {
    fn from(error: ReaderError) -> Self {
        match error {
            ReaderError::Io(e) => Self::Io(e),
            ReaderError::Ivf(e) => Self::Ivf(e),
            ReaderError::UnitTooLarge {
                offset,
                declared,
                cap,
            } => Self::UnitTooLarge {
                offset,
                declared,
                cap,
                valid_len: 0,
            },
        }
    }
}

/// The OBU at the start of the unread bytes.
enum Next {
    /// The prefix and the header are known. The body can be incomplete.
    Obu {
        obu_type: ObuType,
        len: usize,
    },
    /// The prefix or the header is incomplete.
    Unknown,
    Malformed,
}

/// Classifies an OBU that the cursor rejected with `error`.
fn classify(rest: &[u8], error: &Error) -> Next {
    match *error {
        Error::ObuPayloadOutOfRange {
            size, remaining, ..
        } => {
            let prefix_len = rest.len().saturating_sub(remaining);
            let body = rest.get(prefix_len..).unwrap_or_default();
            match read_obu_header_from_slice(body, ByteOffset::new(0)) {
                Ok(header) => Next::Obu {
                    obu_type: header.obu_type,
                    len: prefix_len.saturating_add(size as usize),
                },
                Err(_) => Next::Unknown,
            }
        }
        Error::UnexpectedEof { .. } if read_leb128(rest, ByteOffset::new(0)).is_err() => {
            Next::Unknown
        }
        _ => Next::Malformed,
    }
}

/// Finds temporal units in a stream that arrives in arbitrary pieces.
///
/// The framer keeps numbers only. The caller keeps the bytes of the current unit, appends new
/// input, and calls [`Self::frame`] with the bytes from the start of the unit. After
/// [`Framing::Unit`] the caller removes the unit and calls again, because the input can hold more
/// units. A temporal delimiter starts the next unit and stays in the input. Reserved OBUs at the
/// start of the input belong to the unit of the delimiter after them, because a decoder ignores
/// them (AV2 § 6.3).
///
/// The scan position survives between calls, so each OBU is examined once and the caller can move
/// the bytes to another allocation. An error does not move the scan position: the same input gives
/// the same error until [`Self::reset`].
#[derive(Debug, Clone)]
pub struct TuFramer {
    offset: ByteOffset,
    scanned: usize,
    /// The scanned bytes contain an OBU that is not reserved.
    started: bool,
    cap: usize,
}

impl Default for TuFramer {
    fn default() -> Self {
        Self::with_max_unit_bytes(DEFAULT_MAX_UNIT_BYTES)
    }
}

impl TuFramer {
    /// Creates a framer that accepts units up to `cap` bytes.
    pub const fn with_max_unit_bytes(cap: usize) -> Self {
        Self {
            offset: ByteOffset::new(0),
            scanned: 0,
            started: false,
            cap,
        }
    }
    /// Absolute offset of the current unit.
    pub const fn offset(&self) -> ByteOffset {
        self.offset
    }
    /// Forgets the current unit. The next input starts a unit at `offset`.
    pub const fn reset(&mut self, offset: ByteOffset) {
        (self.offset, self.scanned, self.started) = (offset, 0, false);
    }
    /// Examines `data`, which starts at [`Self::offset`].
    ///
    /// Set `end_of_input` when no more bytes follow `data`: at the end of the stream, or when the
    /// container gives the end of the unit. The last unit then needs no delimiter after it.
    ///
    /// # Errors
    /// Returns [`FramingError`] for a malformed OBU, a truncated last OBU, or an oversized unit.
    pub fn frame(&mut self, data: &[u8], end_of_input: bool) -> Result<Framing, FramingError> {
        loop {
            let rest = data.get(self.scanned..).unwrap_or_default();
            let at = self.offset.saturating_add(self.scanned as u64);
            let valid_len = self.scanned;
            let (next, error) = match AnnexBObuCursor::new(rest, at).next_obu() {
                Ok(Some(obu)) => {
                    let prefix_len = obu.offset.get() - at.get();
                    let next = Next::Obu {
                        obu_type: obu.header.obu_type,
                        len: prefix_len as usize + obu.size as usize,
                    };
                    (next, None)
                }
                Ok(None) => {
                    return Ok(match (end_of_input, valid_len) {
                        (true, 0) => Framing::End,
                        (true, _) => self.take_unit(),
                        (false, _) => Framing::NeedMore { len: valid_len + 1 },
                    });
                }
                Err(source) => (classify(rest, &source), Some(source)),
            };
            let needed = match next {
                Next::Obu { obu_type, .. }
                    if obu_type == ObuType::TemporalDelimiter && self.started =>
                {
                    return Ok(self.take_unit());
                }
                Next::Obu { len, .. } => {
                    let needed = valid_len.saturating_add(len);
                    if needed > self.cap {
                        return Err(FramingError::UnitTooLarge {
                            offset: self.offset,
                            declared: needed as u64,
                            cap: self.cap,
                            valid_len,
                        });
                    }
                    needed
                }
                Next::Unknown => data.len() + 1,
                Next::Malformed => data.len(),
            };
            match (next, error) {
                (Next::Obu { obu_type, .. }, None) => {
                    self.scanned = needed;
                    self.started |= !obu_type.is_reserved();
                }
                (Next::Malformed, Some(source)) => {
                    return Err(FramingError::Malformed { source, valid_len });
                }
                (_, Some(source)) if end_of_input => {
                    return Err(FramingError::Truncated { source, valid_len });
                }
                _ => return Ok(Framing::NeedMore { len: needed }),
            }
        }
    }

    fn take_unit(&mut self) -> Framing {
        let len = core::mem::take(&mut self.scanned);
        self.started = false;
        self.offset = self.offset.saturating_add(len as u64);
        Framing::Unit { len }
    }
}
