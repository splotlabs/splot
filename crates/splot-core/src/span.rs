// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Byte- and bit-offset newtypes shared by the parser and the validator.

use core::fmt;
use serde::{Deserialize, Serialize};
/// Zero-based byte offset into a bitstream.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct ByteOffset(u64);
impl ByteOffset {
    /// Creates a [`ByteOffset`] from a raw byte count.
    pub const fn new(value: u64) -> Self {
        Self(value)
    }
    /// Returns the raw byte offset.
    pub const fn get(self) -> u64 {
        self.0
    }
    /// Advances by `delta` bytes, saturating at [`u64::MAX`].
    #[must_use]
    pub const fn saturating_add(self, delta: u64) -> Self {
        Self(self.0.saturating_add(delta))
    }
}
impl fmt::Display for ByteOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl From<u64> for ByteOffset {
    fn from(value: u64) -> Self {
        Self(value)
    }
}
/// Bit position within a byte (`0..=7`, MSB-first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BitOffset(u8);
impl BitOffset {
    /// Creates a [`BitOffset`] from a value known to be `0..=7`.
    pub const fn from_bits(value: u8) -> Self {
        Self(value)
    }
    /// Creates a [`BitOffset`], returning `None` if `value > 7`.
    pub const fn try_new(value: u8) -> Option<Self> {
        if value <= 7 { Some(Self(value)) } else { None }
    }
    /// Returns the raw bit position (`0..=7`).
    pub const fn get(self) -> u8 {
        self.0
    }
}
impl fmt::Display for BitOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
pub_structs! {
    /// Contiguous byte span in a bitstream.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ByteSpan {
        /// Position of the first byte.
        pub start: ByteOffset,
        /// Length in bytes.
        pub len: u64,
    }
    /// Contiguous bit span relative to an observed bitstream unit.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
    pub struct BitSpan {
        /// Position of the first bit, from 0 at the start of the unit.
        pub start_bit: u64,
        /// Length in bits.
        pub bit_len: u64,
    }
}
impl ByteSpan {
    /// Creates a [`ByteSpan`].
    pub const fn new(start: ByteOffset, len: u64) -> Self {
        Self { start, len }
    }
    /// First byte offset past the end (saturating).
    pub const fn end(self) -> ByteOffset {
        self.start.saturating_add(self.len)
    }
}
impl BitSpan {
    /// Creates a [`BitSpan`].
    pub const fn new(start_bit: u64, bit_len: u64) -> Self {
        Self { start_bit, bit_len }
    }
    /// First bit index past the end (saturating).
    pub const fn end_bit(self) -> u64 {
        self.start_bit.saturating_add(self.bit_len)
    }
    /// Returns `true` when zero bits are covered.
    pub const fn is_empty(self) -> bool {
        self.bit_len == 0
    }
    /// Byte offset of [`Self::start_bit`].
    pub const fn start_byte_offset(self) -> ByteOffset {
        ByteOffset::new(self.start_bit / 8)
    }
    /// MSB-first bit offset (`0..=7`) of [`Self::start_bit`].
    pub const fn start_bit_offset(self) -> BitOffset {
        BitOffset::from_bits((self.start_bit % 8) as u8)
    }
    /// Minimal [`ByteSpan`] enclosing every byte touched by this bit span.
    pub const fn enclosing_byte_span(self) -> ByteSpan {
        let start = self.start_bit / 8;
        let len = if self.bit_len == 0 {
            0
        } else {
            self.end_bit().div_ceil(8).saturating_sub(start)
        };
        ByteSpan::new(ByteOffset::new(start), len)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn offsets_and_spans_work() {
        let o = ByteOffset::new(42);
        assert_eq!(
            (
                o.get(),
                ByteOffset::from(42),
                o.saturating_add(8).get(),
                ByteOffset::new(u64::MAX).saturating_add(1).get()
            ),
            (42, o, 50, u64::MAX)
        );
        assert!(ByteOffset::new(1) < ByteOffset::new(2));
        assert_eq!(
            (
                ByteSpan::new(ByteOffset::new(4), 6).end(),
                ByteSpan::new(ByteOffset::new(u64::MAX), 1).end()
            ),
            (ByteOffset::new(10), ByteOffset::new(u64::MAX))
        );
        assert_eq!(
            (
                ByteOffset::new(7).to_string(),
                BitOffset::from_bits(3).to_string()
            ),
            ("7".to_owned(), "3".to_owned())
        );
        assert_eq!(
            (
                BitOffset::try_new(7).map(BitOffset::get),
                BitOffset::try_new(8)
            ),
            (Some(7), None)
        );
        let span = BitSpan::new(5, 6);
        assert!(
            !span.is_empty()
                && span.end_bit() == 11
                && span.start_byte_offset() == ByteOffset::new(0)
                && span.start_bit_offset() == BitOffset::from_bits(5)
        );
        assert_eq!(
            span.enclosing_byte_span(),
            ByteSpan::new(ByteOffset::new(0), 2)
        );
        let empty = BitSpan::new(16, 0);
        assert!(
            empty.is_empty() && empty.enclosing_byte_span() == ByteSpan::new(ByteOffset::new(2), 0)
        );
    }
}
