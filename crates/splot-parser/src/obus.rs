// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Borrowed OBU iteration over a temporal unit with a known end (AV2 Annex B § B.2).

use splot_core::annexb::{AnnexBObuCursor, ObuEnvelope};
use splot_core::error::Result;
use splot_core::span::{ByteOffset, ByteSpan};
use std::ops::Deref;

/// One OBU and the position of its length prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Obu<'a> {
    start: ByteOffset,
    envelope: ObuEnvelope<'a>,
}

impl<'a> Obu<'a> {
    /// The header, the declared size and the borrowed payload.
    pub const fn envelope(&self) -> &ObuEnvelope<'a> {
        &self.envelope
    }
    /// The `obu_length` prefix.
    pub const fn prefix_span(&self) -> ByteSpan {
        ByteSpan::new(self.start, self.envelope.offset.get() - self.start.get())
    }
    /// The OBU header, which follows the prefix.
    pub const fn header_span(&self) -> ByteSpan {
        let len = self.envelope.header.header_size_bytes as u64;
        ByteSpan::new(self.envelope.offset, len)
    }
    /// The OBU payload, which follows the header.
    pub fn payload_span(&self) -> ByteSpan {
        let len = self.envelope.payload.len() as u64;
        ByteSpan::new(self.envelope.payload_offset(), len)
    }
}

impl<'a> Deref for Obu<'a> {
    type Target = ObuEnvelope<'a>;
    fn deref(&self) -> &Self::Target {
        &self.envelope
    }
}

/// Iterator over the OBUs of one unit, without a payload parse.
///
/// The end of `bytes` is the end of the unit: no temporal delimiter has to follow. The iterator
/// returns the OBUs before a malformed or truncated OBU, then the error, then `None`.
#[derive(Debug, Clone)]
pub struct Obus<'a> {
    cursor: AnnexBObuCursor<'a>,
    failed: bool,
}

impl<'a> Obus<'a> {
    /// Iterates `bytes`, whose first byte is at the absolute position `offset`.
    pub const fn new(bytes: &'a [u8], offset: ByteOffset) -> Self {
        Self {
            cursor: AnnexBObuCursor::new(bytes, offset),
            failed: false,
        }
    }
    /// Absolute end of the OBUs returned so far, which is the valid prefix after an error.
    pub const fn offset(&self) -> ByteOffset {
        self.cursor.offset()
    }
}

impl<'a> Iterator for Obus<'a> {
    type Item = Result<Obu<'a>>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        let start = self.cursor.offset();
        let next = self.cursor.next_obu();
        self.failed = next.is_err();
        next.map(|obu| obu.map(|envelope| Obu { start, envelope }))
            .transpose()
    }
}
impl std::iter::FusedIterator for Obus<'_> {}
